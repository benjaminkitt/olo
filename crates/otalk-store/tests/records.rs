//! Cross-app editing, retry and restore using the same schemas for live and
//! isolated records. All instants and durations are Unix milliseconds.

use anyhow::Result;
use otalk_lang::{Inputs, access::Access, compile};
use otalk_store::*;
use serde_json::{Value, json};
use std::sync::Arc;

const LOG: &str = r#"app Log {
    needs Project read because "Show the active projects"
    needs Entry read, change because "Update the selected entry"
    view {
        for p in Project.all() { Text(p.name) }
        for e in Entry.all() { Button(e.note, press: () => { change e { end += 15min } }) }
    }
}
kind Project {
    name: Text
    unique name because "Choose another name."
}
kind Entry {
    project: Id<Project>
    start: Time
    end: Time
    note: Text = ""
    must end > start because "Finish after starting."
}
"#;

fn log() -> Parts {
    Parts { code: LOG.into(), title: "Log".into(), ..Parts::default() }
}
fn entry() -> Value {
    json!({"project":"atlas","start":0,"end":7_200_000,"note":"private","local.attachments":["cover"]})
}
fn project() -> Edit {
    Edit::Add { kind: "Project".into(), id: "atlas".into(), body: json!({"name":"Atlas"}) }
}
fn monday() -> Edit {
    Edit::Add { kind: "Entry".into(), id: "monday".into(), body: entry() }
}
fn update(field: &str, value: Value) -> Edit {
    Edit::Change { kind: "Entry".into(), id: "monday".into(), fields: [(field.into(), value)].into_iter().collect() }
}
fn who() -> Who {
    Who { app: "owner".into(), at: 1, ..Default::default() }
}
fn read() -> Find {
    Find { kind: "Entry".into(), ..Default::default() }
}

