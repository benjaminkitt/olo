use anyhow::Result;
use jiff::tz::TimeZone;
use otalk_store::{Change, Door, Edit, Find, Long, Parts, Store, To, Who};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

const OLD: &str = r#"app Schedule {
    needs Appointment read because "Show the time reserved for each appointment"
    view { for a in Appointment.all() { Text(a.title) } }
}
kind Appointment {
    title: Text, start: Time, end: Time, repeat: Repeat? = none
    minutes: Int, topic: Text, label: Text
}
"#;
const MIGRATION: &str = r#"
kind OldAppointment {
    title: Text, start: Time, end: Time, repeat: Repeat? = none
    minutes: Int, topic: Text, label: Text
}
lens OldAppointment from Appointment {
    title = title
    start = start
    end = end
    repeat = repeat
    minutes = minutes / 1min
    topic = topic
    label = label
}
"#;

const FIRST: &str = "weekly@1970-01-01";
const SECOND: &str = "weekly@1970-01-08";

fn edit(id: &str, fields: Value) -> Edit {
    Edit::Change { kind: "Appointment".into(), id: id.into(), fields: fields.as_object().unwrap().clone() }
}

fn setup() -> Result<(tempfile::TempDir, Store, Change)> {
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let db = Store::open(dir.path())?;
    db.set_zone(TimeZone::UTC);
    let parts = |code: String| Parts { title: "Schedule".into(), code, ..Default::default() };
    let ready = db.bind("schedule", parts(OLD.into()), 0)?;
    let body = json!({"title":"Planning","start":0,"end":3_600_000,"repeat":{"every":"week","except":["1970-01-15"]},"minutes":30,"topic":"Series","label":"Standard"});
    let base = Edit::Add { kind: "Appointment".into(), id: "weekly".into(), body };
    db.edit(&[base, edit(FIRST, json!({"minutes":45,"start":120_000}))], &Who::default())?;
    let code = OLD.replace("minutes: Int", "minutes: Duration") + MIGRATION;
    let change = Change { apps: vec![To::Parts { app: ready.app, from: ready.version.id, parts: parts(code) }], at: 1, ..Default::default() };
    Ok((dir, db, change))
}

