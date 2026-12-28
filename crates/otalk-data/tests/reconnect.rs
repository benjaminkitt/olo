use anyhow::Result;
use otalk_data::{Client, Service};
use otalk_store::{Edit, Find, Long, Parts, Store, Who};
use serde_json::json;

#[test]
fn reconnect_cannot_reuse_revisions_from_a_different_profile() -> Result<()> {
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let socket = dir.path().join("data");
    let task = |id: &str, text: &str| Edit::Add { kind: "Task".into(), id: id.into(), body: json!({"text":text}) };
    let open = |name: &str| -> Result<(Store, Service)> {
        let db = Store::open(&dir.path().join(name))?;
        let source = r#"app Tasks {
            needs Task read, change because "Edit task titles"
            view { for t in Task.all() { Button(t.text, press: () => { change t { text = "Done" } }) } }
        }"#;
        let ready = db.bind("tasks", Parts { title: "Tasks".into(), code: source.into(), ..Default::default() }, 0)?;
        for need in &ready.program.needs {
            db.grant(&ready, &need.access, Long::Always, 0)?;
        }
        db.edit(&[task("first", name)], &Who::default())?;
        let owner = Service::start(&db, &socket)?;
        Ok((db, owner))
    };
    let (_db, owner) = open("Build the boat")?;
    let mut client = Client::connect(&socket, "tasks")?;
    let find = Find { kind: "Task".into(), ..Default::default() };
    let mut watch = client.watch(find.clone())?;
    let old = watch.next_batch()?;
    owner.shutdown();

    let (db, _new) = open("Paint the sign")?;
    assert_eq!(old.sequence, db.newest()?);
    db.edit(&[task("second", "Pack lunch")], &Who::default())?;
    assert!(client.observed(&find).is_err());
    assert!(client.reconnect().is_err());

    // Replaying only the second task would leave the old title on the first.
    watch.reconnect()?;
    let batch = watch.next_batch()?;
    assert!(batch.initial);
    assert_eq!(batch.changes.len(), 2);
    assert_eq!(batch.changes[0].row.as_ref().unwrap().body["text"], "Paint the sign");
    Ok(())
}
