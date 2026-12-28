mod support;

use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    sync::mpsc,
    time::{Duration, Instant},
};

use jiff::{Timestamp, civil::date, tz::TimeZone};
use olo_calendar::event::When;
use olo_mail::{Account, Auth, Provider, compose, smtp, standin};
use olo_todo::{
    item::{Remind, ToDo},
    store::{self, Book},
};
use otalk_providers::{
    API_VERSION, Approval, Error, Principal, Projection, Request,
    calendar::{Access, Calendar, Week},
    files::{Folder, Location, ProjectLink},
    mail::{self, Delivery, Drafts, Mailbox},
    tasks::{Edit, Tasks},
};
use serde_json::json;
use support::{HANG_GUARD, NOW};
use tempfile::tempdir;

pub fn principal() -> Principal {
    Principal { app: "planner".into(), revision: "1".into(), layer: None, caller: String::new() }
}

pub fn approval() -> Approval {
    Approval { principal: principal(), fields: None, expires: None, calls_per_minute: 80 }
}

pub fn request() -> Request {
    Request::new(&principal(), HANG_GUARD)
}

#[test]
fn a_second_editor_can_change_notes_move_a_task_or_replace_it() {
    let scratch = tempdir().unwrap();
    let root = scratch.path();
    fs::create_dir(root.join("work")).unwrap();
    fs::write(root.join("work/displayname"), "Design").unwrap();
    fs::write(root.join("work/olo-sections"), "Ready\nApproved").unwrap();
    fs::create_dir(root.join("done")).unwrap();
    let mut task = ToDo::new("atlas", "Review pages");
    let attachment = store::attach_bytes(root, "work", "atlas", "proof.txt", b"first draft", Some("text/plain")).unwrap();
    task.attachments.push(attachment.clone());
    task.due = Some(When::Date(date(2026, 3, 5)));
    task.remind = Some(Remind::Before(60));
    task.order = 1024;
    task.section = Some("Ready".into());
    let path = store::create(root, "work", &task).unwrap();
    let raw = fs::read_to_string(&path).unwrap().replace("END:VTODO", "X-STUDIO:ink\r\nEND:VTODO");
    fs::write(&path, &raw).unwrap();
    store::create(root, "other", &ToDo::new("elsewhere", "Private")).unwrap();
    let tasks = Tasks::open(approval(), root, &["work", "done"], true).unwrap();
    let list = tasks.lists(&request()).unwrap().pop().unwrap();
    assert_eq!(list.name, "Design");
    assert_eq!(list.sections, ["Ready", "Approved"]);
    let first = tasks.refresh(&request()).unwrap();
    assert_eq!(first.len(), 1);
    let base = &first[0];
    assert_eq!(base.data().due, task.due);
    assert_eq!(base.data().remind, task.remind);
    assert_eq!(base.data().order, 1024);
    assert_eq!(base.data().section.as_deref(), Some("Ready"));
    let now = Timestamp::from_second(NOW).unwrap();
    let title = |s: &str| Edit { title: Some(s.into()), ..Edit::default() };
    tasks.edit(&request(), base, title(&task.title), now).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), raw);
    let mut visible = Projection::new(API_VERSION, &principal()).unwrap();
    visible.attach(tasks.grant()).unwrap();
    let mut preview = visible.preview().unwrap();
    preview.simulate("ToDo", &base.link().id(), &json!({"title":"Trial"})).unwrap();
    assert_eq!(preview.read("ToDo").unwrap()[0].body["title"], "Trial");
    assert_eq!(fs::read_to_string(&path).unwrap(), raw);

    let book = Book::load(root);
    let external = book.item("atlas").unwrap();
    let mut other = external.todo.clone();
    other.notes = "Second editor".into();
    store::change(external, &other).unwrap();
    let edited = tasks.edit(&request(), base, title("Book proofs"), now).unwrap();
    assert_ne!(base.version(), edited.version());
    let updated = fs::read_to_string(&path).unwrap();
    assert!(updated.contains("X-STUDIO:ink"));
    let read = Book::load(root);
    let actual = read.item("atlas").unwrap();
    assert_eq!(actual.todo.title, "Book proofs");
    assert_eq!(actual.todo.notes, "Second editor");
    assert_eq!(actual.todo.attachments, vec![attachment.clone()]);
    assert_eq!(fs::read(attachment.path().unwrap()).unwrap(), b"first draft");
    tasks.edit(&request(), base, title("Book proofs"), now).unwrap();
    assert_eq!(tasks.edit(&request(), base, title("Stale title"), now).err(), Some(Error::Conflict));
    assert_eq!(fs::read_to_string(&path).unwrap(), updated);

    let moved = store::move_to(root, actual, "done").unwrap();
    assert_eq!(tasks.edit(&request(), &edited, title("Late edit"), now).err(), Some(Error::Moved));
    let found = tasks.resolve(&request(), base.link()).unwrap();
    assert_eq!(found.list(), "done");
    assert_eq!(found.link().id(), base.link().id());
    assert_eq!(fs::read(found.data().attachments[0].path().unwrap()).unwrap(), b"first draft");
    fs::write(&moved, olo_todo::item::new_file(&ToDo::new("new", "Different"), now)).unwrap();
    assert_eq!(tasks.edit(&request(), &found, title("Late edit"), now).err(), Some(Error::Replaced));
    fs::remove_file(moved).unwrap();
    assert_eq!(tasks.resolve(&request(), found.link()).err(), Some(Error::Missing));
    tasks.grant().revoke();
    assert_eq!(preview.read("ToDo").err(), Some(Error::Denied));
}

