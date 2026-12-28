use anyhow::Result;
use otalk_inspector::{Change, Listing, Proposal, Request, Response, archive, handle};
use otalk_store::{Edit, Store, Who};
use serde_json::json;

#[test]
fn large_exports_use_bounded_messages_and_keep_private_values_out() -> Result<()> {
    let root = tempfile::tempdir_in("/var/tmp")?;
    let path = root.path().join("notes.json");
    let source = Store::open(&root.path().join("source"))?;
    let destination = Store::open(&root.path().join("destination"))?;
    let note = json!({"title":"A".repeat(1_200_000),"app.extra":{"attachment":"cover"}});
    source.edit(
        &[Edit::Add { kind: "Note".into(), id: "one".into(), body: note.clone() }, Edit::Add { kind: "keep 9".into(), id: "private".into(), body: json!({"value":"secret"}) }],
        &Who::default(),
    )?;
    let request = |q: Request, db: &Store| -> Result<Response> {
        assert!(serde_json::to_vec(&q)?.len() < 1024 * 1024);
        let reply = handle(q, db)?;
        assert!(serde_json::to_vec(&reply)?.len() < 1024 * 1024);
        Ok(reply)
    };
    assert!(request(Request::Records(Listing { kind: "keep 9".into(), ..Default::default() }), &source).is_err());
    archive(|q| request(q, &source), &path, false)?;
    assert!(!std::fs::read_to_string(&path)?.contains("secret"));
    assert!(archive(|q| request(q, &source), &path, false).is_err());
    archive(|q| request(q, &destination), &path, true)?;
    assert_eq!(destination.get("Note", "one")?, Some(note));
    assert_eq!(destination.get("keep 9", "private")?, None);
    Ok(())
}

#[test]
fn review_requires_a_fresh_record_and_checks_its_type_and_rules() -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    let add = |id: &str, title: &str| Edit::Add { kind: "Task".into(), id: id.into(), body: json!({"text":title}) };
    db.edit(&[add("work", "Meet Rae"), add("home", "Read")], &Who::default())?;
    let list = Listing { kind: "Task".into(), field: "text".into(), query: "rae".into(), ..Default::default() };
    let Response::Records(page) = handle(Request::Records(list), &db)? else { unreachable!() };
    assert_eq!(page.total, 1);
    let key = page.rows[0].key.clone();
    let set = |text: &str| Proposal { key: key.clone(), change: Change::Set { field: "text".into(), text: text.into() } };
    assert!(handle(Request::Review(set("   ")), &db).is_err());
    let Response::Review(review) = handle(Request::Review(set("Meet Rae later")), &db)? else { unreachable!() };
    assert_eq!(review.differences[0], ["text", "Meet Rae", "Meet Rae later"]);
    let update = Edit::Change { kind: key.kind.as_str().into(), id: key.id.as_str().into(), fields: [("text".into(), json!("Newer"))].into_iter().collect() };
    db.edit(&[update], &Who::default())?;
    assert!(handle(Request::Apply(review), &db).is_err());
    assert_eq!(db.get("Task", "work")?.unwrap()["text"], "Newer");
    Ok(())
}

#[test]
fn examples_pair_only_approved_fields_and_name_implicit_writes() -> Result<()> {
    use otalk_store::{Long, Parts, Scope};
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    let code = r#"app Billing {
        needs Charge read, change because "Calculate the bill."
        view { for c in Charge.all() { Button(c.job, press: () => { change c { minutes += 15 } }) } }
    }
    kind Charge {
        job: Text
        begins: Time
        minutes: Int
    }
    lens Charge from Event {
        job = place
        begins = start
        minutes = minutes(from: start, to: end) writes end
        hide title
        repeat shown one by one
    }"#;
    let app = db.bind("billing", Parts { title: "Billing".into(), code: code.into(), ..Default::default() }, 0)?;
    for need in &app.program.needs {
        db.grant(&app, &need.access, Long::Always, 0)?;
    }
    let event = Edit::Add { kind: "Event".into(), id: "monday".into(), body: json!({"title":"Owner note","place":"Atlas","start":0,"end":7_200_000}) };
    db.edit(&[event], &Who::default())?;
    let key = otalk_inspector::Key { kind: "Event".into(), id: "monday".into(), revision: db.revision("Event", "monday")? };
    let Response::Mappings(examples) = handle(Request::Mappings(key.clone()), &db)? else { unreachable!() };
    assert!(!serde_json::to_string(&examples)?.contains("Owner note"));
    assert!(examples.iter().any(|row| row.projected == "Charge.minutes = 120" && row.writes == "end"));
    assert!(examples.iter().any(|row| row.projected.starts_with("Charge.begins") && row.writes.contains("end") && row.writes.contains("start")));
    assert!(examples.iter().any(|row| row.projected == "Charge.job = Atlas"));
    db.grant_read(&app, "Charge", &Scope::default(), Long::Always, 0, &["start", "end"])?;
    let Response::Mappings(filtered) = handle(Request::Mappings(key), &db)? else { unreachable!() };
    assert_eq!(filtered.len(), 2);
    let encoded = serde_json::to_string(&filtered)?;
    assert!(!encoded.contains("Atlas") && !encoded.contains("Owner note"));
    Ok(())
}

