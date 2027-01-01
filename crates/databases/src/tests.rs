use std::{ffi::OsStr, os::unix::ffi::OsStrExt, time::Duration};

use olo_kit::{MouseButton, TextInputEvent, View as _, WindowHandle, WindowOptions, lint, open_window, point, px};
use rusqlite::Connection;

use super::Workspace;

fn click_row(window: &WindowHandle<Workspace>, text: &str) {
    lint::settle(window);
    let nodes = lint::nodes(window);
    let row = nodes.iter().find(|n| n.role == "Row" && n.name.as_ref().is_some_and(|s| s.contains(text)) && !n.offscreen).unwrap_or_else(|| panic!("Missing row {text} in {nodes:?}"));
    let at = point(px(row.x + row.width / 2.), px(row.y + row.height / 2.));
    for down in [true, false] {
        lint::drawn(window, move |cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(Duration::from_secs(5)).expect("The database row did not answer the click.");
    }
}

#[test]
fn undo_stays_in_its_column_and_a_draft_survives_a_reload() -> anyhow::Result<()> {
    let _lint = lint::Lint::new();
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join(OsStr::from_bytes(b"Addresses-\xff.sqlite"));
    let db = Connection::open(&path)?;
    db.execute_batch("CREATE TABLE cities(id INTEGER PRIMARY KEY, name TEXT, country TEXT); INSERT INTO cities VALUES(1,'Cork','Ireland')")?;
    let window = open_window(WindowOptions::new("Databases", 900., 540.), Workspace::new);
    window.update(move |v, cx| v.open_files(vec![path], cx));
    lint::until_drawn(&window, "opening the database with a non-UTF-8 name", |v, _| v.job.is_none());
    click_row(&window, "Cork");
    assert!(lint::drawn(&window, |cx| cx.command("edit-row")));
    let type_value = |text: &'static str| {
        assert!(lint::drawn(&window, |cx| cx.command("select-all")));
        lint::drawn(&window, move |cx| cx.headless_text_input(TextInputEvent::Insert(text.into())));
    };
    type_value("Lisbon");
    click_row(&window, "Ireland");
    lint::drawn(&window, |cx| cx.command("undo"));
    assert!(lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes.iter().any(|n| n.role == "TextInput" && n.focused && n.value.as_deref() == Some("Ireland"))));
    type_value("Portugal");
    let saved = lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.snapshot(cx)).unwrap());
    window.close();
    // A session may restart again before SQLite has reopened the file.
    let pending = open_window(WindowOptions::new("Databases", 372., 204.), Workspace::new);
    let saved_again = lint::drawn(&pending, move |cx| {
        cx.update_main_view(|v: &mut Workspace, cx| {
            v.restore(&saved, cx);
            let state = v.snapshot(cx);
            v.command("stop", cx);
            state
        })
        .unwrap()
    });
    lint::until_drawn(&pending, "stopping the first restore", |v, _| v.job.is_none());
    let (saved, blocked, may_close) = lint::drawn(&pending, |cx| cx.update_main_view(|v: &mut Workspace, cx| (v.snapshot(cx), v.session_blocked(cx), v.close_requested(cx))).unwrap());
    assert!(blocked && !may_close);
    assert_eq!(saved_again, saved);
    pending.close();
    let restored = open_window(WindowOptions::new("Databases", 372., 204.), Workspace::new);
    restored.update(move |v, cx| v.restore(&saved, cx));
    lint::until_drawn(&restored, "recovering the unfinished edit", |v, _| v.job.is_none());
    let read = || db.query_row("SELECT name, country FROM cities WHERE id = 1", [], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)));
    assert_eq!(read()?, ("Cork".into(), "Ireland".into()));
    assert!(lint::drawn(&restored, |cx| cx.command("save")));
    lint::until_drawn(&restored, "saving the edited row", |v, _| v.job.is_none());
    assert_eq!(read()?, ("Lisbon".into(), "Portugal".into()));
    restored.close();
    Ok(())
}

