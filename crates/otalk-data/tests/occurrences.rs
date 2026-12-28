use anyhow::Result;
use otalk_data::{Client, Event, Service};
use otalk_examples::CLOCK_MS;
use otalk_store::{Do, Edit, Find, Is, Long, May, Parts, Store, Who, repeat};
use serde_json::json;
use std::time::Duration;

#[test]
fn moving_one_weekly_event_preserves_the_same_results_on_refresh() -> Result<()> {
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let db = Store::open(dir.path())?;
    let code = r#"app Hours {
        needs Event read, change because "Read the log and update notes"
        needs Meeting read because "Show each meeting on the schedule"
        view {
            for e in Event.all() { Button(e.title, press: () => { change e { title = "edited" } }) }
            for m in Meeting.all() { Text(m.title) }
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
    let _owner = Service::start(&db, &socket)?;
    let mut client = Client::connect(&socket, "hours")?;
    let day = 86_400_000;
    let hour = 3_600_000;
    let earlier = CLOCK_MS - 2 * day;
    let body = json!({"title":"Weekly", "start":CLOCK_MS, "end":CLOCK_MS+hour, "repeat":{"every":"week","interval":1}});
    db.edit(&[Edit::Add { kind: "Event".into(), id: "meeting".into(), body }], &Who::default())?;
    let first = format!("meeting@{}", repeat::local(CLOCK_MS, &db.zone()).0);
    let range = Find { kind: "Event".into(), between: Some((earlier, earlier + hour)), ..Default::default() };
    let mut watch = client.watch(range.clone())?;
    assert!(watch.next_batch()?.changes.is_empty());

    // Move the first meeting before the series starts. Later meetings keep their original title.
    let fields = vec![("start".into(), json!(earlier)), ("end".into(), json!(earlier + hour)), ("title".into(), json!("Kickoff"))];
    client.begin()?;
    client.edit(Do::Change { kind: "Event".into(), id: first.as_str().into(), fields }, None)?;
    assert_eq!(client.commit(1, CLOCK_MS)?, May::Yes);
    let cancel = watch.cancel_handle();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let _ = tx.send(watch.next_batch());
    });
    let result = rx.recv_timeout(Duration::from_secs(5));
    cancel.cancel();
    worker.join().unwrap();
    let update = result??;
    assert_eq!(update.changes.len(), 1);
    assert_eq!(update.changes[0].event, Event::Added);
    let moved = update.changes[0].row.as_ref().unwrap();
    assert_eq!(moved.id.as_ref(), first);
    assert_eq!(moved.body["title"], "Kickoff");
    assert_eq!(client.things(&range, CLOCK_MS)?, std::slice::from_ref(moved));
    assert_eq!(client.observed(&range)?, std::slice::from_ref(moved));
    assert_eq!(client.count(&range)?, 1);

    let both = Find { between: Some((earlier, CLOCK_MS + 8 * day)), ..range };
    let rows = client.things(&both, CLOCK_MS)?;
    assert_eq!(rows.len(), 2);
    let later = &rows[1];
    assert_eq!(later.body["title"], "Weekly");
    for (key, value, expected) in [("title", json!("Kickoff"), moved), ("id", json!(later.id), later), ("start", later.body["start"].clone(), later), ("end", later.body["end"].clone(), later)] {
        let filtered = Find { filters: vec![(key.into(), Is::Same, value)], ..both.clone() };
        assert_eq!(client.things(&filtered, CLOCK_MS)?, std::slice::from_ref(expected), "{key}");
    }
    let wrong_day = Find { id: Some(later.id.to_string()), between: Some((CLOCK_MS, CLOCK_MS + hour)), ..both };
    assert!(client.things(&wrong_day, CLOCK_MS)?.is_empty());

    let by_time = Find { kind: "Meeting".into(), filters: vec![("begins".into(), Is::Same, json!(earlier))], ..Default::default() };
    let meetings = client.things(&by_time, CLOCK_MS)?;
    assert_eq!(meetings.len(), 1);
    assert_eq!(meetings[0].id, moved.id);
    Ok(())
}
