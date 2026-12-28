//! Exercise the broker, compiled programs and the runtime together.

use std::{
    sync::{Arc, mpsc},
    time::Duration,
};

use olo_todo::{
    item::ToDo,
    store::{self, Book},
};
use otalk_lang::{Inputs, Program, Span, ast::BinOp, compile};
use otalk_providers::{
    API_VERSION, Approval, DEMO_CLOCK_MS, Error, FREE_SOURCE, NativeHost, PLANNER_SOURCE, Principal, Projection, Request, demo,
    tasks::{Edit, Tasks},
};
use otalk_runtime::{Host, Query, Runtime};
use serde_json::json;

const HANG_GUARD: Duration = Duration::from_secs(60);

fn program(app: &str) -> Arc<Program> {
    Arc::new(compile(Inputs { app, ..Inputs::default() }).unwrap_or_else(|e| panic!("{}", e.show())))
}

fn render(vm: &mut Runtime) -> Vec<String> {
    let view = vm.render(550., 430.).unwrap();
    view.walk().filter(|n| n.kind == "Text").map(|n| n.text().to_owned()).collect()
}

#[test]
fn all_four_native_sources_can_be_read_and_revoked_independently() {
    let planner = program(PLANNER_SOURCE);
    let projection = demo("planner", &planner).unwrap();
    let (tx, rx) = mpsc::channel();
    let subscription = projection
        .subscribe(move |name| {
            tx.send(name).unwrap();
        })
        .unwrap();
    let host = NativeHost::new(&planner, projection.clone()).unwrap();
    let mut vm = Runtime::configured(planner, Box::new(host), DEMO_CLOCK_MS, 1, "UTC").unwrap();
    vm.open().unwrap();
    let mut rows = render(&mut vm);
    assert_eq!(rows, ["Week of 02 Mar 2026", "To-Do", "Check proofs", "Calendar", "Wed 15:00 · Studio review", "Files", "Proofs.txt", "Mail", "Atlas brief"]);
    for (kind, position) in [("Message", 7), ("Meeting", 3), ("ToDo", 1)] {
        projection.revoke(kind).unwrap();
        assert_eq!(rx.recv_timeout(HANG_GUARD).unwrap(), kind);
        rows.drain(position..position + 2);
        assert_eq!(render(&mut vm), rows);
    }
    drop(subscription);
    projection.revoke("Document").unwrap();
    assert!(projection.schemas().is_empty());
    assert!(rx.try_recv().is_err());
    assert_eq!(render(&mut vm), ["Week of 02 Mar 2026", "No project items are available."]);

    let free = program(FREE_SOURCE);
    let projection = demo("availability", &free).unwrap();
    let host = NativeHost::new(&free, projection).unwrap();
    let mut vm = Runtime::configured(free, Box::new(host), DEMO_CLOCK_MS, 1, "UTC").unwrap();
    vm.open().unwrap();
    assert_eq!(render(&mut vm), ["Wednesday, 04 Mar 2026", "Free from 09:00 to 15:00", "Free from 16:00 to 17:00"]);
}

