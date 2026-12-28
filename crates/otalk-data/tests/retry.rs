use anyhow::Result;
use otalk_data::{Client, Mutation, Outcome, Provider, Service};
use otalk_store::{Do, Edit, Long, Parts, Request, Store, Who};
use serde_json::json;

#[test]
fn validating_a_retried_deletion_recognizes_its_receipt_after_undo() -> Result<()> {
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let db = Store::open(dir.path())?;
    let source = r#"app Tasks {
        needs Task read, delete because "Remove completed tasks"
        view { for t in Task.all() { Button(t.text, press: () => { delete t }) } }
    }"#;
    let ready = db.bind("tasks", Parts { title: "Tasks".into(), code: source.into(), ..Default::default() }, 0)?;
    for need in &ready.program.needs {
        db.grant(&ready, &need.access, Long::Always, 0)?;
    }
    let tasks = ["first", "second"].map(|id| Edit::Add { kind: "Task".into(), id: id.into(), body: json!({"text":id}) });
    db.edit(&tasks, &Who::default())?;
    let socket = dir.path().join("data");
    let owner = Service::start(&db, &socket)?;
    let mut client = Client::connect(&socket, "tasks")?;
    let remove = |id: &str| -> Result<_> { Ok([Mutation { expected: db.revision("Task", id)?, change: Do::Delete { kind: "Task".into(), id: id.into() }, reason: None }]) };
    let request = Request::new("person");
    let edits = remove("first")?;
    let receipt = client.apply(&request, &edits)?;
    assert!(matches!(receipt, Outcome::Accepted(_)));
    owner.shutdown();
    db.apply_inverse(&db.plan_inverse(db.revision("Task", "first")?)?, 1)?;
    let _next = Service::start(&db, &socket)?;
    client.reconnect()?;

    assert_eq!(client.validate(&request, &edits)?, receipt);
    assert!(client.validate(&request, &remove("second")?).is_err());
    assert_eq!(client.apply(&request, &edits)?, receipt);
    assert_eq!(db.how_many("Task")?, 2);
    Ok(())
}
