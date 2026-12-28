use anyhow::Result;
use jiff::tz::TimeZone;
use otalk_store::{Do, Door, Edit, Find, Long, May, Parts, Store, Who};
use serde_json::{Value, json};

const OLD: &str = r#"app Schedule {
    needs Project read because "Show the name of each project"
    needs Appointment read because "Show the schedule"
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

const LENS: &str = r#"
kind Visit {
    title: Text, start: Time, end: Time, repeat: Repeat? = none
    minutes: Int, project: Id<Project>? = none
}
lens Visit from Appointment {
    title = title
    start = start
    end = end
    repeat = repeat
    minutes = minutes / 1min
    project = kept(none)
}
"#;

const SOURCE: &str = "Schedule.Project";
const FIRST: &str = "weekly@1970-01-01";
fn code(local: bool) -> String {
    let mut code = OLD.replace("minutes: Int, project: Id<Project>? = none", "minutes: Duration").replace(
        "    view {",
        r#"    needs Visit read, change because "Update the project on each visit"
    view {
        for v in Visit.all() { Button(v.title, press: () => { change v { project = none } }) }"#,
    ) + LENS;
    if local {
        code = code.replace("kind Project { name: Text }", "kind Project { name: Text, source: Int }");
    }
    code
}

fn parts(code: &str) -> Parts {
    Parts { title: "Schedule".into(), code: code.into(), ..Default::default() }
}

fn add(db: &Store, kind: &str, id: &str, body: Value) -> Result<()> {
    db.edit(&[Edit::Add { kind: kind.into(), id: id.into(), body }], &Who::default())
}

fn remove(db: &Store, kind: &str) -> Result<()> {
    db.edit(&[Edit::Delete { kind: kind.into(), id: "atlas".into() }], &Who::default())
}

fn setup(migrated: bool) -> Result<(tempfile::TempDir, Store)> {
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let db = Store::open(dir.path())?;
    db.set_zone(TimeZone::UTC);
    db.bind("costs", parts("app Costs { view { Text(\"Costs\") } } kind Project { name: Text }"), 0)?;
    if migrated {
        db.bind("schedule", parts(OLD), 0)?;
        db.bind("schedule", parts(&code(false)), 1)?;
    }
    let ready = db.bind("schedule", parts(&code(true)), 2)?;
    assert_eq!(&*ready.vias["Project"].kind, SOURCE);
    add(&db, "Project", "atlas", json!({"name":"Other"}))?;
    add(&db, SOURCE, "atlas", json!({"name":"Atlas","source":13}))?;
    add(&db, "Appointment", "weekly", json!({"title":"Planning","start":0,"end":3_600_000,"repeat":{"every":"week"},"minutes":1_800_000}))?;
    Ok((dir, db))
}

fn change(db: &Store, id: &str, value: Value) -> Result<()> {
    change_as(db, "schedule", id, value)
}

fn change_as(db: &Store, app: &str, id: &str, value: Value) -> Result<()> {
    let ready = db.bound(app)?;
    for need in &ready.program.needs {
        db.grant(&ready, &need.access, Long::Always, 3)?;
    }
    let mut owner = Door::new(db, ready);
    let f = Find { kind: "Visit".into(), id: Some(id.into()), ..Default::default() };
    assert_eq!(owner.things(&f, 3)?.len(), 1);
    owner.begin();
    owner.edit(Do::Change { kind: "Visit".into(), id: id.into(), fields: vec![("project".into(), value.clone())] }, None).map_err(anyhow::Error::msg)?;
    assert_eq!(owner.commit(3, 4)?, May::Yes);
    assert_eq!(owner.things(&f, 4)?[0].body["project"], value);
    assert_eq!(db.get("Appointment", id)?.unwrap()[format!("@{app}.Visit.project")], value);
    Ok(())
}

fn exercise(migrated: bool, id: &str) -> Result<()> {
    let (dir, db) = setup(migrated)?;
    change(&db, id, json!("atlas"))?;
    let revision = db.newest()?;
    remove(&db, "Project")?;
    assert!(remove(&db, SOURCE).is_err());
    assert!(remove(&db.preview()?, SOURCE).is_err());
    drop(db);
    let db = Store::open(dir.path())?;
    db.set_zone(TimeZone::UTC);
    assert!(remove(&db, SOURCE).is_err());
    let inverse = db.apply_inverse(&db.plan_inverse(revision)?, 5)?;
    remove(&db.preview()?, SOURCE)?;
    db.apply_inverse(&db.plan_inverse(inverse)?, 6)?;
    assert!(remove(&db, SOURCE).is_err());
    change(&db, id, Value::Null)?;
    remove(&db, SOURCE)?;
    Ok(())
}

#[test]
fn a_new_local_project_is_protected_after_a_migration() -> Result<()> {
    exercise(true, "weekly")
}

#[test]
fn an_ordinary_kept_project_is_protected_on_the_whole_series() -> Result<()> {
    exercise(false, "weekly")
}

#[test]
fn an_ordinary_kept_project_is_protected_on_one_date() -> Result<()> {
    exercise(false, FIRST)
}

#[test]
fn undoing_the_app_change_does_not_reassign_a_saved_local_link() -> Result<()> {
    let (_dir, db) = setup(true)?;
    let old = db.bound("schedule")?;
    change(&db, FIRST, json!("atlas"))?;
    let back = db.undo(old.version.change, 4)?;
    assert!(remove(&db, SOURCE).is_err());
    db.undo(back.change, 5)?;
    assert!(remove(&db, SOURCE).is_err());
    change(&db, FIRST, Value::Null)?;
    remove(&db, SOURCE)?;
    Ok(())
}

#[test]
fn an_owner_update_preserves_another_apps_empty_link_column() -> Result<()> {
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let db = Store::open(dir.path())?;
    db.set_zone(TimeZone::UTC);
    db.bind("costs", parts("app Costs { view { Text(\"Costs\") } } kind Project { name: Text }"), 0)?;
    let mut main = parts(&OLD.replace("app Schedule", "app Calendar").replace("minutes: Int, project: Id<Project>? = none", "minutes: Duration"));
    let owner = db.bind("calendar", main.clone(), 1)?;
    db.bind("schedule", parts(&code(true)), 2)?;
    main.title = "Updated".into();
    db.bind("calendar", main, 3)?;
    assert!(db.owns_public_kind(owner.app, "Appointment")?);
    add(&db, SOURCE, "atlas", json!({"name":"Atlas","source":13}))?;
    add(&db, "Appointment", "weekly", json!({"title":"Planning","start":0,"end":3_600_000,"repeat":{"every":"week"},"minutes":1_800_000}))?;
    change(&db, FIRST, json!("atlas"))?;
    assert!(remove(&db, SOURCE).is_err());
    Ok(())
}

#[test]
fn a_visitor_can_reuse_its_own_unset_column_for_text() -> Result<()> {
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let db = Store::open(dir.path())?;
    let main = parts(&OLD.replace("app Schedule", "app Calendar").replace("minutes: Int, project: Id<Project>? = none", "minutes: Duration"));
    db.bind("calendar", main, 1)?;
    db.bind("company.schedule", parts(&code(true)), 2)?;
    db.bind("company.schedule", parts(&code(true).replace("Id<Project>?", "Text?")), 3)?;
    add(&db, "Appointment", "weekly", json!({"title":"Planning","start":0,"end":3_600_000,"minutes":1_800_000}))?;
    change_as(&db, "company.schedule", "weekly", json!("Display only"))?;
    Ok(())
}

#[test]
fn opening_an_earlier_store_recovers_distinct_owner_and_visitor_links() -> Result<()> {
    for skip in [true, false] {
        let (dir, db) = setup(!skip)?;
        let visitor = code(false).replace("app Schedule", "app Visitor");
        db.bind("team.visitor", parts(&visitor), 3)?;
        change(&db, "weekly", json!("atlas"))?;
        change_as(&db, "team.visitor", FIRST, json!("atlas"))?;
        let before = db.get("Appointment", "weekly")?;
        let seq = db.newest()?;
        drop(db);
        let file = dir.path().join("records.sqlite3");
        // The earlier writer stored the values but did not type or index
        // the app-specific fields.
        let c = rusqlite::Connection::open(&file)?;
        let mut schema: Value = serde_json::from_str(&c.query_row("select schema from fields where kind='Appointment'", [], |r| r.get::<_, String>(0))?)?;
        schema["fields"].as_array_mut().unwrap().retain(|field| !field["name"].as_str().unwrap().starts_with('@'));
        c.execute("update fields set schema=? where kind='Appointment'", [schema.to_string()])?;
        c.execute_batch(
            "
           delete from refs where kind='Appointment';
           delete from meta where name like 'otalk.occurrence_refs.%';
           insert into meta values('otalk.occurrence_refs.v2',
             json_array((select seq from sqlite_sequence where name='things'),(select seq from sqlite_sequence where name='changes')));
           create trigger interrupt before insert on refs when new.target='Project' begin select raise(abort,'interrupted'); end;
        ",
        )?;
        if skip {
            c.execute_batch("drop trigger shared_insert;drop trigger shared_remove;drop table shared_revision;pragma user_version=1;")?;
        }
        drop(c);
        assert!(Store::open(dir.path()).is_err());
        let c = rusqlite::Connection::open(&file)?;
        assert_eq!(c.query_row("select count(*) from refs where kind='Appointment'", [], |r| r.get::<_, i64>(0))?, 0);
        c.execute_batch("drop trigger interrupt")?;
        drop(c);
        let db = Store::open(dir.path())?;
        db.set_zone(TimeZone::UTC);
        assert_eq!(db.newest()?, seq);
        assert_eq!(db.get("Appointment", "weekly")?, before);
        for profile in [&db, &db.preview()?] {
            assert!(remove(profile, "Project").is_err());
            assert!(remove(profile, SOURCE).is_err());
        }
        change(&db, "weekly", Value::Null)?;
        remove(&db, SOURCE)?;
        assert!(remove(&db, "Project").is_err());
        change_as(&db, "team.visitor", FIRST, Value::Null)?;
        remove(&db, "Project")?;
    }
    Ok(())
}

const EVENT_APP: &str = r#"app Calendar {
       needs Visit read, change because "Update the project for this meeting"
       needs Project read because "Show the project names"
       view {
           for v in Visit.all() { Button(v.title, press: () => { change v { project = none } }) }
           for p in Project.all() { Text(p.name) }
       }
    }
    kind Project { name: Text }
    kind Visit { title: Text, start: Time, minutes: Int, project: Id<Project>? = none }
    lens Visit from Event {
        title = title
        start = start
        minutes = minutes(from: start, to: end) writes end
        repeat shown one by one
        project = kept(none)
    }"#;

