//! Each writer exits without unwinding. The parent keeps the native sources
//! and servers alive and opens new adapters to check the result.

use std::{
    cell::Cell,
    env, fs,
    os::unix::{fs::PermissionsExt, process::ExitStatusExt},
    path::Path,
    process,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use jiff::{Timestamp, civil::date, tz::TimeZone};
use olo_calendar::{dav, event::When, standin::Standin, store::Kept};
use olo_mail::{Account, Auth, Provider, Store, compose, smtp, standin};
use olo_todo::{
    item::{self, ToDo},
    store::{self, Book},
};
use rustix::process::{DumpableBehavior, Resource, Rlimit, Signal, set_dumpable_behavior, setrlimit};
use serde::{Deserialize, Serialize};
use tempfile::tempdir;

use crate::{
    Approval, Error, Principal, Request,
    calendar::{self, Calendar, Meeting, Week},
    mail::{self, Compose, Delivery, Drafts},
    tasks::{Edit, Tasks},
};

const NOW: i64 = 1_772_625_600;
const WRITER: &str = "OTALK_PROVIDER_TEST_WRITER";
const ISOLATED: &str = "OTALK_PROVIDER_TEST_ISOLATED";
const INTERRUPTED: i32 = 86;
const PARTIAL: u64 = 16;
const ACCOUNT: &str = "rae@example.test";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Cut {
    TaskPartial,
    TaskWritten,
    TaskSynced,
    TaskRenamed,
    ListSynced,
    BeforeDraftSave,
    DraftPartial,
    DraftRenameDenied,
    DraftSyncDenied,
    DraftSaved,
    ReceiptFolder,
    ClaimPartial,
    ClaimStaged,
    ClaimPublished,
    ClaimSynced,
    SmtpAccepted,
    ReplyLost,
    SentPartial,
    SentStaged,
    SentPublished,
    SentSynced,
    DraftRemoved,
    BeforePut,
    PutLost,
    PutReplyLost,
    AfterPut,
}

impl Cut {
    fn draft_mode(self) -> Option<u32> {
        match self {
            Self::DraftRenameDenied => Some(0o500),
            Self::DraftSyncDenied => Some(0o300),
            _ => None,
        }
    }
}

thread_local! {
    static STOP: Cell<Option<Cut>> = const { Cell::new(None) };
}

pub(crate) fn interrupt(point: Cut) {
    if STOP.get() == Some(point) {
        process::exit(INTERRUPTED);
    }
}

// Wait until the provider has read the old draft and checked its revision.
// Mail can sync the temporary file under .new in both cases. The directory
// mode blocks either the rename or opening drafts for the final sync.
pub(crate) fn before_draft_save(store: &Store) {
    use rustix::thread::{CapabilitySet, capabilities, set_capabilities};
    interrupt(Cut::BeforeDraftSave);
    let Some(mode) = STOP.get().and_then(Cut::draft_mode) else { return };
    // Even a privileged test runner must respect the directory mode.
    let mut caps = capabilities(None).unwrap();
    let bypass = CapabilitySet::DAC_OVERRIDE | CapabilitySet::DAC_READ_SEARCH;
    if caps.effective.intersects(bypass) {
        caps.effective.remove(bypass);
        set_capabilities(None, caps).unwrap();
    }
    fs::set_permissions(store.root().join("drafts"), fs::Permissions::from_mode(mode)).unwrap();
}

fn child() -> Result<Option<(Cut, u16)>> {
    if env::var_os(ISOLATED).is_none() {
        return Ok(None);
    }
    let Some(spec) = env::var_os(WRITER) else { return Ok(None) };
    let (point, port) = serde_json::from_str(&spec.to_string_lossy())?;
    STOP.set(Some(point));
    if matches!(point, Cut::TaskPartial | Cut::DraftPartial | Cut::ClaimPartial) {
        limit_write()?;
    }
    Ok(Some((point, port)))
}

// Only the writer child takes this limit. The kernel stops it during
// write_all, before the provider or native Mail can remove its temp file.
fn limit_write() -> Result<()> {
    set_dumpable_behavior(DumpableBehavior::NotDumpable)?;
    setrlimit(Resource::Fsize, Rlimit { current: Some(PARTIAL), maximum: Some(PARTIAL) })?;
    Ok(())
}

fn isolated(test: &str, root: &Path) -> Result<process::Command> {
    let mut command = process::Command::new(env::current_exe()?);
    command.args(["--include-ignored", "--exact", test]).current_dir(root).env_clear().env("HOME", root).env("TMPDIR", root).env(ISOLATED, "1");
    Ok(command)
}

fn stop_writer(test: &str, root: &Path, point: Cut, port: u16) -> Result<()> {
    let output = isolated(test, root)?.env(WRITER, serde_json::to_string(&(point, port))?).output()?;
    if let Some(mode) = point.draft_mode() {
        let dir = root.join("mail/drafts");
        let actual = fs::metadata(&dir)?.permissions().mode() & 0o777;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        assert_eq!(actual, mode);
        assert!(fs::read_dir(root.join("mail/.new"))?.next().is_none());
    }
    let scratch = match point {
        Cut::TaskPartial => Some("work"),
        Cut::DraftPartial => Some("mail/.new"),
        Cut::ClaimPartial | Cut::SentPartial => Some("receipts"),
        _ => None,
    };
    if let Some(scratch) = scratch {
        assert_eq!(output.status.signal(), Some(Signal::XFSZ.as_raw()), "{point:?} {output:?}");
        let mut lengths = Vec::new();
        for entry in fs::read_dir(root.join(scratch))? {
            lengths.push(entry?.metadata()?.len());
        }
        assert!(lengths.contains(&PARTIAL), "No partial write at {point:?}.");
    } else {
        assert_eq!(output.status.code(), Some(INTERRUPTED), "{point:?} {output:?}");
    }
    Ok(())
}

fn approval() -> Approval {
    let principal = Principal { app: "planner".into(), revision: "1".into(), layer: None, caller: String::new() };
    Approval { principal, fields: None, expires: None, calls_per_minute: 40 }
}

fn request() -> Request {
    Request::new(&approval().principal, Duration::from_secs(60))
}

fn tasks(root: &Path) -> Result<Tasks> {
    Ok(Tasks::open(approval(), root, &["work"], true)?)
}

fn edit() -> Edit {
    Edit { title: Some("Corrected proof".into()), notes: Some("Keep the first page.\nPrint two copies.".into()) }
}

#[test]
fn task_replacement() -> Result<()> {
    let now = Timestamp::from_second(NOW)?;
    if child()?.is_some() {
        let tasks = tasks(&env::current_dir()?)?;
        let original = tasks.refresh(&request())?.remove(0);
        tasks.edit(&request(), &original, edit(), now)?;
        bail!("The writer missed the task interruption.");
    }
    for point in [Cut::TaskPartial, Cut::TaskWritten, Cut::TaskSynced, Cut::TaskRenamed, Cut::ListSynced] {
        let dir = tempdir()?;
        let root = dir.path();
        let path = store::create(root, "work", &ToDo::new("proof", "First proof"))?;
        let old = fs::read_to_string(&path)?.replace("END:VTODO", "X-STUDIO:ink\r\nEND:VTODO");
        fs::write(&path, &old)?;
        let original = tasks(root)?.refresh(&request())?.remove(0);
        let mut proposed = original.data().clone();
        proposed.title = edit().title.unwrap();
        proposed.notes = edit().notes.unwrap();
        let new = item::rewrite(&old, original.data(), &proposed, now).context("The new task must fit the original file.")?;
        assert_ne!(old, new);

        stop_writer("recovery::task_replacement", root, point, 0)?;
        let expected = if matches!(point, Cut::TaskPartial | Cut::TaskWritten | Cut::TaskSynced) { &old } else { &new };
        assert_eq!(&fs::read_to_string(&path)?, expected, "{point:?}");
        let restarted = tasks(root)?;
        let rows = restarted.refresh(&request())?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].link().id(), original.link().id());
        assert_eq!(rows[0].data(), &item::read_file(expected).unwrap().0);
        assert_eq!(Book::load(root).item("proof").unwrap().todo, *rows[0].data());
        restarted.edit(&request(), &original, edit(), now)?;
        assert_eq!(fs::read_to_string(&path)?, new);
    }
    Ok(())
}