#[test]
fn isolated_checks_reuse_ids_and_commit_their_own_private_state() -> Result<()> {
    let program = Arc::new(compile(Inputs { app: LOG, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
    for _ in 0..2 {
        let mut check = Store::for_checks_with_seed(program.clone(), 8)?;
        let mut item = entry();
        item["id"] = json!("monday");
        // Entry sorts before its Project in the serialized fixture.
        let fixture = [("Entry".into(), vec![item]), ("Project".into(), vec![json!({"id":"atlas","name":"Atlas"})])];
        check.seed(&fixture.into_iter().collect(), 0)?;
        check.give("Project", json!({"name":"Ferry"}), 0).map_err(anyhow::Error::msg)?;
        assert_eq!(check.store.get("Project", "new8")?.unwrap()["name"], "Ferry");
        check.begin();
        check.edit(Do::Change { kind: "Entry".into(), id: "monday".into(), fields: vec![("end".into(), json!(8_100_000))] }, None).map_err(anyhow::Error::msg)?;
        let kept = [("draft".into(), json!("unsaved"), "Text".into())];
        assert_eq!(check.commit_with_keep(1, 0, &kept)?, May::Yes);
        assert_eq!(check.kept("draft")?.unwrap().0, "unsaved");
        assert_eq!(check.things(&read(), 0)?[0].body["end"], 8_100_000);
    }
    Ok(())
}

#[test]
fn new_records_reserve_dated_occurrence_ids_in_live_and_isolated_batches() -> Result<()> {
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let db = Store::open(dir.path())?;
    let ready = db.bind("log", log(), 0)?;
    let mut check = Store::for_checks(ready.program.clone())?;
    let add = |id: &str| Proposed { expected: 0, edit: Edit::Add { kind: "Project".into(), id: id.into(), body: json!({"name":id}) } };
    let fixture = |ids: &[&str]| [("Project".into(), ids.iter().map(|id| json!({"id":id, "name":id})).collect())].into_iter().collect();
    let valid = "atlas@work";
    let dated = "atlas@2026-12-24";
    let live = db.apply(&[add(valid), add(dated)], &who(), &Request::new("person"));
    let isolated = check.seed(&fixture(&[valid, dated]), 0);
    assert!(live.is_err());
    assert!(isolated.is_err());
    assert_eq!(db.how_many("Project")?, 0);
    assert!(check.things(&Find { kind: "Project".into(), ..Default::default() }, 0)?.is_empty());

    db.apply(&[add(valid)], &who(), &Request::new("person"))?;
    check.seed(&fixture(&[valid]), 0)?;
    let nested = "atlas@work@2026-12-24";
    assert!(db.apply(&[add(nested)], &who(), &Request::new("person")).is_err());
    assert!(check.seed(&fixture(&[nested]), 0).is_err());
    for store in [&db, &check.store] {
        assert_eq!(store.get("Project", valid)?, Some(json!({"name":valid})));
        assert!(store.get("Project", "atlas")?.is_none());
    }
    Ok(())
}

#[test]
fn older_archives_keep_a_literal_id_that_looks_like_an_occurrence() -> Result<()> {
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let store = dir.path().join("records");
    let base = "atlas@work";
    let literal = "atlas@work@2026-12-24";
    let start = "2026-12-24T12:00:00Z".parse::<jiff::Timestamp>()?.as_millisecond();
    let series = json!({"title":"Weekly","start":start,"end":start+3_600_000,"repeat":{"every":"week"}});
    let single = json!({"title":"Independent","start":start,"end":start+3_600_000});
    let record = |id: &str, body| Archived { kind: "Event".into(), id: id.into(), body: Arc::new(body), revision: 1 };
    let old = Archive { format: 1, records: vec![record(base, series.clone()), record(literal, single.clone())], excluded: vec![], retained_by_source: vec![] };
    Store::open(&store)?.import(&old, &who())?;
    let db = Store::open(&store)?;
    db.set_zone(jiff::tz::TimeZone::UTC);
    assert_eq!(db.get("Event", literal)?, Some(single));
    let edit = Edit::Change { kind: "Event".into(), id: literal.into(), fields: [("title".into(), json!("Edited"))].into_iter().collect() };
    db.apply(&[Proposed { expected: db.revision("Event", literal)?, edit }], &who(), &Request::new("person"))?;
    let restored = Store::open(&dir.path().join("restored"))?;
    restored.import(&db.export(&["Event"])?, &who())?;
    for records in [&db, &restored] {
        assert_eq!(records.get("Event", literal)?.unwrap()["title"], "Edited");
        assert_eq!(records.get("Event", base)?.as_ref(), Some(&series));
    }
    Ok(())
}

#[test]
fn shared_and_private_edits_commit_together_or_both_fail() -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    let ready = db.bind("log", log(), 0)?;
    db.edit(&[project(), monday()], &who())?;
    let access = Access::Read("Entry".into());
    let mut app = Door::new(&db, ready.clone());
    assert!(app.things(&read(), 0)?.is_empty());
    db.grant(&ready, &access, Long::Quarter, 0)?;
    assert!(app.things(&read(), 0)?[0].body.get("local.attachments").is_none());
    assert!(app.things(&read(), 900_000)?.is_empty());
    app.scope.layer = "late".into();
    assert!(app.things(&read(), 1)?.is_empty());
    app.scope = Scope::default();
    db.grant(&ready, &Access::Change("Entry".into()), Long::Always, 0)?;
    app.begin();
    app.edit(Do::Change { kind: "Entry".into(), id: "monday".into(), fields: vec![("end".into(), json!(8_100_000))] }, None).map_err(anyhow::Error::msg)?;
    db.edit(&[update("end", json!(9_000_000))], &who())?;
    assert!(app.commit_with_keep(1, 10, &[("draft".into(), json!("text"), "Text".into())]).is_err());
    assert!(app.kept("draft")?.is_none());
    assert_eq!(db.get("Entry", "monday")?.unwrap()["end"], 9_000_000);
    Ok(())
}

#[test]
fn selective_undo_preserves_unrelated_edits_and_blocks_overlaps() -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    db.bind("log", log(), 0)?;
    db.edit(&[project(), monday()], &who())?;
    let seq = db.revision("Entry", "monday")?;
    let agent = Request { operation: "charge".into(), cause: "monday".into(), actor: "agent".into(), layer: "time".into() };
    let change = [Proposed { expected: seq, edit: update("end", json!(8_100_000)) }];
    let first = db.apply(&change, &who(), &agent)?;
    assert_eq!(db.apply(&change, &who(), &agent)?, first);
    assert_eq!(db.versions("Entry", "monday")?.len(), 2);
    let stale = db.apply(&change, &who(), &Request::new("person")).unwrap_err();
    assert_eq!(stale.downcast_ref::<Conflict>().unwrap().actual, first.last);
    let early = db.plan_inverse(first.last)?;
    db.edit(&[update("note", json!("late edit"))], &who())?;
    assert!(db.apply_inverse(&early, 20).is_err());
    let plan = db.plan_inverse(first.last)?;
    assert_eq!(plan.changes[0].actor, "agent");
    let redo = db.apply_inverse(&plan, 21)?;
    let saved = db.get("Entry", "monday")?.unwrap();
    assert_eq!(saved["end"], 7_200_000);
    assert_eq!(saved["note"], "late edit");
    let redone = db.apply_inverse(&db.plan_inverse(redo)?, 22)?;
    assert_eq!(db.get("Entry", "monday")?.unwrap()["end"], 8_100_000);
    db.edit(&[update("end", json!(9_000_000))], &who())?;
    let plan = db.plan_inverse(redone)?;
    let conflict = &plan.changes[0].conflicts[0];
    assert_eq!((&conflict.field[..], conflict.chosen.clone(), conflict.later.clone()), ("end", json!(8_100_000), json!(9_000_000)));
    assert!(db.apply_inverse(&plan, 23).is_err());
    Ok(())
}

#[test]
fn undoing_a_rename_keeps_fields_removed_by_a_later_restore() -> Result<()> {
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let db = Store::open(dir.path())?;
    let first = json!({"title":"Final"});
    let target = Edit::Add { kind: "Note".into(), id: "other".into(), body: json!({"title":"Other"}) };
    let note = Edit::Add { kind: "Note".into(), id: "draft".into(), body: first.clone() };
    db.edit(&[target, note], &who())?;
    let original = db.revision("Note", "draft")?;
    let change = |fields: Value| {
        let edit = Edit::Change { kind: "Note".into(), id: "draft".into(), fields: fields.as_object().unwrap().clone() };
        db.edit(&[edit], &who())
    };
    change(json!({"title":"Draft","text":"Discarded detail","links":["other"]}))?;
    change(json!({"title":"Final"}))?;
    let rename = db.revision("Note", "draft")?;
    db.restore("Note", "draft", original, 10)?;
    db.edit(&[Edit::Delete { kind: "Note".into(), id: "other".into() }], &who())?;
    let plan = db.plan_inverse(rename)?;
    let expected = Some(json!({"title":"Draft"}));
    assert_eq!(plan.changes[0].proposed, expected);
    let redo = db.apply_inverse(&plan, 11)?;
    assert_eq!(db.get("Note", "draft")?, expected);
    db.apply_inverse(&db.plan_inverse(redo)?, 12)?;
    assert_eq!(db.get("Note", "draft")?, Some(first));
    assert!(db.get("Note", "other")?.is_none());
    Ok(())
}

#[test]
fn undo_keeps_later_edits_to_other_dates_and_blocks_the_same_meeting() -> Result<()> {
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let db = Store::open(dir.path())?;
    db.set_zone(jiff::tz::TimeZone::UTC);
    let body = json!({"title":"Planning","start":0,"end":3_600_000,"repeat":{"every":"week"}});
    db.edit(&[Edit::Add { kind: "Event".into(), id: "weekly".into(), body }], &who())?;
    let first = "weekly@1970-01-01";
    let second = "weekly@1970-01-08";
    let rename = |id: &str, title: &str| {
        let fields = [("title".into(), json!(title))].into_iter().collect();
        db.edit(&[Edit::Change { kind: "Event".into(), id: id.into(), fields }], &who())
    };
    rename(first, "Kickoff")?;
    let chosen = db.newest()?;
    rename(second, "Retrospective")?;
    let plan = db.plan_inverse(chosen)?;
    assert!(plan.changes[0].conflicts.is_empty());
    let redo = db.apply_inverse(&plan, 10)?;
    assert_eq!(db.get("Event", first)?.unwrap()["title"], "Planning");
    assert_eq!(db.get("Event", second)?.unwrap()["title"], "Retrospective");
    let redone = db.apply_inverse(&db.plan_inverse(redo)?, 11)?;
    assert_eq!(db.get("Event", first)?.unwrap()["title"], "Kickoff");
    assert_eq!(db.get("Event", second)?.unwrap()["title"], "Retrospective");
    rename(second, "Wrap up")?;
    let plan = db.plan_inverse(redone)?;
    assert!(plan.changes[0].conflicts.is_empty());
    rename(first, "New title")?;
    let conflict = db.plan_inverse(redone)?;
    assert_eq!(conflict.changes[0].conflicts.len(), 1);
    assert_eq!(conflict.changes[0].conflicts[0].sequence, db.newest()?);
    assert!(db.apply_inverse(&conflict, 12).is_err());
    Ok(())
}

#[test]
fn redo_merges_dates_even_when_the_undo_removed_the_last_override() -> Result<()> {
    for undo_second_first in [false, true] {
        let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
        let db = Store::open(dir.path())?;
        db.set_zone(jiff::tz::TimeZone::UTC);
        let body = json!({"title":"Planning","start":0,"end":3_600_000,"repeat":{"every":"week"}});
        db.edit(&[Edit::Add { kind: "Event".into(), id: "weekly".into(), body: body.clone() }], &who())?;
        let first = "weekly@1970-01-01";
        let second = "weekly@1970-01-08";
        let rename = |id: &str, title: &str| {
            let fields = [("title".into(), json!(title))].into_iter().collect();
            db.edit(&[Edit::Change { kind: "Event".into(), id: id.into(), fields }], &who())
        };
        rename(first, "Kickoff")?;
        let redo = db.apply_inverse(&db.plan_inverse(db.newest()?)?, 10)?;
        assert_eq!(db.get("Event", "weekly")?, Some(body.clone()));
        rename(second, "Retrospective")?;
        let second_edit = db.newest()?;
        if undo_second_first {
            db.apply_inverse(&db.plan_inverse(second_edit)?, 11)?;
        }
        let plan = db.plan_inverse(redo)?;
        assert!(plan.changes[0].conflicts.is_empty());
        let redone = db.apply_inverse(&plan, 12)?;
        assert_eq!(db.get("Event", first)?.unwrap()["title"], "Kickoff");
        if undo_second_first {
            assert_eq!(db.get("Event", second)?.unwrap()["title"], "Planning");
        } else {
            assert_eq!(db.get("Event", second)?.unwrap()["title"], "Retrospective");
            db.apply_inverse(&db.plan_inverse(second_edit)?, 13)?;
        }
        db.apply_inverse(&db.plan_inverse(redone)?, 14)?;
        assert_eq!(db.get("Event", "weekly")?, Some(body));
    }
    Ok(())
}

#[test]
fn approved_rows_survive_an_export_without_grants_or_caches() -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(&dir.path().join("one"))?;
    let ready = db.bind("log", log(), 0)?;
    db.grant(&ready, &Access::Read("Entry".into()), Long::Always, 0)?;
    db.edit(&[project(), monday()], &who())?;
    for (key, bad) in [("project", json!("missing")), ("end", json!("late")), ("start", json!(7_200_000))] {
        assert!(db.edit(&[update(key, bad)], &who()).is_err());
    }
    let unlink = Edit::Delete { kind: "Project".into(), id: "atlas".into() };
    assert!(db.edit(&[unlink], &who()).is_err());
    let copy = db.preview()?;
    copy.edit(&[update("note", json!("unapproved"))], &who())?;
    assert_eq!(db.get("Entry", "monday")?.unwrap(), entry());
    let archive = db.export(&["Entry", "Project"])?;
    let other = Store::open(&dir.path().join("two"))?;
    let bound = other.bind("log", log(), 0)?;
    assert_eq!(other.import(&archive, &who())?, 2);
    assert!(other.import(&archive, &who()).is_err());
    assert_eq!(other.get("Entry", "monday")?.unwrap(), entry());
    assert!(Door::new(&other, bound).things(&read(), 0)?.is_empty());
    db.edit(&[Edit::Delete { kind: "Entry".into(), id: "monday".into() }], &who())?;
    let review = db.review_removal("Entry", "monday")?;
    assert!(db.remove_history(&review).is_err());
    drop(copy);
    db.remove_history(&review)?;
    assert!(db.versions("Entry", "monday")?.is_empty());
    assert_eq!(other.inspect(0)?.iter().find(|k| k.name == "Entry").unwrap().count, 1);
    Ok(())
}