#[test]
fn copy_row_keeps_null_text_and_multiline_cells_distinct_in_browse_and_query() -> anyhow::Result<()> {
    let _lint = lint::Lint::new();
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("Notes.sqlite");
    let db = Connection::open(&path)?;
    db.execute_batch("CREATE TABLE notes(note TEXT, empty TEXT, missing TEXT, label TEXT, data BLOB)")?;
    db.execute("INSERT INTO notes VALUES(?1,'',NULL,'NULL',x'00FF')", ["One\t\"Two\"\nThree"])?;
    let window = open_window(WindowOptions::new("Databases", 900., 540.), Workspace::new);
    window.update(move |v, cx| v.open_files(vec![path], cx));
    lint::until_drawn(&window, "opening Notes.sqlite", |v, _| v.job.is_none());
    for query in [false, true] {
        if query {
            assert!(lint::drawn(&window, |cx| cx.command("query") && cx.command("run-query")));
            lint::until_drawn(&window, "running the query", |v, _| v.job.is_none());
        }
        let doc = lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.agent_document(&serde_json::json!({"action":"inspect"}), cx).unwrap()).unwrap());
        let first = &doc["rows"][0];
        assert_eq!(first[0]["value"], "One\t\"Two\"\nThree");
        assert_eq!(first[1]["value"], "");
        assert_eq!(first[2]["kind"], "Null");
        assert!(first[2]["value"].is_null());
        assert_eq!(first[3]["value"], "NULL");
        assert_eq!(first[4]["value"], "00FF");
        click_row(&window, "Three");
        assert!(lint::drawn(&window, |cx| cx.command("copy")));
        lint::until_drawn(&window, "copying the complete row", |v, _| v.job.is_none());
        assert!(
            lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| { v.menus(cx).iter().any(|m| m.find_action("copy").is_some_and(|a| a.enabled)) }).unwrap()),
            "Copy should keep the selection active"
        );
        let (send, receive) = std::sync::mpsc::channel();
        olo_kit::clipboard::paste_item(move |item| {
            let _ = send.send(item.and_then(|i| i.text()));
        });
        assert_eq!(receive.recv_timeout(Duration::from_secs(5))?.as_deref(), Some("\"One\t\"\"Two\"\"\nThree\"\t\"\"\tNULL\t\"NULL\"\tx'00FF'"));
    }
    let target = tmp.path().join("Review.sqlite");
    let dest = Connection::open(&target)?;
    dest.execute_batch("CREATE TABLE notes(note TEXT, empty TEXT, missing TEXT, label TEXT, data BLOB)")?;
    let review = open_window(WindowOptions::new("Databases", 780., 480.), Workspace::new);
    review.update(move |v, cx| v.open_files(vec![target], cx));
    lint::until_drawn(&review, "opening the paste target", |v, _| v.job.is_none());
    assert!(lint::drawn(&review, |cx| cx.command("paste")));
    lint::until_drawn(&review, "reviewing the typed row", |v, _| v.history.showing && v.job.is_none());
    let state = lint::drawn(&review, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.snapshot(cx)).unwrap());
    let cells = &state["changes"][0]["changes"][0]["Save"]["cells"];
    assert_eq!(cells[0]["text"], "One\t\"Two\"\nThree");
    assert_eq!(cells[1]["text"], "");
    assert_eq!(cells[1]["kind"], "Text");
    assert_eq!(cells[2]["kind"], "Null");
    assert_eq!(cells[3]["text"], "NULL");
    assert_eq!(cells[3]["kind"], "Text");
    assert_eq!(cells[4]["text"], "00FF");
    assert_eq!(cells[4]["kind"], "Blob");
    assert_eq!(dest.query_row("SELECT count(*) FROM notes", [], |r| r.get::<_, i64>(0))?, 0);
    review.close();
    window.close();
    Ok(())
}