#[test]
fn a_project_link_survives_a_rename_and_never_follows_a_replacement() {
    let scratch = tempdir().unwrap();
    let root = scratch.path().join("work");
    fs::create_dir(&root).unwrap();
    fs::write(scratch.path().join("private"), "unrelated").unwrap();
    symlink(scratch.path().join("private"), root.join("atlas-link")).unwrap();
    fs::write(root.join("atlas.md"), "draft").unwrap();
    let mut folder = Folder::open(approval(), &root).unwrap();
    folder.refresh(&request()).unwrap();
    let mut hits = folder.find(&request(), "ATLAS", 10).unwrap();
    assert_eq!(hits.len(), 1);
    let link = ProjectLink { project: "atlas".into(), target: hits.remove(0) };
    assert_eq!(folder.read(&request(), &link.target).unwrap(), b"draft");

    // No watch was active for the move. Reopening the project must find it.
    let encoded = serde_json::to_vec(&link).unwrap();
    fs::rename(root.join("atlas.md"), root.join("renamed.md")).unwrap();
    let mut restored: ProjectLink = serde_json::from_slice(&encoded).unwrap();
    let Location::Moved(doc) = folder.resolve(&request(), &restored).unwrap() else { panic!("missed the rename") };
    assert_eq!(doc.name, "renamed.md");
    assert_eq!(doc.id(), link.target.id());
    restored.target = doc;
    let (tx, rx) = mpsc::sync_channel(1);
    folder
        .watch(&request(), move || {
            let _ = tx.try_send(());
        })
        .unwrap();
    folder.refresh(&request()).unwrap();
    fs::write(scratch.path().join("incoming"), "replacement").unwrap();
    fs::rename(scratch.path().join("incoming"), root.join("renamed.md")).unwrap();
    rx.recv_timeout(HANG_GUARD).expect("the watch did not report replacement");
    folder.sync(&request()).unwrap();
    let replacement = folder.find(&request(), "renamed", 1).unwrap().remove(0);
    assert_ne!(replacement.id(), restored.target.id());
    assert!(matches!(folder.resolve(&request(), &restored), Ok(Location::Replaced)));
    assert_eq!(folder.read(&request(), &restored.target), Err(Error::Replaced));
    fs::remove_file(root.join("renamed.md")).unwrap();
    assert!(matches!(folder.resolve(&request(), &restored), Ok(Location::Missing)));
    assert_eq!(restored.project, "atlas");
    fs::set_permissions(&root, fs::Permissions::from_mode(0o000)).unwrap();
    let denied = folder.refresh(&request());
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(denied, Err(Error::Denied));
    fs::rename(&root, scratch.path().join("unmounted")).unwrap();
    assert_eq!(folder.refresh(&request()), Err(Error::Unavailable));
    fs::create_dir(&root).unwrap();
    assert_eq!(folder.refresh(&request()), Err(Error::Replaced));
    fs::remove_dir(&root).unwrap();
    fs::rename(scratch.path().join("unmounted"), &root).unwrap();
    folder.refresh(&request()).unwrap();
}

#[test]
fn only_the_approved_revision_can_dispatch_and_read_results() {
    let scratch = tempdir().unwrap();
    fs::write(scratch.path().join("paper"), "notes").unwrap();
    let mut terms = approval();
    terms.calls_per_minute = 1;
    let mut folder = Folder::open(terms, scratch.path()).unwrap();
    let mut stranger = principal();
    stranger.layer = Some("received".into());
    let mut projection = Projection::new(API_VERSION, &stranger).unwrap();
    assert_eq!(projection.attach(folder.grant()), Err(Error::Denied));
    assert_eq!(folder.refresh(&Request::new(&stranger, HANG_GUARD)), Err(Error::Denied));
    stranger.layer = None;
    stranger.revision = "prior".into();
    assert_eq!(folder.refresh(&Request::new(&stranger, HANG_GUARD)), Err(Error::Denied));
    let cancelled = request();
    cancelled.cancel();
    assert_eq!(folder.refresh(&cancelled), Err(Error::Cancelled));
    assert_eq!(folder.refresh(&Request::new(&principal(), Duration::ZERO)), Err(Error::Timeout));
    folder.refresh(&request()).unwrap();
    assert_eq!(folder.refresh(&request()), Err(Error::RateLimited));
    assert_eq!(Projection::new(API_VERSION + 1, &principal()).err(), Some(Error::Version));
    let mut projection = Projection::new(API_VERSION, &principal()).unwrap();
    projection.attach(folder.grant()).unwrap();
    let rows = projection.read("Document", None, None, &[]).unwrap();
    assert_eq!(rows.len(), 1);
    let mut preview = projection.preview().unwrap();
    assert_eq!(preview.simulate("Document", &rows[0].id, &json!({"name":"renamed"})), Err(Error::ReadOnly));
    folder.grant().revoke();
    assert!(projection.read("Document", None, None, &[]).unwrap().is_empty());
    let mut terms = approval();
    terms.expires = Some(Instant::now());
    let mut expired = Folder::open(terms, scratch.path()).unwrap();
    assert_eq!(expired.refresh(&request()), Err(Error::Denied));
}