fn link_event(db: &Store, app: &str, id: &str, project: &str) -> Result<()> {
    let ready = db.bound(app)?;
    for need in &ready.program.needs {
        db.grant(&ready, &need.access, Long::Always, 2)?;
    }
    let mut door = Door::new(db, ready);
    door.begin();
    door.edit(Do::Change { kind: "Visit".into(), id: id.into(), fields: vec![("project".into(), json!(project))] }, None).map_err(anyhow::Error::msg)?;
    assert_eq!(door.commit(3, 4)?, May::Yes);
    assert_eq!(db.get("Event", id)?.unwrap()[format!("@{app}.Visit.project")], project);
    Ok(())
}

#[test]
fn kept_event_links_leave_ownership_with_the_app_that_declares_an_extension() -> Result<()> {
    for extension_first in [false, true] {
        let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
        let db = Store::open(dir.path())?;
        db.set_zone(TimeZone::UTC);
        let extend = || {
            db.bind(
                "travel",
                parts(
                    r#"app Travel { view { Text("Calendar travel time") } }
              extend Event { travel: Duration = 0s "How long it takes to get there" }"#,
                ),
                1,
            )
        };
        if extension_first {
            extend()?;
        }
        let app = db.bind("calendar", parts(EVENT_APP), 1)?.app;
        let visitor = db.bind("team.notes", parts(&EVENT_APP.replace("app Calendar", "app Diary")), 1)?.app;
        for id in ["atlas", "other"] {
            add(&db, "Project", id, json!({"name":id}))?;
        }
        add(&db, "Event", "weekly", json!({"title":"Planning","start":0,"end":3_600_000,"repeat":{"every":"week"}}))?;
        assert!(link_event(&db, "calendar", "weekly@1970-01-02", "atlas").is_err());
        link_event(&db, "calendar", FIRST, "atlas")?;
        let seq = db.newest()?;
        link_event(&db, "team.notes", "weekly@1970-01-08", "other")?;
        assert!(!db.owns_public_kind(app, "Event")?);
        assert!(remove(&db, "Project").is_err());
        assert!(remove(&db.preview()?, "Project").is_err());
        let owner = extend()?.app;
        drop(db);
        let db = Store::open(dir.path())?;
        db.set_zone(TimeZone::UTC);
        assert!(db.owns_public_kind(owner, "Event")?);
        assert!(!db.owns_public_kind(app, "Event")?);
        assert!(!db.owns_public_kind(visitor, "Event")?);
        assert_eq!(db.get("Event", FIRST)?.unwrap()["@calendar.Visit.project"], "atlas");
        assert_eq!(db.get("Event", "weekly@1970-01-08")?.unwrap()["@team.notes.Visit.project"], "other");
        let other = Edit::Delete { kind: "Project".into(), id: "other".into() };
        assert!(db.edit(std::slice::from_ref(&other), &Who::default()).is_err());
        assert!(remove(&db, "Project").is_err());
        let redo = db.apply_inverse(&db.plan_inverse(seq)?, 5)?;
        remove(&db.preview()?, "Project")?;
        assert!(db.edit(&[other], &Who::default()).is_err());
        db.apply_inverse(&db.plan_inverse(redo)?, 6)?;
        assert!(remove(&db, "Project").is_err());
    }
    Ok(())
}