fn drafts(root: &Path, access: mail::Access) -> Drafts {
    let account = Account { provider: Provider::Gmail, address: ACCOUNT.into() };
    Drafts::new(approval(), Store::at(root.join("mail")), account, None, &root.join("receipts"), access)
}

fn saved_draft(root: &Path) -> Result<Compose> {
    let mut draft = drafts(root, mail::Access::Open).open(&request(), None)?;
    draft.to = "pat@example.test".into();
    draft.subject = "Proofs".into();
    draft.text = "First proof".into();
    Ok(drafts(root, mail::Access::Save).save(&request(), &draft, NOW)?)
}

fn reopen(root: &Path) -> Result<Compose> {
    let rows = Store::at(root.join("mail")).drafts();
    assert_eq!(rows.len(), 1);
    Ok(drafts(root, mail::Access::Open).open(&request(), Some(&rows[0].id))?)
}

#[test]
fn draft_replacement() -> Result<()> {
    if let Some((point, _)) = child()? {
        let root = env::current_dir()?;
        let mut draft = reopen(&root)?;
        draft.subject = "Second proof".into();
        draft.text = "Corrections on page two.".into();
        let result = drafts(&root, mail::Access::Save).save(&request(), &draft, NOW + 1);
        if point.draft_mode().is_some() {
            assert_eq!(result.as_ref().err(), Some(&Error::Denied));
            interrupt(point);
        }
        result?;
        bail!("The writer missed the draft interruption.");
    }
    for point in [Cut::BeforeDraftSave, Cut::DraftPartial, Cut::DraftRenameDenied, Cut::DraftSyncDenied, Cut::DraftSaved] {
        let dir = tempdir()?;
        let root = dir.path();
        let before = saved_draft(root)?;
        let store = Store::at(root.join("mail"));
        let mut expected = store.drafts().remove(0);
        stop_writer("recovery::draft_replacement", root, point, 0)?;
        let after = reopen(root)?;
        assert_eq!(after.to, before.to);
        assert_eq!(after.id(), before.id());
        let replaced = matches!(point, Cut::DraftSyncDenied | Cut::DraftSaved);
        if replaced {
            assert_ne!(after.revision(), before.revision());
            expected.rev = after.revision();
            expected.saved = NOW + 1;
            expected.subject = "Second proof".into();
            expected.text = "Corrections on page two.".into();
        }
        assert_eq!(store.drafts(), [expected], "{point:?}");
        let editor = drafts(root, mail::Access::Save);
        if !replaced {
            let mut retry = before.clone();
            retry.text = "Retry after reopening.".into();
            editor.save(&request(), &retry, NOW + 2)?;
        }
        let latest = store.drafts();
        assert_eq!(editor.save(&request(), &before, NOW + 3).err(), Some(Error::Conflict));
        assert_eq!(store.drafts(), latest);
    }
    Ok(())
}

