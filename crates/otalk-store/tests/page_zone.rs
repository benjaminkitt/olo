use anyhow::Result;
use jiff::tz::TimeZone;
use otalk_store::{Door, Edit, Find, Long, Parts, Query, Store, Who};
use serde_json::json;

const DAY: i64 = 86_400_000;

fn calendar(duration: Long) -> Result<(tempfile::TempDir, Store, Door)> {
    let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let db = Store::open(dir.path())?;
    db.set_zone(TimeZone::UTC);
    let code = r#"app Calendar {
        needs Event read because "List the recurring series"
        needs Meeting read because "Show the latest meetings"
        needs Slot read because "Show start times on the local clock"
        view {
            for e in Event.all() { Text(e.title) }
            for m in Meeting.all() { Text(m.title) }
            for s in Slot.all() { Text(s.title) }
        }
    }
    kind Meeting { title: Text, begins: Time }
    lens Meeting from Event {
        title = title
        begins = start
        repeat shown one by one
    }
    kind Stamp { title: Text, start: Time }
    kind Slot { title: Text, date: Date, clock: Int }
    lens Slot from Stamp {
        title = title
        date = day(start)
        clock = minute(start)
    }"#;
    let ready = db.bind("calendar", Parts { title: "Calendar".into(), code: code.into(), ..Default::default() }, 0)?;
    for n in &ready.program.needs {
        db.grant(&ready, &n.access, duration, 0)?;
    }
    let edits = [
        Edit::Add { kind: "Event".into(), id: "series".into(), body: json!({"title":"Daily","start":0,"end":3_600_000,"repeat":{"every":"day"}}) },
        Edit::Add { kind: "Event".into(), id: "past".into(), body: json!({"title":"Past","start":-DAY,"end":-DAY+3_600_000}) },
        Edit::Add { kind: "Stamp".into(), id: "early".into(), body: json!({"title":"Early","start":0}) },
        Edit::Add { kind: "Stamp".into(), id: "late".into(), body: json!({"title":"Late","start":12*3_600_000}) },
    ];
    db.edit(&edits, &Who::default())?;
    let app = Door::new(&db, ready);
    Ok((dir, db, app))
}

fn first(kind: &str) -> Query {
    Query { limit: 1, ..Query::from(Find { kind: kind.into(), ..Default::default() }) }
}

#[test]
fn the_first_page_sets_the_end_of_a_rolling_year() -> Result<()> {
    let (_dir, db, mut app) = calendar(Long::Always)?;
    let mut q = Query { sort: Some("begins".into()), descending: true, ..first("Meeting") };
    let page = app.page(&q, 0)?;
    assert_eq!(page.rows[0].body["begins"], 365 * DAY);
    // Older clients return only these three cursor fields.
    let cursor = serde_json::to_value(page.next)?;
    q.cursor = Some(serde_json::from_value(json!({
        "sequence":cursor["sequence"],"offset":cursor["offset"],"query":cursor["query"]
    }))?);
    let mut next = q.clone();
    let mut peer = Door::new(&db, app.ready.clone());
    let second = peer.page(&next, DAY)?;
    assert_eq!(second.rows[0].body["begins"], 364 * DAY);
    next.cursor = second.next;
    assert_eq!(app.page(&next, 2 * DAY)?.rows[0].body["begins"], 363 * DAY);
    q.cursor = None;
    assert_eq!(app.page(&q, DAY)?.rows[0].body["begins"], 366 * DAY);
    Ok(())
}

#[test]
fn an_older_calendar_page_does_not_extend_read_access() -> Result<()> {
    let (_dir, _db, mut app) = calendar(Long::Hour)?;
    let mut q = first("Meeting");
    q.cursor = app.page(&q, 0)?.next;
    assert!(q.cursor.is_some());
    assert!(app.page(&q, DAY).is_err());
    Ok(())
}

#[test]
fn a_zone_change_invalidates_only_pages_that_use_local_time() -> Result<()> {
    let (_dir, db, mut app) = calendar(Long::Always)?;
    let mut range = first("Event");
    range.find.between = Some((0, 2 * DAY));
    let mut slots = Query { sort: Some("clock".into()), ..first("Slot") };
    let mut raw = first("Event");
    let page = app.page(&range, 0)?;
    assert_eq!(&*page.rows[0].id, "series@1970-01-01");
    range.cursor = page.next;
    let page = app.page(&slots, 0)?;
    assert_eq!(&*page.rows[0].id, "early");
    slots.cursor = page.next;
    raw.cursor = app.page(&raw, 0)?.next;
    db.set_zone(TimeZone::UTC);
    db.clock_changed();
    assert_eq!(&*app.page(&range, DAY)?.rows[0].id, "series@1970-01-02");
    assert_eq!(&*app.page(&slots, DAY)?.rows[0].id, "late");
    db.set_zone(TimeZone::get("America/Los_Angeles")?);
    assert_eq!(&*app.page(&raw, DAY)?.rows[0].id, "past");
    assert!(app.page(&range, DAY).is_err());
    assert!(app.page(&slots, DAY).is_err());
    range.cursor = None;
    slots.cursor = None;
    assert_eq!(&*app.page(&range, DAY)?.rows[0].id, "series@1969-12-31");
    assert_eq!(&*app.page(&slots, DAY)?.rows[0].id, "late");
    Ok(())
}