const SERIES: &str = "BEGIN:VCALENDAR
VERSION:2.0
BEGIN:VEVENT
UID:studio
DTSTART;TZID=America/Los_Angeles:20260307T090000
DTEND;TZID=America/Los_Angeles:20260307T100000
RRULE:FREQ=DAILY;COUNT=3
SUMMARY:Private review
ATTENDEE;CN=Pat:mailto:pat@example.test
DESCRIPTION:Private notes
X-PROOF:magenta
END:VEVENT
BEGIN:VEVENT
UID:studio
RECURRENCE-ID;TZID=America/Los_Angeles:20260309T090000
DTSTART;TZID=America/Los_Angeles:20260309T140000
DTEND;TZID=America/Los_Angeles:20260309T150000
SUMMARY:Earlier exception
X-KEPT:yes
END:VEVENT
END:VCALENDAR
";

#[test]
#[ignore = "live: CalDAV stand-in over loopback"]
fn moving_one_occurrence_preserves_daylight_saving_time_and_other_devices_edits() {
    let (standin, server, kept) = support::calendar(SERIES, false);
    let zone = TimeZone::get("America/Los_Angeles").unwrap();
    let first = date(2026, 3, 5);
    let mut calendar = Calendar::open(approval(), Access::MoveOccurrence, kept.clone(), first, zone.clone()).unwrap();
    let Week::Meetings(week) = calendar.week(&request()).unwrap() else { panic!() };
    assert_eq!(week.len(), 3);
    let at = |d, h| When::Zoned(date(2026, 3, d).at(h, 0, 0, 0).to_zoned(zone.clone()).unwrap());
    assert_eq!(week[0].start, at(7, 9));
    assert_eq!(week[1].start, at(8, 9));
    assert_eq!(week[1].start.moment(&zone).timestamp().as_second() - week[0].start.moment(&zone).timestamp().as_second(), 23 * 3600);
    let now = Timestamp::from_second(NOW).unwrap();
    let _ = standin.asked();
    assert_eq!(calendar.move_occurrence(&request(), &server, &week[1], at(8, 11), at(8, 10), now), Err(Error::Invalid));
    calendar.move_occurrence(&request(), &server, &week[1], at(8, 9), at(8, 10), now).unwrap();
    assert!(standin.asked().is_empty());
    calendar.move_occurrence(&request(), &server, &week[1], at(8, 11), at(8, 12), now).unwrap();
    assert_eq!(calendar.move_occurrence(&request(), &server, &week[1], at(8, 11), at(8, 12), now), Err(Error::Conflict));
    let raw = standin.get("project", "weekly.ics").unwrap();
    for line in ["X-KEPT:yes", "X-PROOF:magenta", "ATTENDEE;CN=Pat:mailto:pat@example.test", "RRULE:FREQ=DAILY;COUNT=3"] {
        assert!(raw.contains(line));
    }
    assert_eq!(raw.matches("BEGIN:VEVENT").count(), 3);
    let Week::Meetings(after) = calendar.week(&request()).unwrap() else { panic!() };
    assert_eq!(after[0].start, at(7, 9));
    assert_eq!(after[1].start, at(8, 11));
    assert_eq!(after[1].id(), week[1].id());
    assert_eq!(after[2].start, at(9, 14));
    let remote = raw.replace("Earlier exception", "Other device");
    standin.put("project", "weekly.ics", &remote);
    assert_eq!(calendar.move_occurrence(&request(), &server, &after[2], at(9, 16), at(9, 17), now), Err(Error::Conflict));
    assert_eq!(standin.get("project", "weekly.ics").unwrap(), remote);
    standin.forget_changes();
    calendar.sync(&request(), &server).unwrap();
    let Week::Meetings(fresh) = calendar.week(&request()).unwrap() else { panic!() };
    assert_eq!(fresh[2].title, "Other device");
    calendar.move_occurrence(&request(), &server, &fresh[2], at(9, 16), at(9, 17), now).unwrap();
    let latest = standin.get("project", "weekly.ics").unwrap();
    assert_eq!(latest.matches("BEGIN:VEVENT").count(), 3);
    assert!(latest.contains("X-KEPT:yes"));

    let (read_only, server, kept) = support::calendar(SERIES, true);
    let mut calendar = Calendar::open(approval(), Access::MoveOccurrence, kept, first, zone).unwrap();
    read_only.asked();
    assert_eq!(calendar.move_occurrence(&request(), &server, &week[0], week[0].start.clone(), week[0].end.clone(), now), Err(Error::ReadOnly));
    assert!(read_only.asked().is_empty());
}

