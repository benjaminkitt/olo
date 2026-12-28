use anyhow::Result;
use otalk_store::{Change, Door, Edit, Find, Long, Parts, Store, To, Who};
use serde_json::json;

const SCHEDULE: &str = r#"app Schedule {
    needs Project read because "Show the name of each project"
    needs Appointment read because "Show appointment titles"
    view {
        for p in Project.all() { Text(p.name) }
        for a in Appointment.all() { Text(a.title) }
    }
}
kind Project { name: Text, source: Int }
kind Appointment { title: Text, minutes: Int, project: Id<Project>? = none }
"#;

fn parts(code: &str) -> Parts {
    Parts { title: "Schedule".into(), code: code.into(), ..Default::default() }
}

fn setup() -> Result<(tempfile::TempDir, Store)> {
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let db = Store::open(dir.path())?;
    db.bind("costs", parts("app Costs { view { Text(\"Costs\") } } kind Project { name: Text }"), 0)?;
    let schedule = db.bind("schedule", parts(SCHEDULE), 0)?;
    assert_eq!(&*schedule.vias["Project"].kind, "Schedule.Project");
    for (kind, body) in [("Project", json!({"name":"Costs"})), ("Schedule.Project", json!({"name":"Atlas","source":13}))] {
        db.edit(&[Edit::Add { kind: kind.into(), id: "atlas".into(), body }], &Who::default())?;
    }
    db.edit(&[Edit::Add { kind: "Appointment".into(), id: "weekly".into(), body: json!({"title":"A meeting","minutes":30,"project":"atlas"}) }], &Who::default())?;
    Ok((dir, db))
}

fn check(db: &Store, appointment: &str) -> Result<()> {
    let ready = db.bound("schedule")?;
    for need in &ready.program.needs {
        db.grant(&ready, &need.access, Long::Always, 8)?;
    }
    let mut reader = Door::new(db, ready);
    let f = Find { kind: appointment.into(), id: Some("weekly".into()), ..Default::default() };
    let project = reader.things(&f, 8)?[0].body["project"].clone();
    assert_eq!(project, "atlas");
    let f = Find { kind: "Project".into(), id: Some(project.as_str().unwrap().into()), ..Default::default() };
    assert_eq!(reader.things(&f, 8)?[0].body["name"], "Atlas");
    assert!(db.edit(&[Edit::Delete { kind: "Schedule.Project".into(), id: "atlas".into() }], &Who::default()).is_err());
    Ok(())
}

#[test]
fn an_app_rename_preserves_separate_collections_and_their_links() -> Result<()> {
    let (_dir, db) = setup()?;
    let code = SCHEDULE.replace("app Schedule", "app Diary");
    let old = db.bound("schedule")?;
    let reviewed = db.ready_for_review(old.app, None, &parts(&code), &[])?;
    assert_eq!(&*reviewed.vias["Project"].kind, "Schedule.Project");
    let change = Change { apps: vec![To::Parts { app: old.app, from: old.version.id, parts: parts(&code) }], at: 1, ..Default::default() };
    let updated = db.switch_in(&change)?;
    check(&db, "Appointment")?;
    let inverse = db.undo(updated.change, 3)?;
    check(&db, "Appointment")?;
    db.undo(inverse.change, 4)?;
    check(&db, "Appointment")?;
    Ok(())
}

#[test]
fn compatible_project_fields_do_not_merge_existing_collections() -> Result<()> {
    let (dir, db) = setup()?;
    let code = SCHEDULE.replace(", source: Int", "");
    let old = db.bound("schedule")?;
    let updated = db.bind("schedule", parts(&code), 4)?;
    assert_eq!(updated.app, old.app);
    drop(db);
    let db = Store::open(dir.path())?;
    check(&db, "Appointment")?;
    db.edit(&[Edit::Delete { kind: "Project".into(), id: "atlas".into() }], &Who::default())?;
    Ok(())
}

#[test]
fn a_kept_id_still_opens_the_original_project() -> Result<()> {
    let (_dir, db) = setup()?;
    let code = migration(SCHEDULE);
    db.bind("schedule", parts(&code), 1)?;
    check(&db, "OldAppointment")?;
    db.bind("schedule", parts(&code.replace(", source: Int", "")), 4)?;
    check(&db, "OldAppointment")?;
    Ok(())
}

