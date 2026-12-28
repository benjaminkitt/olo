//! Compare the app's records with a direct calculation on a disposable
//! provider. The provider keeps notes and attachments the app cannot see.

use std::sync::Arc;

use anyhow::Result;
use jiff::{Timestamp, tz::TimeZone};
use otalk_lang::{Inputs, compile};
use otalk_store::{
    Change, Do, Door, Edit, Find, Is, Long, May, Parts, Query, Ready, Scope, Store, To, Who,
    lens::{Dice, Glass},
};
use serde_json::{Value, json};

const MINUTE: i64 = 60_000;
const NOW: i64 = 1_798_142_400_000;
const BILLING: &str = r#"app Billing {
    needs Charge read, change because "Review and adjust work before sending invoices"
    view {
        for c in Charge.all() {
            Button(c.job, press: () => { change c { minutes += 1 } })
        }
    }
}
kind WorkLog {
    project: Text
    start: Time
    end: Time
    owner: Text?
    note: Text?
    deleted: Bool
    must end > start because "An entry needs positive elapsed time."
}
kind Charge {
    job: Text
    begins: Time
    minutes: Int
    person: Text
}
lens Charge from WorkLog {
    job = project
    begins = start
    minutes = minutes(from: start, to: end) writes end
    person = owner ?? "Unassigned"
    where deleted == false
    hide note
}"#;

fn parts(title: &str, source: &str) -> Parts {
    Parts { title: title.into(), code: source.into(), ..Default::default() }
}

fn actor() -> Who {
    Who { app: "owner".into(), at: NOW, ..Default::default() }
}

fn grant(store: &Store, ready: &Ready) -> Result<()> {
    for need in &ready.program.needs {
        store.grant(ready, &need.access, Long::Always, NOW)?;
    }
    Ok(())
}

fn find(kind: &str) -> Find {
    Find { kind: kind.into(), ..Default::default() }
}

fn time(instant: &str) -> i64 {
    instant.parse::<Timestamp>().unwrap().as_millisecond()
}

type Rows = Vec<(String, Value)>;

fn generated() -> Rows {
    let mut dice = Dice::new(0x00a7_2026);
    let labels = ["Atlas", "Ferry", "Ångström", "A\u{30a}", "二丁目", "", "x::y\n🦉"];
    let start = time("2026-11-01T07:00:00Z");
    (0..84)
        .map(|i| {
            let project = labels[dice.below(labels.len() as u64) as usize];
            let begins = start + (dice.below(12) as i64 - 6) * 30 * MINUTE;
            let length = (dice.below(9) as i64 + 1) * 15 * MINUTE + [0, 1, 29_999, 30_000, 59_999][i % 5];
            let mut body = json!({
                "project":project,"start":begins,"end":begins+length, "deleted":i%11==0,
                "note":format!("Private note {i}"),
                "extra.attachments":[{"name":"résumé.pdf","index":i}],"extra.zone":"America/Los_Angeles"
            });
            match i % 4 {
                0 => body["owner"] = Value::Null,
                1 => body["owner"] = json!("Rae"),
                2 => body["owner"] = json!("Zoë"),
                _ => {}
            }
            (format!("entry-{i:03}"), body)
        })
        .collect()
}

fn install(store: &Store) -> Result<(Arc<Ready>, Rows)> {
    let ready = store.bind("billing", parts("Billing", BILLING), NOW)?;
    grant(store, &ready)?;
    let rows = generated();
    let edits = rows.iter().map(|(id, body)| Edit::Add { kind: "WorkLog".into(), id: id.as_str().into(), body: body.clone() }).collect::<Vec<_>>();
    store.edit(&edits, &actor())?;
    Ok((ready, rows))
}

fn project(body: &Value) -> Option<Value> {
    if body["deleted"] == true {
        return None;
    }
    let start = body["start"].as_i64()?;
    let end = body["end"].as_i64()?;
    Some(json!({
        "job":body["project"], "begins":start, "minutes":(end-start+MINUTE/2)/MINUTE,
        "person":body["owner"].as_str().unwrap_or("Unassigned")
    }))
}