#[test]
fn availability_hides_all_details_and_clips_the_edges_of_the_week() {
    let standin = olo_calendar::standin::Standin::offline("rae@example.test");
    standin.add_calendar("work", "Work", None);
    standin.put("work", "series.ics", SERIES);
    standin.put("work", "away.ics", "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:away\nDTSTART;VALUE=DATE:20260304\nDTEND;VALUE=DATE:20260306\nSUMMARY:Off site\nEND:VEVENT\nEND:VCALENDAR\n");
    standin.put("work", "notes.ics", "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:note\nDTSTART:20260306T103000\nDTEND:20260306T113000\nSUMMARY:Pat\nTRANSP:TRANSPARENT\nEND:VEVENT\nEND:VCALENDAR\n");
    let source = standin.kept("rae").remove(0);
    let first = date(2026, 3, 5);
    let calendar = Calendar::open(approval(), Access::Meetings, source.clone(), first, TimeZone::UTC).unwrap();
    let Week::Meetings(all) = calendar.week(&request()).unwrap() else { panic!() };
    assert!(matches!(all[0].start, When::Date(_)));
    assert!(matches!(all[1].start, When::Floating(_)));
    assert!(matches!(all[2].start, When::Zoned(_)));
    let narrow = Calendar::open(approval(), Access::Availability, source, first, TimeZone::UTC).unwrap();
    let Week::Availability { busy, free } = narrow.week(&request()).unwrap() else { panic!() };
    assert_eq!(busy.len(), 4);
    assert_eq!(busy[0].start, first.at(0, 0, 0, 0).to_zoned(TimeZone::UTC).unwrap().timestamp().as_millisecond());
    assert_eq!(busy[0].end, free[0].start);
    let mut projection = Projection::new(API_VERSION, &principal()).unwrap();
    projection.attach(narrow.grant()).unwrap();
    assert_eq!(projection.read("Meeting", None, None, &[]).err(), Some(Error::Denied));
    for name in ["title", "summary", "notes", "description", "person", "attendees", "alias.title", "start.title"] {
        let error = projection.read("Busy", None, None, &[name]).err().unwrap();
        assert_eq!(error, Error::Denied);
        assert!(!error.to_string().contains(name));
    }
    let rows = projection.read("Busy", None, Some((busy[0].start, busy[0].end)), &["start", "end"]).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].body, json!({"start": busy[0].start, "end": busy[0].end}));
    assert!(projection.read("Busy", Some(all[0].id()), None, &[]).unwrap().is_empty());
}

