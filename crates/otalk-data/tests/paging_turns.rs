use anyhow::Result;
use otalk_data::{Client, Service};
use otalk_store::{Do, Door, Edit, Find, Long, Parts, Query, Store, Who};
use serde_json::json;

fn remove(id: &str) -> Do {
    Do::Delete { kind: "Task".into(), id: id.into() }
}
fn query() -> Query {
    Query { limit: 1, sort: Some("id".into()), ..Query::from(Find { kind: "Task".into(), ..Default::default() }) }
}

fn setup() -> Result<(tempfile::TempDir, Store, Service)> {
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let db = Store::open(dir.path())?;
    let source = r#"app Tasks {
        needs Task read, change, delete because "Rename or remove tasks"
        needs Note read, delete because "Remove old notes"
        view {
            for t in Task.all() {
                Button(t.text, press: () => { delete t })
                Button("Rename", press: () => { change t { text = "Updated" } })
            }
            for n in Note.all() { Button(n.title, press: () => { delete n }) }
        }
    }"#;
    let ready = db.bind("tasks", Parts { title: "Tasks".into(), code: source.into(), ..Default::default() }, 0)?;
    for need in &ready.program.needs {
        db.grant(&ready, &need.access, Long::Always, 0)?;
    }
    let tasks = ["a", "b", "c"].map(|id| Edit::Add { kind: "Task".into(), id: id.into(), body: json!({"text":id}) });
    db.edit(&tasks, &Who::default())?;
    db.edit(&[Edit::Add { kind: "Note".into(), id: "unused".into(), body: json!({"title":"Old"}) }], &Who::default())?;
    db.edit(&[Edit::Add { kind: "Note".into(), id: "holder".into(), body: json!({"title":"Current","links":["unused"]}) }], &Who::default())?;
    let service = Service::start(&db, &dir.path().join("data"))?;
    Ok((dir, db, service))
}

fn connect(dir: &tempfile::TempDir) -> Result<Client> {
    Client::connect(&dir.path().join("data"), "tasks")
}

#[test]
fn empty_edits_unrelated_edits_and_failed_turns_preserve_the_saved_page() -> Result<()> {
    let (dir, db, _service) = setup()?;
    let mut app = connect(&dir)?;
    let mut before = query();
    let initial = app.page(&before)?;
    assert_eq!(&*initial.rows[0].id, "a");
    before.cursor = initial.next;
    let mut peer = connect(&dir)?;
    assert_eq!(&*peer.page(&before)?.rows[0].id, "b");
    app.begin()?;
    app.edit(Do::Change { kind: "Task".into(), id: "a".into(), fields: vec![("text".into(), json!("a"))] }, None)?;
    assert_eq!(&*app.page(&before)?.rows[0].id, "b");
    app.commit(1, 0)?;
    assert_eq!(&*app.page(&before)?.rows[0].id, "b");
    app.begin()?;
    app.edit(Do::Delete { kind: "Note".into(), id: "unused".into() }, None)?;
    assert_eq!(&*app.page(&before)?.rows[0].id, "b");
    assert!(app.edit(remove("gone"), None).is_err());
    assert_eq!(&*app.page(&before)?.rows[0].id, "b");
    app.begin()?;
    app.edit(remove("a"), None)?;
    assert!(app.page(&before).is_err());
    assert_eq!(&*app.page(&before)?.rows[0].id, "b");

    // The linked note blocks the whole commit, including the staged task deletion.
    peer.begin()?;
    peer.edit(remove("a"), None)?;
    peer.edit(Do::Delete { kind: "Note".into(), id: "unused".into() }, None)?;
    let mut staged = query();
    staged.cursor = peer.page(&staged)?.next;
    assert!(peer.commit(2, 0).is_err());
    assert_eq!(db.newest()?, initial.sequence);
    assert_eq!(&*peer.page(&before)?.rows[0].id, "b");
    assert!(peer.page(&staged).is_err());
    Ok(())
}

#[test]
fn pending_pages_belong_to_their_turn_and_change_with_the_rows() -> Result<()> {
    let (dir, _db, _service) = setup()?;
    let mut app = connect(&dir)?;
    app.begin()?;
    app.edit(remove("a"), None)?;
    let mut after = query();
    let filtered = app.page(&after)?;
    assert_eq!(&*filtered.rows[0].id, "b");
    after.cursor = filtered.next;
    assert_eq!(&*app.page(&after)?.rows[0].id, "c");
    app.rollback()?;
    assert!(app.page(&after).is_err());
    app.begin()?;
    app.edit(remove("c"), None)?;
    assert!(app.page(&after).is_err());

    let mut left = connect(&dir)?;
    let mut right = connect(&dir)?;
    left.begin()?;
    right.begin()?;
    left.edit(remove("c"), None)?;
    right.edit(remove("a"), None)?;
    let mut common = query();
    common.cursor = left.page(&common)?.next;
    assert!(right.page(&common).is_err());
    left.edit(Do::Change { kind: "Task".into(), id: "a".into(), fields: vec![] }, None)?;
    assert_eq!(&*left.page(&common)?.rows[0].id, "b");
    left.edit(remove("a"), None)?;
    assert!(left.page(&common).is_err());
    Ok(())
}

#[test]
fn preview_pages_follow_their_own_writes() -> Result<()> {
    let (dir, db, _service) = setup()?;
    let ready = db.bound("tasks")?;
    let copy = db.preview()?;
    copy.agree(ready.program.needs.iter().map(|n| (ready.app, n.access.to_string())));
    let mut door = Door::new(&copy, ready.clone());
    let mut preview = query();
    let first = door.page(&preview, 0)?;
    assert_eq!(&*first.rows[0].id, "a");
    preview.cursor = first.next;
    copy.edit(&[Edit::Delete { kind: "Task".into(), id: "a".into() }], &Who::default())?;
    assert!(door.page(&preview, 0).is_err());
    let mut fresh = query();
    let new = door.page(&fresh, 0)?;
    assert_eq!(&*new.rows[0].id, "b");
    fresh.cursor = new.next;
    assert_eq!(&*door.page(&fresh, 0)?.rows[0].id, "c");
    let second = Store::open_copy(dir.path(), copy.space())?;
    second.agree(ready.program.needs.iter().map(|n| (ready.app, n.access.to_string())));
    second.edit(&[Edit::Delete { kind: "Task".into(), id: "c".into() }], &Who::default())?;
    assert!(Door::new(&second, ready).page(&fresh, 0).is_err());
    Ok(())
}