#[test]
fn staged_agent_edits_are_undoable_and_recovered_without_the_database_path() -> anyhow::Result<()> {
    use serde_json::json;
    let _lint = lint::Lint::new();
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("Private.sqlite");
    let db = Connection::open(&path)?;
    db.execute_batch("CREATE TABLE notes(id INTEGER PRIMARY KEY, line TEXT); INSERT INTO notes VALUES(1, 'Old');")?;
    let window = open_window(WindowOptions::new("Databases", 900., 540.), Workspace::new);
    window.update(move |v, cx| v.open_files(vec![path], cx));
    lint::until_drawn(&window, "opening the data grid", |v, _| v.job.is_none());
    let previous = lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.agent_revision(cx)).unwrap());
    click_row(&window, "Old");
    let state = lint::drawn(&window, move |cx| {
        cx.update_main_view(|v: &mut Workspace, cx| {
            let stale = json!({"action":"edit", "op":"set-cell","row":0,"column":1,"kind":"Text","value":"Wrong","revision":previous});
            assert!(v.agent_document(&stale, cx).is_err());
            let initial = v.agent_document(&json!({"action":"inspect"}), cx).unwrap();
            let edit = json!({"action":"edit", "op":"set-cell","row":0,"column":1,"kind":"Text","value":"New","revision":initial["revision"]});
            v.agent_document(&edit, cx).unwrap();
            assert!(v.agent_document(&edit, cx).is_err());
            let inspect = json!({"action":"inspect"});
            assert_eq!(v.agent_document(&inspect, cx).unwrap()["rows"][0][1]["value"], "New");
            v.agent_document(&json!({"action":"edit", "op":"undo"}), cx).unwrap();
            assert_eq!(v.agent_document(&inspect, cx).unwrap()["rows"][0][1]["value"], "Old");
            v.agent_document(&json!({"action":"edit", "op":"redo"}), cx).unwrap();
            assert!(v.agent_document(&json!({"action":"edit", "op":"commit"}), cx).is_err());
            v.recovery(cx)()
        })
        .unwrap()
    });
    assert!(!state.to_string().contains("Private.sqlite"));
    window.close();
    let restored = open_window(WindowOptions::new("Databases", 480., 310.), Workspace::new);
    lint::drawn(&restored, move |cx| {
        cx.update_main_view(|v: &mut Workspace, cx| {
            assert!(v.recover(&state, cx));
            assert!(v.document_paths().is_empty());
            assert!(v.session_blocked(cx));
            assert!(v.command("commit", cx));
            assert!(v.job.is_none());
            assert!(v.recovery(cx)().to_string().contains("New"));
        })
        .unwrap()
    });
    assert_eq!(db.query_row("SELECT line FROM notes", [], |r| r.get::<_, String>(0))?, "Old");
    restored.close();
    Ok(())
}

fn reject_value_paste(window: &WindowHandle<Workspace>, text: String) {
    let (tx, rx) = std::sync::mpsc::channel();
    olo_kit::clipboard::write_then(olo_kit::ClipboardItem::new_string(text), move |ok| {
        let _ = tx.send(ok);
    });
    assert!(rx.recv_timeout(lint::HANG_GUARD).unwrap());
    assert!(lint::drawn(window, |cx| cx.command("paste")));
    let deadline = std::time::Instant::now() + lint::HANG_GUARD;
    while olo_kit::ask_windows(deadline.saturating_duration_since(std::time::Instant::now()), |cx| {
        let nodes = cx.agent_nodes();
        let ok = nodes.iter().find(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_str() == olo_kit::tr!("OK")))?;
        cx.click_at(ok.bounds.center());
        Some(())
    })
    .is_empty()
    {
        assert!(std::time::Instant::now() < deadline, "No warning for the oversized paste");
    }
}

#[test]
fn undo_after_a_rejected_inline_paste_does_not_turn_null_into_empty_text() -> anyhow::Result<()> {
    let _lint = lint::Lint::new();
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("Labels.sqlite");
    let db = Connection::open(&path)?;
    db.execute_batch("CREATE TABLE labels(name TEXT); INSERT INTO labels VALUES(NULL)")?;
    let window = open_window(WindowOptions::new("Databases", 640., 400.), Workspace::new);
    window.update(move |v, cx| v.open_files(vec![path], cx));
    lint::until_drawn(&window, "opening the empty label", |v, _| v.job.is_none());
    click_row(&window, "NULL");
    assert!(lint::drawn(&window, |cx| cx.command("edit-cell")));
    reject_value_paste(&window, "X".repeat(super::db::MAX_VALUE + 1));
    lint::drawn(&window, |cx| cx.command("undo"));
    assert!(lint::drawn(&window, |cx| cx.command("save")));
    let grid = lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.agent_document(&serde_json::json!({"action":"inspect"}), cx).unwrap()).unwrap());
    assert_eq!(grid["rows"][0][0]["kind"], "Null");
    assert_eq!(grid["pending"], 0);
    window.close();
    Ok(())
}