#[test]
fn planner_distinguishes_dates_floating_times_and_zoned_meetings() {
    use otalk_providers::calendar::{Access, Calendar};

    let planner = program(PLANNER_SOURCE);
    let owner = Principal::for_program("planner", &planner);
    let standin = olo_calendar::standin::Standin::offline("rae@example.test");
    standin.add_calendar("project", "Project", None);
    for (uid, title, start, end) in [
        ("office", "Office closed", ";VALUE=DATE:20260302", ";VALUE=DATE:20260303"),
        ("walk", "Walk", ":20260303T093000", ":20260303T100000"),
        ("call", "Call", ";TZID=America/New_York:20260304T120000", ";TZID=America/New_York:20260304T123000"),
    ] {
        let event = format!("BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:{uid}\nSUMMARY:{title}\nDTSTART{start}\nDTEND{end}\nEND:VEVENT\nEND:VCALENDAR\n");
        standin.put("project", &format!("{uid}.ics"), &event);
    }
    let source = standin.kept("rae").remove(0);
    for (zone, call) in [("America/Los_Angeles", "Wed 09:00 · Call"), ("Europe/Paris", "Wed 18:00 · Call")] {
        let terms = Approval { principal: owner.clone(), fields: None, expires: None, calls_per_minute: 8 };
        let calendar = Calendar::open(terms, Access::Meetings, source.clone(), jiff::civil::date(2026, 3, 2), jiff::tz::TimeZone::get(zone).unwrap()).unwrap();
        calendar.week(&Request::new(&owner, HANG_GUARD)).unwrap();
        let mut projection = Projection::new(API_VERSION, &owner).unwrap();
        projection.attach(calendar.grant()).unwrap();
        let others = NativeHost::new(&planner, demo("planner", &planner).unwrap()).unwrap();
        let host = NativeHost::new(&planner, projection).unwrap().with_fallback(Box::new(others));
        let mut vm = Runtime::configured(planner.clone(), Box::new(host), DEMO_CLOCK_MS, 1, zone).unwrap();
        vm.open().unwrap();
        let rows = render(&mut vm);
        assert_eq!(rows[3..9], ["Calendar", "Mon all day · Office closed", "Calendar", "Tue 09:30 local · Walk", "Calendar", call]);
    }
}

#[test]
fn changing_a_withheld_field_cannot_wake_a_subscriber_or_affect_a_filter() {
    let root = tempfile::tempdir().unwrap();
    let mut todo = ToDo::new("proof", "Review");
    todo.notes = "Private".into();
    store::create(root.path(), "work", &todo).unwrap();
    let app = r#"app Review {
        needs ToDo read because "List the titles on the project board."
        view { for item in ToDo.all { Text(item.title) } }
    }
    kind ToDo { title: Text }"#;
    let compiled = program(app);
    let owner = Principal::for_program("review", &compiled);
    let approval = Approval { principal: owner.clone(), fields: Some(vec!["title".into()]), expires: None, calls_per_minute: 12 };
    let tasks = Tasks::open(approval, root.path(), &["work"], true).unwrap();
    let request = Request::new(&owner, HANG_GUARD);
    let mut projection = Projection::new(API_VERSION, &owner).unwrap();
    projection.attach(tasks.grant()).unwrap();
    let (tx, rx) = mpsc::channel();
    let _subscription = projection
        .subscribe(move |name| {
            tx.send(name).unwrap();
        })
        .unwrap();
    let original = tasks.refresh(&request).unwrap().remove(0);
    assert_eq!(rx.recv_timeout(HANG_GUARD).unwrap(), "ToDo");
    let catalog = projection.schemas();
    assert_eq!(catalog.len(), 1);
    assert_eq!(catalog[0].fields.len(), 1);
    assert_eq!(catalog[0].fields[0].name, "title");
    let visible = projection.read("ToDo", None, None, &["title"]).unwrap();
    assert_eq!(visible[0].body, json!({"title": "Review"}));
    assert_eq!(projection.read("ToDo", None, None, &["notes"]).err(), Some(Error::Denied));
    let hidden = Edit { notes: Some("Overwritten".into()), title: None };
    assert_eq!(tasks.edit(&request, &original, hidden, jiff::Timestamp::UNIX_EPOCH).err(), Some(Error::Denied));
    let mut host = NativeHost::new(&compiled, projection.clone()).unwrap();
    let query = |field: &str, value: &str| Query { kind: "ToDo".into(), get: None, between: None, filters: vec![(field.into(), BinOp::Eq, json!(value))] };
    assert!(host.query(&query("notes", "Private")).is_err());
    assert!(host.query(&query("title", "No match")).unwrap().is_empty());
    assert_eq!(host.query(&query("title", "Review")).unwrap().len(), 1);
    host.caller(Some("unapproved"));
    assert!(host.query(&query("title", "Review")).is_err());
    host.caller(None);

    let mut vm = Runtime::with_host(compiled.clone(), Box::new(host)).unwrap();
    vm.open().unwrap();
    assert_eq!(render(&mut vm), ["Review"]);
    let book = Book::load(root.path());
    let current = book.item("proof").unwrap();
    let mut other = current.todo.clone();
    other.notes = "Changed elsewhere".into();
    store::change(current, &other).unwrap();
    tasks.refresh(&request).unwrap();
    assert!(rx.try_recv().is_err());
    other.title = "Print".into();
    store::change(current, &other).unwrap();
    tasks.refresh(&request).unwrap();
    assert_eq!(rx.recv_timeout(HANG_GUARD).unwrap(), "ToDo");
    assert!(rx.try_recv().is_err());
    assert_eq!(render(&mut vm), ["Print"]);

    let next = program(&app.replace("board", "list"));
    assert!(vm.replace(next).is_err());
    assert_eq!(render(&mut vm), ["Print"]);
    let layered = NativeHost::new(&compiled, projection).unwrap().origins([(Span::new(0, app.len()), "received")]);
    let mut vm = Runtime::with_host(compiled, Box::new(layered)).unwrap();
    vm.open().unwrap();
    assert!(vm.render(550., 430.).is_err());
}

