//! Older archives can contain a literal ID that a series also generates.
use anyhow::Result;
use otalk_data::{Batch, Client, Event, Mutation, Outcome, Provider, Service, Watch};
use otalk_store::{Archive, Archived, Do, Door, Edit, Find, Is, Long, May, Parts, Proposed, Query, Request, Store, Who, repeat};
use serde_json::json;
use std::time::Duration;

const BASE: &str = "atlas@work";
const START: i64 = 1_798_113_600_000;
const END: i64 = START + 3_600_000;

fn next(mut watch: Watch) -> Result<(Watch, Batch)> {
    let cancel = watch.cancel_handle();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let _ = tx.send(watch.next_batch().map(|b| (watch, b)));
    });
    let reply = rx.recv_timeout(Duration::from_secs(5));
    if reply.is_err() {
        cancel.cancel();
    }
    worker.join().unwrap();
    reply?
}

fn rename(id: &str, title: &str) -> Do {
    Do::Change { kind: "Event".into(), id: id.into(), fields: vec![("title".into(), json!(title))] }
}

fn exact(id: &str) -> Find {
    Find { kind: "Event".into(), id: Some(id.into()), ..Default::default() }
}

fn range() -> Find {
    Find { kind: "Event".into(), between: Some((START, END)), ..Default::default() }
}

fn setup() -> Result<(tempfile::TempDir, Store, Service, Client, String)> {
    setup_series(BASE)
}

fn setup_series(base: &str) -> Result<(tempfile::TempDir, Store, Service, Client, String)> {
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let db = Store::open(dir.path())?;
    let code = r#"app Hours {
        needs Event read, change because "Read the log and update notes"
        needs Meeting read, change because "Change a meeting title"
        view {
          for e in Event.all() { Button(e.title, press: () => { change e { title = "edited" } }) }
          for m in Meeting.all() { Button(m.title, press: () => { change m { title = "edited" } }) }
        }
    }
    kind Meeting { title: Text, begins: Time }
    lens Meeting from Event {
        title = title
        begins = start
        repeat shown one by one
    }"#;
    let ready = db.bind("hours", Parts { title: "Hours".into(), code: code.into(), ..Default::default() }, 0)?;
    for need in &ready.program.needs {
        db.grant(&ready, &need.access, Long::Always, 0)?;
    }
    let socket = dir.path().join("data");
    let owner = Service::start(&db, &socket)?;
    let app = Client::connect(&socket, "hours")?;
    let series = json!({"title":"Weekly","start":START,"end":END,"repeat":{"every":"week"}});
    db.edit(&[Edit::Add { kind: "Event".into(), id: base.into(), body: series }], &Who::default())?;
    let id = format!("{base}@{}", repeat::local(START, &db.zone()).0);
    Ok((dir, db, owner, app, id))
}

fn import(db: &Store, id: &str) -> Result<()> {
    let body = json!({"title":"Independent","start":START,"end":END});
    let old = Archived { kind: "Event".into(), id: id.into(), revision: 7, body: std::sync::Arc::new(body) };
    db.import(&Archive { format: 1, records: vec![old], excluded: vec![], retained_by_source: vec![] }, &Who::default())?;
    Ok(())
}

