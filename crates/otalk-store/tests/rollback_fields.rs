use anyhow::Result;
use jiff::tz::TimeZone;
use otalk_store::{Change, Door, Edit, Find, Long, Parts, Store, To, Who};
use serde_json::{Value, json};

const OLD: &str = r#"app Schedule {
    needs Appointment read because "Show the scheduled appointments"
    needs Project read because "Show projects for these appointments"
    view {
        for a in Appointment.all() { Text(a.title) }
        for p in Project.all() { Text(p.name) }
    }
}
kind Project { name: Text }
kind Appointment { title: Text, start: Time, end: Time, repeat: Repeat? = none, minutes: Int }
"#;
const TYPES: &str = r#"
enum Routing { solo, team(group: Group) }
record Group { members: List<Id<Project>> }
"#;
const LENS: &str = r#"
kind OldAppointment { title: Text, start: Time, end: Time, repeat: Repeat? = none, minutes: Int }
lens OldAppointment from Appointment {
    title = title
    start = start
    end = end
    repeat = repeat
    minutes = minutes / 1min
    hide notes
    hide owners
}
"#;
const DATE: &str = "weekly@1970-01-01";

fn newer(convert: bool) -> String {
    let code = OLD.replace("minutes: Int", "minutes: Int, notes: Text? = none, owners: Routing? = none") + TYPES;
    if convert { code.replace("minutes: Int", "minutes: Duration") + LENS } else { code }
}

fn parts(code: &str) -> Parts {
    Parts { title: "Schedule".into(), code: code.into(), ..Default::default() }
}

fn setup(code: &str) -> Result<(tempfile::TempDir, Store)> {
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let db = Store::open(dir.path())?;
    db.set_zone(TimeZone::UTC);
    db.bind("schedule", parts(code), 0)?;
    let project = Edit::Add { kind: "Project".into(), id: "atlas".into(), body: json!({"name":"Atlas"}) };
    let weekly = Edit::Add { kind: "Appointment".into(), id: "weekly".into(), body: json!({"title":"Review","start":0,"end":3_600_000,"repeat":{"every":"week"},"minutes":30}) };
    db.edit(&[project, weekly], &Who::default())?;
    Ok((dir, db))
}

fn update(db: &Store, code: &str) -> Result<Change> {
    let app = db.bound("schedule")?;
    Ok(Change { apps: vec![To::Parts { app: app.app, from: app.version.id, parts: parts(code) }], at: 1, ..Default::default() })
}

fn set(id: &str, field: &str, value: Value) -> Edit {
    Edit::Change { kind: "Appointment".into(), id: id.into(), fields: [(field.into(), value)].into_iter().collect() }
}

fn remove(db: &Store) -> Result<()> {
    db.edit(&[Edit::Delete { kind: "Project".into(), id: "atlas".into() }], &Who::default())
}

#[test]
fn rolling_an_app_back_preserves_newer_fields_and_their_links() -> Result<()> {
    for convert in [false, true] {
        let (dir, db) = setup(OLD)?;
        let updated = db.switch_in(&update(&db, &newer(convert))?)?;
        let team = json!({"case":"team","group":{"members":["atlas"]}});
        let note = json!("Review the new plans");
        db.edit(&[set(DATE, "owners", team.clone()), set(DATE, "notes", note.clone()), set("weekly", "notes", note.clone())], &Who::default())?;
        assert!(remove(&db).is_err());
        let rolled = db.undo(updated.change, 2)?;
        drop(db);

        let db = Store::open(dir.path())?;
        db.set_zone(TimeZone::UTC);
        assert!(db.fields_for("Appointment")?.iter().any(|f| f.name == "owners"));
        assert_eq!(db.get("Appointment", DATE)?.unwrap()["owners"], team);
        assert_eq!(db.get("Appointment", "weekly")?.unwrap()["notes"], note);
        let old = db.bound("schedule")?;
        for n in &old.program.needs {
            db.grant(&old, &n.access, Long::Always, 2)?;
        }
        let mut reader = Door::new(&db, old);
        let date = Find { kind: "Appointment".into(), id: Some(DATE.into()), ..Default::default() };
        let row = reader.things(&date, 2)?.remove(0);
        assert!(row.body.get("owners").is_none() && row.body.get("notes").is_none());
        assert!(!reader.describe("Appointment".into(), 2)?.fields.iter().any(|f| f.name == "owners"));
        db.edit(&[set(DATE, "title", json!("Kickoff"))], &Who::default())?;
        assert!(remove(&db.preview()?).is_err());
        assert!(remove(&db).is_err());

        db.undo(rolled.change, 3)?;
        db.edit(&[set("weekly", "notes", json!("Review the budget"))], &Who::default())?;
        let first = db.get("Appointment", DATE)?.unwrap();
        assert_eq!(first["owners"], team);
        assert_eq!(first["notes"], note);
        assert_eq!(first["title"], "Kickoff");
        db.edit(&[set(DATE, "owners", Value::Null)], &Who::default())?;
        remove(&db)?;
    }
    Ok(())
}