#[test]
fn a_rejected_multibyte_paste_in_the_row_form_preserves_redo() -> anyhow::Result<()> {
    let _lint = lint::Lint::new();
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("Labels.sqlite");
    let db = Connection::open(&path)?;
    db.execute_batch("CREATE TABLE labels(name TEXT, notes TEXT, details TEXT)")?;
    // The two other values leave five bytes for the label. Maple fits
    // exactly, but two three-byte characters would exceed the row limit.
    let notes = "a".repeat(super::db::MAX_VALUE);
    let details = "b".repeat(super::db::MAX_ROW - notes.len() - 5);
    db.execute("INSERT INTO labels VALUES('Cedar', ?1, ?2)", [notes, details])?;
    let window = open_window(WindowOptions::new("Databases", 810., 520.), Workspace::new);
    window.update(move |v, cx| v.open_files(vec![path], cx));
    lint::until_drawn(&window, "opening the full row", |v, _| v.job.is_none());
    click_row(&window, "Cedar");
    assert!(lint::drawn(&window, |cx| cx.command("edit-row")));
    assert!(lint::drawn(&window, |cx| cx.command("select-all")));
    let field = || lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes.into_iter().find(|n| n.role == "TextInput" && n.focused).and_then(|n| n.value));
    lint::drawn(&window, |cx| cx.headless_text_input(TextInputEvent::Insert("Maple".into())));
    assert_eq!(field().as_deref(), Some("Maple"));
    assert!(lint::drawn(&window, |cx| cx.command("undo")));
    assert_eq!(field().as_deref(), Some("Cedar"));
    reject_value_paste(&window, "茶葉".into());
    assert_eq!(field().as_deref(), Some("Cedar"));
    assert!(lint::drawn(&window, |cx| cx.command("redo")));
    assert_eq!(field().as_deref(), Some("Maple"));
    assert!(lint::drawn(&window, |cx| cx.command("save")));
    lint::until_drawn(&window, "saving the redone label", |v, _| v.job.is_none());
    assert_eq!(db.query_row("SELECT name FROM labels", [], |r| r.get::<_, String>(0))?, "Maple");
    window.close();
    Ok(())
}

#[test]
fn an_oversized_inline_paste_keeps_the_previous_edit_for_reopening() -> anyhow::Result<()> {
    let _lint = lint::Lint::new();
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("Labels.sqlite");
    let db = Connection::open(&path)?;
    db.execute_batch("CREATE TABLE labels(name TEXT); INSERT INTO labels VALUES('Cedar')")?;
    let window = open_window(WindowOptions::new("Databases", 640., 400.), Workspace::new);
    window.update(move |v, cx| v.open_files(vec![path], cx));
    lint::until_drawn(&window, "opening the editable label", |v, _| v.job.is_none());
    click_row(&window, "Cedar");
    assert!(lint::drawn(&window, |cx| cx.command("edit-cell")));
    lint::drawn(&window, |cx| cx.headless_text_input(TextInputEvent::Insert("Maple".into())));
    assert!(lint::drawn(&window, |cx| cx.command("select-all")));
    lint::drawn(&window, |cx| cx.headless_text_input(TextInputEvent::Insert("A".repeat(super::db::MAX_VALUE + 1).into())));
    let saved = lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.snapshot(cx)).unwrap());
    window.close();
    let restored = open_window(WindowOptions::new("Databases", 640., 400.), Workspace::new);
    restored.update(move |v, cx| v.restore(&saved, cx));
    lint::until_drawn(&restored, "reopening the edited label", |v, _| v.job.is_none());
    assert!(lint::drawn(&restored, |cx| cx.command("save")));
    lint::until_drawn(&restored, "saving the edited label", |v, _| v.job.is_none());
    assert_eq!(db.query_row("SELECT name FROM labels", [], |r| r.get::<_, String>(0))?, "Maple");
    restored.close();
    Ok(())
}

#[test]
fn inline_edits_and_pasted_rows_share_review_and_leave_disk_untouched_until_commit() -> anyhow::Result<()> {
    let _lint = lint::Lint::new();
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("Meals.sqlite");
    let db = Connection::open(&path)?;
    db.execute_batch("CREATE TABLE meals(dish TEXT); INSERT INTO meals VALUES ('Soup'),('Bread')")?;
    let window = open_window(WindowOptions::new("Databases", 480., 300.), Workspace::new);
    window.update(move |v, cx| v.open_files(vec![path], cx));
    lint::until_drawn(&window, "opening the editable grid", |v, _| v.job.is_none());
    click_row(&window, "Soup");
    assert!(lint::drawn(&window, |cx| cx.command("edit-cell")));
    lint::drawn(&window, |cx| cx.headless_text_input(TextInputEvent::Insert("Salad".into())));
    assert!(lint::drawn(&window, |cx| cx.command("save")));
    let inspect = || lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.agent_document(&serde_json::json!({"action":"inspect"}), cx).unwrap()).unwrap());
    assert_eq!(inspect()["rows"][0][0]["value"], "Salad");
    lint::drawn(&window, |cx| {
        // A sheet's plain display text would split the first cell into two rows.
        olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string("Fruit\nSalad\nCheese".into()).and_data("text/tab-separated-values", b"\"Fruit\nSalad\"\nCheese".as_slice()));
        assert!(cx.command("paste"));
    });
    lint::until_drawn(&window, "preparing pasted rows for review", |v, _| v.history.showing && v.job.is_none());
    let nodes = lint::nodes(&window);
    assert!(nodes.iter().any(|n| n.role == "ColumnHeader" && n.name.as_deref() == Some("dish")));
    assert!(nodes.iter().any(|n| n.role == "Row" && n.name.as_deref().is_some_and(|name| name.contains("After") && name.contains("Fruit"))));
    let rows = inspect();
    assert_eq!(rows["rows"][0][0]["value"], "Fruit\nSalad");
    assert_eq!(rows["rows"][1][0]["value"], "Cheese");
    assert!(lint::drawn(&window, |cx| cx.command("undo")));
    let rows = inspect();
    assert_eq!(rows["rows"][0][0]["value"], "Salad");
    assert_eq!(rows["rows"][1][0]["value"], "Bread");
    assert!(lint::drawn(&window, |cx| cx.command("undo")));
    assert_eq!(inspect()["rows"][0][0]["value"], "Soup");
    assert_eq!(db.query_row("SELECT group_concat(dish, ',') FROM meals", [], |r| r.get::<_, String>(0))?, "Soup,Bread");
    window.close();
    Ok(())
}