#[test]
fn an_imported_id_replaces_a_generated_occurrence_in_live_and_resumed_queries() -> Result<()> {
    let (_dir, db, _owner, mut app, name) = setup()?;
    let id = name.as_str();
    let target = exact(id);
    let mut live = app.watch(target.clone())?;
    let first = live.next_batch()?;
    assert_eq!(first.changes.len(), 1);
    let generated = first.changes[0].row.as_ref().unwrap();
    assert_eq!(generated.id.as_ref(), id);
    assert_eq!(generated.body["title"], "Weekly");
    assert_eq!(app.things(&range(), 0)?, std::slice::from_ref(generated));
    assert_eq!(db.get("Event", id)?.unwrap()["title"], "Weekly");
    let change = |expected| [Mutation { expected, change: rename(id, "Kickoff"), reason: None }];
    let edits = change(generated.revision);
    let request = Request::new("person");
    assert!(matches!(app.validate(&request, &edits)?, Outcome::Accepted(_)));
    let saved = app.apply(&request, &edits)?;
    assert!(matches!(saved, Outcome::Accepted(_)));
    let (live, changed) = next(live)?;
    assert_eq!(changed.changes[0].event, Event::Updated);
    assert_eq!(changed.changes[0].row.as_ref().unwrap().body["title"], "Kickoff");
    let before = db.revision("Event", BASE)?;
    assert_eq!(before, db.revision("Event", id)?);
    assert_eq!(db.get("Event", BASE)?.unwrap()["title"], "Weekly");
    let mut offline = app.watch(range())?;
    assert_eq!(offline.next_batch()?.changes.len(), 1);
    offline.cancel_handle().cancel();
    let ready = db.bound("hours")?;
    let copy = db.preview()?;
    copy.agree(ready.program.needs.iter().map(|n| (ready.app, n.access.to_string())));
    let mut preview = Door::new(&copy, ready);
    let prior = app.things(&target, 0)?;
    assert_eq!(prior[0].body["title"], "Kickoff");
    app.begin()?;
    app.edit(rename(id, "Staged"), None)?;
    assert_eq!(app.things(&target, 0)?[0].body["title"], "Staged");

    import(&db, id)?;
    assert!(app.commit(1, 0).is_err());
    let literal = db.revision("Event", id)?;
    assert!(literal > before);
    let (_, replaced) = next(live)?;
    assert!(replaced.initial);
    assert_eq!(replaced.changes.len(), 1);
    assert_eq!(replaced.changes[0].row.as_ref().unwrap().body["title"], "Independent");
    offline.reconnect()?;
    let (_, fresh) = next(offline)?;
    assert_eq!(fresh, replaced);
    let alternative = format!("{id}T00:00:00+00");
    assert!(db.get("Event", &alternative)?.is_none());
    assert!(app.things(&exact(&alternative), 0)?.is_empty());
    let hidden = Find { filters: vec![("title".into(), Is::Same, json!("Kickoff"))], ..range() };
    assert!(app.things(&hidden, 0)?.is_empty());
    assert_eq!(app.page(&Query::from(range()))?.rows.len(), 1);
    assert_eq!(app.things(&range(), 0)?, app.things(&target, 0)?);
    assert!(matches!(app.apply(&Request::new("person"), &change(before))?, Outcome::Conflict(c) if c.current == literal));
    assert_eq!(app.apply(&request, &edits)?, saved);
    assert_eq!(db.get("Event", id)?.unwrap()["title"], "Independent");
    assert_eq!(db.versions("Event", BASE)?.len(), 2);
    assert_eq!(db.versions("Event", id)?.len(), 1);
    assert_eq!(preview.things(&target, 0)?, prior);
    assert_eq!(preview.things(&range(), 0)?, prior);
    preview.begin();
    preview.edit(rename(id, "Preview"), None).map_err(anyhow::Error::msg)?;
    assert_eq!(preview.things(&range(), 0)?[0].body["title"], "Preview");
    assert_eq!(preview.commit(2, 0)?, May::Yes);
    assert_eq!(copy.get("Event", id)?.unwrap()["title"], "Preview");
    assert_eq!(db.get("Event", id)?.unwrap()["title"], "Independent");
    Ok(())
}