fn edit(glass: &Glass<'_>, old: &Value, fields: Value) -> Result<Value> {
    glass.save(Some(old), fields.as_object().unwrap()).map_err(anyhow::Error::msg)
}

fn check_record(glass: &Glass<'_>, body: &Value) -> Result<()> {
    let expected = project(body);
    assert_eq!(glass.show(body), expected);
    let Some(view) = expected else {
        assert!(edit(glass, body, json!({"job":"Invisible"})).is_err());
        return Ok(());
    };
    assert_eq!(edit(glass, body, view.clone())?, *body);
    let renamed = edit(glass, body, json!({"job":"Rae\n🦉"}))?;
    let mut expected = body.clone();
    expected["project"] = json!("Rae\n🦉");
    assert_eq!(renamed, expected);
    let begins = view["begins"].as_i64().unwrap() + 17 * MINUTE;
    let minutes = view["minutes"].as_i64().unwrap() + 12;
    let changed = edit(glass, body, json!({"job":"Atlas: east","begins":begins,"minutes":minutes}))?;
    expected["project"] = json!("Atlas: east");
    expected["start"] = json!(begins);
    expected["end"] = json!(begins + minutes * MINUTE);
    assert_eq!(changed, expected);
    assert_eq!(glass.show(&changed), project(&expected));
    Ok(())
}

#[test]
fn generated_edits_also_round_trip_on_an_isolated_copy_of_approved_records() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path())?;
    let (ready, rows) = install(&store)?;
    let zone = TimeZone::get("America/Los_Angeles")?;
    let glass = Glass { lens: &ready.program.lenses[0], zone: &zone };
    for (_, body) in &rows {
        check_record(&glass, body)?;
    }

    let mut approved = Door::new(&store, ready.clone());
    let visible = approved.things(&find("Charge"), NOW)?;
    assert_eq!(visible.len(), rows.iter().filter(|(_, r)| project(r).is_some()).count());
    let before = store.shared_revision()?;
    let copy = store.preview()?;
    let mut preview = Door::new(&copy, ready.clone());
    assert!(preview.things(&find("Charge"), NOW)?.is_empty());
    copy.agree([(ready.app, "read Charge".to_owned())]);
    let isolated = preview.things(&find("Charge"), NOW)?;
    assert_eq!(isolated, visible);
    for record in &isolated {
        let body = copy.get("WorkLog", &record.id)?.unwrap();
        check_record(&glass, &body)?;
        assert_eq!(Some(&*record.body), project(&body).as_ref());
    }
    let first = &isolated[0].id;
    let mutation = || Do::Change { kind: "Charge".into(), id: first.clone(), fields: vec![("job".into(), json!("Test only")), ("minutes".into(), json!(33))] };
    preview.begin();
    preview.edit(mutation(), None).map_err(anyhow::Error::msg)?;
    assert_eq!(preview.commit(1, NOW)?, May::No);
    assert_eq!(copy.get("WorkLog", first)?, store.get("WorkLog", first)?);
    copy.agree(ready.program.needs.iter().map(|need| (ready.app, need.access.to_string())));
    preview.begin();
    preview.edit(mutation(), None).map_err(anyhow::Error::msg)?;
    assert_eq!(preview.commit(2, NOW)?, May::Yes);
    let changed = copy.get("WorkLog", first)?.unwrap();
    assert_eq!(changed["project"], "Test only");
    let original = store.get("WorkLog", first)?.unwrap();
    assert_eq!(changed["extra.attachments"], original["extra.attachments"]);
    assert_eq!(changed["note"], original["note"]);
    assert_ne!(changed, original);
    assert_eq!(store.shared_revision()?, before);
    Ok(())
}