#[test]
fn an_otalk_action_can_edit_a_preview_without_touching_the_vdir() {
    let app = r#"app Trial {
        needs ToDo read, change because "Preview a revised task title."
        action rename() { for item in ToDo.all { change item { title = "Print" } } }
        view { for item in ToDo.all { Text(item.title) } }
    }
    kind ToDo { title: Text }"#;
    let compiled = program(app);
    let root = tempfile::tempdir().unwrap();
    let path = store::create(root.path(), "work", &ToDo::new("proof", "Review")).unwrap();
    let before = std::fs::read(&path).unwrap();
    let owner = Principal::for_program("trial", &compiled);
    let terms = Approval { principal: owner.clone(), fields: Some(vec!["title".into()]), expires: None, calls_per_minute: 8 };
    let tasks = Tasks::open(terms, root.path(), &["work"], true).unwrap();
    tasks.refresh(&Request::new(&owner, HANG_GUARD)).unwrap();
    let mut projection = Projection::new(API_VERSION, &owner).unwrap();
    projection.attach(tasks.grant()).unwrap();
    let host = NativeHost::new(&compiled, projection.clone()).unwrap();
    let mut trial = host.preview(&compiled).unwrap();
    let query = Query { kind: "ToDo".into(), get: None, between: None, filters: vec![] };
    let row = trial.query(&query).unwrap().remove(0);
    trial.begin(1).unwrap();
    trial.edit(otalk_runtime::Edit::Change { kind: "ToDo".into(), id: row.id, fields: vec![("title".into(), json!("Discard"))] }, &Default::default()).unwrap();
    assert_eq!(trial.query(&query).unwrap()[0].body["title"], "Discard");
    trial.rollback();
    let mut vm = Runtime::with_host(compiled.clone(), Box::new(trial)).unwrap();
    vm.open().unwrap();
    assert_eq!(render(&mut vm), ["Review"]);
    vm.call("rename", &[]).unwrap();
    assert_eq!(render(&mut vm), ["Print"]);
    let host = NativeHost::new(&compiled, projection).unwrap();
    let mut live = Runtime::with_host(compiled, Box::new(host)).unwrap();
    live.open().unwrap();
    assert!(live.call("rename", &[]).is_err());
    assert_eq!(render(&mut live), ["Review"]);
    assert_eq!(std::fs::read(path).unwrap(), before);
    tasks.grant().revoke();
    assert!(render(&mut vm).is_empty());
}