#[test]
fn undo_review_lists_later_edits_and_blocks_a_conflicting_value() -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    db.edit(&[Edit::Add { kind: "Note".into(), id: "one".into(), body: json!({"title":"Original","text":"First"}) }], &Who::default())?;
    let change = |name: &str, value: &str| Edit::Change { kind: "Note".into(), id: "one".into(), fields: [(name.into(), json!(value))].into_iter().collect() };
    let revision = || db.revision("Note", "one");
    let first =
        db.apply(&[otalk_store::Proposed { expected: revision()?, edit: change("title", "Second") }], &Who { app: "Notebook".into(), ..Who::default() }, &otalk_store::Request::new("agent"))?;
    db.edit(&[change("text", "Keep me")], &Who::default())?;
    let review = || -> Result<_> {
        let key = otalk_inspector::Key { kind: "Note".into(), id: "one".into(), revision: revision()? };
        let Response::Review(what) = handle(Request::Review(Proposal { key, change: Change::Undo(first.last) }), &db)? else { unreachable!() };
        Ok(what)
    };
    let proposal = review()?;
    assert!(!proposal.blocked);
    assert!(proposal.differences.iter().any(|row| row[0] == "Later revisions" && row[2] == "Kept"));
    assert!(proposal.footer.contains("agent") && proposal.footer.contains("Notebook"));
    db.edit(&[change("title", "A newer value")], &Who::default())?;
    assert!(handle(Request::Apply(proposal), &db).is_err());
    let conflict = review()?;
    assert!(conflict.blocked);
    assert!(conflict.differences.iter().any(|row| row[1] == "Second" && row[2] == "A newer value"));
    assert!(handle(Request::Apply(conflict), &db).is_err());
    assert_eq!(db.get("Note", "one")?.unwrap()["title"], "A newer value");
    Ok(())
}

#[test]
fn undo_reports_each_requested_change_and_never_retries_mail() -> Result<()> {
    use jiff::Timestamp;
    use olo_todo::{item::ToDo, store};
    use otalk_inspector::{OutsideChange, OutsideResult, undo};
    use otalk_providers::{
        Approval, Principal, Request as ProviderRequest,
        mail::Delivery,
        tasks::{Edit as TaskEdit, Tasks},
    };
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(&dir.path().join("data"))?;
    let local = Edit::Add { kind: "Note".into(), id: "one".into(), body: json!({"title":"Draft"}) };
    db.edit(&[local], &Who::default())?;
    let plan = db.plan_inverse(db.revision("Note", "one")?)?;

    std::fs::create_dir(dir.path().join("work"))?;
    store::create(dir.path(), "work", &ToDo::new("atlas", "Draft"))?;
    let principal = Principal { app: "notebook".into(), revision: "1".into(), layer: None, caller: String::new() };
    let request = || ProviderRequest::new(&principal, std::time::Duration::from_secs(20));
    let approval = Approval { principal: principal.clone(), fields: None, expires: None, calls_per_minute: 40 };
    let provider = Tasks::open(approval, dir.path(), &["work"], true)?;
    let before = provider.refresh(&request())?.pop().unwrap();
    let title = |text: &str| TaskEdit { title: Some(text.to_string()), notes: None };
    let notes = |text: &str| TaskEdit { title: None, notes: Some(text.to_string()) };
    // Another writer saved a note while our title edit was in flight.
    let annotation = provider.edit(&request(), &before, notes("Keep this"), Timestamp::now())?;
    let renamed = provider.edit(&request(), &before, title("Review"), Timestamp::now())?;
    provider.edit(&request(), &renamed, notes("Newer"), Timestamp::now())?;
    let effects = [
        OutsideChange::Task { provider: &provider, request: &request(), before: &before, after: &renamed, changed: &title("Review") },
        OutsideChange::Task { provider: &provider, request: &request(), before: &before, after: &annotation, changed: &notes("Keep this") },
        OutsideChange::Mail(Delivery::Sent),
        OutsideChange::Mail(Delivery::Uncertain),
    ];
    let report = undo(&db, &plan, 2, effects)?;
    assert_eq!(report.local_changes, 1);
    assert!(db.get("Note", "one")?.is_none());
    assert!(matches!(
        report.outside.as_slice(),
        [OutsideResult::Confirmed { provider: "To-Do" }, OutsideResult::Unconfirmed { provider: "To-Do", .. }, OutsideResult::Sent, OutsideResult::DeliveryUnknown,]
    ));
    assert!(report.message.contains("sent message cannot be recalled"));
    assert!(report.message.contains("did not confirm"));
    assert!(!report.message.contains("Keep this"));
    let current = provider.refresh(&request())?.pop().unwrap();
    assert_eq!(current.data().title, "Draft");
    assert_eq!(current.data().notes, "Newer");
    // Retrying the old plan must fail before contacting the provider.
    let would_change_title = OutsideChange::Task { provider: &provider, request: &request(), before: &renamed, after: &current, changed: &title("Draft") };
    assert!(undo(&db, &plan, 3, [would_change_title]).is_err());
    assert_eq!(provider.refresh(&request())?[0].data().title, "Draft");
    db.apply_inverse(&db.plan_inverse(report.redo)?, 4)?;
    assert_eq!(db.get("Note", "one")?.unwrap()["title"], "Draft");
    Ok(())
}

