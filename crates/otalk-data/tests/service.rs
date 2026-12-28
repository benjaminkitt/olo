//! The second process runs this test executable as a separate app host.
//! No session service or user profile participates.

use anyhow::{Context, Result};
use otalk_data::{Batch, Client, Event, Service, Watch};
use otalk_examples::{CLOCK_MS, Profile, embedded, seed};
use otalk_lang::access::Access;
use otalk_store::{Do, Door, Edit, Find, Is, Long, May, Parts, Scope, Store, Who};
use serde_json::json;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{process::Command, thread};

const LOG: &str = r#"app Hours {
    needs Event read, change because "Read the log and update notes"
    view { for e in Event.all() { Button(e.title, press: () => { change e { title = "edited" } }) } }
}"#;
const BILL: &str = r#"app Billing {
    needs Charge read, change because "Adjust the billable minutes"
    view {
        for c in Charge.all() { Button(c.job, press: () => { change c { minutes += 15 } }) }
    }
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
}
"#;
const CHILD: &str = "OTALK_DATA_TEST_CLIENT";

fn setup(store: &Store) -> Result<()> {
    for (id, code) in [("hours", LOG), ("billing", BILL)] {
        let parts = Parts { title: id.into(), code: code.into(), ..Default::default() };
        let ready = store.bind(id, parts, 0).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        for need in &ready.program.needs {
            store.grant(&ready, &need.access, Long::Always, 0)?
        }
    }
    let edits = [("monday", "Atlas", 120), ("tuesday", "Ferry", 75), ("wednesday", "Atlas", 90), ("thursday", "Ferry", 120)].map(|(id, name, minutes)| Edit::Add {
        kind: "Event".into(),
        id: id.into(),
        body: json!({"title":"owner only","place":name,"start":0,"end":minutes*60_000}),
    });
    store.edit(&edits, &Who::default())
}

fn find(kind: &str) -> Find {
    Find { kind: kind.into(), ..Default::default() }
}
fn minutes(n: i64) -> Do {
    Do::Change { kind: "Charge".into(), id: "monday".into(), fields: vec![("minutes".into(), json!(n))] }
}
fn next(mut watch: Watch) -> Result<(Watch, Batch)> {
    let cancel = watch.cancel_handle();
    let (tx, rx) = std::sync::mpsc::channel();
    let work = thread::spawn(move || {
        let _ = tx.send(watch.next_batch().map(|batch| (watch, batch)));
    });
    let result = rx.recv_timeout(Duration::from_secs(5));
    if result.is_err() {
        cancel.cancel()
    }
    work.join().unwrap();
    result.context("The query update did not arrive.")?
}

#[test]
fn two_processes_and_one_log() -> Result<()> {
    let expect_week = |batch: &Batch| {
        assert!(batch.initial);
        assert!(batch.changes.iter().all(|change| change.event == Event::Added));
        let mut ids = batch.changes.iter().map(|change| &*change.id).collect::<Vec<_>>();
        ids.sort();
        assert_eq!(ids, ["monday", "thursday", "tuesday", "wednesday"]);
    };
    if let Some(socket) = std::env::var_os(CHILD) {
        let mut billing = Client::connect(std::path::Path::new(&socket), "billing")?;
        let mut watch = billing.watch(find("Charge"))?;
        let batch = watch.next_batch()?;
        expect_week(&batch);
        let monday = batch.changes.iter().find(|delta| &*delta.id == "monday").unwrap().row.as_ref().unwrap();
        assert_eq!(monday.body["job"], "atlas");
        assert_eq!(monday.body["minutes"], 120);
        assert!(!serde_json::to_string(&batch)?.contains("Pier plan"));
        let mut hidden = find("Charge");
        hidden.filters.push(("note".into(), Is::Same, json!("Pier plan")));
        assert!(billing.things(&hidden, CLOCK_MS).is_err());
        billing.begin()?;
        billing.edit(minutes(135), None)?;
        assert_eq!(billing.commit(1, CLOCK_MS)?, May::Yes);
        let (_, update) = next(watch)?;
        assert!(!update.initial && update.changes.len() == 1);
        assert_eq!(update.changes[0].row.as_ref().unwrap().body["minutes"], 135);
        return Ok(());
    }
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    assert!(Store::open(dir.path()).is_err());
    for package in embedded()?.into_iter().filter(|p| matches!(p.manifest.id.as_str(), "hours" | "billing")) {
        let source = package.effective(&[])?;
        let parts = Parts { title: package.manifest.name, code: source.source, checks: source.checks, spec: source.spec, ..Default::default() };
        let ready = db.bind(&package.manifest.id, parts, CLOCK_MS)?;
        for need in &ready.program.needs {
            db.grant(&ready, &need.access, Long::Always, CLOCK_MS)?;
        }
    }
    seed(&db, Profile::Atlas)?;
    let socket = dir.path().join("data");
    let service = Service::start(&db, &socket)?;
    let mut hours = Client::connect(&socket, "hours")?;
    let mut watch = hours.watch(find("Entry"))?;
    let copy = db.preview()?;
    let ready = db.bound("billing")?;
    copy.agree([(ready.app, "change Charge".into())]);
    let mut preview = Door::new(&copy, ready);
    preview.begin();
    preview.edit(minutes(45), None).map_err(anyhow::Error::msg)?;
    assert_eq!(preview.commit(1, CLOCK_MS)?, May::Yes);
    let start = db.get("Entry", "monday")?.unwrap()["start"].as_i64().unwrap();
    assert_eq!(copy.get("Entry", "monday")?.unwrap()["end"], start + 45 * 60_000);
    assert_eq!(db.get("Entry", "monday")?.unwrap()["end"], start + 120 * 60_000);
    let child = Command::new(std::env::current_exe()?).args(["--exact", "two_processes_and_one_log"]).env(CHILD, &socket).output()?;
    assert!(child.status.success(), "{} {}", String::from_utf8_lossy(&child.stdout), String::from_utf8_lossy(&child.stderr));
    // The change committed after the query opened and before its first batch was read.
    let initial = watch.next_batch()?;
    expect_week(&initial);
    let monday = initial.changes.iter().find(|row| &*row.id == "monday").unwrap().row.as_ref().unwrap();
    assert_eq!(monday.body["end"], start + 120 * 60_000);
    let (watch, batch) = next(watch)?;
    assert!(!batch.initial && batch.sequence > initial.sequence);
    assert_eq!(batch.changes.len(), 1);
    let change = &batch.changes[0];
    assert_eq!(change.event, Event::Updated);
    assert_eq!(&*change.id, "monday");
    assert_eq!(change.row.as_ref().unwrap().body["end"], start + 135 * 60_000);
    assert_eq!(copy.get("Entry", "monday")?.unwrap()["end"], start + 45 * 60_000);
    assert_eq!(hours.count(&find("Entry"))?, 4);
    service.shutdown();
    assert!(hours.begin().is_err());
    let _new = Service::start(&db, &socket)?;
    hours.reconnect()?;
    hours.begin()?;
    hours.edit(Do::Change { kind: "Entry".into(), id: "monday".into(), fields: vec![("note".into(), json!("newer note"))] }, None)?;
    assert_eq!(hours.commit(2, CLOCK_MS + 1)?, May::Yes);
    db.apply_inverse(&db.plan_inverse(batch.sequence)?, CLOCK_MS + 2)?;
    let mut recovered = watch;
    recovered.reconnect()?;
    let (_, later) = next(recovered)?;
    assert!(!later.initial);
    assert_eq!(later.changes.len(), 2);
    assert!(later.changes[0].revision < later.changes[1].revision);
    let monday = later.changes[1].row.as_ref().unwrap();
    assert_eq!(monday.body["end"], start + 120 * 60_000);
    assert_eq!(monday.body["note"], "newer note");
    assert_eq!(hours.count(&find("Entry"))?, 4);
    Ok(())
}

