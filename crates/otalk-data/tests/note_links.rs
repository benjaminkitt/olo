use anyhow::Result;
use otalk_data::{Client, Mutation, Outcome, Provider, Service};
use otalk_store::{Do, Edit, Long, Parts, Request, Store, Who};
use serde_json::json;

#[test]
fn note_deletion_previews_follow_existing_links() -> Result<()> {
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let db = Store::open(dir.path())?;
    let code = r#"app Notebook {
        needs Note read, delete because "Remove finished notes"
        view { for n in Note.all() { Button(n.title, press: () => { delete n }) } }
    }"#;
    let ready = db.bind("notebook", Parts { title: "Notebook".into(), code: code.into(), ..Default::default() }, 0)?;
    for need in &ready.program.needs {
        db.grant(&ready, &need.access, Long::Always, 0)?;
    }
    let first = Edit::Add { kind: "Note".into(), id: "first".into(), body: json!({"title":"First"}) };
    let second = Edit::Add { kind: "Note".into(), id: "second".into(), body: json!({"title":"Second","links":["first"]}) };
    db.edit(&[first, second], &Who::default())?;
    let socket = dir.path().join("data");
    let _owner = Service::start(&db, &socket)?;
    let mut app = Client::connect(&socket, "notebook")?;
    let edits = [Mutation { expected: db.revision("Note", "first")?, change: Do::Delete { kind: "Note".into(), id: "first".into() }, reason: None }];
    let request = Request::new("person");
    let validated = app.validate(&request, &edits);
    let committed = app.apply(&request, &edits);
    assert!(validated.is_err());
    assert!(committed.is_err());
    let fields = [("links".into(), json!([]))].into_iter().collect();
    let unlink = Edit::Change { kind: "Note".into(), id: "second".into(), fields };
    let delete = Edit::Delete { kind: "Note".into(), id: "first".into() };
    let preview = db.preview()?;
    preview.edit(std::slice::from_ref(&unlink), &Who::default())?;
    preview.edit(std::slice::from_ref(&delete), &Who::default())?;
    assert!(db.get("Note", "first")?.is_some());
    let pinned = db.preview()?;
    db.edit(&[unlink], &Who::default())?;
    assert!(pinned.edit(std::slice::from_ref(&delete), &Who::default()).is_err());
    let added = db.preview()?;
    let fields = [("links".into(), json!(["first"]))].into_iter().collect();
    added.edit(&[Edit::Change { kind: "Note".into(), id: "second".into(), fields }], &Who::default())?;
    assert!(added.edit(&[delete], &Who::default()).is_err());
    assert!(matches!(app.validate(&request, &edits)?, Outcome::Accepted(_)));
    assert!(matches!(app.apply(&request, &edits)?, Outcome::Accepted(_)));
    assert!(db.get("Note", "first")?.is_none());
    Ok(())
}