#[test]
fn inspector_times_round_trip_in_the_profiles_zone() -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    db.set_zone(jiff::tz::TimeZone::get("America/Los_Angeles")?);
    let start = "2026-12-21T09:00:00.123-08:00".parse::<jiff::Timestamp>()?.as_millisecond();
    let event = Edit::Add { kind: "Event".into(), id: "morning".into(), body: json!({"title":"Morning","start":start,"end":start+3_600_000}) };
    db.edit(&[event], &Who::default())?;
    let key = otalk_inspector::Key { kind: "Event".into(), id: "morning".into(), revision: db.revision("Event", "morning")? };
    let Response::Open(record) = handle(Request::Open(key.clone()), &db)? else { unreachable!() };
    let field = record.fields.iter().find(|f| f.name == "start").unwrap();
    assert!(field.text.contains("09:00:00.123"));
    assert_eq!(field.text.parse::<jiff::Timestamp>()?.as_millisecond(), start);
    let new = field.text.replace("09:00", "09:30");
    let proposal = Proposal { key, change: Change::Set { field: "start".into(), text: new } };
    let Response::Review(review) = handle(Request::Review(proposal), &db)? else { unreachable!() };
    assert!(review.differences[0][1].contains("09:00"));
    assert!(review.differences[0][2].contains("09:30"));
    handle(Request::Apply(review), &db)?;
    assert_eq!(db.get("Event", "morning")?.unwrap()["start"], start + 1_800_000);
    Ok(())
}

#[test]
fn removing_a_package_leaves_its_typed_shared_records_inspectable() -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    let code = r#"app Readings {
        needs Meter read because "Show the location of every meter."
        view { for m in Meter.all() { Text(m.location) } }
    }
    kind Meter {
        location: Text
        must location.trim() != "" because "Name the location."
    }"#;
    let ready = db
        .bind("readings", otalk_store::Parts { title: "Readings".into(), code: code.into(), ..Default::default() }, 0)
        .map_err(|error| anyhow::Error::msg(error.downcast_ref::<otalk_store::Stop>().map(otalk_store::Stop::diagnostics).unwrap_or_else(|| error.to_string())))?;
    db.grant(&ready, &ready.program.needs[0].access, otalk_store::Long::Always, 0)?;
    db.edit(&[Edit::Add { kind: "Meter".into(), id: "one".into(), body: json!({"location":"North"}) }], &Who::default())?;
    db.switch_in(&otalk_store::Change { apps: vec![otalk_store::To::Remove { app: ready.app }], at: 2, ..Default::default() })?;
    drop(db);
    let db = Store::open(dir.path())?;
    let Response::Catalog(cat) = handle(Request::Catalog, &db)? else { unreachable!() };
    let kind = cat.kinds.iter().find(|k| k.name == "Meter").unwrap();
    assert_eq!(kind.count, 1);
    assert_eq!(cat.apps[&kind.owner.unwrap()], "Readings (removed)");
    assert!(kind.readers.is_empty());
    assert!(kind.rules.iter().any(|rule| rule.contains("location")));
    let key = otalk_inspector::Key { kind: "Meter".into(), id: "one".into(), revision: db.revision("Meter", "one")? };
    let Response::Open(record) = handle(Request::Open(key.clone()), &db)? else { unreachable!() };
    assert_eq!(record.fields[0].text, "North");
    let change = Change::Set { field: "location".into(), text: " ".into() };
    assert!(handle(Request::Review(Proposal { key, change }), &db).is_err());
    Ok(())
}