#[test]
fn a_billing_watch_reports_the_new_revision_for_a_ten_second_change() -> Result<()> {
    use otalk_data::{Mutation, Outcome, Provider};
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let db = Store::open(dir.path())?;
    setup(&db)?;
    let socket = dir.path().join("data");
    let _server = Service::start(&db, &socket)?;
    let mut app = Client::connect(&socket, "billing")?;
    let mut watch = app.watch(find("Charge"))?;
    let first = watch.next_batch()?;
    let monday = first.changes.iter().find(|row| &*row.id == "monday").unwrap();

    // Both end times change. Only Tuesday's billable minutes change.
    let changes = [("monday", 7_210_000), ("tuesday", 4_560_000)].map(|(id, end)| Edit::Change { kind: "Event".into(), id: id.into(), fields: [("end".into(), json!(end))].into_iter().collect() });
    db.edit(&changes, &Who::default())?;
    let (_, batch) = next(watch)?;
    let update = batch.changes.iter().find(|row| row.id == monday.id).context("Billing missed Monday’s new revision.")?;
    assert_eq!(update.event, Event::Updated);
    assert_eq!(update.row.as_ref().unwrap().body, monday.row.as_ref().unwrap().body);
    let edits = [Mutation { expected: update.revision, change: minutes(135), reason: None }];
    assert!(matches!(app.apply(&otalk_store::Request::new("person"), &edits)?, Outcome::Accepted(_)));
    assert_eq!(db.get("Event", "monday")?.unwrap()["end"], 135 * 60_000);
    Ok(())
}

#[test]
fn expiry_scope_revocation_and_cancel() -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    setup(&db)?;
    let socket = dir.path().join("data");
    let _server = Service::start(&db, &socket)?;
    let ready = db.bound("billing")?;
    let mut app = Client::connect(&socket, "billing")?;
    let read = Access::Read("Charge".into());
    let change = Access::Change("Charge".into());
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as i64;
    db.grant(&ready, &read, Long::Quarter, now - 1_000_000)?;
    assert!(app.things(&find("Charge"), now - 999_999)?.is_empty());
    db.grant(&ready, &read, Long::Once, now)?;
    let mut passive = app.watch_all()?;
    assert!(passive.next_batch()?.changes.is_empty());
    drop(passive);
    assert!(app.observed(&find("Charge"))?.is_empty());
    assert_eq!(app.may(&read)?, May::Yes);
    assert_eq!(app.dispatch(&read)?, May::Yes);
    assert_eq!(app.dispatch(&read)?, May::Ask);
    db.grant(&ready, &read, Long::Always, now)?;
    app.set_scope(&Scope { layer: "personal".into(), caller: String::new() })?;
    assert!(app.things(&find("Charge"), 0)?.is_empty());
    assert!(app.observed(&find("Charge"))?.is_empty());
    let values = [("draft".into(), json!("layer"), "Text".into())];
    assert!(app.keep(&values, 1, now).is_err());
    assert!(app.kept("draft").is_err());
    app.begin()?;
    assert!(app.commit_with_keep(1, now, &values).is_err());
    app.set_scope(&Scope::default())?;
    app.begin()?;
    app.edit(minutes(140), None)?;
    assert_eq!(app.observed(&find("Charge"))?[0].body["minutes"], 120);
    db.revoke(&ready, &change)?;
    let kept = [("draft".into(), json!("unsaved"), "Text".into())];
    assert_eq!(app.commit_with_keep(7, 0, &kept)?, May::No);
    assert!(app.kept("draft")?.is_none());
    assert_eq!(db.get("Event", "monday")?.unwrap()["end"], 7_200_000);
    let mut watch = app.watch(find("Charge"))?;
    assert_eq!(watch.next_batch()?.changes.len(), 4);
    db.revoke(&ready, &read)?;
    let (mut watch, cleared) = next(watch)?;
    assert!(cleared.initial && cleared.changes.is_empty());
    let cancel = watch.cancel_handle();
    let worker = thread::spawn(move || watch.next_batch());
    cancel.cancel();
    assert!(worker.join().unwrap().is_err());
    Ok(())
}