#[test]
fn an_unextended_event_keeps_its_links_across_older_writes() -> Result<()> {
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let db = Store::open(dir.path())?;
    db.set_zone(TimeZone::UTC);
    let app = db.bind("calendar", parts(EVENT_APP), 1)?.app;
    add(&db, "Project", "atlas", json!({"name":"Atlas"}))?;
    add(&db, "Event", "one", json!({"title":"Planning","start":0,"end":3_600_000}))?;
    link_event(&db, "calendar", "one", "atlas")?;
    let before = db.get("Event", "one")?;
    let seq = db.newest()?;
    drop(db);
    let file = dir.path().join("records.sqlite3");
    let old = rusqlite::Connection::open(&file)?;
    old.execute_batch(
        "
        delete from meta where name='otalk.builtin_links.Event' or name like 'otalk.occurrence_refs.%';
        insert into meta values('otalk.occurrence_refs.v3',
            json_array((select seq from sqlite_sequence where name='things'),(select seq from sqlite_sequence where name='changes')));
        delete from refs where kind='Event';
    ",
    )?;
    drop(old);
    let db = Store::open(dir.path())?;
    assert!(!db.owns_public_kind(app, "Event")?);
    assert_eq!(db.newest()?, seq);
    assert_eq!(db.get("Event", "one")?, before);
    assert!(remove(&db, "Project").is_err());
    db.edit(&[Edit::Change { kind: "Event".into(), id: "one".into(), fields: [("title".into(), json!("Updated"))].into_iter().collect() }], &Who::default())?;
    drop(db);
    // An earlier writer rebuilt this record's links without the lens.
    let old = rusqlite::Connection::open(&file)?;
    old.execute("delete from refs where kind='Event' and id='one'", [])?;
    drop(old);
    let db = Store::open(dir.path())?;
    assert!(remove(&db, "Project").is_err());
    assert_eq!(db.get("Event", "one")?.unwrap()["title"], "Updated");
    Ok(())
}

