//! In-memory views for a requested demo. Use the native formats in a
//! fresh temporary folder. No real account or account lookup is involved.

use std::{fs, time::Duration};

use jiff::{civil::date, tz::TimeZone};
use olo_mail::{Account, Provider, Role, Store, Summary};
use otalk_lang::{Program, access::Access};

use crate::{
    API_VERSION, Approval, Error, Principal, Projection, Request, Result,
    calendar::{self, Calendar},
    files::Folder,
    mail::Mailbox,
    tasks::Tasks,
};

pub const PLANNER_SOURCE: &str = include_str!("../examples/planner.otalk");
pub const FREE_SOURCE: &str = include_str!("../examples/free.otalk");
pub const DEMO_CLOCK_MS: i64 = 1_772_625_600_000;

/// Call on a worker only for an explicit sample session. The projection
/// retains the selected rows in memory after the fixtures go away.
pub fn demo(id: &str, program: &Program) -> Result<Projection> {
    let principal = Principal::for_program(id, program);
    let approval = |kind: &str| {
        let need = program.needs.iter().find(|n| matches!(&n.access, Access::Read(name) if &**name == kind))?;
        let record = program.types.records.iter().find(|r| r.shared && &*r.name == kind)?;
        let fields = record.fields[..record.declared()].iter().filter(|f| need.fields.as_ref().is_none_or(|names| names.contains(&f.name))).map(|f| f.name.to_string()).collect();
        Some(Approval { principal: principal.clone(), fields: Some(fields), expires: None, calls_per_minute: 8 })
    };
    let mut projection = Projection::new(API_VERSION, &principal)?;
    let request = Request::new(&principal, Duration::from_secs(30));
    let scratch = tempfile::tempdir()?;
    if let Some(terms) = approval("ToDo") {
        let root = scratch.path().join("tasks");
        olo_todo::store::create(&root, "work", &olo_todo::item::ToDo::new("atlas", "Check proofs"))?;
        let tasks = Tasks::open(terms, &root, &["work"], false)?;
        tasks.refresh(&request)?;
        projection.attach(tasks.grant())?;
    }
    if let Some(terms) = approval("Document") {
        let path = scratch.path().join("documents");
        fs::create_dir(&path)?;
        fs::write(path.join("Proofs.txt"), "Check the caption.")?;
        let mut files = Folder::open(terms, &path)?;
        files.refresh(&request)?;
        projection.attach(files.grant())?;
    }
    for (kind, access) in [("Meeting", calendar::Access::Meetings), ("Busy", calendar::Access::Availability)] {
        let Some(terms) = approval(kind) else { continue };
        let standin = olo_calendar::standin::Standin::offline("rae@example.test");
        standin.add_calendar("project", "Project", None);
        standin.put(
            "project",
            "review.ics",
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:atlas\r\nSUMMARY:Studio review\r\nDTSTART:20260304T150000Z\r\nDTEND:20260304T160000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        );
        let source = standin.kept("rae").pop().ok_or(Error::Unavailable)?;
        let calendar = Calendar::open(terms, access, source, date(2026, 3, 2), TimeZone::UTC)?;
        calendar.week(&request)?;
        projection.attach(calendar.grant())?;
    }
    if let Some(terms) = approval("Message") {
        let account = Account { provider: Provider::Gmail, address: "rae@example.test".into() };
        let store = Store::at(scratch.path().join("mail"));
        let inbox = olo_mail::Folder { name: "INBOX".into(), role: Role::Inbox, validity: 1, uid_next: 2, exists: 1, ..Default::default() };
        let msg = Summary { uid: 1, id: "atlas@example.test".into(), subject: "Atlas brief".into(), date: DEMO_CLOCK_MS / 1000, ..Default::default() };
        store.save_folders(&account.id(), std::slice::from_ref(&inbox))?;
        store.save_summaries(&account.id(), &inbox.name, &[msg])?;
        let mail = Mailbox::open(terms, store, account, None, &inbox)?;
        mail.refresh(&request, true, DEMO_CLOCK_MS / 1000)?;
        projection.attach(mail.grant())?;
    }
    Ok(projection)
}
