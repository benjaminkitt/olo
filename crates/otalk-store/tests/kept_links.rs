use anyhow::Result;
use jiff::tz::TimeZone;
use otalk_store::{Change, Door, Edit, Find, Long, Parts, Store, To, Who};
use serde_json::{Value, json};

const OLD: &str = r#"app Schedule {
    needs Project read because "Show the names of the projects"
    needs Appointment read because "Show the schedule of appointments"
    view {
        for p in Project.all() { Text(p.name) }
        for a in Appointment.all() { Text(a.title) }
    }
}
kind Project { name: Text }
kind Appointment {
    title: Text, start: Time, end: Time, repeat: Repeat? = none
    minutes: Int, project: Id<Project>? = none
}
"#;

const MIGRATION: &str = r#"
kind OldAppointment {
    title: Text, start: Time, end: Time, repeat: Repeat? = none
    minutes: Int, project: Id<Project>? = none
}
lens OldAppointment from Appointment {
    title = title
    start = start
    end = end
    repeat = repeat
    minutes = minutes / 1min
    project = kept(none)
}
"#;
const FIRST: &str = "weekly@1970-01-01";

fn parts(code: &str) -> Parts {
    Parts { title: "Schedule".into(), code: code.into(), ..Default::default() }
}

fn update(id: &str, name: &str, v: Value) -> Edit {
    Edit::Change { kind: "Appointment".into(), id: id.into(), fields: [(name.into(), v)].into_iter().collect() }
}

fn remove(db: &Store, id: &str) -> Result<()> {
    db.edit(&[Edit::Delete { kind: "Project".into(), id: id.into() }], &Who::default())
}

fn setup() -> Result<(tempfile::TempDir, Store, i64)> {
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let db = Store::open(dir.path())?;
    db.set_zone(TimeZone::UTC);
    let owner = db.bind("schedule", parts(OLD), 0)?;
    db.bind("visitor", parts(&OLD.replace("app Schedule", "app Visitor")), 0)?;
    let projects = ["main", "other"].map(|id| Edit::Add { kind: "Project".into(), id: id.into(), body: json!({"name":id}) });
    db.edit(&projects, &Who::default())?;
    let base = Edit::Add { kind: "Appointment".into(), id: "weekly".into(), body: json!({"title":"Meeting","start":0,"end":3_600_000,"repeat":{"every":"week"},"minutes":30,"project":"main"}) };
    db.edit(&[base, update(FIRST, "project", json!("other"))], &Who::default())?;
    assert!(remove(&db, "main").is_err());
    assert!(remove(&db, "other").is_err());
    let code = OLD.replace("minutes: Int, project: Id<Project>? = none", "minutes: Duration") + MIGRATION;
    let change = Change { apps: vec![To::Parts { app: owner.app, from: owner.version.id, parts: parts(&code) }], at: 1, ..Default::default() };
    let done = db.switch_in(&change)?;
    Ok((dir, db, done.change))
}

#[test]
fn a_project_used_by_a_migrated_kept_field_is_still_referenced() -> Result<()> {
    let (_dir, db, change) = setup()?;
    let ready = db.bound("visitor")?;
    for need in &ready.program.needs {
        db.grant(&ready, &need.access, Long::Always, 2)?;
    }
    let mut reader = Door::new(&db, ready);
    let f = Find { kind: "Appointment".into(), id: Some(FIRST.into()), ..Default::default() };
    assert_eq!(reader.things(&f, 2)?[0].body["project"], "other");
    let preview = db.preview()?;
    for records in [&preview, &db] {
        assert!(remove(records, "main").is_err());
        assert!(remove(records, "other").is_err());
    }
    db.undo(change, 3)?;
    Ok(())
}

#[test]
fn clearing_the_restored_project_releases_its_link() -> Result<()> {
    let (_dir, db, change) = setup()?;
    db.undo(change, 2)?;
    db.edit(&[update("weekly", "project", Value::Null), update(FIRST, "project", Value::Null)], &Who::default())?;
    remove(&db, "main")?;
    remove(&db, "other")?;
    Ok(())
}