#[test]
fn private_values_need_continuous_access_to_the_original_fields() -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    setup(&db)?;
    let socket = dir.path().join("data");
    let _server = Service::start(&db, &socket)?;
    let ready = db.bound("hours")?;
    let read = Access::Read("Event".into());
    let mut app = Client::connect(&socket, "hours")?;
    let saved = [("draft".into(), json!("Copied from the note"), "Text".into())];
    let changed = [("draft".into(), json!(""), "Text".into())];
    app.keep(&saved, 1, 0)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as i64;
    db.grant(&ready, &read, Long::Quarter, now - 900_000)?;
    assert!(app.kept("draft")?.is_none());
    assert!(app.keep(&changed, 2, 0).is_err());
    app.begin()?;
    app.edit(Do::Change { kind: "Event".into(), id: "monday".into(), fields: vec![("title".into(), json!("overwritten"))] }, None)?;
    assert_eq!(app.commit_with_keep(3, 0, &changed)?, May::No);
    assert_eq!(db.get("Event", "monday")?.unwrap()["title"], "owner only");
    db.grant_read(&ready, "Event", &Scope::default(), Long::Always, now, &["start"])?;
    assert!(app.kept("draft")?.is_none());
    assert!(!app.may_read_all_fields("Event")?);
    db.grant(&ready, &read, Long::Once, now)?;
    assert!(app.kept("draft")?.is_none());
    assert!(app.keep(&changed, 4, 0).is_err());
    assert_eq!(app.may_observe(&read)?, May::No);
    assert_eq!(app.may(&read)?, May::Yes);
    assert_eq!(app.things(&find("Event"), 0)?.len(), 4);
    assert_eq!(app.receipt(&read)?, May::Yes);
    assert_eq!(app.dispatch(&read)?, May::Ask);
    db.grant(&ready, &read, Long::Hour, now)?;
    assert!(app.may_read_all_fields("Event")?);
    assert_eq!(app.kept("draft")?.unwrap().0, saved[0].1);
    db.revoke(&ready, &read)?;
    assert_eq!(app.receipt(&read)?, May::No);
    assert!(app.kept("draft")?.is_none());
    Ok(())
}

#[test]
fn two_billing_windows_cannot_replace_a_newer_invoice() -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    setup(&db)?;
    let socket = dir.path().join("data");
    let _server = Service::start(&db, &socket)?;
    let mut first = Client::connect(&socket, "billing")?;
    let mut other = Client::connect(&socket, "billing")?;
    let invoices = |items| ("invoices".into(), items, "List<Text>".into());
    let monday = [invoices(json!(["monday"]))];
    let wednesday = [invoices(json!(["wednesday"]))];
    assert!(first.kept("invoices")?.is_none());
    assert!(other.kept("invoices")?.is_none());
    first.begin()?;
    assert_eq!(first.commit_with_keep(1, 0, &monday)?, May::Yes);
    other.begin()?;
    other.edit(minutes(150), None)?;
    let err = other.commit_with_keep(1, 0, &wednesday).unwrap_err();
    assert!(err.to_string().contains("another window"));
    assert_eq!(db.get("Event", "monday")?.unwrap()["end"], 120 * 60_000);
    assert!(other.keep(&wednesday, 2, 0).is_err());
    assert_eq!(first.kept("invoices")?.unwrap().0, monday[0].1);
    let kind = otalk_store::keeps(db.bound("billing")?.app);
    let generation = db.revision(&kind, "invoices")?;
    other.keep(&monday, 3, 0)?;
    assert_eq!(generation, db.revision(&kind, "invoices")?);
    let both = [invoices(json!(["monday", "wednesday"]))];
    other.keep(&both, 4, 0)?;
    assert!(first.keep(&monday, 5, 0).is_err());
    let mut reopened = Client::connect(&socket, "billing")?;
    assert!(reopened.keep(&monday, 6, 0).is_err());
    assert_eq!(reopened.kept("invoices")?.unwrap().0, both[0].1);
    reopened.keep(&monday, 7, 0)?;
    reopened.keep(&both, 8, 0)?;
    assert_eq!(first.kept("invoices")?.unwrap().0, both[0].1);
    Ok(())
}