fn submit(port: u16, account: &Account, message: &compose::Outgoing) -> Result<(), String> {
    let server = smtp::Submission::Plain(format!("127.0.0.1:{port}"));
    smtp::send_at(&server, account, &Auth::Password(standin::PASSWORD.into()), &account.address, &message.recipients(), &compose::message(message))
}

#[test]
#[ignore = "live: SMTP stand-in over loopback"]
fn smtp_delivery() -> Result<()> {
    if let Some((point, port)) = child()? {
        let root = env::current_dir()?;
        let draft = reopen(&root)?;
        let sent = drafts(&root, mail::Access::Send).send(&request(), &draft, |account, message| {
            submit(port, account, message).unwrap();
            interrupt(Cut::SmtpAccepted);
            if point == Cut::SentPartial {
                limit_write().unwrap();
            }
            if point == Cut::ReplyLost { Err("Lost reply".into()) } else { Ok(()) }
        });
        assert_eq!(sent, Ok(Delivery::Uncertain));
        interrupt(Cut::ReplyLost);
        bail!("The writer missed the SMTP interruption.");
    }

    let server = standin::Smtp::start();
    let port = server.address().parse::<std::net::SocketAddr>()?.port();
    for point in [
        Cut::ReceiptFolder,
        Cut::ClaimPartial,
        Cut::ClaimStaged,
        Cut::ClaimPublished,
        Cut::ClaimSynced,
        Cut::SmtpAccepted,
        Cut::ReplyLost,
        Cut::SentPartial,
        Cut::SentStaged,
        Cut::SentPublished,
        Cut::SentSynced,
        Cut::DraftRemoved,
    ] {
        let dir = tempdir()?;
        let root = dir.path();
        let saved = saved_draft(root)?;
        let count = server.sent().len();
        stop_writer("recovery::smtp_delivery", root, point, port)?;
        let claimed = !matches!(point, Cut::ReceiptFolder | Cut::ClaimPartial | Cut::ClaimStaged);
        let waiting = matches!(point, Cut::ClaimPublished | Cut::ClaimSynced);
        let confirmed = matches!(point, Cut::SentPublished | Cut::SentSynced | Cut::DraftRemoved);
        assert_eq!(server.sent().len(), count + usize::from(claimed && !waiting), "{point:?}");
        let reader = drafts(root, mail::Access::Open);
        if point == Cut::DraftRemoved {
            assert_eq!(reader.open(&request(), Some(saved.id())).err(), Some(Error::Missing));
        } else {
            let current = reopen(root)?;
            assert_eq!(current.revision(), saved.revision());
            assert_eq!(current.id(), saved.id());
            assert_eq!(current.text, saved.text);
            if claimed {
                assert_eq!(drafts(root, mail::Access::Save).save(&request(), &current, NOW + 1).err(), Some(Error::Conflict));
            }
        }
        let sender = drafts(root, mail::Access::Send);
        let result = sender.send(&request(), &saved, |account, message| {
            assert!(!claimed, "SMTP was called again after {point:?}.");
            submit(port, account, message)
        })?;
        let expected = if confirmed || !claimed { Delivery::Sent } else { Delivery::Uncertain };
        assert_eq!(result, expected, "{point:?}");
        let again = drafts(root, mail::Access::Send).send(&request(), &saved, |_, _| panic!("Duplicate SMTP attempt after {point:?}."))?;
        assert_eq!(again, expected);
        let deliveries = server.sent();
        assert_eq!(deliveries.len(), count + usize::from(!waiting));
        if !waiting {
            let delivered = &deliveries[count];
            assert!(delivered.data.contains(saved.id()));
            assert_eq!(delivered.to, [saved.to]);
        }
    }
    Ok(())
}