#[test]
fn weekly_boundaries_follow_local_midnight() -> Result<()> {
    let db = Store::sandbox(3)?;
    db.set_zone(jiff::tz::TimeZone::get("America/Los_Angeles")?);
    for (date, hours) in [("2026-03-08", 167), ("2026-11-01", 169)] {
        let noon = date.parse::<jiff::civil::Date>()?.at(12, 0, 0, 0).in_tz("America/Los_Angeles")?.timestamp().as_millisecond();
        let (start, end) = db.week(noon, 1)?;
        assert!(start <= noon && noon < end);
        assert_eq!((end - start) / 3_600_000, hours);
    }
    Ok(())
}

#[test]
fn alternating_layers_stop_before_repeating_the_same_pair_again() -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    db.bind("log", log(), 0)?;
    db.edit(&[project(), monday()], &who())?;
    let step = |i: u32| {
        let mut request = Request::new("agent");
        request.layer = if i % 2 == 0 { "a".into() } else { "b".into() };
        request.cause = "same user action".into();
        let writes = [Proposed { expected: db.revision("Entry", "monday")?, edit: update("note", json!(request.layer)) }];
        db.apply(&writes, &Who { why: format!("rule.{}", request.layer), ..who() }, &request)
    };
    for i in 0..4 {
        step(i)?;
    }
    assert!(step(4).unwrap_err().is::<Cycle>());
    assert_eq!(db.get("Entry", "monday")?.unwrap()["note"], "b");
    let paused = db.suspended()?.pop().unwrap();
    assert_eq!(paused.rules.len(), 2);
    db.resume_after_review(&paused)?;
    step(4)?;
    assert_eq!(db.get("Entry", "monday")?.unwrap()["note"], "a");
    Ok(())
}