#[test]
fn the_same_code_in_another_app_does_not_inherit_the_saved_mapping() -> Result<()> {
    let (dir, db) = setup()?;
    let old = db.bound("schedule")?;
    let mut copied = (*old.version.parts).clone();
    copied.code = SCHEDULE.replace("app Schedule", "app Reader").replace(", source: Int", "");
    let other = db.ready_for_review(0, Some("reader"), &copied, &[])?;
    let plan = Store::match_kinds(dir.path(), "reader", false, other.program.clone())?;
    assert_eq!(plan.kinds["Project"].collection, "Project");
    assert_eq!(&*other.vias["Project"].kind, "Project");
    let installed = Store::match_kinds(dir.path(), "schedule", true, other.program.clone())?;
    assert_eq!(installed.kinds["Project"].collection, "Schedule.Project");
    Ok(())
}

fn migration(source: &str) -> String {
    source
        .replace("minutes: Int, project: Id<Project>? = none", "minutes: Duration")
        .replace("view {", "needs OldAppointment read because \"Show the previous project assignment\"\n    view {\n        for a in OldAppointment.all() { Text(a.title) }")
        + r#"
kind OldAppointment { title: Text, minutes: Int, project: Id<Project>? = none, note: Text? = none }
lens OldAppointment from Appointment {
    title = title
    minutes = minutes / 1min
    project = kept(none)
    note = kept(none)
}
"#
}

#[test]
fn a_public_project_id_cannot_become_a_reference_to_a_separate_collection() -> Result<()> {
    for scoped in [false, true] {
        let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
        let db = Store::open(dir.path())?;
        db.bind("costs", parts("app Costs { view { Text(\"Costs\") } } kind Project { name: Text }"), 0)?;
        let ordinary = SCHEDULE.replace(", source: Int", "");
        let schedule = db.bind("schedule", parts(&ordinary), 0)?;
        assert_eq!(&*schedule.vias["Project"].kind, "Project");
        db.edit(&[Edit::Add { kind: "Project".into(), id: "atlas".into(), body: json!({"name":"Atlas"}) }], &Who::default())?;
        if !scoped {
            db.edit(&[Edit::Add { kind: "Appointment".into(), id: "weekly".into(), body: json!({"title":"A meeting","minutes":30,"project":"atlas"}) }], &Who::default())?;
            assert!(db.bind("schedule", parts(SCHEDULE), 1).is_err());
            let before = db.get("Appointment", "weekly")?;
            let target = parts(&migration(SCHEDULE));
            let change = Change { apps: vec![To::Parts { app: schedule.app, from: schedule.version.id, parts: target.clone() }], at: 1, ..Default::default() };
            assert!(db.preview_change(&change).is_err());
            assert!(db.bind("schedule", target, 1).is_err());
            assert_eq!(db.get("Appointment", "weekly")?, before);
        }
        let ready = db.bind("schedule", parts(&migration(&ordinary)), 2)?;
        if scoped {
            let body = json!({"title":"A meeting","minutes":1_800_000,"@schedule.OldAppointment.project":"atlas"});
            db.edit(&[Edit::Add { kind: "Appointment".into(), id: "weekly".into(), body }], &Who::default())?;
        }
        let changed = parts(&migration(SCHEDULE));
        let before = db.get("Appointment", "weekly")?;
        let review = db.ready_for_review(ready.app, None, &changed, &[])?;
        let plan = Store::match_kinds(dir.path(), "schedule", true, review.program.clone())?;
        assert_eq!(plan.kinds["Project"].collection, "Schedule.Project");
        let change = Change { apps: vec![To::Parts { app: ready.app, from: ready.version.id, parts: changed.clone() }], at: 4, ..Default::default() };
        let preview = db.preview_change(&change).unwrap_err().to_string();
        assert!(preview.contains("would point to another collection"), "{preview}");
        assert!(db.bind("schedule", changed.clone(), 4).is_err());
        assert_eq!(db.get("Appointment", "weekly")?, before);
        let current = db.bound("schedule")?;
        assert_eq!(&*current.vias["Project"].kind, "Project");
        assert!(db.edit(&[Edit::Delete { kind: "Project".into(), id: "atlas".into() }], &Who::default()).is_err());
        db.edit(&[Edit::Delete { kind: "Appointment".into(), id: "weekly".into() }], &Who::default())?;
        // An extension can still link to Project through a different field.
        let visitor = ordinary.replace("app Schedule", "app Visitor").replace("minutes: Int, project:", "minutes: Duration, backup:");
        db.bind("visitor", parts(&visitor), 5)?;
        let body = json!({"title":"Another meeting","minutes":1_800_000,"backup":"atlas"});
        db.edit(&[Edit::Add { kind: "Appointment".into(), id: "visitor".into(), body }], &Who::default())?;
        let switched = db.bind("schedule", changed, 6)?;
        assert_eq!(&*switched.vias["Project"].kind, "Schedule.Project");
        // A previous reader can still save a link to the public project.
        let body = json!({"title":"New meeting","minutes":1_800_000,"OldAppointment.project":"atlas","OldAppointment.note":"Unrelated"});
        db.edit(&[Edit::Add { kind: "Appointment".into(), id: "other".into(), body }], &Who::default())?;
        drop(db);
        let db = Store::open(dir.path())?;
        let owner = db.bound("schedule")?;
        for need in &owner.program.needs {
            db.grant(&owner, &need.access, Long::Always, 8)?;
        }
        let mut reader = Door::new(&db, owner);
        let f = Find { kind: "OldAppointment".into(), id: Some("other".into()), ..Default::default() };
        let rows = reader.things(&f, 8)?;
        assert_eq!(rows[0].body["project"], serde_json::Value::Null);
        assert_eq!(rows[0].body["note"], "Unrelated");
    }
    Ok(())
}