fn public_link_cannot_move(builtin: bool, id: &str, existing: bool) -> Result<()> {
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let db = Store::open(dir.path())?;
    db.set_zone(TimeZone::UTC);
    db.bind("costs", parts("app Costs { view { Text(\"Costs\") } } kind Project { name: Text }"), 0)?;
    add(&db, "Project", "atlas", json!({"name":"Public"}))?;
    if existing {
        let original = "app Schedule { view { Text(\"Other schedule\") } } kind Project { name: Text, source: Int }";
        db.bind("separate", parts(original), 0)?;
        add(&db, SOURCE, "atlas", json!({"name":"Unrelated","source":19}))?;
        db.bind("separate", parts(&original.replace("app Schedule", "app Former")), 1)?;
    }
    let (kind, first) = if builtin { ("Event", EVENT_APP.replace("app Calendar", "app Schedule")) } else { ("Appointment", code(false)) };
    let ready = db.bind("schedule", parts(&first), 2)?;
    let next = parts(&first.replace("kind Project { name: Text }", "kind Project { name: Text, source: Int }"));
    add(&db, kind, "weekly", json!({"title":"Planning","start":0,"end":3_600_000,"repeat":{"every":"week"},"minutes":1_800_000}))?;
    if builtin {
        link_event(&db, "schedule", id, "atlas")?;
    } else {
        change(&db, id, json!("atlas"))?;
    }
    let before = db.get(kind, "weekly")?;
    let request = otalk_store::Change { apps: vec![otalk_store::To::Parts { app: ready.app, from: ready.version.id, parts: next.clone() }], at: 4, ..Default::default() };
    let preview = db.preview_change(&request).unwrap_err().to_string();
    assert!(preview.contains("would point to another collection"), "{preview}");
    assert!(db.bind("schedule", next.clone(), 4).is_err());
    assert_eq!(db.get(kind, "weekly")?, before);
    assert_eq!(&*db.bound("schedule")?.vias["Project"].kind, "Project");
    assert!(remove(&db, "Project").is_err());
    if existing {
        remove(&db.preview()?, SOURCE)?;
    }
    db.edit(&[Edit::Change { kind: kind.into(), id: id.into(), fields: [("@schedule.Visit.project".into(), Value::Null)].into_iter().collect() }], &Who::default())?;
    let switched = db.bind("schedule", next, 5)?;
    let target = &switched.vias["Project"].kind;
    if existing {
        assert_ne!(&**target, SOURCE);
        assert!(db.get(target, "atlas")?.is_none());
        assert_eq!(db.get(SOURCE, "atlas")?.unwrap()["name"], "Unrelated");
    } else {
        assert_eq!(&**target, SOURCE);
    }
    remove(&db, "Project")?;
    Ok(())
}