#[test]
fn changing_the_meaning_of_a_saved_nested_type_requires_review() -> Result<()> {
    let (_dir, db) = setup(&newer(false))?;
    let code = OLD.replace("minutes: Int", "minutes: Int, speakers: Group? = none") + "record Group { names: List<Text> }";
    let change = update(&db, &code)?;
    db.preview_change(&change)?;
    let team = json!({"case":"team","group":{"members":["atlas"]}});
    db.edit(&[set(DATE, "owners", team.clone())], &Who::default())?;
    let before = db.newest()?;
    assert!(db.preview_change(&change).is_err());
    assert!(db.switch_in(&change).is_err());
    assert_eq!(db.newest()?, before);
    assert_eq!(db.get("Appointment", DATE)?.unwrap()["owners"], team);
    assert!(remove(&db).is_err());
    Ok(())
}

#[test]
fn extending_a_kind_cannot_redirect_a_dated_teams_project_links() -> Result<()> {
    let (_dir, db) = setup(&newer(false))?;
    let team = json!({"case":"team","group":{"members":["atlas"]}});
    db.edit(&[set(DATE, "owners", team.clone())], &Who::default())?;
    let fields = db.fields_for("Appointment")?;
    let extra = OLD.replace("app Schedule", "app Visitor").replace("minutes: Int", "minutes: Int, speakers: Group? = none");
    let visitor = extra.clone() + "record Group { names: List<Text> }";
    let before = db.newest()?;
    assert!(db.bind("visitor", parts(&visitor), 2).is_err());
    assert_eq!(db.newest()?, before);
    assert_eq!(db.fields_for("Appointment")?, fields);
    assert_eq!(db.get("Appointment", DATE)?.unwrap()["owners"], team);
    assert!(remove(&db).is_err());
    assert!(remove(&db.preview()?).is_err());

    db.bind("visitor", parts(&(extra + "record Group { members: List<Id<Project>> }")), 3)?;
    db.edit(&[set(DATE, "speakers", json!({"members":["atlas"]})), set(DATE, "owners", Value::Null)], &Who::default())?;
    assert!(remove(&db).is_err());
    db.edit(&[set(DATE, "speakers", Value::Null)], &Who::default())?;
    remove(&db)?;
    Ok(())
}

#[test]
fn an_unused_visitor_field_still_needs_its_nested_type() -> Result<()> {
    let (_dir, db) = setup(OLD)?;
    db.bind("visitor", parts(&newer(false).replace("app Schedule", "app Visitor")), 1)?;
    let fields = db.fields_for("Appointment")?;
    let conflict = OLD.replace("minutes: Int", "minutes: Int, speakers: Group? = none") + "record Group { names: List<Text> }";
    let change = update(&db, &conflict)?;
    assert!(db.preview_change(&change).is_err());
    assert!(db.switch_in(&change).is_err());
    assert_eq!(fields, db.fields_for("Appointment")?);
    db.edit(&[set(DATE, "owners", json!({"case":"team","group":{"members":["atlas"]}}))], &Who::default())?;
    assert!(remove(&db).is_err());
    Ok(())
}

#[test]
fn a_broken_visitor_cannot_prove_its_field_is_unused() -> Result<()> {
    let (dir, db) = setup(OLD)?;
    let visitor = db.bind("visitor", parts(&newer(false).replace("app Schedule", "app Visitor")), 1)?;
    let before = db.fields_for("Appointment")?;
    let c = rusqlite::Connection::open(dir.path().join("records.sqlite3"))?;
    c.execute("update versions set code=replace(code,'Text(a.title)','Text(a.unavailable)') where id=?", [visitor.version.id])?;
    drop(c);
    let conflict = OLD.replace("minutes: Int", "minutes: Int, speakers: Group? = none") + "record Group { names: List<Text> }";
    let change = update(&db, &conflict)?;
    assert!(db.preview_change(&change).is_err());
    assert!(db.switch_in(&change).is_err());
    assert_eq!(db.fields_for("Appointment")?, before);
    Ok(())
}

#[test]
fn the_owners_title_change_keeps_a_visitors_unused_fields() -> Result<()> {
    let (_dir, db) = setup(OLD)?;
    db.bind("visitor", parts(&newer(false).replace("app Schedule", "app Visitor").replace("Routing? = none", "Routing?")), 1)?;
    let before = db.fields_for("Appointment")?;
    assert!(before.iter().any(|f| f.name == "owners"));
    db.bind("schedule", Parts { title: "My schedule".into(), ..parts(OLD) }, 2)?;
    assert_eq!(before, db.fields_for("Appointment")?);
    let team = json!({"case":"team","group":{"members":["atlas"]}});
    db.edit(&[set(DATE, "owners", team)], &Who::default())?;
    assert!(remove(&db).is_err());
    Ok(())
}