#[test]
fn returning_after_an_omitted_declaration_reuses_the_owned_collection() -> Result<()> {
    let (dir, db) = setup()?;
    db.bind("schedule", parts("app Schedule { view { Text(\"Later\") } }"), 1)?;
    let code = SCHEDULE.replace(", source: Int", "");
    let restored = db.bind("schedule", parts(&code), 2)?;
    drop(db);
    let db = Store::open(dir.path())?;
    assert_eq!(&*restored.vias["Project"].kind, "Schedule.Project");
    check(&db, "Appointment")?;
    Ok(())
}

#[test]
fn undo_finds_the_previous_collection_across_a_rename_and_gap() -> Result<()> {
    let (dir, db) = setup()?;
    let code = SCHEDULE.replace("app Schedule", "app Diary").replace(", source: Int", "");
    db.bind("schedule", parts(&code), 1)?;
    let removed = db.bind("schedule", parts("app Diary { view { Text(\"No Project today\") } }"), 2)?;
    let trial = db.ready_for_review(removed.app, None, &parts(&code), &[])?;
    let installed = Store::match_kinds(dir.path(), "schedule", true, trial.program.clone())?;
    let restored = db.undo(removed.version.change, 3)?;
    check(&db, "Appointment")?;
    assert_eq!(&*trial.vias["Project"].kind, "Schedule.Project");
    assert_eq!(installed.kinds["Project"].collection, "Schedule.Project");
    let hidden = db.undo(restored.change, 4)?;
    db.undo(hidden.change, 5)?;
    check(&db, "Appointment")?;
    Ok(())
}

#[test]
fn an_older_explicit_public_binding_takes_precedence_over_a_disused_local_kind() -> Result<()> {
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let db = Store::open(dir.path())?;
    db.bind("costs", parts("app Costs { view { Text(\"Costs\") } } kind Project { name: Text }"), 0)?;
    let local = "app Schedule { view { Text(\"Schedule\") } } kind Project { name: Text, source: Int }";
    let shared = local.replace(", source: Int", "");
    db.bind("schedule", parts(local), 0)?;
    let last = db.bind("schedule", parts(&shared), 1)?.version.id;
    drop(db);
    // Earlier versions returned to the public collection when the two
    // declarations became compatible. That choice is already in the file.
    let saved = rusqlite::Connection::open(dir.path().join("records.sqlite3"))?;
    saved.execute("update versions set extra=json_remove(extra,'$.kinds') where id=?", [last])?;
    drop(saved);
    let db = Store::open(dir.path())?;
    db.bind("schedule", parts("app Schedule { view { Text(\"Later\") } }"), 2)?;
    let restored = db.bind("schedule", parts(&shared), 3)?;
    assert_eq!(&*restored.vias["Project"].kind, "Project");
    Ok(())
}

fn reader_door(db: &Store, app: &str) -> Result<Door> {
    let ready = db.bound(app)?;
    for need in &ready.program.needs {
        db.grant(&ready, &need.access, Long::Always, 9)?;
    }
    Ok(Door::new(db, ready))
}