#[test]
fn paging_after_filtering_and_sorting_matches_direct_evaluation() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path())?;
    let (ready, rows) = install(&store)?;
    let mut door = Door::new(&store, ready);
    for (field, op, want) in
        [("job", Is::Same, json!("Atlas")), ("person", Is::Same, json!("Unassigned")), ("minutes", Is::AtLeast, json!(46)), ("begins", Is::Less, json!(time("2026-11-01T07:30:00Z")))]
    {
        let mut matching = rows
            .iter()
            .filter_map(|(id, body)| Some((id.clone(), project(body)?)))
            .filter(|(_, v)| match op {
                Is::Same => v[field] == want,
                Is::AtLeast => v[field].as_i64().unwrap() >= want.as_i64().unwrap(),
                Is::Less => v[field].as_i64().unwrap() < want.as_i64().unwrap(),
                _ => unreachable!(),
            })
            .collect::<Vec<_>>();
        assert!(matching.len() > 4);
        for (sort, descending) in [("minutes", true), ("job", false), ("begins", false)] {
            matching.sort_by(|(ida, a), (idb, b)| {
                let order = if sort == "job" { a[sort].as_str().cmp(&b[sort].as_str()) } else { a[sort].as_i64().cmp(&b[sort].as_i64()) };
                (if descending { order.reverse() } else { order }).then_with(|| ida.cmp(idb))
            });
            let mut q = Query::from(find("Charge"));
            q.find.filters.push((field.into(), op, want.clone()));
            q.fields = vec!["job".into()];
            q.sort = Some(sort.into());
            q.descending = descending;
            q.limit = 4;
            let mut actual = Vec::new();
            loop {
                let page = door.page(&q, NOW)?;
                assert!(page.rows.len() <= 4);
                actual.extend(page.rows.into_iter().map(|r| (r.id.to_string(), (*r.body).clone())));
                assert!(actual.len() <= matching.len());
                let Some(next) = page.next else { break };
                q.cursor = Some(next);
            }
            let expected = matching.iter().map(|(id, v)| (id.clone(), json!({"job":v["job"]}))).collect::<Vec<_>>();
            assert_eq!(actual, expected, "filter {field}, sort {sort}");
        }
    }
    Ok(())
}

#[test]
fn sorting_and_filtering_require_every_input_of_the_derived_field() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path())?;
    let (ready, _) = install(&store)?;
    let limit = |names: &[&str]| store.grant_read(&ready, "Charge", &Scope::default(), Long::Always, NOW, names);
    // Even a projection containing only the job depends on the deletion flag.
    assert!(limit(&["project"]).is_err());
    assert!(limit(&["project", "deleted", "note"]).is_err());
    limit(&["project", "start", "deleted"])?;
    let mut door = Door::new(&store, ready.clone());
    let mut q = Query::from(find("Charge"));
    q.fields = vec!["job".into()];
    let page = door.page(&q, NOW)?;
    assert!(!page.rows.is_empty());
    assert!(page.rows.iter().all(|r| r.body.as_object().unwrap().len() == 1 && r.body["job"].is_string()));
    for denied in ["minutes", "person", "note", "extra.attachments"] {
        let mut selection = q.clone();
        selection.fields.push(denied.into());
        assert!(door.page(&selection, NOW).is_err());
        let mut sort = q.clone();
        sort.sort = Some(denied.into());
        assert!(door.page(&sort, NOW).is_err());
        let mut test = q.clone();
        test.find.filters.push((denied.into(), Is::Same, json!(30)));
        assert!(door.page(&test, NOW).is_err());
    }
    let restricted = door.describe("Charge".into(), NOW)?;
    assert!(!restricted.fields.iter().any(|f| f.name == "minutes"));
    limit(&["project", "start", "end", "deleted"])?;
    let expanded = door.describe("Charge".into(), NOW)?;
    let minutes = expanded.fields.iter().find(|f| f.name == "minutes").unwrap();
    assert_eq!(minutes.writes.iter().map(AsRef::as_ref).collect::<Vec<&str>>(), ["end"]);
    for source in ["start", "end", "deleted"] {
        assert!(minutes.reads.iter().any(|f| &**f == source));
    }
    assert_eq!(expanded.mapping, restricted.mapping);
    q.sort = Some("minutes".into());
    q.find.filters.push(("minutes".into(), Is::AtLeast, json!(30)));
    assert!(!door.page(&q, NOW)?.rows.is_empty());
    Ok(())
}