#[test]
#[ignore = "live: IMAP and SMTP stand-ins over loopback"]
fn mail_uses_one_mailbox_and_never_retries_an_unconfirmed_send() {
    let dir = tempdir().unwrap();
    let (store, account, mut inbox) = support::mail(&dir.path().join("cache"));
    let mailbox = Mailbox::open(approval(), store.clone(), account.clone(), None, &inbox).unwrap();
    let first = mailbox.refresh(&request(), false, NOW).unwrap();
    assert_eq!(first.conversations.len(), 1);
    assert!(!first.partial);
    let one = &first.conversations[0].messages[0];
    assert_eq!(one.summary.subject, "Atlas brief");
    let foreign = Account { provider: Provider::Fastmail, address: account.address.clone() };
    let mut reply = one.summary.clone();
    reply.subject = "Shared name, private mailbox".into();
    store.save_summaries(&foreign.id(), "INBOX", &[reply.clone()]).unwrap();
    store.save_summaries(&account.id(), "Other", &[reply]).unwrap();
    inbox.exists += 2;
    store.save_folders(&account.id(), &[inbox.clone()]).unwrap();
    let cached = mailbox.refresh(&request(), true, NOW).unwrap();
    assert!(cached.partial && cached.offline);
    assert_eq!(cached.conversations.len(), 1);
    assert_eq!(cached.conversations[0].messages[0].id, one.id);
    assert_eq!(cached.conversations[0].subject, "Atlas brief");
    inbox.validity += 1;
    store.save_folders(&account.id(), &[inbox]).unwrap();
    assert_eq!(mailbox.refresh(&request(), false, NOW).err(), Some(Error::Replaced));

    let receipts = dir.path().join("receipts");
    let drafts = |access| Drafts::new(approval(), store.clone(), account.clone(), None, &receipts, access);
    let reader = drafts(mail::Access::Open);
    let editor = drafts(mail::Access::Save);
    let mut draft = reader.open(&request(), None).unwrap();
    assert!(store.drafts().is_empty());
    draft.to = "pat@example.test".into();
    draft.subject = "Atlas review".into();
    draft.text = "See you Friday.".into();
    assert_eq!(editor.open(&request(), None).err(), Some(Error::Denied));
    assert_eq!(reader.save(&request(), &draft, NOW).err(), Some(Error::ReadOnly));
    let saved = editor.save(&request(), &draft, NOW).unwrap();
    assert_eq!(editor.save(&request(), &saved, NOW + 1).unwrap().revision(), saved.revision());
    let reopened = reader.open(&request(), Some(saved.id())).unwrap();
    assert_eq!(reopened.text, draft.text);
    assert_eq!(editor.save(&request(), &draft, NOW).err(), Some(Error::Conflict));
    assert_eq!(editor.send(&request(), &saved, |_, _| panic!()), Err(Error::ReadOnly));
    let other = Drafts::new(approval(), store.clone(), foreign.clone(), None, &receipts, mail::Access::Open);
    assert_eq!(other.open(&request(), Some(saved.id())).err(), Some(Error::Missing));
    let other = Drafts::new(approval(), store.clone(), foreign, None, &receipts, mail::Access::Send);
    assert_eq!(other.send(&request(), &saved, |_, _| panic!()), Err(Error::Denied));
    let smtp = standin::Smtp::start();
    assert!(smtp.sent().is_empty());
    let submit = |account: &Account, mail: &compose::Outgoing| {
        smtp::send_at(&smtp::Submission::Plain(smtp.address()), account, &Auth::Password(standin::PASSWORD.into()), &account.address, &mail.recipients(), &compose::message(mail))
    };
    let sender = drafts(mail::Access::Send);
    assert_eq!(sender.save(&request(), &draft, NOW).err(), Some(Error::ReadOnly));
    let lost = sender.send(&request(), &saved, |a, m| {
        submit(a, m).unwrap();
        Err("Reply lost after SMTP accepted the message".into())
    });
    assert_eq!(lost, Ok(Delivery::Uncertain));
    drop(sender);
    let restarted = drafts(mail::Access::Send);
    assert_eq!(restarted.send(&request(), &reopened, |_, _| panic!()), Ok(Delivery::Uncertain));
    assert_eq!(smtp.sent().len(), 1);
    let mut next = reader.open(&request(), None).unwrap();
    next.to = draft.to;
    next.text = "New message".into();
    let second = editor.save(&request(), &next, NOW).unwrap();
    assert_eq!(restarted.send(&request(), &second, submit), Ok(Delivery::Sent));
    assert_eq!(restarted.send(&request(), &second, |_, _| panic!()), Ok(Delivery::Sent));
    assert_eq!(smtp.sent().len(), 2);
    assert_eq!(reader.open(&request(), Some(second.id())).err(), Some(Error::Missing));
}

#[test]
fn closing_a_view_cancels_its_worker_and_drops_the_in_flight_result() {
    let scratch = tempdir().unwrap();
    fs::write(scratch.path().join("report"), "draft").unwrap();
    let mut folder = Folder::open(approval(), scratch.path()).unwrap();
    let grant = folder.grant().clone();
    let (progress, started) = mpsc::sync_channel(1);
    let (ready, projected) = mpsc::sync_channel(1);
    let (release, resume) = mpsc::sync_channel(1);
    let (done, received) = mpsc::sync_channel(1);
    let call = request().with_progress(move |count| {
        progress.try_send(count).unwrap();
    });
    let mut projection = Projection::new(API_VERSION, &principal()).unwrap();
    projection.attach(&grant).unwrap();
    grant
        .dispatch(
            &call,
            move |r| {
                folder.refresh(r)?;
                let rows = projection.read("Document", None, None, &[])?;
                ready.send(()).unwrap();
                resume.recv_timeout(HANG_GUARD).expect("the test did not release the worker");
                Ok(rows)
            },
            move |result| {
                done.send(result).unwrap();
            },
        )
        .unwrap();
    projected.recv_timeout(HANG_GUARD).expect("folder did not finish projecting rows");
    assert_eq!(started.try_recv().unwrap(), 1);
    assert_eq!(grant.dispatch(&request(), |_| Ok(()), |_| panic!()), Err(Error::RateLimited));
    call.cancel();
    release.send(()).unwrap();
    assert_eq!(received.recv_timeout(HANG_GUARD).unwrap().err(), Some(Error::Cancelled));
}

fn test_account() -> Account {
    Account { provider: Provider::Gmail, address: "rae@example.test".into() }
}