#[test]
fn formatted_sql_and_independent_query_tabs_survive_session_handoff() -> anyhow::Result<()> {
    let _lint = lint::Lint::new();
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("Notes.sqlite");
    Connection::open(&path)?.execute_batch("CREATE TABLE notes(body TEXT); INSERT INTO notes VALUES ('task')")?;
    let window = open_window(WindowOptions::new("Databases", 816., 440.), Workspace::new);
    window.update(move |v, cx| v.open_files(vec![path], cx));
    lint::until_drawn(&window, "opening a database for SQL", |v, _| v.job.is_none());
    assert!(lint::drawn(&window, |cx| cx.command("query")));
    // Closing the last editor leaves a fresh field. A completion from
    // the suggested query must never insert text into the new field.
    let offers_completions = || lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes.iter().any(|n| n.role == "ComboBox" && n.name.as_deref() == Some("SQL completion")));
    assert!(lint::drawn(&window, |cx| cx.command("complete")));
    assert!(offers_completions());
    assert!(lint::drawn(&window, |cx| cx.command("close-query")));
    assert!(!offers_completions());
    assert!(lint::drawn(&window, |cx| {
        let nodes = olo_kit::agent::tree(cx).nodes;
        let menus = cx.update_main_view(|v: &mut Workspace, cx| v.menus(cx)).unwrap();
        [("Run", "run-query"), ("Plan", "plan")].iter().all(|&(label, command)| {
            nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some(label) && !n.enabled) && menus.iter().any(|m| m.find_action(command).is_some_and(|a| !a.enabled))
        })
    }));
    // The same SQL in an earlier comment must not move the error location.
    lint::drawn(&window, |cx| cx.headless_text_input(TextInputEvent::Insert("-- SELECT FROM notes\nSELECT FROM notes".into())));
    assert!(lint::drawn(&window, |cx| cx.command("plan")));
    lint::until_drawn(&window, "checking the bad statement", |v, _| v.job.is_none());
    assert!(lint::nodes(&window).iter().any(|n| n.name.as_deref().is_some_and(|s| s.contains("Line 2, column 8"))));
    assert!(lint::drawn(&window, |cx| cx.command("select-all")));
    lint::drawn(&window, |cx| cx.headless_text_input(TextInputEvent::Insert("select 'from; where' as phrase, body from notes".into())));
    assert!(lint::drawn(&window, |cx| cx.command("format")));
    assert!(lint::drawn(&window, |cx| cx.command("run-query")));
    lint::until_drawn(&window, "checking the result after formatting", |v, _| v.job.is_none());
    click_row(&window, "from; where");
    assert!(lint::drawn(&window, |cx| cx.command("new-query")));
    lint::drawn(&window, |cx| cx.headless_text_input(TextInputEvent::Insert("SELECT 42".into())));
    let state = lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.snapshot(cx)).unwrap());
    assert!(lint::drawn(&window, |cx| cx.command("result-query")));
    let original = lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.snapshot(cx)).unwrap());
    assert_eq!(original["active"], 0);
    assert_eq!(original["editors"], state["editors"]);
    window.close();
    let restored = open_window(WindowOptions::new("Databases", 620., 360.), Workspace::new);
    restored.update(move |v, cx| {
        v.configure("query", cx);
        v.restore(&state, cx);
    });
    lint::until_drawn(&restored, "restoring the SQL tabs", |v, _| v.job.is_none());
    let state = lint::drawn(&restored, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.snapshot(cx)).unwrap());
    assert_eq!(state["editors"][0]["text"], "SELECT 'from; where' AS phrase, body\nFROM notes");
    assert_eq!(state["editors"][1]["text"], "SELECT 42");
    assert_eq!(state["active"], 1);
    restored.close();
    Ok(())
}