#[test]
fn hidden_fields_and_provider_rules_survive_failed_edits() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path())?;
    let (ready, _) = install(&store)?;
    let mut door = Door::new(&store, ready);
    let first = door.things(&find("Charge"), NOW)?.remove(0);
    let original = store.get("WorkLog", &first.id)?.unwrap();
    let sequence = store.shared_revision()?;
    for (name, value) in [("note", json!("changed")), ("minutes", json!(-5)), ("minutes", json!(i64::MAX)), ("minutes", json!("short"))] {
        door.begin();
        let edit = Do::Change { kind: "Charge".into(), id: first.id.clone(), fields: vec![("job".into(), json!("Partial")), (name.into(), value)] };
        let error = door.edit(edit, None).expect_err("an invalid edit must not be staged");
        assert!(!error.is_empty());
        door.rollback();
        assert_eq!(store.get("WorkLog", &first.id)?, Some(original.clone()));
        assert_eq!(store.shared_revision()?, sequence);
    }
    Ok(())
}

#[test]
fn local_dates_respect_leap_days_and_both_sides_of_clock_changes() -> Result<()> {
    let app = r#"app Schedule { view {} }
        kind Stamp { start: Time }
        kind Slot { date: Date, clock: Int }
        lens Slot from Stamp {
            date = day(start)
            clock = minute(start)
        }"#;
    let p = compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    let zone = TimeZone::get("America/Los_Angeles")?;
    let glass = Glass { lens: &p.lenses[0], zone: &zone };
    for (utc, date, minute) in [
        ("2024-03-01T07:59:59.999Z", "2024-02-29", 1439),
        ("2026-03-08T09:59:59.999Z", "2026-03-08", 119),
        ("2026-03-08T10:00:00Z", "2026-03-08", 180),
        ("2026-11-01T08:30:00Z", "2026-11-01", 90),
        ("2026-11-01T09:30:00Z", "2026-11-01", 90),
        ("2027-01-01T07:59:59.999Z", "2026-12-31", 1439),
        ("2027-01-01T08:00:00Z", "2027-01-01", 0),
    ] {
        let original = json!({"start":time(utc),"attachment":"ticket","repeat":{"every":"week","days":[7]}});
        let slot = json!({"date":date,"clock":minute});
        assert_eq!(glass.show(&original), Some(slot.clone()));
        assert_eq!(edit(&glass, &original, slot)?, original);
        let find = Find { kind: "Slot".into(), filters: vec![("date".into(), Is::Same, json!(date))], ..Default::default() };
        let translated = glass.ask(&find).unwrap();
        assert!(translated.filters.iter().all(|(field, op, want)| otalk_store::data::passes(&original[&**field], *op, want)));
    }
    let spring = json!({"start":time("2026-03-08T09:30:00Z")});
    for invalid in [json!({"date":"2100-02-29"}), json!({"clock":-1}), json!({"clock":1440}), json!({"clock":150})] {
        assert!(edit(&glass, &spring, invalid).is_err());
    }
    Ok(())
}