#[test]
fn saved_fields_follow_their_source_across_declaration_and_alias_changes() -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    let socket = dir.path().join("data");
    let _owner = Service::start(&db, &socket)?;
    let bind = |reads: &str, rows: &str, lens: &str| -> Result<_> {
        let code = format!(
            r#"app Hours {{
            {reads}
            keep draft = "" "Unfinished note"
            view {{
                Text(draft)
                {rows}
            }}
        }}
        {lens}"#
        );
        let ready = db.bind("hours", Parts { title: "Hours".into(), code, ..Default::default() }, 0)?;
        for need in &ready.program.needs {
            db.grant(&ready, &need.access, Long::Always, 0)?;
        }
        Ok((ready, Client::connect(&socket, "hours")?))
    };
    let (writer, mut original) = bind(r#"needs Event(title) read because "Show the event name""#, "for e in Event.all() { Text(e.title) }", "")?;
    let note = [("draft".into(), json!("Copied event title"), "Text".into())];
    original.keep(&note, 1, 0)?;
    assert_eq!(original.kept("draft")?.unwrap().0, note[0].1);
    let window = original.window_reads()?;
    assert_eq!(window[0]["source"], "Event");
    assert_eq!(window[0]["fields"], json!(["title"]));
    db.edit(&[Edit::Add { kind: otalk_store::keeps(writer.app), id: "legacy".into(), body: json!({"value":"Older title","shape":"Text"}) }], &Who::default())?;
    assert_eq!(original.strict_kept("legacy")?.unwrap().0, "Older title");
    original.allow_window(None)?;
    let (_, mut none) = bind("", "", "")?;
    assert!(none.kept("draft")?.is_none());
    assert!(none.strict_kept("draft").is_err());
    assert!(none.strict_kept("legacy").is_err());
    assert!(none.allow_window(Some(window.clone())).is_err());
    assert!(none.allow_window(None).is_err());
    assert!(none.keep(&[("draft".into(), json!(""), "Text".into())], 2, 0).is_err());
    let (_, mut start) = bind(r#"needs Event(start) read because "Show the start time""#, r#"for e in Event.all() { Text("{e.start}") }"#, "")?;
    assert!(start.kept("draft")?.is_none());
    assert!(start.allow_window(Some(window.clone())).is_err());
    let via = BILL.split_once("kind Charge").unwrap().1;
    let alias = |mapping: &str| bind(r#"needs Charge(job) read because "Show the event name""#, "for c in Charge.all() { Text(c.job) }", &format!("kind Charge{mapping}"));
    let (_, mut place) = alias(via)?;
    assert!(place.kept("draft")?.is_none());
    assert!(place.allow_window(Some(window.clone())).is_err());
    let (ready, mut title) = alias(&via.replace("job = place", "job = title").replace("hide title", "hide place"))?;
    assert_eq!(title.kept("draft")?.unwrap().0, note[0].1);
    assert_eq!(title.window_reads()?, window);
    title.allow_window(Some(window.clone()))?;
    let access = Access::Read("Charge".into());
    db.revoke(&ready, &access)?;
    assert!(title.kept("draft")?.is_none());
    assert!(title.strict_kept("draft").is_err());
    assert!(title.strict_kept("new")?.is_none());
    assert!(title.allow_window(Some(window.clone())).is_err());
    assert!(title.window_reads().is_err());
    db.grant(&ready, &access, Long::Always, 0)?;
    assert_eq!(title.strict_kept("draft")?.unwrap().0, note[0].1);
    title.allow_window(Some(window))?;
    let (_, mut complete) = bind(r#"needs Event read because "Show event details""#, "for e in Event.all() { Text(e.title) }", "")?;
    assert_eq!(complete.strict_kept("legacy")?.unwrap().0, "Older title");
    complete.allow_window(None)?;
    Ok(())
}

mod raw {
    use anyhow::Result;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    pub fn send(stream: &mut UnixStream, value: serde_json::Value) -> Result<()> {
        let bytes = serde_json::to_vec(&value)?;
        stream.write_all(&(bytes.len() as u32).to_be_bytes())?;
        stream.write_all(&bytes)?;
        Ok(())
    }
    pub fn receive(stream: &mut UnixStream) -> Result<serde_json::Value> {
        let mut n = [0; 4];
        stream.read_exact(&mut n)?;
        let mut bytes = vec![0; u32::from_be_bytes(n) as usize];
        stream.read_exact(&mut bytes)?;
        Ok(serde_json::from_slice(&bytes)?)
    }
}

#[test]
fn read_offers_bind_saved_values_to_their_original_layer_and_operation() -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    let socket = dir.path().join("data");
    let _owner = Service::start(&db, &socket)?;
    let provider = r#"app Hours {
        offer fn latest() -> Text "Read the latest note" { "Pier plan" }
        offer action openEntry(id: Text) "Open an entry" {}
        view { Text("Hours") }
    }"#;
    db.bind("hours", Parts { title: "Hours".into(), code: provider.into(), ..Default::default() }, 0)?;
    let source = r#"app Billing {
        needs Hours.latest because "Display the latest note"
        needs Hours.openEntry because "Open the original entry"
        keep draft = "" "Unfinished note"
        view {
            Text(draft)
            Text(Hours.latest() ?? "")
            Button("Open", press: () => Hours.openEntry("monday"))
        }
    }"#;
    let mut parts = Parts { title: "Billing".into(), code: source.into(), ..Default::default() };
    let reader = db.bind("billing", parts.clone(), 0)?;
    let read = Access::App("Hours".into(), "latest".into());
    let command = Access::App("Hours".into(), "openEntry".into());
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as i64;
    let mut app = Client::connect(&socket, "billing")?;
    let note = [("draft".into(), json!("Pier plan"), "Text".into())];
    db.grant(&reader, &read, Long::Once, now)?;
    assert!(app.keep(&note, 1, 0).is_err());
    assert!(app.window_reads().is_err());
    assert_eq!(app.may(&read)?, May::Yes);
    db.grant(&reader, &read, Long::Always, now)?;
    db.revoke(&reader, &command)?;
    app.keep(&note, 1, 0)?;
    let previous = app.window_reads()?;
    assert_eq!(previous.as_array().unwrap().len(), 1);
    assert_eq!(previous[0]["offer"], "latest");
    db.revoke(&reader, &read)?;
    assert!(app.strict_kept("draft").is_err());
    assert!(app.allow_window(Some(previous.clone())).is_err());
    db.grant(&reader, &read, Long::Hour, now)?;
    app.allow_window(Some(previous.clone()))?;
    assert_eq!(app.strict_kept("draft")?.unwrap().0, note[0].1);

    parts.extra.insert("otalk_reads".into(), json!({"":[], "weekly":[]}));
    parts.extra.insert("otalk_offer_reads".into(), json!({"":[], "weekly":[["Hours","latest"]]}));
    let reader = db.bind("billing", parts, 0)?;
    let mut layered = Client::connect(&socket, "billing")?;
    db.grant(&reader, &read, Long::Always, now)?;
    assert!(layered.window_reads().is_err());
    let scope = Scope { layer: "weekly".into(), caller: String::new() };
    db.grant_scoped(&reader, &read, &scope, Long::Always, now)?;
    assert!(layered.strict_kept("draft").is_err());
    assert!(layered.allow_window(Some(previous)).is_err());
    let layer = layered.window_reads()?;
    assert_eq!(layer[0]["layer"], "weekly");
    let copy = [("layer/weekly/draft".into(), note[0].1.clone(), "Text".into())];
    layered.keep(&copy, 1, 0)?;
    db.decide(&reader, &read, &scope, None, 0)?;
    assert!(layered.allow_window(Some(layer)).is_err());
    assert!(layered.strict_kept("layer/weekly/draft").is_err());
    db.grant_scoped(&reader, &read, &scope, Long::Always, now)?;
    assert_eq!(layered.strict_kept("layer/weekly/draft")?.unwrap().0, note[0].1);
    Ok(())
}

