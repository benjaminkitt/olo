use super::{Pick, Workspace};
use olo_kit::{TextInputEvent, View as _, WindowOptions, lint, open_window};
use rusqlite::Connection;

#[test]
fn a_saved_multibyte_query_file_reopens_in_full() -> anyhow::Result<()> {
    let _lint = lint::Lint::new();
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("Notes.sqlite");
    Connection::open(&path)?.execute("CREATE TABLE notes(body TEXT)", [])?;
    let window = open_window(WindowOptions::new("Databases", 816., 440.), Workspace::new);
    window.update(move |v, cx| v.open_files(vec![path], cx));
    lint::until_drawn(&window, "opening the database", |v, _| v.job.is_none());
    assert!(lint::drawn(&window, |cx| cx.command("query")));
    assert!(lint::drawn(&window, |cx| cx.command("select-all")));
    let script = format!("SELECT '{}';\n", "文字".repeat(40)).repeat(144);
    let text = script.clone();
    lint::drawn(&window, move |cx| cx.headless_text_input(TextInputEvent::Insert(text.into())));
    let file = tmp.path().join("Report.sql");
    let destination = file.clone();
    window.update(move |v, cx| v.picked(Pick::SaveSql, destination, cx));
    lint::until_drawn(&window, "saving Report.sql", |v, _| v.job.is_none());
    assert_eq!(std::fs::read_to_string(&file)?, script);
    window.update(move |v, cx| {
        v.command("close-query", cx);
        v.picked(Pick::OpenSql, file, cx);
    });
    lint::until_drawn(&window, "reopening Report.sql", |v, _| v.job.is_none());
    let state = lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.snapshot(cx)).unwrap());
    assert_eq!(state["sql"].as_str().unwrap().len(), script.len());
    assert_eq!(state["sql"], script);
    window.close();
    Ok(())
}