#[test]
fn a_late_scoped_reference_survives_an_empty_interval_and_reopen() -> Result<()> {
    let (dir, db, _change) = setup()?;
    let key = "OldAppointment.project";
    db.edit(&[update("weekly", key, Value::Null), update(FIRST, key, Value::Null)], &Who::default())?;
    remove(&db, "main")?;
    let mut p = (*db.bound("schedule")?.version.parts).clone();
    p.title = "My schedule".into();
    db.bind("schedule", p, 2)?;
    let scoped = "@schedule.OldAppointment.project";
    db.edit(&[update(FIRST, scoped, json!("other"))], &Who::default())?;
    drop(db);
    let db = Store::open(dir.path())?;
    db.set_zone(TimeZone::UTC);
    assert!(remove(&db, "other").is_err());
    db.edit(&[update(FIRST, scoped, Value::Null), update(FIRST, "@another.OldAppointment.project", json!("other"))], &Who::default())?;
    remove(&db, "other")?;
    assert!(db.edit(&[update(FIRST, key, json!("missing"))], &Who::default()).is_err());
    Ok(())
}

#[test]
fn unrelated_new_owner_alias_is_not_typed_by_an_old_project_link() -> Result<()> {
    let (_dir, db, _) = setup()?;
    let mut p = (*db.bound("schedule")?.version.parts).clone();
    p.code = p.code.replace("project: Id<Project>?", "project: Text?");
    db.bind("schedule", p, 4)?;
    db.edit(&[update(FIRST, "@schedule.OldAppointment.project", json!("Display only"))], &Who::default())?;
    assert!(remove(&db, "main").is_err());
    assert!(remove(&db, "other").is_err());
    Ok(())
}

#[test]
fn a_migrated_kept_list_references_each_member() -> Result<()> {
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let db = Store::open(dir.path())?;
    db.set_zone(TimeZone::UTC);
    let original = OLD.replace("project: Id<Project>? = none", "project: Team? = none") + "record Team { projects: List<Id<Project>> }";
    let old = db.bind("schedule", parts(&original), 0)?;
    db.edit(&[Edit::Add { kind: "Project".into(), id: "atlas".into(), body: json!({"name":"Atlas"}) }], &Who::default())?;
    let base = Edit::Add { kind: "Appointment".into(), id: "weekly".into(), body: json!({"title":"Meeting","start":0,"end":3_600_000,"repeat":{"every":"week"},"minutes":30,"project":null}) };
    db.edit(&[base, update(FIRST, "project", json!({"projects":["atlas"]}))], &Who::default())?;
    let code = original.replace("minutes: Int, project: Team? = none", "minutes: Duration") + &MIGRATION.replace("project: Id<Project>? = none", "project: Team? = none");
    let change = Change { apps: vec![To::Parts { app: old.app, from: old.version.id, parts: parts(&code) }], at: 1, ..Default::default() };
    let migration = db.switch_in(&change)?;
    assert!(remove(&db, "atlas").is_err());
    db.undo(migration.change, 2)?;
    db.edit(&[update(FIRST, "project", Value::Null)], &Who::default())?;
    remove(&db, "atlas")?;
    Ok(())
}

// Earlier writers stored kept values without their field declarations.
// A profile may already have an up-to-date index for ordinary dated links.
fn without_kept_fields(dir: &tempfile::TempDir) -> Result<rusqlite::Connection> {
    let c = rusqlite::Connection::open(dir.path().join("records.sqlite3"))?;
    let saved: String = c.query_row("select schema from fields where kind='Appointment'", [], |r| r.get(0))?;
    let mut schema: Value = serde_json::from_str(&saved)?;
    schema["fields"].as_array_mut().unwrap().retain(|f| !f["name"].as_str().unwrap().contains('.'));
    c.execute("update fields set schema=? where kind='Appointment'", [schema.to_string()])?;
    c.execute_batch(
        "
        delete from refs where kind='Appointment';
        delete from meta where name like 'otalk.occurrence_refs.%';
        insert into meta values('otalk.occurrence_refs.v1',
            json_array((select seq from sqlite_sequence where name='things'), (select seq from sqlite_sequence where name='changes')));
        update kinds set fields=json_remove(fields,'$.was[0].converted_dates') where name='Appointment';
    ",
    )?;
    Ok(c)
}