#[test]
fn retaining_a_base_grant_never_renews_it_or_approves_a_layer() -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    let old = db.bind("log", log(), 0)?;
    let read = Access::Read("Entry".into());
    let edit = Access::Change("Entry".into());
    db.grant_read(&old, "Entry", &Scope::default(), Long::Quarter, 0, &["start", "end"])?;
    db.revoke(&old, &edit)?;
    db.edit(&[project(), monday()], &who())?;
    let mut next = log();
    next.title = "Daily".into();
    let new = db.bind("log", next, 10)?;
    assert_eq!(db.carry_grants(&old, &new, &Scope::default(), 10)?, 2);
    assert_eq!(db.carry_grants(&old, &new, &Scope::default(), 10)?, 0);
    let mut door = Door::new(&db, new.clone());
    assert_eq!(door.may_now(&edit, 10)?, May::No);
    assert!(door.things(&Find { kind: "Entry".into(), ..Default::default() }, 10)?[0].body.get("note").is_none());
    assert_eq!(door.may_now(&read, 900_000)?, May::Ask);
    door.scope.layer = "extra".into();
    assert_eq!(door.may_now(&read, 100)?, May::Ask);
    let mut different = log();
    different.code = LOG.replace("Update the selected entry", "Read other projects");
    let changed = db.bind("log", different, 20)?;
    assert_eq!(db.carry_grants(&new, &changed, &Scope::default(), 20)?, 0);
    Ok(())
}