#[test]
fn mailbox_copies_with_one_message_id_keep_their_own_uids_and_flags() {
    let temp = tempdir().unwrap();
    let store = olo_mail::Store::at(temp.path().join("cache"));
    let account = test_account();
    let folder = olo_mail::Folder { name: "INBOX".into(), validity: 1, exists: 2, ..Default::default() };
    let first = olo_mail::Summary { id: "shared@example.test".into(), uid: 8, subject: "Proofs".into(), ..Default::default() };
    let mut other = olo_mail::Summary { uid: 9, subject: "Updated proofs".into(), ..first.clone() };
    other.flags.seen = true;
    store.save_folders(&account.id(), std::slice::from_ref(&folder)).unwrap();
    store.save_summaries(&account.id(), &folder.name, &[first.clone(), other.clone()]).unwrap();
    let mailbox = Mailbox::open(approval(), store, account, None, &folder).unwrap();
    let mail = mailbox.refresh(&request(), false, NOW).unwrap();
    assert!(!mail.partial);
    assert_eq!(mail.conversations.len(), 1);
    let copies = &mail.conversations[0].messages;
    assert_eq!(copies.len(), 2);
    assert_ne!(copies[0].id, copies[1].id);
    assert_eq!(copies[0].summary, first);
    assert_eq!(copies[1].summary, other);
    let mut projection = Projection::new(API_VERSION, &principal()).unwrap();
    projection.attach(mailbox.grant()).unwrap();
    let rows = projection.read("Message", None, None, &["subject", "read"]).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].body["read"], false);
    assert_eq!(rows[1].body["read"], true);
    assert_eq!(rows[1].body["subject"], "Updated proofs");
}

fn mail_fixture(root: &std::path::Path) -> (olo_mail::Store, Drafts, Drafts, mail::Compose) {
    let store = olo_mail::Store::at(root.join("mail"));
    let drafts = |access| Drafts::new(approval(), store.clone(), test_account(), None, &root.join("receipts"), access);
    let reader = drafts(mail::Access::Open);
    let sender = drafts(mail::Access::Send);
    let mut draft = reader.open(&request(), None).unwrap();
    draft.to = "pat@example.test".into();
    draft.text = "Blue cover".into();
    let saved = drafts(mail::Access::Save).save(&request(), &draft, NOW).unwrap();
    (store, reader, sender, saved)
}

#[test]
fn a_send_receipt_applies_only_to_the_saved_revision() {
    for accepted in [true, false] {
        let temp = tempdir().unwrap();
        let (store, reader, sender, saved) = mail_fixture(temp.path());
        let mut changed = store.drafts().remove(0);
        changed.rev = olo_mail::store::new_rev();
        changed.text = "Green cover".into();
        let expected = if accepted { Delivery::Sent } else { Delivery::Uncertain };
        let sent = sender.send(&request(), &saved, |_, _| {
            store.save_draft(&changed).unwrap();
            if accepted { Ok(()) } else { Err("Lost reply".into()) }
        });
        assert_eq!(sent, Ok(expected));
        let current = reader.open(&request(), Some(saved.id())).unwrap();
        assert_eq!(current.text, "Green cover");
        let next = Drafts::new(approval(), store.clone(), test_account(), None, &temp.path().join("receipts"), mail::Access::Send);
        assert_eq!(next.send(&request(), &current, |_, _| panic!("sent a newer revision")), Err(Error::Conflict));
        assert_eq!(next.send(&request(), &saved, |_, _| panic!("sent the old revision twice")), sent);
        assert_eq!(store.drafts(), [changed]);
    }
}

#[test]
fn a_cancelled_send_keeps_the_transport_result() {
    let temp = tempdir().unwrap();
    let (_, _, sender, saved) = mail_fixture(temp.path());
    let call = request();
    let delivery = sender.send(&call, &saved, |_, _| {
        call.cancel();
        Ok(())
    });
    assert_eq!(delivery, Ok(Delivery::Sent));
    assert_eq!(sender.send(&request(), &saved, |_, _| panic!()), delivery);
}

#[test]
fn a_worker_returns_the_delivery_outcome_even_after_revocation() {
    for accepted in [true, false] {
        let temp = tempdir().unwrap();
        let (_, _, sender, saved) = mail_fixture(temp.path());
        let grant = sender.grant().clone();
        let (tx, rx) = mpsc::sync_channel(1);
        grant
            .dispatch(
                &request(),
                move |call| {
                    sender.send(call, &saved, |_, _| {
                        sender.grant().revoke();
                        if accepted { Ok(()) } else { Err("Lost reply".into()) }
                    })
                },
                move |result| tx.send(result).unwrap(),
            )
            .unwrap();
        assert_eq!(rx.recv_timeout(HANG_GUARD).unwrap(), Ok(if accepted { Delivery::Sent } else { Delivery::Uncertain }));
    }
}