#[test]
fn the_first_open_restores_kept_links_even_if_the_old_dated_index_is_current() -> Result<()> {
    for skip in [false, true] {
        let (dir, db, _) = setup()?;
        let old = db.get("Appointment", "weekly")?;
        let cursor = db.newest()?;
        drop(db);
        let c = without_kept_fields(&dir)?;
        if skip {
            c.execute_batch("drop trigger shared_insert; drop trigger shared_remove; drop table shared_revision; pragma user_version=1;")?;
        }
        c.execute_batch("create trigger interrupt before insert on refs when new.item='other' begin select raise(abort,'interrupted'); end;")?;
        drop(c);
        assert!(Store::open(dir.path()).is_err());
        let c = rusqlite::Connection::open(dir.path().join("records.sqlite3"))?;
        assert_eq!(c.query_row("select count(*) from refs where kind='Appointment'", [], |r| r.get::<_, i64>(0))?, 0);
        assert_eq!(c.query_row("select instr(schema,'.project') from fields where kind='Appointment'", [], |r| r.get::<_, i64>(0))?, 0);
        c.execute_batch("drop trigger interrupt")?;
        drop(c);
        let db = Store::open(dir.path())?;
        db.set_zone(TimeZone::UTC);
        assert_eq!(db.newest()?, cursor);
        assert_eq!(db.get("Appointment", "weekly")?, old);
        for store in [&db, &db.preview()?] {
            assert!(remove(store, "main").is_err());
            assert!(remove(store, "other").is_err());
        }
        db.edit(&[update("weekly", "OldAppointment.project", Value::Null), update(FIRST, "OldAppointment.project", Value::Null)], &Who::default())?;
        remove(&db, "main")?;
        remove(&db, "other")?;
    }
    Ok(())
}

#[test]
fn a_dangling_older_link_does_not_block_an_unrelated_edit() -> Result<()> {
    let (dir, db, _) = setup()?;
    drop(db);
    let c = without_kept_fields(&dir)?;
    c.execute("delete from things where kind='Project' and id='main'", [])?;
    drop(c);
    let db = Store::open(dir.path())?;
    db.set_zone(TimeZone::UTC);
    db.edit(&[update("weekly", "title", json!("Planning"))], &Who::default())?;
    assert!(db.edit(&[update("weekly", "@schedule.OldAppointment.project", json!("main"))], &Who::default()).is_err());
    db.edit(&[update("weekly", "OldAppointment.project", Value::Null)], &Who::default())?;
    assert!(db.edit(&[update("weekly", "OldAppointment.project", json!("main"))], &Who::default()).is_err());
    assert!(remove(&db, "other").is_err());
    Ok(())
}

#[test]
fn a_missing_earlier_interface_does_not_prevent_opening_other_records() -> Result<()> {
    let (dir, db, _) = setup()?;
    let version = db.bound("schedule")?.version.id;
    drop(db);
    let c = without_kept_fields(&dir)?;
    let code: String = c.query_row("select code from versions where id=?", [version], |r| r.get(0))?;
    c.execute("update versions set code=replace(code,'Text(a.title)','Text(a.obsolete)') where id=?", [version])?;
    drop(c);
    let db = Store::open(dir.path())?;
    assert_eq!(db.get("Project", "main")?.unwrap()["name"], "main");
    assert!(!db.fields_for("Appointment")?.iter().any(|f| f.name.ends_with(".project")));
    drop(db);
    let c = rusqlite::Connection::open(dir.path().join("records.sqlite3"))?;
    c.execute("update versions set code=? where id=?", rusqlite::params![code, version])?;
    drop(c);
    let db = Store::open(dir.path())?;
    db.bind("another", parts("app Another { view { Text(\"Another\") } }"), 5)?;
    drop(db);
    let db = Store::open(dir.path())?;
    assert!(remove(&db, "main").is_err());
    Ok(())
}

#[test]
fn the_original_target_kind_survives_a_name_collision() -> Result<()> {
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let db = Store::open(dir.path())?;
    db.bind("costs", parts("app Costs { view { Text(\"Costs\") } } kind Project { name: Int }"), 0)?;
    let old = db.bind("schedule", parts(OLD), 0)?;
    for (kind, name) in [("Project", json!(42)), ("Schedule.Project", json!("Atlas"))] {
        db.edit(&[Edit::Add { kind: kind.into(), id: "atlas".into(), body: json!({"name":name}) }], &Who::default())?;
    }
    let base = Edit::Add { kind: "Appointment".into(), id: "weekly".into(), body: json!({"title":"Meeting","start":0,"end":3_600_000,"minutes":30,"project":"atlas"}) };
    db.edit(&[base], &Who::default())?;
    let code = OLD.replace("minutes: Int, project: Id<Project>? = none", "minutes: Duration") + MIGRATION;
    let change = Change { apps: vec![To::Parts { app: old.app, from: old.version.id, parts: parts(&code) }], at: 1, ..Default::default() };
    db.switch_in(&change)?;
    drop(db);
    drop(without_kept_fields(&dir)?);
    let db = Store::open(dir.path())?;
    remove(&db, "atlas")?;
    assert!(db.edit(&[Edit::Delete { kind: "Schedule.Project".into(), id: "atlas".into() }], &Who::default()).is_err());
    Ok(())
}