#[test]
fn replacing_the_records_file_never_reuses_another_profiles_decisions() -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let other = tempfile::tempdir_in("/var/tmp")?;
    let read = Access::Read("Entry".into());
    for path in [dir.path(), other.path()] {
        let db = Store::open(path)?;
        let bound = db.bind("log", log(), 0)?;
        if path == dir.path() {
            db.grant(&bound, &read, Long::Always, 0)?;
        }
        db.edit(&[project(), monday()], &who())?;
    }
    let db = Store::open(dir.path())?;
    assert_eq!(Door::new(&db, db.bound("log")?).may_now(&read, 0)?, May::Yes);
    let old_identity = db.note("profile")?;
    drop(db);
    for path in [dir.path(), other.path()] {
        assert!(!path.join("records.sqlite3-wal").exists());
    }
    std::fs::copy(other.path().join("records.sqlite3"), dir.path().join("records.sqlite3"))?;
    let db = Store::open(dir.path())?;
    assert_ne!(old_identity, db.note("profile")?);
    assert_eq!(Door::new(&db, db.bound("log")?).may_now(&read, 0)?, May::Ask);
    Ok(())
}

#[test]
fn large_integer_edits_and_predicates_keep_the_low_bits() -> Result<()> {
    use otalk_store::data::{passes, same};
    let a = json!(9_007_199_254_740_992_i64);
    let b = json!(9_007_199_254_740_993_i64);
    assert!(!same(&a, &b));
    assert!(same(&a, &json!(9_007_199_254_740_992_f64)));
    assert!(passes(&b, otalk_store::Is::More, &a));
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    let kind = "Note";
    db.edit(&[Edit::Add { kind: kind.into(), id: "count".into(), body: json!({"title":"Counter","app.count":a}) }], &who())?;
    db.edit(&[Edit::Change { kind: kind.into(), id: "count".into(), fields: [("app.count".into(), b.clone())].into_iter().collect() }], &who())?;
    assert_eq!(db.get(kind, "count")?.unwrap()["app.count"], b);
    Ok(())
}

