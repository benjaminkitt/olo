//! Compile a small otalk planner and read its view before and after Mail
//! access ends. The app directory and its four sources are disposable.

#[path = "../tests/support/mod.rs"]
mod support;

use std::{fs, sync::Arc};

use anyhow::{Result, anyhow, ensure};
use jiff::{civil::date, tz::TimeZone};
use olo_todo::{item::ToDo, store};
use otalk_lang::Inputs;
use otalk_providers::{
    API_VERSION, Approval, FREE_SOURCE, NativeHost, PLANNER_SOURCE, Principal, Projection, Request,
    calendar::{Access, Calendar},
    files::Folder,
    mail::Mailbox,
    tasks::Tasks,
};
use otalk_runtime::Runtime;
use support::{HANG_GUARD, NOW};

fn approve(owner: &Principal, fields: &[&str]) -> Approval {
    Approval { principal: owner.clone(), fields: Some(fields.iter().map(|s| s.to_string()).collect()), expires: None, calls_per_minute: 8 }
}

fn labels(planner: &mut Runtime) -> Result<Vec<String>> {
    let view = planner.render(560., 400.)?;
    Ok(view.walk().filter(|n| n.kind == "Text").map(|n| n.text().to_owned()).collect())
}

fn availability(kept: olo_calendar::store::Kept) -> Result<()> {
    let source = FREE_SOURCE;
    let compiled = otalk_lang::compile(Inputs { app: source, ..Inputs::default() }).map_err(|e| anyhow!(e.show()))?;
    let owner = Principal::for_program("availability", &compiled);
    let scoped = approve(&owner, &["start", "end"]);
    let calendar = Calendar::open(scoped, Access::Availability, kept, date(2026, 3, 2), TimeZone::UTC)?;
    calendar.week(&Request::new(&owner, HANG_GUARD))?;
    let mut projection = Projection::new(API_VERSION, &owner)?;
    projection.attach(calendar.grant())?;
    let host = NativeHost::new(&compiled, projection)?;
    let mut app = Runtime::with_host(Arc::new(compiled), Box::new(host))?;
    app.set_clock(NOW * 1000);
    app.open()?;
    let slots = labels(&mut app)?;
    ensure!(slots == ["Wednesday, 04 Mar 2026", "Free from 09:00 to 15:00", "Free from 16:00 to 17:00"], "Unexpected free intervals {slots:?}");
    println!("{}\n", slots.join("\n"));
    Ok(())
}

fn main() -> Result<()> {
    let root = tempfile::tempdir()?;
    let app = root.path().join("planner");
    fs::create_dir(&app)?;
    fs::write(app.join("app.otalk"), PLANNER_SOURCE)?;
    let source = fs::read_to_string(app.join("app.otalk"))?;
    let compiled = otalk_lang::compile(Inputs { app: &source, ..Inputs::default() }).map_err(|e| anyhow!(e.show()))?;

    let owner = Principal::for_program("planner", &compiled);
    let request = || Request::new(&owner, HANG_GUARD);
    let folder = root.path().join("documents");
    fs::create_dir(&folder)?;
    let doc = folder.join("Proofs.txt");
    fs::write(&doc, b"Check the caption.")?;
    let mut files = Folder::open(approve(&owner, &["name"]), &folder)?;
    files.refresh(&request())?;
    let vdir = root.path().join("tasks");
    let path = store::create(&vdir, "work", &ToDo::new("atlas", "Check proofs"))?;
    let original = fs::read(&path)?;
    let tasks = Tasks::open(approve(&owner, &["title"]), &vdir, &["work"], false)?;
    tasks.refresh(&request())?;

    let event = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:atlas\r\nSUMMARY:Studio review\r\nDTSTART:20260304T150000Z\r\nDTEND:20260304T160000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let (standin, _server, kept) = support::calendar(event, false);
    availability(kept.clone())?;
    let calendar = Calendar::open(approve(&owner, &["title", "start", "timeKind"]), Access::Meetings, kept, date(2026, 3, 2), TimeZone::UTC)?;
    calendar.week(&request())?;
    let (cache, account, inbox) = support::mail(&root.path().join("mail"));
    let original_messages = cache.summaries(&account.id(), &inbox.name);
    let mail = Mailbox::open(approve(&owner, &["subject"]), cache.clone(), account.clone(), None, &inbox)?;
    mail.refresh(&request(), true, NOW)?;

    let mut projection = Projection::new(API_VERSION, &owner)?;
    for grant in [files.grant(), tasks.grant(), calendar.grant(), mail.grant()] {
        projection.attach(grant)?;
    }
    let host = NativeHost::new(&compiled, projection)?;
    let mut planner = Runtime::with_host(Arc::new(compiled), Box::new(host))?;
    planner.set_clock(NOW * 1000);
    planner.open()?;
    let before = labels(&mut planner)?;
    ensure!(before == ["Week of 02 Mar 2026", "To-Do", "Check proofs", "Calendar", "Wed 15:00 · Studio review", "Files", "Proofs.txt", "Mail", "Atlas brief"], "Unexpected planner rows {before:?}");
    println!("{}", before.join("\n"));
    mail.grant().revoke();
    let after = labels(&mut planner)?;
    ensure!(after == before[..7], "Unexpected rows after revocation {after:?}");
    println!("\nAfter revoking Mail access\n{}", after.join("\n"));

    drop(planner);
    drop((mail, calendar, tasks, files));
    fs::remove_dir_all(app)?;
    ensure!(fs::read(path)? == original);
    ensure!(fs::read(doc)? == b"Check the caption.");
    ensure!(standin.get("project", "weekly.ics").as_deref() == Some(event));
    ensure!(cache.summaries(&account.id(), &inbox.name) == original_messages);
    println!("\nPlanner was removed. All four sources are unchanged.");
    Ok(())
}

#[test]
#[ignore = "live: otalk planner with CalDAV and IMAP stand-ins"]
fn revoke_just_mail_then_remove_the_planner() {
    main().unwrap();
}
