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
        click_row(&window, "Three");
        assert!(lint::drawn(&window, |cx| cx.command("copy")));
        let (send, receive) = std::sync::mpsc::channel();
        olo_kit::clipboard::paste_item(move |item| {
            let _ = send.send(item.and_then(|i| i.text()));
        });
        assert_eq!(receive.recv_timeout(Duration::from_secs(5))?.as_deref(), Some("\"One\t\"\"Two\"\"\nThree\"\t\"\"\tNULL\t\"NULL\"\tx'00FF'"));
    }
    window.close();
    Ok(())
}