#[test]
fn a_new_visitor_with_another_project_collection_gets_its_own_appointments() -> Result<()> {
    let (dir, db) = setup()?;
    let reader = SCHEDULE
        .replace("app Schedule", "app Reader")
        .replace(", source: Int", "")
        .replace("Appointment read because", "Appointment read, change because")
        .replace("Text(a.title)", "Button(a.title, press: () => { change a { project = none } })");
    let trial = db.ready_for_review(0, Some("reader"), &parts(&reader), &[])?;
    let plan = Store::match_kinds(dir.path(), "reader", false, trial.program.clone())?;
    let installed = db.bind("reader", parts(&reader), 2)?;
    let mut door = reader_door(&db, "reader")?;
    let f = Find { kind: "Appointment".into(), id: Some("weekly".into()), ..Default::default() };
    let rows = door.things(&f, 9)?;
    assert!(rows.is_empty());
    assert_eq!(&*trial.vias["Appointment"].kind, "Reader.Appointment");
    assert_eq!(plan.kinds["Appointment"].collection, "Reader.Appointment");
    assert_eq!(plan.kinds["Appointment"].resolution, "separate");
    assert_eq!(&*installed.vias["Appointment"].kind, "Reader.Appointment");
    db.edit(&[Edit::Add { kind: "Reader.Appointment".into(), id: "weekly".into(), body: json!({"title":"Personal","minutes":10,"project":null}) }], &Who::default())?;
    assert_eq!(door.things(&f, 10)?[0].body["title"], "Personal");
    door.begin();
    door.edit(otalk_store::Do::Change { kind: "Appointment".into(), id: "weekly".into(), fields: vec![("project".into(), json!("atlas"))] }, None).map_err(anyhow::Error::msg)?;
    assert_eq!(door.commit(11, 11)?, otalk_store::May::Yes);
    let projects = Find { kind: "Project".into(), id: Some("atlas".into()), ..Default::default() };
    assert_eq!(door.things(&projects, 12)?[0].body["name"], "Costs");
    assert!(db.edit(&[Edit::Delete { kind: "Project".into(), id: "atlas".into() }], &Who::default()).is_err());
    check(&db, "Appointment")?;
    Ok(())
}

#[test]
fn a_published_visitor_cannot_silently_redirect_its_project_links() -> Result<()> {
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let db = Store::open(dir.path())?;
    let simple = SCHEDULE.replace(", source: Int", "");
    db.bind("schedule", parts(&simple), 0)?;
    let old = db.bind("reader", parts(&simple.replace("app Schedule", "app Reader")), 1)?;
    db.edit(
        &[
            Edit::Add { kind: "Project".into(), id: "atlas".into(), body: json!({"name":"Shared"}) },
            Edit::Add { kind: "Appointment".into(), id: "weekly".into(), body: json!({"title":"Shared meeting","minutes":30,"project":"atlas"}) },
        ],
        &Who::default(),
    )?;
    let next = parts(&SCHEDULE.replace("app Schedule", "app Reader"));
    let preview = db.ready_for_review(old.app, None, &next, &[]);
    let switched = db.bind("reader", next, 2);
    assert!(preview.is_err());
    assert!(switched.is_err());
    let current = db.bound("reader")?;
    assert_eq!(current.version.id, old.version.id);
    assert_eq!(&*current.vias["Appointment"].kind, "Appointment");
    let mut door = reader_door(&db, "reader")?;
    assert_eq!(door.things(&Find { kind: "Appointment".into(), id: Some("weekly".into()), ..Default::default() }, 9)?[0].body["title"], "Shared meeting");
    Ok(())
}

#[test]
fn nested_id_mappings_follow_the_visible_collection_in_any_declaration_order() -> Result<()> {
    let (_dir, db) = setup()?;
    let owner = r#"app Schedule { view { Text("Appointments") } }
       kind Reminder { title: Text, group: Id<Roster>? = none }
       kind Roster { title: Text, people: Group? = none }
       record Group { projects: List<Id<Project>> }
       kind Project { name: Text, source: Int }"#;
    db.bind("schedule", parts(owner), 2)?;
    let reader = owner.replace("app Schedule", "app Reader").replace(", source: Int", "");
    let installed = db.bind("reader", parts(&reader), 3)?;
    assert_eq!(&*installed.vias["Project"].kind, "Project");
    assert_eq!(&*installed.vias["Roster"].kind, "Reader.Roster");
    assert_eq!(&*installed.vias["Reminder"].kind, "Reader.Reminder");
    Ok(())
}