const SERIES: &str = "BEGIN:VCALENDAR
VERSION:2.0
BEGIN:VEVENT
UID:proof
SUMMARY:Proofs
DTSTART:20260304T090000
DTEND:20260304T100000
RRULE:FREQ=DAILY;COUNT=2
X-STUDIO:ink
END:VEVENT
END:VCALENDAR
";

fn source(port: u16) -> (dav::Server, Kept) {
    let server = dav::Server::new(dav::Auth::Basic { user: ACCOUNT.into(), password: "standin".into() });
    let collection = server.calendars(&format!("http://127.0.0.1:{port}/")).unwrap().remove(0);
    let mut kept = Kept::new("test", &collection);
    kept.sync(&server).unwrap();
    (server, kept)
}

fn calendar(kept: Kept) -> Result<Calendar> {
    Ok(Calendar::open(approval(), calendar::Access::MoveOccurrence, kept, date(2026, 3, 2), TimeZone::UTC)?)
}

fn meetings(calendar: &Calendar) -> Result<Vec<Meeting>> {
    let Week::Meetings(items) = calendar.week(&request())? else { bail!("Expected meeting details.") };
    assert_eq!(items.len(), 2);
    Ok(items)
}

fn at(day: i8, hour: i8) -> When {
    When::Floating(date(2026, 3, day).at(hour, 0, 0, 0))
}

fn reschedule(calendar: &mut Calendar, server: &dav::Server, item: &Meeting) -> crate::Result<()> {
    calendar.move_occurrence(&request(), server, item, at(5, 11), at(5, 12), Timestamp::from_second(NOW).unwrap())
}

// Lose a complete conditional PUT either before or after the stand-in
// receives it. Both cases look like the same broken connection to otalk.
fn lose_reply(kept: &mut Kept, accept: bool) -> Result<std::sync::mpsc::Receiver<()>> {
    use std::{
        io::{BufRead, BufReader, Read},
        net::TcpListener,
    };
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let (href, item) = kept.items.pop_first().unwrap();
    let tag = item.etag.clone();
    kept.items.insert(format!("http://{}/proof.ics", listener.local_addr()?), item);
    let (done, received) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let stream = listener.accept().unwrap().0;
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut request = BufReader::new(stream);
        let mut lines = (&mut request).lines();
        assert!(lines.next().unwrap().unwrap().starts_with("PUT /proof.ics "));
        let mut length = None;
        let mut condition = None;
        for line in lines {
            let line = line.unwrap();
            if line.is_empty() {
                break;
            }
            let (key, value) = line.split_once(':').unwrap();
            if key.eq_ignore_ascii_case("Content-Length") {
                length = Some(value.trim().parse::<usize>().unwrap());
            } else if key.eq_ignore_ascii_case("If-Match") {
                condition = Some(value.trim().to_owned());
            }
        }
        assert_eq!(condition.as_ref(), Some(&tag));
        let mut body = vec![0; length.filter(|n| (1..=8192).contains(n)).unwrap()];
        request.read_exact(&mut body).unwrap();
        if accept {
            let server = dav::Server::new(dav::Auth::Basic { user: ACCOUNT.into(), password: "standin".into() });
            server.put(&href, str::from_utf8(&body).unwrap(), Some(&tag)).unwrap();
        }
        drop(request);
        done.send(()).unwrap();
    });
    Ok(received)
}