#[test]
fn a_sorted_page_survives_private_edits_and_rejects_shared_changes() -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    let entries = (0..120).map(|i| Edit::Add { kind: "Task".into(), id: format!("id{i:03}").into(), body: json!({"text":format!("Task {i:03}")}) }).collect::<Vec<_>>();
    db.edit(&entries, &Who::default())?;
    let mut query = Listing { kind: "Task".into(), field: "text".into(), sort: Some((1, false)), ..Default::default() };
    let Response::Records(first) = handle(Request::Records(query.clone()), &db)? else { unreachable!() };
    assert_eq!(first.rows.len(), 100);
    assert_eq!(first.rows[0].value, "Task 119");
    query.offset = 100;
    query.sequence = Some(first.sequence);
    db.edit(&[Edit::Add { kind: "keep 7".into(), id: "draft".into(), body: json!({"value":"Text"}) }], &Who::default())?;
    let Response::Records(page) = handle(Request::Records(query.clone()), &db)? else { unreachable!() };
    assert_eq!(page.rows.len(), 20);
    assert_eq!(page.rows[0].value, "Task 019");
    db.edit(&[Edit::Delete { kind: "Task".into(), id: "id118".into() }], &Who::default())?;
    assert!(handle(Request::Records(query), &db).is_err());
    Ok(())
}

#[test]
fn reset_and_reimport_preserves_inline_attachments_and_never_fetches_links() -> Result<()> {
    let folder = tempfile::tempdir_in("/var/tmp")?;
    let profile = folder.path().join("profile");
    let export = folder.path().join("notes.json");
    let source = Store::open(&profile)?;
    let body = json!({
        "title":"Studio",
        "pictures":[{"picture":"diagram"}],
        "notebook.attachments":[
            {"name":"Read me.txt","type":"text/plain","bytes":b"Check the caption".to_vec()},
            {"name":"Original","uri":"https://example.invalid/remote"}
        ],
        "billing.color":"#353535"
    });
    source.edit(
        &[
            Edit::Add { kind: "Note".into(), id: "one".into(), body: body.clone() },
            Edit::Add { kind: "Note".into(), id: "old".into(), body: json!({"title":"Deleted item"}) },
            Edit::Add { kind: "keep 4".into(), id: "draft".into(), body: json!({"value":"Private text"}) },
        ],
        &Who::default(),
    )?;
    source.edit(&[Edit::Delete { kind: "Note".into(), id: "old".into() }], &Who::default())?;
    let report = archive(|request| handle(request, &source), &export, false)?;
    assert!(report.contains("private values") && report.contains("Remote records stay with their providers."));
    let data: otalk_store::Archive = serde_json::from_slice(&std::fs::read(&export)?)?;
    assert_eq!(data.records.len(), 1);
    assert!(data.excluded.iter().any(|s| s == "linked file contents"));
    assert!(data.retained_by_source.iter().any(|s| s.contains("Mail")));
    let encoded = std::fs::read_to_string(&export)?;
    assert!(!encoded.contains("Private text") && !encoded.contains("Deleted item"));
    drop(source);
    // Set the old profile aside. A new profile has no databases or caches.
    std::fs::rename(&profile, folder.path().join("retired"))?;
    let clean = Store::open(&profile)?;
    assert!(clean.inspect(0)?.is_empty());
    assert_eq!(archive(|request| handle(request, &clean), &export, true)?, "Restored one record");
    assert_eq!(clean.get("Note", "one")?, Some(body));
    assert!(clean.versions("Note", "old")?.is_empty());
    assert!(clean.get("keep 4", "draft")?.is_none());
    assert_eq!(clean.versions("Note", "one")?.len(), 1);
    Ok(())
}

#[test]
fn a_long_shared_prefix_cannot_hide_the_edited_text() -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    let prefix = "山".repeat(1200);
    db.edit(&[Edit::Add { kind: "Note".into(), id: "one".into(), body: json!({"title":"Test","text":format!("{prefix}original")}) }], &Who::default())?;
    let key = otalk_inspector::Key { kind: "Note".into(), id: "one".into(), revision: db.revision("Note", "one")? };
    let change = Change::Set { field: "text".into(), text: format!("{prefix}replacement") };
    let Response::Review(review) = handle(Request::Review(Proposal { key, change }), &db)? else { unreachable!() };
    let row = &review.differences[0];
    assert!(row[1].contains("original") && row[2].contains("replacement"));
    assert_ne!(row[1], row[2]);
    Ok(())
}
