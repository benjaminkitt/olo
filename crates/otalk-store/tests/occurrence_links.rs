use anyhow::Result;
use otalk_store::{Do, Door, Edit, Find, Long, May, Parts, Store, Who, repeat};
use serde_json::json;
use std::path::Path;

fn open(path: &Path) -> Result<Store> {
    let db = Store::open(path)?;
    let code = r#"app Schedule {
        needs Project read because "Show project names"
        needs Appointment read, change because "Edit the meeting schedule"
        view {
            for p in Project.all() { Text(p.name) }
            for e in Appointment.all() { Button(e.title, press: () => { change e { title = "Meeting" } }) }
        }
    }
    kind Project { name: Text }
    kind Appointment {
        title: Text, project: Id<Project>, start: Time, end: Time, repeat: Repeat? = none
        labels: Map<Id<Project>, Text> = [:], group: Team? = none
    }
    record Team { members: List<Id<Project>> }"#;
    let ready = db.bind("schedule", Parts { title: "Schedule".into(), code: code.into(), ..Default::default() }, 0)?;
    for need in &ready.program.needs {
        db.grant(&ready, &need.access, Long::Always, 0)?;
    }
    Ok(db)
}

fn setup() -> Result<(tempfile::TempDir, Store, String)> {
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let db = open(dir.path())?;
    let projects = ["first", "second", "third"].map(|id| Edit::Add { kind: "Project".into(), id: id.into(), body: json!({"name":id}) });
    db.edit(&projects, &Who::default())?;
    let body = json!({"title":"Planning","project":"first","start":0,"end":3_600_000,"repeat":{"every":"week"}});
    db.edit(&[Edit::Add { kind: "Appointment".into(), id: "weekly".into(), body }], &Who::default())?;
    let id = format!("weekly@{}", repeat::local(0, &db.zone()).0);
    Ok((dir, db, id))
}

fn delete(db: &Store, id: &str) -> Result<()> {
    db.edit(&[Edit::Delete { kind: "Project".into(), id: id.into() }], &Who::default())
}

#[test]
fn deleting_and_restoring_a_meeting_releases_and_protects_its_project() -> Result<()> {
    let (_dir, db, id) = setup()?;
    let mut app = Door::new(&db, db.bound("schedule")?);
    let change = |to: &str| Do::Change { kind: "Appointment".into(), id: id.as_str().into(), fields: vec![("project".into(), json!(to))] };
    app.begin();
    app.edit(change("missing"), None).map_err(anyhow::Error::msg)?;
    assert!(app.commit(1, 0).is_err());
    app.begin();
    app.edit(change("second"), None).map_err(anyhow::Error::msg)?;
    assert_eq!(app.commit(2, 0)?, May::Yes);
    let fields = [("title".into(), json!("Renamed"))].into_iter().collect();
    db.edit(&[Edit::Change { kind: "Appointment".into(), id: "weekly".into(), fields }], &Who::default())?;
    let date = Find { kind: "Appointment".into(), id: Some(id.clone()), ..Default::default() };
    let hour = Find { kind: "Appointment".into(), between: Some((0, 3_600_000)), ..Default::default() };
    let shown = app.things(&hour, 0)?;
    assert_eq!(shown, app.things(&date, 0)?);
    assert_eq!(shown[0].body["project"], "second");
    for view in [&db, &db.preview()?] {
        assert!(delete(view, "first").is_err());
        assert!(delete(view, "second").is_err());
    }
    db.edit(&[Edit::Delete { kind: "Appointment".into(), id: id.into() }], &Who::default())?;
    let skipped = db.newest()?;
    delete(&db, "second")?;
    let project = db.newest()?;
    assert!(db.apply_inverse(&db.plan_inverse(skipped)?, 3).is_err());
    assert_eq!(db.newest()?, project);
    db.apply_inverse(&db.plan_inverse(project)?, 4)?;
    db.apply_inverse(&db.plan_inverse(skipped)?, 5)?;
    assert!(delete(&db, "second").is_err());
    Ok(())
}

#[test]
fn an_archive_requires_nested_ids_but_text_can_match_an_unrelated_id() -> Result<()> {
    let (dir, db, id) = setup()?;
    let fields = [("group".into(), json!({"members":["second"]})), ("labels".into(), json!({"second":"third"}))].into_iter().collect();
    db.edit(&[Edit::Change { kind: "Appointment".into(), id: id.into(), fields }], &Who::default())?;
    delete(&db, "third")?;
    let archive = db.export(&["Appointment", "Project"])?;
    let mut partial = archive.clone();
    partial.records.retain(|r| &*r.id != "second");
    let restored = open(&dir.path().join("restored"))?;
    assert!(restored.import(&partial, &Who::default()).is_err());
    assert_eq!(restored.how_many("Appointment")?, 0);
    restored.import(&archive, &Who::default())?;
    assert!(delete(&restored, "second").is_err());
    Ok(())
}