#[test]
fn older_peers_cannot_exchange_rows_without_delivery_checks() -> Result<()> {
    use raw::{receive, send};
    use std::os::unix::net::{UnixListener, UnixStream};

    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    setup(&db)?;
    let socket = dir.path().join("data");
    let owner = Service::start(&db, &socket)?;
    let mut old = UnixStream::connect(&socket)?;
    send(&mut old, json!({"Hello":{"app":"hours","version":1}}))?;
    assert!(receive(&mut old)?["Error"].as_str().is_some_and(|s| s.contains("protocol")));
    owner.shutdown();

    let listener = UnixListener::bind(&socket)?;
    let v1 = json!({
        "protocol":1, "provider":"local", "preview":true, "transactions":true, "notifications":true,
        "offline":true, "export":true, "undo":true
    });
    let version = db.bound("hours")?.version.clone();
    let peer = thread::spawn(move || -> Result<()> {
        let (mut old, _) = listener.accept()?;
        assert_eq!(receive(&mut old)?["Hello"]["app"], "hours");
        send(&mut old, json!({"Hello":[v1,version]}))
    });
    assert!(Client::connect(&socket, "hours").is_err());
    peer.join().unwrap()?;
    Ok(())
}

#[test]
fn revoke_or_expire_during_delivery_discards_the_decoded_value() -> Result<()> {
    use raw::{receive, send};
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    setup(&db)?;
    let socket = dir.path().join("data");
    let _owner = Service::start(&db, &socket)?;
    let mut channel = std::os::unix::net::UnixStream::connect(&socket)?;
    send(&mut channel, json!({"Hello":{"app":"hours","version":otalk_data::VERSION}}))?;
    assert!(receive(&mut channel)?["Hello"][0]["checked_delivery"] == true);
    let ready = db.bound("hours")?;
    let read = Access::Read("Event".into());
    let query = json!({"Read":find("Event")});
    send(&mut channel, query.clone())?;
    assert_eq!(receive(&mut channel)?["Records"].as_array().unwrap().len(), 4);
    db.revoke(&ready, &read)?;
    send(&mut channel, json!("Received"))?;
    assert_eq!(receive(&mut channel)?["valid"], false);
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as i64;
    db.grant(&ready, &read, Long::Quarter, now - 899_000)?;
    send(&mut channel, query)?;
    assert_eq!(receive(&mut channel)?["Records"].as_array().unwrap().len(), 4);
    thread::sleep(Duration::from_millis(1_010));
    send(&mut channel, json!("Received"))?;
    assert_eq!(receive(&mut channel)?["valid"], false);
    Ok(())
}

#[test]
fn reconnect_replaces_rows_if_the_granted_fields_changed() -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    setup(&db)?;
    let socket = dir.path().join("data");
    let owner = Service::start(&db, &socket)?;
    let mut watch = Client::connect(&socket, "billing")?.watch(find("Charge"))?;
    let first = watch.next_batch()?;
    assert!(first.changes.iter().all(|change| change.row.as_ref().unwrap().body["job"].is_string()));
    owner.shutdown();
    let ready = db.bound("billing")?;
    db.grant_read(&ready, "Charge", &Scope::default(), Long::Always, 0, &["start", "end"])?;
    let _owner = Service::start(&db, &socket)?;
    watch.reconnect()?;
    let (mut watch, restricted) = next(watch)?;
    assert!(restricted.initial && restricted.changes.len() == 4);
    assert!(restricted.changes.iter().all(|change| change.row.as_ref().unwrap().body.get("job").is_none()));
    db.grant(&ready, &Access::Read("Charge".into()), Long::Always, 0)?;
    watch.reconnect()?;
    let (_, restored) = next(watch)?;
    assert!(restored.initial && restored.changes.len() == 4);
    assert!(restored.changes.iter().all(|change| change.row.as_ref().unwrap().body["job"].is_string()));
    let new_client = Client::connect(&socket, "billing")?;
    let (_, fresh) = next(new_client.watch_since(find("Charge"), restricted.sequence)?)?;
    assert!(fresh.initial && fresh.changes.len() == 4);
    assert!(fresh.changes.iter().all(|change| change.row.as_ref().unwrap().body["job"].is_string()));
    Ok(())
}