#[test]
fn recovered_import_copies_every_row_even_when_the_preview_is_shorter() -> anyhow::Result<()> {
    use serde_json::json;
    let _lint = lint::Lint::new();
    let window = open_window(WindowOptions::new("Databases", 680., 420.), Workspace::new);
    let changes = (0..80)
        .map(|i| {
            json!({"Save": {"original":null, "cells":[
                {"kind":"Text","text":format!("{i} {}", "ø".repeat(512))}
            ]}})
        })
        .collect::<Vec<_>>();
    let state = json!({"version":1,"editors":[],"changes":[
        {"label":"Import", "table":"notes", "version":1, "sql":[], "changes":changes}
    ]});
    assert!(lint::drawn(&window, move |cx| cx.update_main_view(|v: &mut Workspace, cx| v.recover(&state, cx)).unwrap()));
    assert!(lint::drawn(&window, |cx| cx.command("copy")));
    lint::until_drawn(&window, "copying the recovered import", |v, _| v.job.is_none());
    let (send, receive) = std::sync::mpsc::channel();
    olo_kit::clipboard::paste_item(move |item| {
        let _ = send.send(item.and_then(|i| i.text()));
    });
    let text = receive.recv_timeout(Duration::from_secs(5))?.unwrap();
    assert_eq!(text.lines().count(), 80);
    assert_eq!(text.lines().last(), Some(format!("+ 79 {}", "ø".repeat(512)).as_str()));
    assert!(lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.session_blocked(cx) && v.document_paths().is_empty()).unwrap()));
    window.close();
    Ok(())
}

#[test]
fn changing_the_workbench_keeps_results_and_editor_history_in_the_same_window() -> anyhow::Result<()> {
    use olo_kit::parts::Part;
    use std::sync::Arc;
    fn layout(first_results: bool, show_editor: bool) -> Arc<Part> {
        let part = |kind: &str| Part { kind: kind.into(), key: kind.into(), ..Default::default() };
        let mut grid = part("DataGrid");
        grid.props.insert("source".into(), "results".into());
        let mut model = part("DocumentModel");
        if show_editor {
            let mut row = part("Row");
            row.children.push(part("SqlEditor"));
            if !first_results {
                row.children.push(part("SqlActions"));
            }
            model.children.push(row);
        }
        model.children.push(grid);
        model.children.push(part("PageNavigation"));
        if first_results {
            model.children.reverse();
        }
        Arc::new(model)
    }

    let _lint = lint::Lint::new();
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("Tasks.sqlite");
    let db = Connection::open(&path)?;
    db.execute_batch("CREATE TABLE tasks(body TEXT); INSERT INTO tasks VALUES ('roundtrip')")?;
    let window = open_window(WindowOptions::new("Databases", 740., 480.), Workspace::new);
    window.update(move |v, cx| {
        let mut grid = Part { kind: "DataGrid".into(), key: "records".into(), ..Default::default() };
        grid.props.insert("source".into(), "records".into());
        v.set_composition(Some(Arc::new(grid)), cx);
        v.open_files(vec![path], cx);
    });
    lint::until_drawn(&window, "loading the records", |v, _| v.job.is_none());
    // View > Query changes the mode before OTalk mounts the editor.
    assert!(lint::drawn(&window, |cx| cx.command("query")));
    window.update(|v, cx| v.set_composition(Some(layout(false, true)), cx));
    assert!(lint::drawn(&window, |cx| {
        let nodes = olo_kit::agent::tree(cx).nodes;
        nodes.iter().find(|n| n.role == "TextInput" && n.name.as_deref() == Some("SQL query")).expect("The query editor should be visible").focused
    }));
    assert!(lint::drawn(&window, |cx| cx.command("select-all")));
    lint::drawn(&window, |cx| cx.headless_text_input(TextInputEvent::Insert("SELECT body FROM tasks".into())));
    assert!(lint::drawn(&window, |cx| cx.command("run-query")));
    lint::until_drawn(&window, "reading the result row", |v, _| v.job.is_none());
    let controls = || {
        // set_composition runs at the end of a flush. Ask the next
        // frame for the controls laid out by that change.
        let nodes = lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
        let y = |role: &str, label: &str| nodes.iter().find(|n| n.role == role && !n.offscreen && n.name.as_ref().is_some_and(|s| s.contains(label))).map(|n| n.y);
        (y("Row", "roundtrip").unwrap(), y("TextInput", "SQL query"), y("Button", "Run").is_some())
    };
    let (row, editor, run) = controls();
    assert!(row > editor.unwrap() && run);
    assert!(lint::drawn(&window, |cx| {
        let bottom = f32::from(cx.viewport_size().height);
        olo_kit::agent::tree(cx).nodes.iter().any(|n| n.name.as_deref() == Some("Next Page") && n.y + n.height >= bottom - 1.)
    }));
    assert!(lint::drawn(&window, |cx| cx.command("format")));
    lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.set_composition(Some(layout(true, true)), cx)));
    let (row, editor, run) = controls();
    assert!(row < editor.unwrap() && !run);
    assert!(lint::drawn(&window, |cx| cx.command("undo")));
    assert!(lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.snapshot(cx)["sql"] == "SELECT body FROM tasks").unwrap()));
    lint::drawn(&window, |cx| {
        cx.update_main_view(|v: &mut Workspace, cx| {
            v.set_composition(Some(layout(true, false)), cx);
            v.command("run-query", cx);
            assert!(v.job.is_none());
        })
    });
    assert!(controls().1.is_none());
    lint::drawn(&window, |cx| cx.headless_text_input(TextInputEvent::Insert("hidden".into())));
    assert!(lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.snapshot(cx)["sql"] == "SELECT body FROM tasks").unwrap()));
    window.close();
    Ok(())
}