fn clearing_a_meeting_default(retitle: bool) -> Result<()> {
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let db = Store::open(dir.path())?;
    db.set_zone(TimeZone::UTC);
    let code = OLD.replace("label: Text", r#"label: Text, details: Json, instructions: Text? = "Steep""#);
    db.bind("schedule", Parts { title: "Schedule".into(), code, ..Default::default() }, 0)?;
    let body = json!({"title":"Planning","start":0,"end":3_600_000,"repeat":{"every":"week"},"minutes":30,"topic":"Series","label":"Standard","details":{"cups":1}});
    db.edit(&[Edit::Add { kind: "Appointment".into(), id: "weekly".into(), body }], &Who::default())?;
    if retitle {
        db.edit(&[edit(FIRST, json!({"title":"Kickoff"}))], &Who::default())?;
    }
    db.edit(&[edit("weekly", json!({"topic":"Budget"}))], &Who::default())?;
    let chosen = db.newest()?;
    let get = |id| db.get("Appointment", id).unwrap().unwrap();
    let title = if retitle { "Kickoff" } else { "Planning" };
    db.edit(&[edit(FIRST, json!({"instructions":null}))], &Who::default())?;
    let cleared = db.newest()?;
    assert_eq!(get(FIRST).get("instructions"), Some(&Value::Null));
    assert_eq!(get(FIRST)["title"], title);
    assert_eq!(get(SECOND).get("instructions"), None);
    assert_eq!(get("weekly").get("instructions"), None);
    assert!(cleared > chosen);
    db.edit(&[edit(FIRST, json!({"instructions":null}))], &Who::default())?;
    db.edit(&[edit(FIRST, json!({"minutes":30.0,"details":{"cups":1.0,"optional":null}}))], &Who::default())?;
    assert_eq!(db.newest()?, cleared);

    let undo = db.apply_inverse(&db.plan_inverse(chosen)?, 1)?;
    assert_eq!(get(FIRST)["topic"], "Series");
    assert_eq!(get(FIRST)["title"], title);
    assert_eq!(get(FIRST).get("instructions"), Some(&Value::Null));
    assert_eq!(get(SECOND).get("instructions"), None);
    db.apply_inverse(&db.plan_inverse(undo)?, 2)?;
    assert_eq!(get(FIRST)["topic"], "Budget");
    let restore = db.apply_inverse(&db.plan_inverse(cleared)?, 3)?;
    assert_eq!(get(FIRST).get("instructions"), None);
    assert_eq!(get(FIRST)["title"], title);
    db.edit(&[edit(SECOND, json!({"title":"Review"}))], &Who::default())?;
    let other = db.newest()?;
    db.apply_inverse(&db.plan_inverse(restore)?, 4)?;
    assert_eq!(get(FIRST).get("instructions"), Some(&Value::Null));
    assert_eq!(get(SECOND)["title"], "Review");
    let plan = db.plan_inverse(other)?;
    assert!(plan.changes[0].conflicts.is_empty());
    db.apply_inverse(&plan, 5)?;
    assert_eq!(get(FIRST)["title"], title);
    assert_eq!(get(FIRST).get("instructions"), Some(&Value::Null));
    assert_eq!(get(SECOND)["title"], "Planning");
    Ok(())
}

#[test]
fn clearing_a_default_on_one_meeting_preserves_a_null_override() -> Result<()> {
    clearing_a_meeting_default(false)
}

#[test]
fn clearing_a_default_after_a_title_change_preserves_both_overrides() -> Result<()> {
    clearing_a_meeting_default(true)
}

#[test]
fn migration_converts_each_meeting_and_an_open_reader_still_sees_minutes() -> Result<()> {
    let (_dir, db, change) = setup()?;
    let visitor = db.bind("visitor", Parts { title: "Visitor".into(), code: OLD.replace("app Schedule", "app Visitor"), ..Default::default() }, 0)?;
    for n in &visitor.program.needs {
        db.grant(&visitor, &n.access, Long::Always, 0)?;
    }
    let mut reader = Door::new(&db, visitor);
    let query = Find { kind: "Appointment".into(), id: Some(FIRST.into()), ..Default::default() };
    assert_eq!(reader.things(&query, 0)?[0].body["minutes"], 45);
    let plan = db.preview_change(&change)?;
    assert_eq!(plan.converted["Appointment"], 1);
    assert_eq!(db.get("Appointment", FIRST)?.unwrap()["minutes"], 45);
    let switched = db.switch_in(&change).expect("the migrated schedule");
    assert_eq!(db.get("Appointment", "weekly")?.unwrap()["minutes"], 30 * 60_000);
    let saved = db.get("Appointment", FIRST)?.unwrap();
    assert_eq!(saved["minutes"], 45 * 60_000);
    assert_eq!(saved["start"], 120_000);
    assert!(db.get("Appointment", "weekly@1970-01-15")?.is_none());
    assert_eq!(reader.things(&query, 1)?[0].body["minutes"], 45);
    db.edit(&[edit(SECOND, json!({"minutes":15*60_000}))], &Who::default())?;
    assert!(db.thin(i64::MAX)? > 0);
    db.undo(switched.change, 2).expect("restore the old units");
    assert_eq!(db.get("Appointment", FIRST)?.unwrap()["minutes"], 45);
    assert_eq!(db.get("Appointment", SECOND)?.unwrap()["minutes"], 15);
    let mut again = change;
    let [To::Parts { from, .. }] = again.apps.as_mut_slice() else { unreachable!() };
    *from = db.bound("schedule")?.version.id;
    db.switch_in(&again).expect("convert to durations again");
    assert_eq!(db.get("Appointment", SECOND)?.unwrap()["minutes"], 15 * 60_000);
    Ok(())
}

#[test]
fn renamed_and_kept_overrides_can_equal_the_series_at_migration_time() -> Result<()> {
    let (_dir, db, mut change) = setup()?;
    let [To::Parts { parts, .. }] = change.apps.as_mut_slice() else { unreachable!() };
    parts.code = parts.code.replacen("topic: Text, label: Text", "subject: Text", 1).replace("topic = topic", "topic = subject").replace("label = label", "label = kept(\"Standard\")");
    let fields = json!({"topic":"Kickoff","label":"Morning"});
    db.edit(&[edit(FIRST, fields.clone()), edit("weekly", fields)], &Who::default())?;
    let switched = db.switch_in(&change).expect("the renamed fields");
    db.edit(&[edit("weekly", json!({"subject":"Review","OldAppointment.label":"Afternoon"}))], &Who::default())?;
    let first = db.get("Appointment", FIRST)?.unwrap();
    assert_eq!(first["subject"], "Kickoff");
    assert_eq!(first["OldAppointment.label"], "Morning");
    db.undo(switched.change, 3).expect("restore the prior field names");
    let first = db.get("Appointment", FIRST)?.unwrap();
    assert_eq!(first["topic"], "Kickoff");
    assert_eq!(first["label"], "Morning");
    Ok(())
}

#[test]
fn an_unrepresentable_override_stops_preview_and_publication() -> Result<()> {
    let (_dir, db, change) = setup()?;
    db.edit(&[edit(FIRST, json!({"minutes":i64::MAX}))], &Who::default())?;
    let seq = db.newest()?;
    let body = db.get("Appointment", "weekly")?;
    assert!(db.preview_change(&change).is_err());
    assert!(db.switch_in(&change).is_err());
    assert_eq!(db.newest()?, seq);
    assert_eq!(db.get("Appointment", "weekly")?, body);
    Ok(())
}

// An older writer converted the series but copied the original overrides.
fn legacy() -> Result<(tempfile::TempDir, Store, i64)> {
    let (dir, db, change) = setup()?;
    let before = db.get("Appointment", "weekly")?.unwrap();
    let switched = db.switch_in(&change).expect("the migrated schedule");
    let seq = db.newest()?;
    drop(db);
    let c = Connection::open(dir.path().join("records.sqlite3"))?;
    assert_eq!(c.execute(r#"update things set body=json_set(body,'$."@moved"',json(?)) where seq=?"#, params![before["@moved"].to_string(), seq])?, 1);
    assert_eq!(c.execute("update kinds set fields=json_remove(fields,'$.was[0].converted_dates') where name='Appointment'", [])?, 1);
    drop(c);
    let db = Store::open(dir.path())?;
    db.set_zone(TimeZone::UTC);
    assert_eq!(db.newest()?, seq);
    assert_eq!(db.get("Appointment", FIRST)?.unwrap()["minutes"], 45);
    Ok((dir, db, switched.change))
}

#[test]
fn rollback_preserves_old_minutes_and_converts_new_edits() -> Result<()> {
    let (_dir, db, change) = legacy()?;
    db.edit(&[edit(FIRST, json!({"title":"Kickoff"})), edit(SECOND, json!({"minutes":15*60_000}))], &Who::default())?;
    db.undo(change, 2).expect("restore minutes");
    let first = db.get("Appointment", FIRST)?.unwrap();
    assert_eq!(first["minutes"], 45);
    assert_eq!(first["title"], "Kickoff");
    assert_eq!(db.get("Appointment", SECOND)?.unwrap()["minutes"], 15);
    Ok(())
}

#[test]
fn rollback_stops_if_the_old_units_are_unclear() -> Result<()> {
    for compact in [false, true] {
        let (_dir, db, change) = legacy()?;
        if compact {
            assert!(db.thin(i64::MAX)? > 0);
        } else {
            db.edit(&[edit(FIRST, json!({"minutes":60*60_000})), edit(FIRST, json!({"minutes":45}))], &Who::default())?;
        }
        let seq = db.newest()?;
        let body = db.get("Appointment", "weekly")?;
        assert!(db.undo(change, 2).is_err());
        assert_eq!(db.newest()?, seq);
        assert_eq!(db.get("Appointment", "weekly")?, body);
    }
    Ok(())
}

#[test]
fn rollback_cannot_round_a_saved_duration_to_whole_minutes() -> Result<()> {
    for id in [SECOND, "weekly"] {
        let (_dir, db, change) = setup()?;
        let published = db.switch_in(&change)?;
        db.edit(&[edit(id, json!({"minutes":90_000}))], &Who::default())?;
        let seq = db.newest()?;
        let row = db.get("Appointment", "weekly")?;
        assert!(db.undo(published.change, 2).is_err());
        assert_eq!(db.newest()?, seq);
        assert_eq!(db.get("Appointment", "weekly")?, row);
        db.edit(&[edit(id, json!({"minutes":120_000}))], &Who::default())?;
        let rollback = db.undo(published.change, 4)?;
        assert_eq!(db.get("Appointment", id)?.unwrap()["minutes"], 2);
        db.undo(rollback.change, 5)?;
        assert_eq!(db.get("Appointment", id)?.unwrap()["minutes"], 120_000);
    }
    Ok(())
}

#[test]
fn a_migration_must_keep_the_fields_that_generate_occurrences() -> Result<()> {
    for moves in [None, Some(json!({})), Some(json!({"1970-01-01":[120_000,3_600_000]}))] {
        let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
        let db = Store::open(dir.path())?;
        db.set_zone(TimeZone::UTC);
        let parts = |code: String| Parts { title: "Schedule".into(), code, ..Default::default() };
        let ready = db.bind("schedule", parts(OLD.into()), 0)?;
        let mut body = json!({"title":"Planning","start":0,"end":3_600_000,"repeat":{"every":"week"},"minutes":30,"topic":"Series","label":"Standard"});
        if let Some(moved) = moves {
            body["@moved"] = moved;
        }
        let base = Edit::Add { kind: "Appointment".into(), id: "weekly".into(), body: body.clone() };
        db.edit(&[base], &Who::default())?;
        let old = db.get("Appointment", FIRST)?;
        assert!(old.is_some());
        let code = OLD.replace("minutes: Int", "minutes: Duration").replace("start: Time", "begins: Time") + &MIGRATION.replace("start = start", "start = begins");
        let change = Change { apps: vec![To::Parts { app: ready.app, from: ready.version.id, parts: parts(code) }], at: 1, ..Default::default() };
        let preview = db.preview_change(&change);
        let applied = db.switch_in(&change);
        assert!(preview.is_err() && applied.is_err());
        assert_eq!(db.get("Appointment", "weekly")?, Some(body.clone()));
        assert_eq!(db.get("Appointment", FIRST)?, old);
        if body.get("@moved").is_none() {
            db.edit(&[edit("weekly", json!({"repeat":null}))], &Who::default())?;
            db.switch_in(&change)?;
            assert_eq!(db.get("Appointment", "weekly")?.unwrap()["begins"], 0);
        }
    }
    Ok(())
}

fn open_reader(db: &Store, app: &str) -> Result<Door> {
    let ready = db.bound(app)?;
    for n in &ready.program.needs {
        db.grant(&ready, &n.access, Long::Always, 2)?;
    }
    Ok(Door::new(db, ready))
}

fn labeled() -> Result<(tempfile::TempDir, Store, Door, Door, Door)> {
    let (_dir, db, mut change) = setup()?;
    let old = OLD
        .replace("app Schedule", "app Visitor")
        .replace("Appointment read because", "Appointment read, change because")
        .replace("Text(a.title)", r#"Button(a.label, press: () => { change a { label = "Today" } })"#);
    db.bind("visitor", Parts { title: "Visitor".into(), code: old, ..Default::default() }, 0)?;
    let [To::Parts { parts, .. }] = change.apps.as_mut_slice() else { unreachable!() };
    parts.code = parts.code.replacen("topic: Text, label: Text", "subject: Text", 1).replace("topic = topic", "topic = subject").replace("label = label", "label = kept(\"Standard\")").replace(
        "    view { for a in Appointment.all() { Text(a.title) } }",
        r#"    needs OldAppointment read, change because "Show and edit labels from earlier appointments"
    view {
        for a in Appointment.all() { Text(a.title) }
        for old in OldAppointment.all() { Button(old.label, press: () => { change old { label = "Today" } }) }
    }"#,
    );
    let other = parts.code.replace("app Schedule", "app Other");
    db.edit(&[edit(FIRST, json!({"label":"Morning"}))], &Who::default())?;
    db.switch_in(&change).unwrap();
    db.bind("other", Parts { title: "Other".into(), code: other, ..Default::default() }, 1)?;
    let (owner, visitor, other) = (open_reader(&db, "schedule")?, open_reader(&db, "visitor")?, open_reader(&db, "other")?);
    Ok((_dir, db, owner, visitor, other))
}

fn label(door: &mut Door, kind: &str, id: &str) -> Result<Value> {
    let f = Find { kind: kind.into(), id: Some(id.into()), ..Default::default() };
    Ok(door.things(&f, 2)?[0].body["label"].clone())
}

fn rename(door: &mut Door, kind: &str, id: &str, text: &str) -> Result<()> {
    use otalk_store::{Do, May};
    door.begin();
    door.edit(Do::Change { kind: kind.into(), id: id.into(), fields: vec![("label".into(), json!(text))] }, None).map_err(anyhow::Error::msg)?;
    assert_eq!(door.commit(3, 3)?, May::Yes);
    Ok(())
}

#[test]
fn owner_and_previous_reader_share_migrated_labels_without_changing_other_apps() -> Result<()> {
    let (_dir, db, mut owner, mut visitor, mut other) = labeled()?;
    assert_eq!(label(&mut owner, "OldAppointment", FIRST)?, "Morning");
    assert_eq!(label(&mut visitor, "Appointment", FIRST)?, "Morning");
    assert_eq!(label(&mut other, "OldAppointment", FIRST)?, "Standard");
    rename(&mut owner, "OldAppointment", FIRST, "Lunch")?;
    assert_eq!(label(&mut visitor, "Appointment", FIRST)?, "Lunch");
    rename(&mut visitor, "Appointment", FIRST, "Afternoon")?;
    assert_eq!(label(&mut owner, "OldAppointment", FIRST)?, "Afternoon");
    assert_eq!(label(&mut other, "OldAppointment", FIRST)?, "Standard");
    rename(&mut other, "OldAppointment", FIRST, "Unrelated")?;
    assert_eq!(label(&mut owner, "OldAppointment", FIRST)?, "Afternoon");
    assert_eq!(label(&mut other, "OldAppointment", FIRST)?, "Unrelated");
    let row = db.get("Appointment", FIRST)?.unwrap();
    assert_eq!(row["OldAppointment.label"], "Afternoon");
    assert_eq!(row["@other.OldAppointment.label"], "Unrelated");
    db.edit(&[edit("weekly", json!({"@schedule.OldAppointment.label":"Series"}))], &Who::default())?;
    assert_eq!(label(&mut owner, "OldAppointment", FIRST)?, "Afternoon");
    Ok(())
}

#[test]
fn a_saved_namespaced_value_can_belong_to_one_date_or_a_whole_record() -> Result<()> {
    let (_dir, db, mut owner, mut visitor, _other) = labeled()?;
    let body = json!({"title":"Extra","start":0,"end":3_600_000,"minutes":1_800_000,"subject":"Other","@schedule.OldAppointment.label":"Local"});
    db.edit(&[Edit::Add { kind: "Appointment".into(), id: "one".into(), body }, edit(SECOND, json!({"@schedule.OldAppointment.label":"Local"}))], &Who::default())?;
    for id in ["one", SECOND] {
        assert_eq!(label(&mut owner, "OldAppointment", id)?, "Local");
        assert_eq!(label(&mut visitor, "Appointment", id)?, "Local");
        rename(&mut visitor, "Appointment", id, "Shared")?;
        assert_eq!(label(&mut owner, "OldAppointment", id)?, "Shared");
        assert_eq!(db.get("Appointment", id)?.unwrap()["@schedule.OldAppointment.label"], "Shared");
    }
    Ok(())
}

#[test]
fn conflicting_saved_labels_need_review_before_an_edit() -> Result<()> {
    let (_dir, db, mut owner, mut visitor, _other) = labeled()?;
    db.edit(&[edit(FIRST, json!({"@schedule.OldAppointment.label":"Evening"}))], &Who::default())?;
    let before = db.get("Appointment", FIRST)?;
    assert_eq!(label(&mut owner, "OldAppointment", FIRST)?, "Evening");
    assert_eq!(label(&mut visitor, "Appointment", FIRST)?, "Morning");
    assert!(rename(&mut owner, "OldAppointment", FIRST, "Replace").is_err());
    assert!(rename(&mut visitor, "Appointment", FIRST, "Replace").is_err());
    assert_eq!(db.get("Appointment", FIRST)?, before);
    Ok(())
}

#[test]
fn reusing_the_alias_for_a_different_lens_does_not_change_a_previous_reader() -> Result<()> {
    let (_dir, db, _owner, _visitor, _other) = labeled()?;
    let mut parts = (*db.bound("schedule")?.version.parts).clone();
    parts.code = parts.code.replace("kept(\"Standard\")", "kept(\"Replacement\")");
    db.bind("schedule", parts, 4)?;
    let body = json!({"title":"Extra","start":0,"end":3_600_000,"minutes":1_800_000,"subject":"Other","@schedule.OldAppointment.label":"New local label"});
    db.edit(&[Edit::Add { kind: "Appointment".into(), id: "one".into(), body }], &Who::default())?;
    for (app, kind, expected) in [("schedule", "OldAppointment", "New local label"), ("visitor", "Appointment", "Standard")] {
        let ready = db.bound(app)?;
        for n in &ready.program.needs {
            db.grant(&ready, &n.access, Long::Always, 0)?;
        }
        let mut reader = Door::new(&db, ready);
        assert_eq!(label(&mut reader, kind, "one")?, expected);
    }
    Ok(())
}

#[test]
fn two_different_saved_labels_survive_rollback_and_reapplication() -> Result<()> {
    let (_dir, db, owner, _visitor, _other) = labeled()?;
    db.edit(&[edit(FIRST, json!({"@schedule.OldAppointment.label":"Evening"}))], &Who::default())?;
    let before = db.get("Appointment", FIRST)?.unwrap();
    let rolled = db.undo(owner.ready.version.change, 5)?;
    db.undo(rolled.change, 6)?;
    let after = db.get("Appointment", FIRST)?.unwrap();
    assert_eq!(before["OldAppointment.label"], after["OldAppointment.label"]);
    assert_eq!(before["@schedule.OldAppointment.label"], after["@schedule.OldAppointment.label"]);
    Ok(())
}

#[test]
fn migration_checks_fractional_minutes_more_strictly_than_display_edits() -> Result<()> {
    for id in ["weekly", FIRST] {
        let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
        let db = Store::open(dir.path())?;
        db.set_zone(TimeZone::UTC);
        let parts = |code: String| Parts { title: "Schedule".into(), code, ..Default::default() };
        let old = OLD.replace("minutes: Int", "minutes: Num");
        let ready = db.bind("schedule", parts(old), 0)?;
        let body = json!({"title":"Planning","start":0,"end":3_600_000,"repeat":{"every":"week"},"minutes":0.7,"topic":"Series","label":"Standard"});
        let weekly = Edit::Add { kind: "Appointment".into(), id: "weekly".into(), body };
        db.edit(&[weekly, edit(FIRST, json!({"minutes":0.95}))], &Who::default())?;
        let code = OLD.replace("minutes: Int", "minutes: Duration") + &MIGRATION.replace("minutes: Int", "minutes: Num");
        let change = Change { apps: vec![To::Parts { app: ready.app, from: ready.version.id, parts: parts(code) }], at: 1, ..Default::default() };

        let saved = db.get("Appointment", id)?.unwrap()["minutes"].clone();
        let fractional = json!({"minutes":1.500001});
        db.edit(&[edit(id, fractional.clone())], &Who::default())?;
        let before = db.newest()?;
        assert!(db.preview_change(&change).is_err());
        assert!(db.switch_in(&change).is_err());
        assert_eq!(db.newest()?, before);
        assert_eq!(db.get("Appointment", id)?.unwrap()["minutes"], fractional["minutes"]);

        db.edit(&[edit(id, json!({"minutes":saved}))], &Who::default())?;
        let published = db.switch_in(&change)?;
        let first = db.get("Appointment", FIRST)?.unwrap();
        assert_eq!(first["minutes"], 57_000);
        assert_eq!(db.get("Appointment", "weekly")?.unwrap()["minutes"], 42_000);
        let current = db.bound("schedule")?;
        let glass = otalk_store::lens::Glass { lens: &current.program.lenses[0], zone: &TimeZone::UTC };
        let edited = glass.save(Some(&first), fractional.as_object().unwrap()).expect("display rounding");
        assert_eq!(edited["minutes"], 90_000);

        db.undo(published.change, 2)?;
        assert_eq!(db.get("Appointment", FIRST)?.unwrap()["minutes"], 0.95);
        assert_eq!(db.get("Appointment", "weekly")?.unwrap()["minutes"], 0.7);
    }
    Ok(())
}

#[test]
fn an_edit_after_rollback_replaces_the_old_scoped_label() -> Result<()> {
    let (_dir, db, owner, _visitor, _other) = labeled()?;
    let body = json!({"title":"Extra","start":0,"end":3_600_000,"minutes":1_800_000,"subject":"Other","@schedule.OldAppointment.label":"Local","@other.OldAppointment.label":"Independent"});
    db.edit(
        &[
            Edit::Add { kind: "Appointment".into(), id: "one".into(), body },
            edit(SECOND, json!({"@schedule.OldAppointment.label":"Local"})),
            edit(FIRST, json!({"@schedule.OldAppointment.label":"Morning"})),
        ],
        &Who::default(),
    )?;
    let rolled = db.undo(owner.ready.version.change, 5)?;
    assert_eq!(db.get("Appointment", "one")?.unwrap()["label"], "Local");
    for id in ["one", FIRST, SECOND] {
        db.edit(&[edit(id, json!({"label":"Revised"}))], &Who::default())?;
    }
    db.undo(rolled.change, 6)?;
    let (mut owner, mut visitor) = (open_reader(&db, "schedule")?, open_reader(&db, "visitor")?);
    for id in ["one", FIRST, SECOND] {
        assert_eq!(label(&mut owner, "OldAppointment", id)?, "Revised");
        assert_eq!(label(&mut visitor, "Appointment", id)?, "Revised");
        rename(&mut owner, "OldAppointment", id, "Revised again")?;
        assert_eq!(label(&mut visitor, "Appointment", id)?, "Revised again");
    }
    assert_eq!(db.get("Appointment", "one")?.unwrap()["@other.OldAppointment.label"], "Independent");
    Ok(())
}