#[test]
fn one_approval_survives_a_broker_restart_and_one_dispatch() -> Result<()> {
    const CHILD: &str = "OTALK_STORE_ONCE_TEST";
    let read = Access::Read("Entry".into());
    if let Some(folder) = std::env::var_os(CHILD) {
        let db = Store::open(std::path::Path::new(&folder))?;
        let owner = Door::new(&db, db.bound("log")?);
        assert_eq!(owner.may_now(&read, 101)?, May::Yes);
        assert_eq!(owner.dispatch(&read, 101)?, May::Yes);
        assert_eq!(owner.dispatch(&read, 102)?, May::Ask);
        return Ok(());
    }
    let dir = tempfile::tempdir_in("/var/tmp")?;
    {
        let db = Store::open(dir.path())?;
        let ready = db.bind("log", log(), 0)?;
        db.grant(&ready, &read, Long::Once, 100)?;
    }
    let child = std::process::Command::new(std::env::current_exe()?).args(["--exact", "one_approval_survives_a_broker_restart_and_one_dispatch"]).env(CHILD, dir.path()).output()?;
    assert!(child.status.success(), "{} {}", String::from_utf8_lossy(&child.stdout), String::from_utf8_lossy(&child.stderr));
    let db = Store::open(dir.path())?;
    let ready = db.bound("log")?;
    let owner = Door::new(&db, ready.clone());
    assert_eq!(owner.may_now(&read, 103)?, May::Ask);
    db.grant(&ready, &read, Long::Once, 104)?;
    assert_eq!(owner.may_now(&read, 3_600_103)?, May::Yes);
    assert_eq!(owner.dispatch(&read, 3_600_104)?, May::Ask);
    Ok(())
}

#[test]
fn immediate_rollback_preserves_the_original_deadline_and_subsequent_denials() -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    let original = db.bind("log", log(), 0)?;
    let read = Access::Read("Entry".into());
    let project = Access::Read("Project".into());
    let edit = Access::Change("Entry".into());
    let layer = Scope { layer: "tax".into(), caller: String::new() };
    db.grant_read(&original, "Entry", &Scope::default(), Long::Quarter, 0, &["start", "end"])?;
    db.grant_scoped(&original, &read, &layer, Long::Day, 0)?;
    db.grant(&original, &project, Long::Once, 0)?;
    db.grant(&original, &edit, Long::Always, 0)?;
    let mut update = log();
    update.title = "In progress".into();
    let failed = db.bind("log", update.clone(), 2)?;
    assert_eq!(db.previous_version(&failed)?, Some(original.version.id));
    db.carry_grants(&original, &failed, &Scope::default(), 3)?;
    assert_eq!(Door::new(&db, failed.clone()).dispatch(&project, 4)?, May::Yes);
    db.revoke(&failed, &edit)?;
    let restored = db.bind("log", log(), 6)?;
    assert_eq!(db.restore_grants(&original, &failed, &restored, 6)?, 3);
    assert_eq!(db.restore_grants(&original, &failed, &restored, 7)?, 0);
    let mut owner = Door::new(&db, restored.clone());
    assert_eq!(owner.may_now(&read, 10)?, May::Yes);
    assert_eq!(owner.may_now(&read, 900_000)?, May::Ask);
    assert_eq!(owner.may_now(&edit, 10)?, May::No);
    assert_eq!(owner.may_now(&project, 10)?, May::Ask);
    assert!(owner.check_fields("Entry", ["note"]).is_err());
    owner.scope = layer;
    assert_eq!(owner.may_now(&read, 900_000)?, May::Yes);
    let next = db.bind("log", update, 11)?;
    assert!(db.restore_grants(&original, &failed, &next, 12).is_err());
    let different = db.bind("log", Parts { title: "A different title".into(), ..log() }, 13)?;
    assert!(db.restore_grants(&restored, &next, &different, 14).is_err());
    Ok(())
}