#[test]
fn a_second_reconnect_before_delivery_cannot_reuse_an_old_versions_sequence() -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    setup(&db)?;
    let socket = dir.path().join("data");
    let owner = Service::start(&db, &socket)?;
    let mut watch = Client::connect(&socket, "hours")?.watch(find("Event"))?;
    let full = watch.next_batch()?;
    assert_eq!(full.changes[0].row.as_ref().unwrap().body["title"], "owner only");
    let code = r#"app Hours {
        needs Event(start) read because "Show the start times"
        view { for e in Event.all() { Text("{e.start}") } }
    }"#;
    let reader = db.bind("hours", Parts { title: "Hours".into(), code: code.into(), ..Default::default() }, 0)?;
    db.grant(&reader, &Access::Read("Event".into()), Long::Always, 0)?;
    watch.reconnect()?;
    // The new owner dies before its first batch reaches the window.
    owner.shutdown();
    let _new = Service::start(&db, &socket)?;
    watch.reconnect()?;
    let (_, restricted) = next(watch)?;
    assert!(restricted.initial && restricted.changes.len() == 4);
    for change in restricted.changes {
        let row = change.row.unwrap();
        assert_eq!(*row.body, json!({"start":0}));
    }
    Ok(())
}

#[test]
fn a_full_record_read_covers_an_explicit_id_and_waiting_flag() -> Result<()> {
    for implicit in ["id", "waiting"] {
        let dir = tempfile::tempdir_in("/var/tmp")?;
        let db = Store::open(dir.path())?;
        let bind = |fields: &str| -> Result<Door> {
            let code = format!(
                r#"app Hours {{
                needs Event{fields} read because "Display event titles"
                keep draft = "" "Title draft"
                view {{
                    Text(draft)
                    for e in Event.all() {{ Text(e.title) }}
                }}
            }}"#
            );
            let ready = db.bind("hours", Parts { title: "Hours".into(), code, ..Default::default() }, 0)?;
            db.grant(&ready, &Access::Read("Event".into()), Long::Always, 0)?;
            Ok(Door::new(&db, ready))
        };
        let mut narrow = bind(&format!("({implicit}, title)"))?;
        let previous = narrow.window_reads()?;
        narrow.keep(&[("draft".into(), json!("Monday"), "Text".into())], 1, 0)?;
        let mut full = bind("")?;
        full.allow_window(Some(previous))?;
        assert_eq!(full.strict_kept("draft")?.unwrap().0, "Monday");
    }
    Ok(())
}

#[test]
fn a_legacy_layer_slot_checks_only_versions_that_could_have_written_it() -> Result<()> {
    for known_layers in [true, false] {
        let dir = tempfile::tempdir_in("/var/tmp")?;
        let db = Store::open(dir.path())?;
        let mut older = Parts { title: "Hours".into(), code: r#"app Hours { view { Text("Dates") } }"#.into(), ..Default::default() };
        if known_layers {
            older.extra.insert("otalk_layers".into(), json!({"dates":"v1"}));
            older.extra.insert("otalk_reads".into(), json!({"":[],"dates":[]}));
        }
        db.bind("hours", older, 0)?;
        let mut parts = Parts { title: "Hours".into(), code: LOG.into(), ..Default::default() };
        parts.extra.insert("otalk_layers".into(), json!({"weekly":"v2"}));
        parts.extra.insert("otalk_reads".into(), json!({"":[],"weekly":["Event"]}));
        let ready = db.bind("hours", parts, 0)?;
        let scope = Scope { layer: "weekly".into(), caller: String::new() };
        let name = "layer/weekly/note";
        db.edit(&[Edit::Add { kind: otalk_store::keeps(ready.app), id: name.into(), body: json!({"value":"Weekly note","shape":"Text"}) }], &Who::default())?;
        let mut app = Door::new(&db, ready.clone());
        assert!(app.strict_kept(name).is_err());
        db.grant_scoped(&ready, &Access::Read("Event".into()), &scope, Long::Always, 0)?;
        let update = [(name.into(), json!("Edited"), "Text".into())];
        if known_layers {
            assert_eq!(app.strict_kept(name)?.unwrap().0, "Weekly note");
            app.keep(&update, 1, 0)?;
            assert_eq!(app.strict_kept(name)?.unwrap().0, "Edited");
        } else {
            assert!(app.strict_kept(name).is_err());
            assert!(app.keep(&update, 1, 0).is_err());
        }
    }
    Ok(())
}

#[test]
fn a_window_follows_only_the_active_layers_without_receiving_rows() -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    let mut parts = Parts { title: "Hours".into(), code: LOG.into(), ..Default::default() };
    parts.extra.insert("otalk_reads".into(), json!({"":[], "weekly":["Event"]}));
    let ready = db.bind("hours", parts, 0)?;
    let scope = Scope { layer: "weekly".into(), caller: String::new() };
    let access = Access::Read("Event".into());
    let socket = dir.path().join("data");
    let _owner = Service::start(&db, &socket)?;
    let mut app = Client::connect(&socket, "hours")?;
    let mut window = app.watch_window()?;
    let first = window.next_batch()?;
    assert!(first.initial && first.sequence == 0 && first.changes.is_empty());
    let add = |id: &str| db.edit(&[Edit::Add { kind: "Event".into(), id: id.into(), body: json!({"title":"Owner note","place":"Atlas","start":0,"end":60_000}) }], &Who::default());
    let quiet = |watch: Watch, id: &str| -> Result<_> {
        let cancel = watch.cancel_handle();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            let mut watch = watch;
            let _ = tx.send(watch.next_batch());
            watch
        });
        add(id)?;
        if !matches!(rx.recv_timeout(Duration::from_millis(120)), Err(std::sync::mpsc::RecvTimeoutError::Timeout)) {
            cancel.cancel();
            anyhow::bail!("A protected record woke a window with no active grant.");
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as i64;
        db.grant_scoped(&ready, &access, &scope, Long::Quarter, now - 899_000)?;
        let renewed = rx.recv_timeout(Duration::from_secs(5))??;
        assert!(renewed.initial && renewed.changes.is_empty());
        Ok(worker.join().unwrap())
    };
    let window = quiet(window, "before")?;
    assert!(!app.may_read_all_fields("Event")?);
    let reads = app.window_reads()?;
    assert_eq!(reads[0]["layer"], "weekly");
    app.allow_window(Some(reads.clone()))?;
    app.set_scope(&scope)?;
    assert!(app.may_read_all_fields("Event")?);
    assert!(app.watch_window().is_err());
    app.set_scope(&Scope::default())?;
    let value = [("layer/weekly/selection".into(), json!("before"), "Text".into())];
    app.keep(&value, 1, 0)?;
    assert!(app.keep(&[("layer/removed/selection".into(), json!("before"), "Text".into())], 1, 0).is_err());
    add("active")?;
    let (window, signal) = next(window)?;
    assert!(!signal.initial && signal.changes.is_empty() && signal.sequence == 0);
    let (window, expired) = next(window)?;
    assert!(expired.initial && expired.changes.is_empty());
    assert!(app.kept("layer/weekly/selection")?.is_none());
    assert!(app.allow_window(Some(reads.clone())).is_err());
    let window = quiet(window, "expired")?;
    app.allow_window(Some(reads))?;
    assert_eq!(app.kept("layer/weekly/selection")?.unwrap().0, "before");
    db.decide(&ready, &access, &scope, None, 0)?;
    let (window, denied) = next(window)?;
    assert!(denied.initial && denied.changes.is_empty());
    assert!(app.kept("layer/weekly/selection")?.is_none());
    drop(quiet(window, "denied")?);
    Ok(())
}