#[test]
fn an_unreviewed_schema_form_survives_handoff_and_recovers_as_a_copy_only() -> anyhow::Result<()> {
    let _lint = lint::Lint::new();
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("Supplies.sqlite");
    let db = Connection::open(&path)?;
    db.execute_batch("CREATE TABLE stock(item TEXT)")?;
    let make = || open_window(WindowOptions::new("Databases", 730., 480.), Workspace::new);
    let window = make();
    window.update(move |v, cx| v.open_files(vec![path], cx));
    lint::until_drawn(&window, "loading the stock table", |v, _| v.job.is_none());
    assert!(lint::drawn(&window, |cx| cx.command("design")));
    lint::drawn(&window, |cx| cx.headless_text_input(TextInputEvent::Insert("Shelf label".into())));
    let (session, copy) = lint::drawn(&window, |cx| {
        cx.update_main_view(|v: &mut Workspace, cx| {
            assert!(v.recovery_revision(cx).is_some());
            let saved = (v.snapshot(cx), v.recovery(cx)());
            assert!(!v.close_requested(cx));
            saved
        })
        .unwrap()
    });
    window.close();
    let restored = make();
    restored.update(move |v, cx| v.restore(&session, cx));
    lint::until_drawn(&restored, "reopening the column form", |v, _| v.job.is_none());
    assert!(lint::drawn(&restored, |cx| olo_kit::agent::tree(cx).nodes.iter().any(|n| n.role == "TextInput" && n.value.as_deref() == Some("Shelf label"))));
    assert!(lint::drawn(&restored, |cx| cx.command("stage-design")));
    let staged = lint::drawn(&restored, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.snapshot(cx)).unwrap());
    assert_eq!(staged["changes"][0]["sql"][0], "ALTER TABLE \"stock\" ADD COLUMN \"Shelf label\" TEXT");
    restored.close();
    assert!(!copy.to_string().contains("Supplies.sqlite"));
    let detached = make();
    lint::drawn(&detached, move |cx| {
        cx.update_main_view(|v: &mut Workspace, cx| {
            assert!(v.recover(&copy, cx));
            assert!(v.document_paths().is_empty());
            assert_eq!(v.recovery(cx)()["changes"][0]["sql"][0], staged["changes"][0]["sql"][0]);
            v.command("commit", cx);
            assert!(v.job.is_none());
        })
        .unwrap()
    });
    assert_eq!(db.query_row("SELECT count(*) FROM pragma_table_info('stock')", [], |r| r.get::<_, i64>(0))?, 1);
    detached.close();
    Ok(())
}