#[test]
fn cancellation_after_submission_cannot_hide_a_receipt_write_failure() {
    let temp = tempdir().unwrap();
    let (_, _, sender, saved) = mail_fixture(temp.path());
    let grant = sender.grant().clone();
    let receipts = temp.path().join("receipts");
    let claimed = temp.path().join("claimed");
    let (tx, rx) = mpsc::sync_channel(1);
    grant
        .dispatch(
            &request(),
            move |call| {
                sender.send(call, &saved, |_, _| {
                    fs::rename(receipts, claimed).unwrap();
                    call.cancel();
                    Ok(())
                })
            },
            move |result| tx.send(result).unwrap(),
        )
        .unwrap();
    assert_eq!(rx.recv_timeout(HANG_GUARD).unwrap(), Err(Error::Uncertain));
}

fn local_calendar(files: &[(&str, &str)]) -> Calendar {
    let standin = olo_calendar::standin::Standin::offline("rae@example.test");
    standin.add_calendar("project", "Project", None);
    for (name, body) in files {
        standin.put("project", name, body);
    }
    let source = standin.kept("rae").remove(0);
    let zone = TimeZone::get("America/Los_Angeles").unwrap();
    Calendar::open(approval(), Access::MoveOccurrence, source, date(2026, 3, 5), zone).unwrap()
}

#[test]
fn floating_times_keep_the_authored_clock_in_a_daylight_saving_gap() {
    let original = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:gap\nSUMMARY:Single\nDTSTART:20260308T023000\nDTEND:20260308T044500\nEND:VEVENT\nEND:VCALENDAR\n";
    let repeats = original.replace("UID:gap", "UID:series").replace("Single", "Repeat").replace("20260308", "20260307").replace("END:VEVENT", "RRULE:FREQ=DAILY;COUNT=2\nEND:VEVENT");
    let changed = repeats
        .replace("UID:series", "UID:exception")
        .replace("END:VCALENDAR", "BEGIN:VEVENT\nUID:exception\nRECURRENCE-ID:20260307T023000\nSUMMARY:Override\nDTSTART:20260308T021500\nDTEND:20260308T024500\nEND:VEVENT\nEND:VCALENDAR");
    let calendar = local_calendar(&[("one.ics", original), ("two.ics", &repeats), ("three.ics", &changed)]);
    let Week::Meetings(all) = calendar.week(&request()).unwrap() else { panic!() };
    let mut projection = Projection::new(API_VERSION, &principal()).unwrap();
    projection.attach(calendar.grant()).unwrap();
    let gap = date(2026, 3, 8);
    for (title, start, end) in [("Single", (2, 30), (4, 45)), ("Repeat", (2, 30), (4, 45)), ("Override", (2, 15), (2, 45))] {
        let meeting = all.iter().find(|m| m.title == title && m.start.local().date() == gap).unwrap();
        assert_eq!(meeting.start, When::Floating(gap.at(start.0, start.1, 0, 0)), "{title}");
        assert_eq!(meeting.end, When::Floating(gap.at(end.0, end.1, 0, 0)), "{title}");
        let row = projection.read("Meeting", Some(meeting.id()), None, &["startsAt", "endsAt"]).unwrap().remove(0);
        assert_eq!(row.body["startsAt"], meeting.start.local().to_string());
        assert_eq!(row.body["endsAt"], meeting.end.local().to_string());
        if title != "Single" {
            let mut preview = projection.preview().unwrap();
            preview.simulate("Meeting", meeting.id(), &json!({"start":row.body["start"],"end":row.body["end"]})).unwrap();
            let copy = preview.read("Meeting").unwrap().into_iter().find(|r| r.id == meeting.id()).unwrap();
            assert_eq!(copy.body, row.body);
        }
    }
}