#[test]
fn field_grants_cover_aliases_sorting_and_continuations() -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    setup(&db)?;
    let socket = dir.path().join("data");
    let _server = Service::start(&db, &socket)?;
    let mut app = Client::connect(&socket, "billing")?;
    let billing = db.bound("billing")?;
    db.grant_read(&billing, "Charge", &Scope::default(), Long::Always, 0, &["start", "end"])?;
    let rows = app.things(&find("Charge"), 0)?;
    assert!(rows.iter().all(|r| r.body.get("job").is_none() && r.body["minutes"].is_number()));
    let mut hidden = find("Charge");
    hidden.filters.push(("job".into(), Is::Same, json!("Atlas")));
    assert!(app.things(&hidden, 0).is_err());
    assert!(app.watch(hidden).is_err());
    let schema = otalk_data::Provider::describe(&mut app, "Charge")?;
    assert!(!schema.fields.iter().any(|f| f.name == "job"));
    let mut query = otalk_store::Query::from(find("Charge"));
    query.sort = Some("job".into());
    assert!(app.page(&query).is_err());
    query.sort = Some("minutes".into());
    query.fields = vec!["minutes".into()];
    query.limit = 2;
    let page = app.page(&query)?;
    assert_eq!(*page.rows[0].body, json!({"minutes":75}));
    assert_eq!(*page.rows[1].body, json!({"minutes":90}));
    query.cursor = page.next;
    let next = app.page(&query)?;
    assert!(next.next.is_none());
    app.begin()?;
    app.edit(minutes(150), None)?;
    app.commit(8, 0)?;
    assert!(app.page(&query).is_err());
    let mut hours = Client::connect(&socket, "hours")?;
    let mut direct = otalk_store::Query::from(find("Event"));
    direct.fields = vec!["place".into()];
    direct.sort = Some("end".into());
    direct.limit = 2;
    let page = hours.page(&direct)?;
    assert_eq!(*page.rows[0].body, json!({"place":"Ferry"}));
    assert_eq!(page.rows[1].id.as_ref(), "wednesday");
    Ok(())
}

#[test]
fn validation_changes_only_a_copy_and_reports_the_current_revision() -> Result<()> {
    use otalk_data::{Mutation, Outcome, Provider};
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    setup(&db)?;
    let socket = dir.path().join("data");
    let _server = Service::start(&db, &socket)?;
    let mut app = Client::connect(&socket, "billing")?;
    let schema = app.describe("Charge")?;
    assert_eq!(schema.collection, "Event");
    let mapping = schema.mapping.as_ref().unwrap();
    assert_eq!(mapping.id, "billing/Charge");
    assert_ne!(mapping.source_schema, mapping.target_schema);
    assert_eq!(mapping.source_schema.len(), 64);
    let minutes_column = schema.fields.iter().find(|f| f.name == "minutes").unwrap();
    assert_eq!(minutes_column.writes[0].as_ref(), "end");
    let before = db.revision("Event", "monday")?;
    let request = otalk_store::Request::new("agent");
    let writes = [Mutation { expected: before, change: minutes(135), reason: None }];
    assert!(matches!(app.validate(&request, &writes)?, Outcome::Accepted(_)));
    assert_eq!(db.revision("Event", "monday")?, before);
    let first = app.apply(&request, &writes)?;
    assert!(matches!(first, Outcome::Accepted(_)));
    let after = db.revision("Event", "monday")?;
    assert_eq!(first, app.apply(&request, &writes)?);
    assert_eq!(after, db.revision("Event", "monday")?);
    let changed = [Mutation { expected: before, change: minutes(200), reason: None }];
    assert!(app.apply(&request, &changed).is_err());
    assert_eq!(after, db.revision("Event", "monday")?);
    let stale = app.apply(&otalk_store::Request::new("person"), &writes)?;
    assert!(matches!(stale, Outcome::Conflict(c) if c.current>before && c.expected==before));
    Ok(())
}