#[test]
fn an_ordinary_kept_id_stays_in_its_public_collection() -> Result<()> {
    public_link_cannot_move(false, "weekly", false)
}

#[test]
fn a_dated_kept_id_cannot_switch_to_an_unrelated_local_record() -> Result<()> {
    public_link_cannot_move(false, FIRST, true)
}

#[test]
fn a_builtin_kept_id_cannot_switch_to_an_unrelated_local_record() -> Result<()> {
    public_link_cannot_move(true, FIRST, true)
}

#[test]
fn an_upgrade_checks_existing_dates_before_the_lens_moves_their_links() -> Result<()> {
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let db = Store::open(dir.path())?;
    db.set_zone(TimeZone::UTC);
    db.bind("costs", parts("app Costs { view { Text(\"Costs\") } } kind Project { name: Text }"), 0)?;
    db.bind("schedule", parts(OLD), 1)?;
    add(&db, "Project", "atlas", json!({"name":"Public"}))?;
    add(&db, "Appointment", "weekly", json!({"title":"Planning","start":0,"end":3_600_000,"repeat":{"every":"week"},"minutes":30,"project":null}))?;
    db.edit(&[Edit::Change { kind: "Appointment".into(), id: FIRST.into(), fields: [("project".into(), json!("atlas"))].into_iter().collect() }], &Who::default())?;
    let before = db.get("Appointment", "weekly")?;
    assert!(db.bind("schedule", parts(&code(true)), 2).is_err());
    assert_eq!(db.get("Appointment", "weekly")?, before);
    assert!(remove(&db, "Project").is_err());
    Ok(())
}

fn saved_scoped_links(builtin: bool) -> Result<()> {
    let (dir, db, app, kind, private) = if builtin {
        let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
        let db = Store::open(dir.path())?;
        db.set_zone(TimeZone::UTC);
        db.bind("costs", parts("app Costs { view { Text(\"Costs\") } } kind Project { name: Text }"), 0)?;
        let source = EVENT_APP.replace("kind Project { name: Text }", "kind Project { name: Text, source: Int }");
        db.bind("calendar", parts(&source), 1)?;
        add(&db, "Project", "atlas", json!({"name":"Other"}))?;
        add(&db, "Calendar.Project", "atlas", json!({"name":"Atlas","source":13}))?;
        add(&db, "Event", "weekly", json!({"title":"Planning","start":0,"end":3_600_000,"repeat":{"every":"week"}}))?;
        link_event(&db, "calendar", FIRST, "atlas")?;
        (dir, db, "calendar", "Event", "Calendar.Project")
    } else {
        let (dir, db) = setup(false)?;
        change(&db, FIRST, json!("atlas"))?;
        (dir, db, "schedule", "Appointment", SOURCE)
    };
    let version = db.bound(app)?.version.id;
    let before = db.get(kind, FIRST)?;
    drop(db);
    let saved = rusqlite::Connection::open(dir.path().join("records.sqlite3"))?;
    if builtin {
        assert_eq!(saved.query_row("select count(*) from kinds where name='Event'", [], |r| r.get::<_, i64>(0))?, 0);
    }
    saved.execute("update versions set extra=json_remove(extra,'$.kinds') where id=?", [version])?;
    drop(saved);
    let db = Store::open(dir.path())?;
    db.set_zone(TimeZone::UTC);
    let error = db.bound(app).unwrap_err().to_string();
    assert!(error.contains("different collection"), "{error}");
    assert_eq!(db.get(kind, FIRST)?, before);
    assert!(remove(&db, private).is_err());
    remove(&db, "Project")?;
    Ok(())
}

#[test]
fn an_older_owner_cannot_redirect_a_scoped_link_on_a_single_meeting() -> Result<()> {
    saved_scoped_links(false)
}

#[test]
fn saved_event_links_are_checked_without_an_explicit_event_owner() -> Result<()> {
    saved_scoped_links(true)
}