#[test]
#[ignore = "live: CalDAV stand-in over loopback"]
fn occurrence_put() -> Result<()> {
    // Run discovery, the interrupted PUT and recovery without inheriting
    // proxy settings from the process that invoked this test.
    if env::var_os(ISOLATED).is_none() {
        let dir = tempdir()?;
        let output = isolated("recovery::occurrence_put", dir.path())?.output()?;
        assert!(output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"), "{output:?}");
        return Ok(());
    }
    assert!(!env::vars_os().any(|(key, _)| key.to_string_lossy().to_ascii_lowercase().ends_with("_proxy")));
    if let Some((point, port)) = child()? {
        let (server, mut kept) = source(port);
        let lost = matches!(point, Cut::PutLost | Cut::PutReplyLost).then(|| lose_reply(&mut kept, point == Cut::PutReplyLost)).transpose()?;
        let mut calendar = calendar(kept)?;
        let occurrence = meetings(&calendar)?.remove(1);
        let mut projection = crate::Projection::new(crate::API_VERSION, &approval().principal)?;
        projection.attach(calendar.grant())?;
        assert_eq!(projection.read("Meeting", None, None, &[])?.len(), 2);
        let result = reschedule(&mut calendar, &server, &occurrence);
        if let Some(lost) = lost {
            lost.recv_timeout(Duration::from_secs(10))?;
            assert_eq!(result, Err(Error::Uncertain));
            assert!(projection.read("Meeting", None, None, &[])?.is_empty());
            interrupt(point);
        }
        result?;
        bail!("The writer missed the calendar interruption.");
    }
    for point in [Cut::BeforePut, Cut::PutLost, Cut::PutReplyLost, Cut::AfterPut] {
        let dir = tempdir()?;
        let remote = Standin::start(ACCOUNT, "standin");
        remote.add_calendar("work", "Work", None);
        remote.put("work", "proof.ics", SERIES);
        let (server, kept) = source(remote.port);
        let old = meetings(&calendar(kept.clone())?)?;
        stop_writer("recovery::occurrence_put", dir.path(), point, remote.port)?;

        let committed = matches!(point, Cut::AfterPut | Cut::PutReplyLost);
        let received = remote.asked().into_iter().filter(|s| s.starts_with("PUT ")).count();
        assert_eq!(received, usize::from(committed));
        let bytes = remote.get("work", "proof.ics").unwrap();
        if committed {
            assert_eq!(bytes.matches("BEGIN:VEVENT").count(), 2);
            assert!(bytes.contains("RECURRENCE-ID:20260305T090000"));
            assert!(bytes.contains("RRULE:FREQ=DAILY;COUNT=2"));
            assert!(bytes.contains("X-STUDIO:ink"));
        } else {
            assert_eq!(bytes, SERIES);
        }
        let mut restarted = calendar(kept)?;
        restarted.sync(&request(), &server)?;
        let fresh = meetings(&restarted)?;
        assert_eq!(fresh[0].start, old[0].start);
        assert_eq!(fresh[0].end, old[0].end);
        assert_eq!(fresh[1].id(), old[1].id());
        assert_eq!(fresh[1].version() != old[1].version(), committed);
        let hour = if committed { 11 } else { 9 };
        assert_eq!(fresh[1].start, at(5, hour));
        assert_eq!(fresh[1].end, at(5, hour + 1));
        if committed {
            assert_eq!(reschedule(&mut restarted, &server, &old[1]), Err(Error::Conflict));
            reschedule(&mut restarted, &server, &fresh[1])?;
            assert!(!remote.asked().iter().any(|s| s.starts_with("PUT ")));
            assert_eq!(remote.get("work", "proof.ics").unwrap(), bytes);
        }
    }
    Ok(())
}

#[test]
#[ignore = "live: loopback proxy sentinel and CalDAV stand-in"]
fn caldav_never_uses_an_inherited_proxy() -> Result<()> {
    let dir = tempdir()?;
    let sentinel = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let address = format!("http://{}", sentinel.local_addr()?);
    let mut test = isolated("recovery::occurrence_put", dir.path())?;
    test.env_remove(ISOLATED);
    for key in ["http_proxy", "HTTP_PROXY", "https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"] {
        test.env(key, &address);
    }
    let output = test.env("NO_PROXY", "").env("no_proxy", "").output()?;
    sentinel.set_nonblocking(true)?;
    assert_eq!(sentinel.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    assert!(output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"), "{output:?}");
    Ok(())
}