#[test]
fn a_deleted_literal_reserves_the_id_until_its_history_is_removed() -> Result<()> {
    let (_dir, db, _owner, mut app, name) = setup()?;
    let id = name.as_str();
    let target = exact(id);
    let before = db.revision("Event", BASE)?;
    import(&db, id)?;
    let literal = db.revision("Event", id)?;
    let mut live = app.watch(target.clone())?;
    assert_eq!(live.next_batch()?.changes.len(), 1);
    let deletion = Edit::Delete { kind: "Event".into(), id: id.into() };
    let request = Request::new("person");
    let edits = [Proposed { expected: literal, edit: deletion.clone() }];
    let receipt = db.apply(&edits, &Who::default(), &request)?;
    let (live, removed) = next(live)?;
    assert!(!removed.initial);
    assert_eq!(removed.changes[0].event, Event::Removed);
    assert_eq!(removed.changes[0].id.as_ref(), id);
    assert!(db.get("Event", id)?.is_none());
    assert!(app.things(&target, 0)?.is_empty());
    assert!(app.things(&range(), 0)?.is_empty());
    assert_eq!(db.revision("Event", BASE)?, before);
    let erased = db.revision("Event", id)?;
    assert!(erased > literal);
    db.apply_inverse(&db.plan_inverse(erased)?, 1)?;
    let (live, restored) = next(live)?;
    assert_eq!(restored.changes[0].event, Event::Added);
    assert_eq!(db.get("Event", id)?.unwrap()["title"], "Independent");
    let current = db.revision("Event", id)?;
    app.things(&target, 0)?;
    app.begin()?;
    app.edit(rename(id, "Staged literal"), None)?;
    db.edit(&[deletion], &Who::default())?;

    // The last delivery includes the deletion and a later write to a different kind.
    db.edit(&[Edit::Add { kind: "Task".into(), id: "later".into(), body: json!({"text":"Other work"}) }], &Who::default())?;
    let mut offline = app.watch(range())?;
    let last = offline.next_batch()?;
    assert!(last.changes.is_empty());
    assert_eq!(last.sequence, db.newest()?);
    offline.cancel_handle().cancel();
    db.remove_history(&db.review_removal("Event", id)?)?;
    assert!(app.commit(3, 0).is_err());
    let unrelated = Edit::Add { kind: "Event".into(), id: "other".into(), body: json!({"title":"Other","start":START,"end":END}) };
    db.edit(&[unrelated], &Who::default())?;
    offline.reconnect()?;
    let (_, replayed) = next(offline)?;
    assert!(replayed.initial);
    assert!(replayed.changes.iter().any(|d| &*d.id == id));
    let (_, reset) = next(live)?;
    assert!(reset.initial);
    assert_eq!(reset.changes[0].row.as_ref().unwrap().body["title"], "Weekly");
    let edit = Mutation { expected: current, change: rename(id, "Old literal"), reason: None };
    assert!(matches!(app.apply(&Request::new("person"), &[edit])?, Outcome::Conflict(c) if c.current == before));
    assert_eq!(db.apply(&edits, &Who::default(), &request)?, receipt);
    assert_eq!(db.get("Event", id)?.unwrap()["title"], "Weekly");
    assert_eq!(db.get("Event", BASE)?.unwrap()["title"], "Weekly");
    Ok(())
}

#[test]
fn the_occurrence_and_its_series_share_a_revision_for_edits() -> Result<()> {
    let (dir, db, _owner, mut app, id) = setup()?;
    let mut second = Client::connect(&dir.path().join("data"), "hours")?;
    assert_eq!(app.page(&Query::from(range()))?.rows.len(), 1);
    assert_eq!(second.things(&exact(BASE), 0)?.len(), 1);
    let change = Edit::Change { kind: "Event".into(), id: BASE.into(), fields: [("title".into(), json!("Newer"))].into_iter().collect() };
    db.edit(&[change], &Who::default())?;
    app.begin()?;
    app.edit(rename(BASE, "Stale series"), None)?;
    second.begin()?;
    second.edit(rename(&id, "Stale occurrence"), None)?;
    assert!(app.commit(1, 0).is_err());
    assert!(second.commit(1, 0).is_err());
    assert_eq!(db.get("Event", BASE)?.unwrap()["title"], "Newer");
    Ok(())
}

#[test]
fn removing_a_literal_invalidates_a_page_that_skipped_the_occurrence() -> Result<()> {
    let (_dir, db, _owner, mut app, id) = setup()?;
    import(&db, &id)?;
    db.edit(&[Edit::Delete { kind: "Event".into(), id: id.as_str().into() }], &Who::default())?;
    for name in ["Friday", "Saturday"] {
        let body = json!({"title": name,"start": START,"end": END});
        db.edit(&[Edit::Add { kind: "Event".into(), id: name.into(), body }], &Who::default())?;
    }
    let mut query = Query { limit: 1, ..Query::from(range()) };
    let first = app.page(&query)?;
    assert_eq!(first.rows[0].body["title"], "Friday");
    query.cursor = first.next;
    assert!(query.cursor.is_some());
    db.remove_history(&db.review_removal("Event", &id)?)?;
    assert!(app.page(&query).is_err());
    assert!(db.versions("Event", &id)?.is_empty());
    assert_eq!(app.things(&range(), 0)?[0].body["title"], "Weekly");
    Ok(())
}