#[test]
fn an_owner_cannot_replace_a_visitors_project_with_a_local_record_of_the_same_id() -> Result<()> {
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let db = Store::open(dir.path())?;
    db.bind("costs", parts("app Costs { view { Text(\"Costs\") } } kind Project { name: Text }"), 0)?;
    let earlier = "app Schedule { view { Text(\"Earlier\") } } kind Project { name: Text, source: Int }";
    db.bind("earlier", parts(earlier), 0)?;
    db.bind("earlier", parts(&earlier.replace("app Schedule", "app Former")), 1)?;
    let ordinary = SCHEDULE.replace(", source: Int", "");
    db.bind("schedule", parts(&ordinary.replace(", project: Id<Project>? = none", "")), 2)?;
    db.bind("reader", parts(&ordinary.replace("app Schedule", "app Reader")), 3)?;
    db.edit(
        &[
            Edit::Add { kind: "Project".into(), id: "atlas".into(), body: json!({"name":"Shared"}) },
            Edit::Add { kind: "Schedule.Project".into(), id: "atlas".into(), body: json!({"name":"Other","source":1}) },
            Edit::Add { kind: "Appointment".into(), id: "weekly".into(), body: json!({"title":"Shared meeting","minutes":30,"project":"atlas"}) },
        ],
        &Who::default(),
    )?;
    assert!(db.bind("schedule", parts(SCHEDULE), 4).is_err());
    assert!(db.edit(&[Edit::Delete { kind: "Project".into(), id: "atlas".into() }], &Who::default()).is_err());
    let mut door = reader_door(&db, "reader")?;
    assert_eq!(door.things(&Find { kind: "Appointment".into(), id: Some("weekly".into()), ..Default::default() }, 9)?[0].body["title"], "Shared meeting");
    Ok(())
}

#[test]
fn an_old_mismatched_shared_binding_requires_review_before_it_opens() -> Result<()> {
    let (dir, db) = setup()?;
    let code = SCHEDULE.replace("app Schedule", "app Reader").replace(", source: Int", "");
    let reader = db.bind("reader", parts(&code), 1)?;
    let latest = reader.version.id;
    drop(db);
    let old = rusqlite::Connection::open(dir.path().join("records.sqlite3"))?;
    old.execute("update versions set extra=json_remove(extra,'$.kinds') where id=?", [latest])?;
    drop(old);
    let db = Store::open(dir.path())?;
    let error = db.bound("reader").unwrap_err().to_string();
    assert!(error.contains("different collection"), "{error}");
    check(&db, "Appointment")?;
    Ok(())
}

#[test]
fn a_visitor_sees_the_project_assigned_by_the_recorded_migration() -> Result<()> {
    let (_dir, db) = setup()?;
    db.bind("schedule", parts(&migration(SCHEDULE)), 1)?;
    let old = SCHEDULE.replace("app Schedule", "app Reader").replace(", source: Int", "");
    let reader = db.bind("reader", parts(&old), 2)?;
    assert_eq!(&*reader.vias["Appointment"].kind, "Reader.Appointment");
    check(&db, "OldAppointment")?;
    Ok(())
}

#[test]
fn a_new_installation_cannot_reuse_a_renamed_visitors_appointments() -> Result<()> {
    let (dir, db) = setup()?;
    let source = SCHEDULE.replace("app Schedule", "app Reader").replace(", source: Int", "");
    let first = db.bind("reader", parts(&source), 1)?;
    let old = first.vias["Appointment"].kind.clone();
    db.edit(&[Edit::Add { kind: old.clone(), id: "weekly".into(), body: json!({"title":"Personal","minutes":10,"project":null}) }], &Who::default())?;
    let renamed = db.bind("reader", parts(&source.replace("app Reader", "app Diary")), 2)?;
    assert_eq!(renamed.vias["Appointment"].kind, old);
    let review = db.ready_for_review(0, Some("new-reader"), &parts(&source), &[])?;
    let plan = Store::match_kinds(dir.path(), "new-reader", false, review.program.clone())?;
    let another = db.bind("new-reader", parts(&source), 3)?;
    let assigned = another.vias["Appointment"].kind.clone();
    let find = Find { kind: "Appointment".into(), id: Some("weekly".into()), ..Default::default() };
    let rows = reader_door(&db, "new-reader")?.things(&find, 9)?;
    assert!(rows.is_empty());
    assert_ne!(assigned, old);
    assert_eq!(review.vias["Appointment"].kind, assigned);
    assert_eq!(plan.kinds["Appointment"].collection, &*assigned);
    assert_eq!(plan.kinds["Appointment"].resolution, "separate");
    assert!(otalk_lang::access::Access::parse(&format!("read {assigned}")).is_some());
    assert_eq!(reader_door(&db, "reader")?.things(&find, 9)?[0].body["title"], "Personal");
    drop(db);
    let db = Store::open(dir.path())?;
    assert_eq!(db.bound("reader")?.vias["Appointment"].kind, old);
    assert_eq!(db.bound("new-reader")?.vias["Appointment"].kind, assigned);
    Ok(())
}