#[test]
fn publication_blocks_commits_and_once_consumption_but_keeps_input_checks_available() -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    let ready = db.bind("log", log(), 0)?;
    db.edit(&[project(), monday()], &who())?;
    let read_entry = Access::Read("Entry".into());
    let edit_entry = Access::Change("Entry".into());
    let read_project = Access::Read("Project".into());
    db.grant(&ready, &read_entry, Long::Always, 0)?;
    db.grant(&ready, &edit_entry, Long::Always, 0)?;
    db.grant(&ready, &read_project, Long::Once, 0)?;
    let expected = db.activation_inputs("log", 2)?;
    let preview = db.preview()?;
    let mut door = Door::new(&db, ready.clone());
    door.begin();
    let change = Do::Change { kind: "Entry".into(), id: "monday".into(), fields: vec![("end".into(), json!(8_100_000))] };
    door.edit(change.clone(), None).map_err(anyhow::Error::msg)?;
    let activation = std::fs::File::open(dir.path())?;
    activation.try_lock()?;
    assert_eq!(door.things(&read(), 2)?.len(), 1);
    assert_eq!(door.may_now(&read_project, 2)?, May::Yes);
    assert_eq!(db.activation_inputs("log", 2)?, expected);
    assert!(door.commit(1, 2).unwrap_err().to_string().contains("Try again"));
    assert!(db.revoke(&ready, &read_entry).is_err());
    assert!(db.grant(&ready, &read_entry, Long::Once, 1).is_err());
    assert!(door.dispatch(&read_project, 2).is_err());
    assert!(db.edit(&[update("end", json!(1))], &who()).is_err());
    assert_eq!(db.activation_inputs("log", 2)?, expected);
    drop(preview);
    drop(activation);
    assert_eq!(door.dispatch(&read_project, 2)?, May::Yes);
    assert_eq!(door.dispatch(&read_project, 2)?, May::Ask);
    door.begin();
    door.edit(change, None).map_err(anyhow::Error::msg)?;
    assert_eq!(door.commit(3, 3)?, May::Yes);
    db.edit(&[Edit::Delete { kind: "Entry".into(), id: "monday".into() }], &who())?;
    db.remove_history(&db.review_removal("Entry", "monday")?)?;
    Ok(())
}

#[test]
fn one_cause_undoes_related_writes_from_two_apps_in_dependency_order() -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    db.bind("log", log(), 0)?;
    let mut first = Request::new("person");
    first.layer = "projects".into();
    let mut second = Request::new("agent");
    second.cause = first.cause.clone();
    second.layer = "tracking".into();
    db.apply(&[Proposed { expected: 0, edit: project() }], &Who { app: "Projects".into(), ..who() }, &first)?;
    let saved = db.apply(&[Proposed { expected: 0, edit: monday() }], &Who { app: "Hours".into(), ..who() }, &second)?;
    let plan = db.plan_inverse(saved.last)?;
    assert_eq!(plan.changes.len(), 2);
    assert_eq!(plan.changes[0].actor, "person");
    assert_eq!(plan.changes[1].app, "Hours");
    assert_eq!(plan.changes[1].layer, "tracking");
    let redo = db.apply_inverse(&plan, 10)?;
    assert_eq!(db.how_many("Entry")?, 0);
    assert_eq!(db.how_many("Project")?, 0);
    db.apply_inverse(&db.plan_inverse(redo)?, 20)?;
    assert_eq!(db.get("Entry", "monday")?, Some(entry()));
    Ok(())
}

#[test]
fn a_missing_predecessor_never_turns_an_undo_into_deletion() -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    db.bind("log", log(), 0)?;
    db.edit(&[project(), monday()], &who())?;
    db.edit(&[update("note", json!("Keep"))], &Who { at: 2, ..who() })?;
    let revision = db.revision("Entry", "monday")?;
    assert_eq!(db.thin(3)?, 1);
    assert!(db.plan_inverse(revision).is_err());
    assert_eq!(db.get("Entry", "monday")?.unwrap()["note"], "Keep");
    Ok(())
}

#[test]
fn passive_notices_leave_one_use_for_the_explicit_read() -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    let ready = db.bind("log", log(), 0)?;
    db.grant(&ready, &Access::Read("Entry".into()), Long::Once, 0)?;
    db.edit(&[project(), monday()], &who())?;
    let mut door = Door::new(&db, ready);
    let changed = db.latest("Entry", None, 1)?.pop().unwrap();
    assert!(door.noticed(&changed, 1)?.is_empty());
    assert_eq!(door.things(&read(), 2)?.len(), 1);
    assert_eq!(door.things(&read(), 3)?.len(), 0);
    Ok(())
}