#[test]
fn a_meeting_preview_rejects_invalid_moves_and_updates_both_clock_forms() {
    let day = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:holiday\nSUMMARY:Holiday\nDTSTART;VALUE=DATE:20260305\nDTEND;VALUE=DATE:20260306\nRRULE:FREQ=DAILY;COUNT=2\nEND:VEVENT\nEND:VCALENDAR\n";
    let single = day.replace("UID:holiday", "UID:single").replace("Holiday", "Single").replace("RRULE:FREQ=DAILY;COUNT=2\n", "");
    let calendar = local_calendar(&[("day.ics", day), ("single.ics", &single), ("studio.ics", SERIES)]);
    let Week::Meetings(all) = calendar.week(&request()).unwrap() else { panic!() };
    let mut projection = Projection::new(API_VERSION, &principal()).unwrap();
    projection.attach(calendar.grant()).unwrap();
    let mut copy = projection.preview().unwrap();
    let key = |name: &str| all.iter().find(|m| m.title == name).unwrap().id();
    let zone = TimeZone::get("America/Los_Angeles").unwrap();
    let at = |d, h| date(2026, 3, d).at(h, 0, 0, 0).to_zoned(zone.clone()).unwrap();
    let propose = |from: jiff::Zoned, to: jiff::Zoned| json!({"start":from.timestamp().as_millisecond(), "end":to.timestamp().as_millisecond()});
    let next = propose(at(8, 0), at(9, 0));
    assert_eq!(copy.simulate("Meeting", key("Single"), &next), Err(Error::ReadOnly));
    for patch in [propose(at(6, 1), at(7, 0)), propose(at(6, 0), at(7, 2)), propose(at(4, 0), at(5, 0)), propose(at(11, 0), at(13, 0))] {
        assert_eq!(copy.simulate("Meeting", key("Holiday"), &patch), Err(Error::Invalid));
    }
    copy.simulate("Meeting", key("Holiday"), &next).unwrap();
    let shift = propose(at(8, 11), at(8, 12));
    copy.simulate("Meeting", key("Private review"), &shift).unwrap();
    let rows = copy.read("Meeting").unwrap();
    let projected = |name: &str| &rows.iter().find(|row| row.id == key(name)).unwrap().body;
    let holiday = projected("Holiday");
    assert_eq!(holiday["startsAt"], "2026-03-08");
    assert_eq!(holiday["endsAt"], "2026-03-09");
    assert_eq!(holiday["end"].as_i64().unwrap() - holiday["start"].as_i64().unwrap(), 23 * 3_600_000);
    assert_eq!(projected("Private review")["startsAt"], at(8, 11).to_string());
    assert_eq!(projected("Private review")["endsAt"], at(8, 12).to_string());
    let original = projection.read("Meeting", Some(key("Holiday")), None, &[]).unwrap();
    assert_eq!(original[0].body["startsAt"], "2026-03-05");
}

#[test]
fn folder_bursts_match_a_fresh_projection_without_changing_previews() -> anyhow::Result<()> {
    let deadline = Instant::now() + HANG_GUARD;
    for fields in [None, Some(vec!["name".into()]), Some(vec!["bytes".into()])] {
        let scratch = tempdir()?;
        let root = scratch.path().join("work");
        fs::create_dir(&root)?;
        for name in ["a.md", "d.md", "e.md", "z.md"] {
            fs::write(root.join(name), name)?;
        }
        let open = || -> anyhow::Result<_> {
            let mut folder = Folder::open(Approval { fields: fields.clone(), ..approval() }, &root)?;
            let mut projection = Projection::new(API_VERSION, &principal())?;
            projection.attach(folder.grant())?;
            let (wake, events) = mpsc::sync_channel(1);
            folder.watch(&request(), move || {
                let _ = wake.try_send(());
            })?;
            folder.refresh(&request())?;
            Ok((folder, projection, events))
        };
        let (mut folder, live, events) = open()?;
        let read = |view: &Projection| view.read("Document", None, None, &[]);
        let original = read(&live)?;
        let copy = live.preview()?;
        let (changed, updates) = mpsc::channel();
        let _subscription = live.subscribe(move |kind| {
            let _ = changed.send(kind);
        })?;
        let wait = || events.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        let mut sync = |notify: bool| -> anyhow::Result<()> {
            let (_other, fresh, _) = open()?;
            let expected = read(&fresh)?;
            let mut before = read(&live)?;
            assert_eq!(before != expected, notify);
            loop {
                folder.sync(&request())?;
                let after = read(&live)?;
                assert!(copy.read("Document")? == original);
                assert_eq!(updates.try_recv().ok(), (before != after).then_some("Document"));
                assert!(updates.try_recv().is_err());
                if after == expected {
                    return Ok(());
                }
                before = after;
                wait()?;
            }
        };
        fs::write(root.join("a.md"), "longer text")?;
        wait()?;
        sync(fields.as_ref().is_none_or(|allowed| allowed[0] == "bytes"))?;
        fs::rename(root.join("z.md"), root.join("b.md"))?;
        wait()?;
        sync(fields.as_ref().is_none_or(|allowed| allowed[0] == "name"))?;
        // Force the watcher to deliver the rename before the remaining
        // changes. The first sync can see only part of the final listing.
        fs::rename(root.join("e.md"), root.join("d.md"))?;
        wait()?;
        fs::write(root.join("c.md"), "new")?;
        fs::write(root.join("aa.md"), "new")?;
        fs::remove_file(root.join("a.md"))?;
        sync(true)?;
        fs::write(scratch.path().join("next"), "new")?;
        fs::rename(scratch.path().join("next"), root.join("c.md"))?;
        wait()?;
        sync(true)?;
        live.revoke("Document")?;
        assert_eq!(folder.sync(&request()), Err(Error::Denied));
        assert!(read(&live)?.is_empty());
        assert_eq!(copy.read("Document").err(), Some(Error::Denied));
    }
    Ok(())
}