#[test]
fn direct_conflicts_keep_each_installations_collection_after_renames() -> Result<()> {
    let (dir, db) = setup()?;
    db.bind("schedule", parts(&SCHEDULE.replace("app Schedule", "app Diary")), 1)?;
    let mut names = std::collections::BTreeSet::from(["Schedule.Project".to_string()]);
    for (app, later) in [("second", "Second"), ("third", "Third")] {
        let trial = db.ready_for_review(0, Some(app), &parts(SCHEDULE), &[])?;
        let plan = Store::match_kinds(dir.path(), app, false, trial.program.clone())?;
        let fresh = db.bind(app, parts(SCHEDULE), 2)?;
        let name = fresh.vias["Project"].kind.clone();
        assert!(names.insert(name.to_string()), "{name}");
        assert_eq!(trial.vias["Project"].kind, name);
        assert_eq!(plan.kinds["Project"].collection, &*name);
        assert!(db.get(&name, "atlas")?.is_none());
        let renamed = db.bind(app, parts(&SCHEDULE.replace("app Schedule", &format!("app {later}"))), 3)?;
        assert_eq!(renamed.vias["Project"].kind, name);
        let current = Store::match_kinds(dir.path(), app, true, renamed.program.clone())?;
        assert_eq!(current.kinds["Project"].collection, &*name);
    }
    check(&db, "Appointment")?;
    Ok(())
}

#[test]
fn an_older_owner_cannot_open_another_project_with_the_same_id() -> Result<()> {
    let (dir, db) = setup()?;
    let version = db.bound("schedule")?.version.id;
    drop(db);
    let saved = rusqlite::Connection::open(dir.path().join("records.sqlite3"))?;
    saved.execute("update versions set extra=json_remove(extra,'$.kinds') where id=?", [version])?;
    drop(saved);
    let db = Store::open(dir.path())?;
    let error = db.bound("schedule").unwrap_err().to_string();
    assert!(error.contains("different collection"), "{error}");
    assert_eq!(db.get("Schedule.Project", "atlas")?.unwrap()["name"], "Atlas");
    assert!(db.edit(&[Edit::Delete { kind: "Schedule.Project".into(), id: "atlas".into() }], &Who::default()).is_err());
    Ok(())
}

#[test]
fn a_stored_name_may_only_select_a_collection_that_installation_owns() -> Result<()> {
    let (dir, db) = setup()?;
    let code = SCHEDULE.replace("app Schedule", "app Reader").replace(", source: Int", "");
    db.bind("reader", parts(&code), 1)?;
    db.bind("reader", parts(&code.replace("app Reader", "app Diary")), 2)?;
    let version = db.bind("new-reader", parts(&code), 3)?.version.id;
    drop(db);
    let saved = rusqlite::Connection::open(dir.path().join("records.sqlite3"))?;
    saved.execute("update versions set extra=json_set(extra,'$.kinds.Appointment','Reader.Appointment') where id=?", [version])?;
    drop(saved);
    let db = Store::open(dir.path())?;
    assert!(db.bound("new-reader").is_err());
    assert_eq!(&*db.bound("reader")?.vias["Appointment"].kind, "Reader.Appointment");
    Ok(())
}

#[test]
fn the_kind_and_field_registries_must_agree_on_the_collection_owner() -> Result<()> {
    for field_owner in [false, true] {
        let (dir, db) = setup()?;
        let other = db.bound("costs")?.app;
        drop(db);
        let saved = rusqlite::Connection::open(dir.path().join("records.sqlite3"))?;
        if field_owner {
            saved.execute("update fields set app=? where kind='Schedule.Project'", [other])?;
        } else {
            saved.execute("update kinds set app=? where name='Schedule.Project'", [other])?;
        }
        drop(saved);
        let db = Store::open(dir.path())?;
        assert!(db.bound("schedule").is_err());
        assert_eq!(db.get("Schedule.Project", "atlas")?.unwrap()["name"], "Atlas");
    }
    Ok(())
}