#[test]
fn splitting_keeps_repeated_separators_in_the_last_component() -> Result<()> {
    let app = r#"app Tags { view {} }
        kind Path { text: Text }
        kind Tag { category: Text, label: Text, locked: Bool }
        lens Tag from Path {
            category = split(text, by: "::", part: 0)
            label = split(text, by: "::", part: 1)
            locked = false
        }"#;
    let p = compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    let glass = Glass { lens: &p.lenses[0], zone: &TimeZone::UTC };
    for (path, label) in [("Work::", ""), ("Work::::Rae::", "::Rae::"), ("Work::A\u{30a}::二丁目", "A\u{30a}::二丁目")] {
        let original = json!({"text":path,"extra.attachment":"memo"});
        let tag = json!({"category":"Work","label":label,"locked":false});
        assert_eq!(glass.show(&original), Some(tag.clone()));
        assert_eq!(edit(&glass, &original, tag)?, original);
        assert_eq!(edit(&glass, &original, json!({"category":"🦉"}))?, json!({"text":format!("🦉::{label}"),"extra.attachment":"memo"}));
        assert!(edit(&glass, &original, json!({"category":"A::B"})).is_err());
        assert!(edit(&glass, &original, json!({"locked":true})).is_err());
    }
    Ok(())
}

#[test]
fn a_reopened_older_client_can_add_records_that_survive_rollback() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let old = r#"app Timer {
        needs Visit read, add because "Record the length of each visit"
        view {
            for v in Visit.all() { Text(v.label) }
            Button("New", press: () => { add Visit(label: "New", minutes: 30) })
        }
    }
    kind Visit { label: Text, minutes: Int }"#;
    let current = format!(
        r#"{}
        kind Previous {{ label: Text, minutes: Int }}
        lens Previous from Visit {{
            label = label
            minutes = minutes / 1min
        }}"#,
        old.replace("minutes: Int", "minutes: Duration").replace("minutes: 30", "minutes: 30min")
    );
    let (change, mapping) = {
        let db = Store::open(dir.path())?;
        let timer = db.bind("timer", parts("Timer", old), NOW)?;
        db.bind("reception", parts("Reception", &old.replace("app Timer", "app Reception")), NOW)?;
        db.edit(&[Edit::Add { kind: "Visit".into(), id: "first".into(), body: json!({"label":"First","minutes":45,"extra.attachment":"ticket"}) }], &actor())?;
        let change =
            Change { who: "owner".into(), sort: "upgrade".into(), at: NOW, apps: vec![To::Parts { app: timer.app, from: timer.version.id, parts: parts("Timer", &current) }], ..Default::default() };
        let done = db.switch_in(&change)?;
        let legacy = db.bound("reception")?;
        grant(&db, &legacy)?;
        let mapping = Door::new(&db, legacy).describe("Visit".into(), NOW)?.mapping.unwrap();
        assert_ne!(mapping.source_schema, mapping.target_schema);
        assert_eq!(mapping.id, "reception/Visit");
        (done.change, mapping)
    };
    let id = {
        let db = Store::open(dir.path())?;
        let mut old_client = Door::new(&db, db.bound("reception")?);
        assert_eq!(old_client.describe("Visit".into(), NOW)?.mapping, Some(mapping));
        assert_eq!(old_client.things(&find("Visit"), NOW)?[0].body["minutes"], 45);
        old_client.begin();
        let id = old_client.edit(Do::Add { kind: "Visit".into(), body: json!({"label":"Café","minutes":85}) }, None).map_err(anyhow::Error::msg)?;
        assert_eq!(old_client.commit(1, NOW)?, May::Yes);
        assert_eq!(db.get("Visit", &id)?.unwrap()["minutes"], 85 * MINUTE);
        id
    };
    {
        let db = Store::open(dir.path())?;
        db.undo(change, NOW + 1)?;
    }
    let db = Store::open(dir.path())?;
    assert_eq!(db.get("Visit", &id)?, Some(json!({"label":"Café","minutes":85})));
    assert_eq!(db.get("Visit", "first")?, Some(json!({"label":"First","minutes":45,"extra.attachment":"ticket"})));
    let old_client = Door::new(&db, db.bound("reception")?);
    assert_eq!(old_client.describe("Visit".into(), NOW + 1)?.mapping, None);
    Ok(())
}