#[test]
fn returning_to_a_connection_keeps_its_filter_and_page_across_handoff() -> anyhow::Result<()> {
    let _lint = lint::Lint::new();
    let tmp = tempfile::tempdir()?;
    let first = tmp.path().join("Stations.sqlite");
    let second = tmp.path().join("Species.sqlite");
    Connection::open(&first)?.execute_batch(
        "CREATE TABLE stations(id INTEGER PRIMARY KEY, site TEXT);
        WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<180)
        INSERT INTO stations SELECT n, CASE WHEN n>100 THEN 'Harbor' ELSE 'Bay' END FROM seq;",
    )?;
    Connection::open(&second)?.execute_batch("CREATE TABLE species(name TEXT)")?;
    let make = || open_window(WindowOptions::new("Databases", 930., 480.), Workspace::new);
    let window = make();
    window.update(move |v, cx| v.open_files(vec![first], cx));
    lint::until_drawn(&window, "opening the stations database", |v, _| v.job.is_none());
    assert!(lint::drawn(&window, |cx| cx.command("find")));
    lint::drawn(&window, |cx| cx.headless_text_input(TextInputEvent::Insert("Harbor".into())));
    assert!(lint::drawn(&window, |cx| cx.command("find-table")));
    lint::until_drawn(&window, "filtering the stations", |v, _| v.job.is_none());
    assert!(lint::drawn(&window, |cx| cx.command("next-page")));
    lint::until_drawn(&window, "moving to the second filtered page", |v, _| v.job.is_none());
    window.update(move |v, cx| v.open_path(second, false, cx));
    lint::until_drawn(&window, "opening the species database", |v, _| v.job.is_none());
    let snapshot = lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.snapshot(cx)).unwrap());
    window.close();
    for old in [false, true] {
        let mut state = snapshot.clone();
        // The old format saved each location and offset without a filter.
        if old {
            for source in state["locations"].as_array_mut().unwrap() {
                source.as_object_mut().unwrap().remove("filter");
            }
        }
        let reopened = make();
        reopened.update(move |v, cx| v.restore(&state, cx));
        lint::until_drawn(&reopened, "reopening the second connection", |v, _| v.job.is_none());
        assert!(lint::drawn(&reopened, |cx| cx.command("disconnect")));
        lint::until_drawn(&reopened, "returning to the first database", |v, _| v.job.is_none());
        let page = lint::drawn(&reopened, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.agent_document(&serde_json::json!({"action":"inspect","limit":1}), cx).unwrap()).unwrap());
        assert_eq!(page["offset"], 64);
        assert_eq!(page["rows"][0][0]["value"], if old { "65" } else { "165" });
        assert_eq!(page["rows"][0][1]["value"], if old { "Bay" } else { "Harbor" });
        reopened.close();
    }
    Ok(())
}

#[test]
fn a_narrow_tile_keeps_the_active_cell_and_its_text_in_view() -> anyhow::Result<()> {
    let _lint = lint::Lint::new();
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("Survey.sqlite");
    Connection::open(&path)?.execute_batch(
        "CREATE TABLE sightings(bird TEXT, habitat TEXT, reserve TEXT, observer TEXT, count INTEGER);
        INSERT INTO sightings VALUES ('Great blue heron', 'Shallow water', 'Willow marsh', 'A. Cooper', 2);",
    )?;
    let window = open_window(WindowOptions::new("Databases", 1000., 620.), Workspace::new);
    window.update(move |v, cx| v.open_files(vec![path], cx));
    lint::until_drawn(&window, "opening the survey", |v, _| v.job.is_none());
    let nodes = lint::nodes(&window);
    let column = nodes.iter().find(|n| n.role == "ColumnHeader" && n.name.as_deref() == Some("count")).unwrap();
    let row = nodes.iter().find(|n| n.role == "Row" && n.name.as_deref().is_some_and(|s| s.contains("heron"))).unwrap();
    let at = point(px(column.x + column.width / 2.), px(row.y + row.height / 2.));
    for down in [true, false] {
        lint::drawn(&window, move |cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(Duration::from_secs(5))?;
    }
    assert!(lint::drawn(&window, |cx| cx.command("edit-cell")));
    lint::drawn(&window, |cx| cx.headless_text_input(TextInputEvent::Insert("79".into())));
    lint::drawn(&window, |cx| cx.resize_window(olo_kit::size(px(346.), px(220.))));
    lint::until_drawn(&window, "placing the cell in the narrow tile", |_, cx| !cx.resize_pending() && cx.viewport_size().width == px(346.));
    let nodes = lint::nodes(&window);
    let editor = nodes.iter().find(|n| n.role == "TextInput" && n.name.as_deref() == Some("count")).unwrap();
    assert!(!editor.offscreen && editor.x >= 0. && editor.x + editor.width <= 346.);
    assert!(lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes.iter().any(|n| n.role == "TextInput" && n.focused && n.value.as_deref() == Some("79"))));
    window.close();
    Ok(())
}