#[test]
fn a_reassigned_name_requires_a_new_read_before_staging_an_edit() -> Result<()> {
    let (_dir, db, _owner, mut app, name) = setup()?;
    let id = name.as_str();
    let target = exact(id);
    assert_eq!(app.things(&target, 0)?[0].body["title"], "Weekly");
    import(&db, id)?;
    app.begin()?;
    app.edit(rename(id, "Stale occurrence"), None)?;
    assert!(app.commit(1, 0).is_err());

    assert_eq!(app.things(&target, 0)?[0].body["title"], "Independent");
    app.begin()?;
    app.edit(rename(id, "New title"), None)?;
    assert_eq!(app.commit(2, 0)?, May::Yes);
    assert_eq!(app.things(&target, 0)?[0].body["title"], "New title");
    assert_eq!(db.get("Event", BASE)?.unwrap()["title"], "Weekly");

    db.edit(&[Edit::Delete { kind: "Event".into(), id: id.into() }], &Who::default())?;
    db.remove_history(&db.review_removal("Event", id)?)?;
    app.begin()?;
    app.edit(rename(id, "Stale literal"), None)?;
    assert!(app.commit(3, 0).is_err());
    assert_eq!(app.things(&target, 0)?[0].body["title"], "Weekly");
    Ok(())
}

#[test]
fn consecutive_edits_through_two_views_keep_the_series_revision() -> Result<()> {
    for (base, concurrent) in [(BASE, false), (BASE, true), ("atlas", false), ("atlas", true)] {
        let (_dir, db, _owner, mut app, name) = setup_series(base)?;
        let week = 7 * 86_400_000;
        let query = Find { between: Some((START, END + week)), ..range() };
        let rows = app.things(&query, 0)?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id.as_ref(), name);
        let other = rows[1].id.clone();
        let meeting = Find { kind: "Meeting".into(), id: Some(other.to_string()), ..Default::default() };
        assert_eq!(app.things(&meeting, 0)?.len(), 1);
        app.begin()?;
        app.edit(rename(&name, "First"), None)?;
        assert_eq!(app.commit(1, 0)?, May::Yes);
        if concurrent {
            let fields = [("title".into(), json!("Another writer"))].into_iter().collect();
            db.edit(&[Edit::Change { kind: "Event".into(), id: other.clone(), fields }], &Who::default())?;
        }
        app.begin()?;
        let edit = Do::Change { kind: "Meeting".into(), id: other.clone(), fields: vec![("title".into(), json!("Second"))] };
        app.edit(edit, None)?;
        let saved = app.commit(2, 0);
        if concurrent {
            assert!(saved.is_err());
            assert_eq!(db.get("Event", &other)?.unwrap()["title"], "Another writer");
        } else {
            assert_eq!(saved?, May::Yes);
            assert_eq!(db.get("Event", &other)?.unwrap()["title"], "Second");
        }
        assert_eq!(db.get("Event", &name)?.unwrap()["title"], "First");
    }
    Ok(())
}

#[test]
fn an_edit_from_a_watch_remembers_the_owner_of_its_returned_id() -> Result<()> {
    for (title, import_literal) in [("First", false), ("First", true), ("Weekly", true)] {
        let (_dir, db, _owner, mut app, name) = setup()?;
        let mut watch = app.watch(range())?;
        let first = watch.next_batch()?;
        let watched = &first.changes[0].id;
        assert_eq!(watched.as_ref(), name);
        app.begin()?;
        let saved = app.edit(rename(watched, title), None)?;
        assert_eq!(app.commit(1, 0)?, May::Yes);
        if import_literal {
            import(&db, &saved)?;
        }
        app.begin()?;
        app.edit(rename(&saved, "Second"), None)?;
        let result = app.commit(2, 0);
        if import_literal {
            assert!(result.is_err());
            assert_eq!(db.get("Event", &saved)?.unwrap()["title"], "Independent");
        } else {
            assert_eq!(result?, May::Yes);
            assert_eq!(db.get("Event", &saved)?.unwrap()["title"], "Second");
        }
    }
    Ok(())
}