#[test]
fn two_billing_edits_report_the_conflicting_charge_revision() -> Result<()> {
    use otalk_data::{Mutation, Outcome, Provider, Stale};
    use otalk_store::Request;
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let db = Store::open(dir.path())?;
    setup(&db)?;
    let socket = dir.path().join("data");
    let _server = Service::start(&db, &socket)?;
    let mut left = Client::connect(&socket, "billing")?;
    let mut right = Client::connect(&socket, "billing")?;
    let expected = db.revision("Event", "monday")?;
    let start = std::sync::Barrier::new(2);
    let save = |client: &mut Client, value| {
        let edits = [Mutation { expected, change: minutes(value), reason: None }];
        let request = Request::new("person");
        start.wait();
        client.apply(&request, &edits)
    };
    let (a, b) = thread::scope(|group| {
        let a = group.spawn(|| save(&mut left, 135));
        let b = save(&mut right, 150);
        (a.join().unwrap(), b)
    });
    let (saved, conflict) = match (a?, b?) {
        (Outcome::Accepted(_), Outcome::Conflict(c)) => (135, c),
        (Outcome::Conflict(c), Outcome::Accepted(_)) => (150, c),
        pair => anyhow::bail!("Expected one saved correction and one conflict, got {pair:?}"),
    };
    let current = db.revision("Event", "monday")?;
    assert_eq!(conflict, Stale { kind: "Charge".into(), id: "monday".into(), expected, current });
    assert_eq!(db.get("Event", "monday")?.unwrap()["end"], saved * 60_000);

    // An app update can block a save even when the revision still matches.
    let publishing = std::fs::File::open(dir.path())?;
    publishing.try_lock()?;
    let edits = [Mutation { expected: current, change: minutes(165), reason: None }];
    assert!(left.apply(&Request::new("person"), &edits).is_err());
    assert_eq!(db.revision("Event", "monday")?, current);
    Ok(())
}

#[test]
fn a_weekly_watch_resets_after_a_clock_change_and_expires_without_a_write() -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    setup(&db)?;
    let socket = dir.path().join("data");
    let _server = Service::start(&db, &socket)?;
    let app = Client::connect(&socket, "hours")?;
    let mut weekly = app.watch_week(find("Event"), 1)?;
    assert!(weekly.next_batch()?.initial);
    db.clock_changed();
    let (weekly, reset) = next(weekly)?;
    assert!(reset.initial);
    drop(weekly);
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as i64;
    let ready = db.bound("hours")?;
    db.grant(&ready, &Access::Read("Event".into()), Long::Quarter, now - 899_000)?;
    let mut timed = app.watch(find("Event"))?;
    assert_eq!(timed.next_batch()?.changes.len(), 4);
    let (_, expired) = next(timed)?;
    assert!(expired.initial && expired.changes.is_empty());
    Ok(())
}

fn stale_after_partial_query(layered: bool, count_only: bool) -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    setup(&db)?;
    let socket = dir.path().join("data");
    let _server = Service::start(&db, &socket)?;
    let (app, kind) = if layered { ("billing", "Charge") } else { ("hours", "Event") };
    let mut client = Client::connect(&socket, app)?;
    let mut old = find(kind);
    old.id = Some("thursday".into());
    assert_eq!(client.things(&old, 0)?.len(), 1);
    db.edit(&[Edit::Change { kind: "Event".into(), id: "thursday".into(), fields: [("end".into(), json!(9_000_000))].into_iter().collect() }], &Who::default())?;
    if count_only {
        assert_eq!(client.count(&find(kind))?, 4);
    } else {
        let mut query = otalk_store::Query::from(find(kind));
        query.sort = Some("id".into());
        query.limit = 1;
        let page = client.page(&query)?;
        assert_eq!(page.rows.len(), 1);
        assert_eq!(page.rows[0].id.as_ref(), "monday");
        assert!(page.next.is_some());
    }
    let field = if layered { ("minutes".into(), json!(160)) } else { ("end".into(), json!(9_600_000)) };
    client.begin()?;
    client.edit(Do::Change { kind: kind.into(), id: "thursday".into(), fields: vec![field] }, None)?;
    assert!(client.commit(1, 0).is_err(), "A hidden row was treated as read.");
    assert_eq!(db.get("Event", "thursday")?.unwrap()["end"], 9_000_000);
    Ok(())
}
#[test]
fn a_direct_page_does_not_observe_the_lookahead() -> Result<()> {
    stale_after_partial_query(false, false)
}
#[test]
fn a_mapped_page_does_not_observe_omitted_rows() -> Result<()> {
    stale_after_partial_query(true, false)
}
#[test]
fn a_count_does_not_observe_the_underlying_rows() -> Result<()> {
    stale_after_partial_query(true, true)
}

#[test]
fn a_consumed_once_grant_can_recover_a_receipt_but_cannot_add_again() -> Result<()> {
    use otalk_data::{Mutation, Outcome, Provider};
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let db = Store::open(dir.path())?;
    let code = r#"app Reminders {
        needs Task add because "Save new reminders in the task list."
        view { Button("Save",press:()=>{add Task(text:"Review")}) }
    }"#;
    let ready = db.bind("reminders", Parts { title: "Reminders".into(), code: code.into(), ..Default::default() }, 0)?;
    let add = Access::Add("Task".into());
    db.grant(&ready, &add, Long::Once, SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as i64)?;
    let socket = dir.path().join("data");
    let _owner = Service::start(&db, &socket)?;
    let mut client = Client::connect(&socket, "reminders")?;
    let request = otalk_store::Request::new("person");
    let edits = [Mutation { expected: 0, reason: None, change: Do::Add { kind: "Task".into(), body: json!({"text":"Review"}) } }];
    let first = client.apply(&request, &edits)?;
    assert!(matches!(first, Outcome::Accepted(_)));
    client.reconnect()?;
    assert_eq!(client.may(&add)?, May::Ask);
    assert_eq!(first, client.apply(&request, &edits)?);
    assert!(client.apply(&otalk_store::Request::new("person"), &edits).is_err());
    client.set_scope(&Scope { caller: "unrelated".into(), layer: String::new() })?;
    assert!(client.apply(&request, &edits).is_err());
    client.set_scope(&Scope::default())?;
    db.revoke(&ready, &add)?;
    assert!(client.apply(&request, &edits).is_err());
    assert_eq!(db.how_many("Task")?, 1);
    Ok(())
}
