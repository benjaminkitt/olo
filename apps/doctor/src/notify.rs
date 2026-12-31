//! At login: the session runs `olo-doctor --watch` beside Deskbar. After
//! the session has settled it looks the computer over, and when there is
//! a problem the person hasn't been told about it says so in a
//! notification, whose click opens Olo Doctor. A problem is told once;
//! one fixed and back later is told again. Then it follows the Wi-Fi
//! healer's report (`/run/olo/wifi-heal.json`, written by the root
//! service, apps/wifi-heal), by inotify, and tells of each time it reset
//! the Wi-Fi chip, and what came of it. (`--notify` is the look alone.)
//! The same look has what Olo suggests (suggest.rs), and each suggestion
//! is told once ever (its click opens Olo Doctor too): one not taken
//! stays in the window, untold again, and "Update brush" after "Use
//! brush" is another. A suggestion with nothing to apply yet (brush
//! before Olo's build of it) waits to be told until it has. What's
//! ignored is never told.
//! And it follows the crash reports Olo's programs leave (`olo_crash`,
//! by inotify on their folder): each new one told once ("Viewer
//! crashed", what and in which thread), a click opening Logs on that
//! program's lines around it.

use std::{collections::BTreeSet, os::unix::fs::DirBuilderExt as _, path::PathBuf, sync::mpsc, time::Duration};

use olo_kit::words::{count, tr};
use olo_kit_base::notify::{Note, NoteEvent, NoteId, Notifier};
use serde::{Deserialize, Serialize};

use crate::checks::{self, Finding, Severity};

/// Long enough for the displays, Deskbar and login items to be up.
const SETTLE: Duration = Duration::from_secs(20);
/// How often it looks again after (Ben: "run periodically like on startup
/// and then maybe every 15 mins"): a look reads sysfs and asks systemd
/// and PackageKit (its cached lists), a few hundred milliseconds of a
/// background thread four times an hour.
const EVERY: Duration = Duration::from_secs(15 * 60);

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Told {
    ids: BTreeSet<String>,
    /// The latest of the Wi-Fi healer's resets told of (its time).
    heals: u64,
    /// The suggestions told of (`told_as`), never forgotten.
    suggested: BTreeSet<String>,
    /// Crash reports told of (their file names; one gone is forgotten).
    crashes: BTreeSet<String>,
}

/// The Wi-Fi healer's report, as much as is told of it.
const HEAL_REPORT: &str = "/run/olo/wifi-heal.json";

#[derive(Default, Deserialize)]
#[serde(default)]
struct Heals {
    heals: Vec<Heal>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Heal {
    at: u64,
    /// What was reset: a network interface, or a Bluetooth controller
    /// ("hci0").
    interface: String,
    driver: String,
    why: String,
    rejoined: Option<String>,
    error: Option<String>,
}

fn told_path() -> PathBuf {
    olo_xdg::state_dir().join("doctor.json")
}

/// The problems to tell of now, and what is remembered as told after.
fn news<'a>(findings: &'a [Finding], told: &Told) -> (Vec<&'a Finding>, Told) {
    let problems: Vec<&Finding> = findings.iter().filter(|f| f.severity.is_problem()).collect();
    let new = problems.iter().filter(|f| !told.ids.contains(&f.id)).copied().collect();
    // What isn't found now is forgotten, to be told again if it comes back.
    (new, Told { ids: problems.iter().map(|f| f.id.clone()).collect(), heals: told.heals, suggested: told.suggested.clone(), crashes: told.crashes.clone() })
}

/// What a suggestion is remembered as told by: its id and title, so a
/// different suggestion under one id ("Update brush") is told too.
fn told_as(f: &Finding) -> String {
    format!("{}\t{}", f.id, f.title)
}

/// The suggestions to tell of now (each once ever, once it can be
/// applied), what's told added to `told`.
fn new_suggestions<'a>(findings: &'a [Finding], told: &mut Told) -> Vec<&'a Finding> {
    findings.iter().filter(|f| f.severity == Severity::Suggestion && f.fix.is_some() && told.suggested.insert(told_as(f))).collect()
}

fn read_told() -> Told {
    olo_kit_base::store::load(&told_path()).unwrap_or_default()
}

fn write_told(told: &Told) {
    let _ = olo_kit_base::store::write(&told_path(), &serde_json::to_vec(told).unwrap_or_default());
}

fn open_doctor() {
    let exe = std::env::current_exe().map(|p| PathBuf::from(p.to_string_lossy().trim_end_matches(" (deleted)"))).unwrap_or_else(|_| "olo-doctor".into());
    let _ = olo_xdg::open::spawn_app(&[exe.into_os_string()], "olo.doctor");
}

/// The background watcher has no window to follow language changes.
/// Ask when there is news, on the worker already preparing the note.
fn note_language() {
    if let Some(settings) = olo_kit_base::settings::current() {
        olo_kit::words::start(&settings.language);
    }
}

fn finding_note(report: &checks::Report, findings: &[&Finding]) -> Note {
    let n = findings.len() as u64;
    let (summary, icon) = match findings.first().map(|f| f.severity) {
        Some(Severity::Suggestion) => (count(n, "Olo has a suggestion", "Olo has {n} suggestions"), "suggestions"),
        Some(Severity::Critical) if n == 1 => (tr("Olo Doctor found a critical problem").to_owned(), "doctor"),
        _ => (count(n, "Olo Doctor found a problem", "Olo Doctor found {n} problems"), "doctor"),
    };
    let body = findings.iter().map(|f| report.shown_detail(&f.title).unwrap_or_else(|| crate::app::curled(&f.title))).collect::<Vec<_>>().join("\n");
    Note::new(summary).body(body).icon(icon).action("default", tr("Show")).action("show", tr("Show in Olo Doctor"))
}

/// Tell of the suggestions in `findings` not told before (one note,
/// the suggestion box its picture).
fn tell_suggestions(notes: &Notifier, report: &checks::Report) {
    let mut told = read_told();
    let new = new_suggestions(&report.findings, &mut told);
    if new.is_empty() {
        return;
    }
    write_told(&told);
    note_language();
    notes.show(None, finding_note(report, &new));
}

/// What's waiting in Olo Doctor, as Deskbar's red dot and Notifications'
/// "Waiting in apps" say: its critical problems and problems, not what's
/// only recommended or suggested, nor what's ignored (`report`'s
/// findings are what's left once those are set aside). Said by the
/// watcher at each look, and by the window at each of its own and at
/// each Ignore, so a problem fixed or ignored there isn't "1 waiting"
/// until the watcher's next look (Ben, 2026-11-19: "olo doctor still has
/// a red dot even after i've looked at the app and chosen something for
/// all the feedback").
pub fn waiting(report: &checks::Report) -> u32 {
    report.findings.iter().filter(|f| crate::network::problem(report, &f.id).is_none() && matches!(f.severity, Severity::Critical | Severity::Problem)).count() as u32
}

/// Look the computer over, and tell of problems not told before (and,
/// `suggestions`, of suggestions); whether a problem was told.
fn look(notes: &Notifier, suggestions: bool) -> bool {
    let report = checks::look_for_watcher();
    // (What's wrong now, as the app's unread count: Deskbar's red dot
    // beside Olo Doctor while its window is open.)
    notes.badge(waiting(&report));
    let mut told = read_told();
    let (new, remember) = news(&report.findings, &told);
    // Something new wrong: Olo Doctor's window's tab gets the red dot, if
    // it's open, until it's looked at.
    if !new.is_empty() {
        olo_kit::unread::mark_app("olo.doctor", true, true);
    }
    told.ids = remember.ids;
    write_told(&told);
    if suggestions {
        tell_suggestions(notes, &report);
    }
    if new.is_empty() {
        return false;
    }
    note_language();
    notes.show(None, finding_note(&report, &new));
    true
}

const DESKBAR_ALERT: &str = "olo.doctor.deskbar";

fn services_socket() -> PathBuf {
    olo_protocol::services::socket_path(&olo_xdg::runtime_dir(), &olo_xdg::display_name())
}

/// The initial list and every change, including a fresh list after a session upgrade.
fn deskbar_failures(path: &std::path::Path) -> std::io::Result<impl Iterator<Item = bool> + use<>> {
    use olo_protocol::services::{Said, State};
    use std::io::{BufRead, BufReader, Write};
    let mut stream = std::os::unix::net::UnixStream::connect(path)?;
    stream.write_all(b"{\"do\":\"watch\"}\n")?;
    Ok(BufReader::new(stream).lines().map_while(Result::ok).map_while(|line| {
        let Said::Services { services } = serde_json::from_str(&line).ok()? else { return None };
        Some(services.iter().any(|s| s.program == "olo-deskbar" && s.state == State::GaveUp && !s.retry_pending))
    }))
}

/// Start one alert on entering GaveUp, even if Doctor started after Deskbar failed.
/// Use our own executable. An older Doctor would take an unknown flag for a launch.
fn watch_deskbar(path: PathBuf, mut stopped: bool, mut alert: impl FnMut()) {
    loop {
        let mut watch = match deskbar_failures(&path) {
            Ok(watch) => watch,
            Err(_) => {
                // Older sessions replace the socket at upgrade. Subscribe before
                // trying again so a new socket cannot escape notice.
                let (tx, rx) = mpsc::channel();
                let Some(_watch) = olo_kit_base::watch::watch([path.clone()], move |_| {
                    let _ = tx.send(());
                }) else {
                    return;
                };
                let Ok(watch) = deskbar_failures(&path) else {
                    if rx.recv().is_err() {
                        return;
                    }
                    continue;
                };
                watch
            }
        };
        // A peer that does not understand Watch cannot tell us about Deskbar.
        let Some(first) = watch.next() else { return };
        for failed in std::iter::once(first).chain(watch) {
            if failed && !stopped {
                alert();
            }
            stopped = failed;
        }
    }
}

/// This window must work without Deskbar, even if Doctor is already open.
pub(crate) fn deskbar_stopped() {
    if !olo_xdg::session::real() {
        return;
    }
    // An upgrade can leave the previous watcher's alert on this
    // display. restore::claim reaps it. Give it a chance to close
    // before checking whether this display still needs a warning.
    if let Some(pid) = olo_kit::instance::running_pid(DESKBAR_ALERT) {
        let (done, wait) = mpsc::channel();
        std::thread::spawn(move || {
            olo_kit::instance::wait_for_exit(pid);
            let _ = done.send(());
        });
        if wait.recv_timeout(Duration::from_secs(5)).is_err() {
            return;
        }
    }
    let Ok(mut watch) = deskbar_failures(&services_socket()) else { return };
    if watch.next() != Some(true) {
        return;
    }
    let Some(listener) = olo_kit::instance::Listener::new(DESKBAR_ALERT) else { return };
    olo_kit::run(DESKBAR_ALERT, move |app| {
        listener.listen(olo_kit::proxy());
        // A manual start, an upgrade or logout cancels the warning,
        // including one still waiting for the screen to unlock.
        std::thread::spawn(move || {
            for stopped in watch {
                if !stopped {
                    break;
                }
            }
            olo_kit::quit();
        });
        struct Unlocked;
        let proxy = olo_kit::proxy();
        std::thread::spawn(move || {
            if olo_protocol::Client::connect().is_ok_and(unlocked) {
                proxy.send(Unlocked);
            } else {
                olo_kit::quit();
            }
        });
        olo_kit::message_handler(app, |msg, _| {
            if msg.is::<Unlocked>() {
                let text = olo_kit::tr!("Deskbar stopped. Olo tried five times to restart it. In Services, select Deskbar to see its log or start it again.");
                olo_kit::widgets::open_app_alert("Olo Doctor", "warning", text, &["Close", olo_kit::tr!("Open Services")], |choice| {
                    if choice == Some(1)
                        && let Some(program) = olo_xdg::find_program("olo-preferences")
                    {
                        let _ = olo_xdg::open::spawn_app(&[program.into(), "services".into()], "olo.preferences");
                    }
                });
            }
        });
    });
}

fn unlocked(mut c: olo_protocol::Client) -> bool {
    use olo_protocol::{Event, EventKind, Reply, Request};
    // Subscribe before asking so an unlock cannot slip between the two.
    if c.subscribe_to(&[EventKind::Power]).is_err() && c.subscribe().is_err() {
        return false;
    }
    loop {
        // An unlock in the queue may already have been followed by another lock.
        let Ok(Reply::Power { status }) = c.request(&Request::PowerStatus) else { return false };
        if !status.locked {
            return true;
        }
        loop {
            match c.read() {
                Ok(Reply::Event { event: Event::PowerChanged { status } }) if !status.locked => break,
                Ok(_) => {}
                Err(_) => return false,
            }
        }
    }
}

/// Crashes at most told one by one in a look; more are one note.
const CRASHES_AT_ONCE: usize = 3;

/// The crashes to tell of (not told before), what's told then (those
/// still there).
fn new_crashes(all: &[crate::crashes::Crash], told: &Told) -> (Vec<crate::crashes::Crash>, BTreeSet<String>) {
    // One notification for a burst. Keep every report in --crashes. The Services watch handles repeated failures.
    let mut previous = None;
    let mut new = Vec::new();
    for crash in all.iter().rev() {
        if crash.program == "olo-deskbar" && previous.replace(crash.at_ms).is_some_and(|at| crash.at_ms.saturating_sub(at) < 60_000) {
            continue;
        }
        if !told.crashes.contains(&crash.file) {
            new.push(crash.clone());
        }
    }
    new.reverse();
    (new, all.iter().map(|c| c.file.clone()).collect())
}

/// Which crash each crash note is, for its click.
type Shown = std::sync::Arc<std::sync::Mutex<std::collections::HashMap<NoteId, crate::crashes::Crash>>>;

/// Tell of the crashes not told before.
fn tell_crashes(notes: &Notifier, shown: &Shown) {
    let all = crate::crashes::list();
    let mut told = read_told();
    let (new, remember) = new_crashes(&all, &told);
    if new.is_empty() && remember == told.crashes {
        return;
    }
    told.crashes = remember;
    write_told(&told);
    if new.is_empty() {
        return;
    }
    note_language();
    if new.len() > CRASHES_AT_ONCE {
        let names: BTreeSet<String> = new.iter().map(|c| crate::crashes::shown_name(&c.program).to_owned()).collect();
        let body = names.into_iter().collect::<Vec<_>>().join(", ");
        let id = notes.show(None, Note::new(count(new.len() as u64, "1 crash", "{n} crashes")).body(body).icon("doctor").action("default", tr("Show")).action("show", tr("Show in Logs")));
        shown.lock().unwrap_or_else(|e| e.into_inner()).insert(id, new[0].clone());
        return;
    }
    for c in new {
        let note = Note::new(olo_kit::tr!("{} crashed", crate::crashes::shown_name(&c.program)))
            .body(crate::crashes::shown_summary(&c))
            .icon(crate::crashes::icon(&c.program))
            .action("default", tr("Show"))
            .action("show", tr("Show in Logs"));
        let id = notes.show(None, note);
        shown.lock().unwrap_or_else(|e| e.into_inner()).insert(id, c);
    }
}

/// Logs, on the program's lines around the crash.
fn open_logs(c: &crate::crashes::Crash) {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    let beside = std::env::current_exe().ok().map(|p| PathBuf::from(p.to_string_lossy().trim_end_matches(" (deleted)")).with_file_name("olo-logs"));
    let exe = beside.filter(|p| p.is_file()).unwrap_or_else(|| "olo-logs".into());
    let _ = olo_xdg::open::spawn_app(&[exe.into_os_string(), "--query".into(), crate::crashes::logs_query(c, now).into()], "olo.logs");
}

fn heal_note(h: &Heal) -> Option<Note> {
    let bluetooth = h.interface.starts_with("hci") || h.driver.starts_with("bt");
    let note = match (&h.rejoined, &h.error) {
        (Some(_), _) if bluetooth => Note::new(tr("Olo fixed Bluetooth")).body(olo_kit::tr!("Bluetooth’s hardware had stopped answering ({}). Olo started it again: devices connect again.", h.why)),
        (Some(network), _) => Note::new(tr("Olo fixed the Wi-Fi")).body(olo_kit::tr!("The Wi-Fi chip had stopped joining networks ({}). Olo started it again and joined {}.", h.why, network)),
        (None, Some(e)) if bluetooth => Note::new(tr("Bluetooth isn’t answering")).body(format!("{e}.")),
        (None, Some(e)) => Note::new(tr("Wi-Fi couldn’t join")).body(format!("{e}.")),
        (None, None) => return None,
    };
    Some(note.icon("doctor").action("default", tr("Show")))
}

/// What the healer did since last told (Wi-Fi's or Bluetooth's), in a
/// notification each.
fn tell_heals(notes: &Notifier) {
    let Some(report) = std::fs::read_to_string(HEAL_REPORT).ok().and_then(|t| serde_json::from_str::<Heals>(&t).ok()) else { return };
    let mut told = read_told();
    let since = told.heals;
    let mut pending = report.heals.iter().filter(|h| h.at > since).peekable();
    if pending.peek().is_none() {
        return;
    }
    note_language();
    for h in pending {
        // Wait for an outcome before recording the reset as told.
        let Some(note) = heal_note(h) else { return };
        notes.show(None, note);
        told.heals = h.at;
        write_told(&told);
    }
}

/// The session's: the look, then the Wi-Fi healer's news, for as long as
/// the session runs.
pub fn watch() -> ! {
    // An upgrade keeps the Doctor and Logs children launched from notifications.
    olo_kit_base::restore::claim();
    // (What it has told is on disk: the new version tells nothing again.)
    olo_kit_base::restore::exec_on_upgrade();
    if olo_xdg::session::real() {
        // Keep reading Services while the previous window closes. One
        // pending alert suffices. It checks again whether Deskbar is down.
        let (alert, pending) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            // An alert can survive our upgrade. Counting the initial
            // list as another failure would reopen it on Close.
            let open = olo_kit::instance::running(DESKBAR_ALERT);
            watch_deskbar(services_socket(), open, || {
                let _ = alert.try_send(());
            });
        });
        std::thread::spawn(move || {
            for () in pending {
                let _ = std::process::Command::new("/proc/self/exe").arg("--deskbar-stopped").status();
            }
        });
    }
    let (tx, rx) = mpsc::channel();
    let notes = Notifier::with_events("Olo Doctor", "olo-doctor", move |e| {
        let _ = tx.send(e);
    });
    std::thread::spawn(move || {
        for e in rx {
            if let NoteEvent::Action { .. } = e {
                open_doctor();
            }
        }
    });
    let shown: Shown = Shown::default();
    let crash_notes = Notifier::with_events("Olo Doctor", "olo-doctor", {
        let shown = shown.clone();
        move |e| {
            if let NoteEvent::Action { id, .. } = e {
                let c = shown.lock().unwrap_or_else(|e| e.into_inner()).get(&id).cloned();
                if let Some(c) = c {
                    open_logs(&c);
                }
            }
        }
    });
    std::thread::sleep(SETTLE);
    look(&notes, true);
    tell_heals(&notes);
    // Crashes as they're reported (the folder made, so it can be
    // watched before the first: private, as the first would make it).
    let crashes_dir = olo_crash::dir();
    let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&crashes_dir);
    let _crash_watch = olo_crash::open_report_dir(&crashes_dir).and_then(|_folder| {
        let notes = crash_notes.clone();
        let visible = shown.clone();
        olo_kit_base::watch::watch([crashes_dir], move |_| tell_crashes(&notes, &visible))
    });
    tell_crashes(&crash_notes, &shown);
    let watching = notes.clone();
    let _watch = olo_kit_base::watch::watch([PathBuf::from(HEAL_REPORT)], move |_| tell_heals(&watching));
    // Then again every quarter of an hour: a problem that came since is
    // told, and Deskbar's tray follows what's found.
    loop {
        std::thread::sleep(EVERY);
        look(&notes, true);
    }
}

pub fn run() {
    std::thread::sleep(SETTLE);
    let (tx, rx) = mpsc::channel();
    let notes = Notifier::with_events("Olo Doctor", "olo-doctor", move |e| {
        let _ = tx.send(e);
    });
    if !look(&notes, false) {
        return;
    }
    // Blocked here (nothing polled) until the person answers or it goes.
    while let Ok(e) = rx.recv() {
        match e {
            NoteEvent::Action { .. } => return open_doctor(),
            NoteEvent::Closed { .. } => return,
            NoteEvent::Replied { .. } => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checks::Severity;

    #[test]
    fn deskbar_alerts_once_per_failure_across_service_lists() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        // Doctor starts after a failure, with or without an alert
        // from the previous version. A new Watch connection alone
        // must not repeat it. A later failure must still raise one.
        for (open, expected) in [(false, 2), (true, 1)] {
            let dir = crate::test_dir::with_limit("services-", 90);
            let path = dir.path().join("services");
            let listener = UnixListener::bind(&path).unwrap();
            let guard = Duration::from_secs(75);
            let (done, wait) = mpsc::channel();
            std::thread::spawn(move || {
                let mut alerts = 0;
                watch_deskbar(path, open, || alerts += 1);
                done.send(alerts).unwrap();
            });
            let server = std::thread::spawn(move || {
                let down = ("gave_up", false);
                let retry = ("gave_up", true);
                for states in [&[down, down][..], &[down, ("stopped", false), retry], &[retry, ("running", false), down, down], &[]] {
                    let (mut stream, _) = listener.accept().unwrap();
                    stream.set_read_timeout(Some(guard)).unwrap();
                    let line = BufReader::new(&stream).lines().next().unwrap().unwrap();
                    assert_eq!(serde_json::from_str::<olo_protocol::services::Ask>(&line).unwrap(), olo_protocol::services::Ask::Watch);
                    for &(state, pending) in states {
                        let mut bar = serde_json::json!({"program":"olo-deskbar", "pid":0, "state":state});
                        if pending {
                            bar["retry_pending"] = true.into();
                        }
                        writeln!(stream, "{}", serde_json::json!({"type":"services", "services":[bar]})).unwrap();
                    }
                }
            });
            assert_eq!(wait.recv_timeout(guard).expect("Doctor never finished reading service changes"), expected);
            server.join().unwrap();
        }
    }

    #[test]
    fn the_deskbar_alert_waits_through_a_second_lock() {
        use olo_protocol::{Client, Event, PowerStatus, Reply, Request};
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        let dir = crate::test_dir::with_limit("power-", 90);
        let path = dir.path().join("ipc");
        let listener = UnixListener::bind(&path).unwrap();
        let guard = Duration::from_secs(75);
        let client = Client::connect_to(&path).unwrap().answers_within(guard);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(guard)).unwrap();
            let mut requests = BufReader::new(stream.try_clone().unwrap()).lines();
            let mut ask = || serde_json::from_str::<Request>(&requests.next().unwrap().unwrap()).unwrap();
            let mut send = |reply: Reply| writeln!(stream, "{}", serde_json::to_string(&reply).unwrap()).unwrap();
            // An older server only knows the subscription to all events.
            assert!(matches!(ask(), Request::SubscribeTo { .. }));
            send(Reply::Error { message: "unknown request".into() });
            assert!(matches!(ask(), Request::Subscribe));
            send(Reply::Ok);
            let power = |locked| PowerStatus { locked, ..Default::default() };
            let change = |locked| Reply::Event { event: Event::PowerChanged { status: power(locked) } };
            assert!(matches!(ask(), Request::PowerStatus));
            send(Reply::Power { status: power(true) });
            send(change(false));
            send(change(true));
            assert!(matches!(ask(), Request::PowerStatus));
            send(Reply::Power { status: power(true) });
            send(change(false));
            assert!(matches!(ask(), Request::PowerStatus));
            send(Reply::Power { status: power(false) });
        });
        assert!(unlocked(client));
        server.join().unwrap();
    }

    fn finding(id: &str, severity: Severity) -> Finding {
        Finding { id: id.into(), severity, title: id.into(), detail: String::new(), fix: None }
    }

    #[test]
    fn doctor_notes_follow_the_language_and_keep_names_actions_and_history() {
        crate::test_language::in_language("de", || {
            use checks::Detail::{Data, Phrase, Said};
            let mut report = checks::Report::default();
            let dock = Finding { title: "Pat's Dock is plugged in but not allowed".into(), ..finding("thunderbolt:0-1", Severity::Problem) };
            let fan = Finding { title: "The Cooler fan profile isn't in force".into(), ..finding("fans:driver", Severity::Problem) };
            report.describe(&dock.title, Phrase("{} is plugged in but not allowed", vec![Data("Pat's Dock".into())]));
            report.describe(&fan.title, Phrase("The {} fan profile isn't in force", vec![Said("Cooler".into())]));
            report.findings.extend([dock.clone(), fan.clone()]);
            let shown = crate::app::shown(&report, "de");
            let translated = finding_note(&report, &[&dock, &fan]);
            for title in ["Noch nicht zugelassen (Pat's Dock)", "Das Lüfterprofil „Kühler“ ist nicht aktiv"] {
                assert!(shown.contains(title), "{shown}");
                assert!(translated.body.contains(title), "{}", translated.body);
            }
            let issue = Finding { title: "rtkit isn't running".into(), ..finding("rtkit", Severity::Problem) };
            let other = finding("example", Severity::Problem);
            let old = told_as(&issue);
            let note = finding_note(&report, &[&issue, &other]);
            assert_eq!(note.summary, "Olo Doctor hat 2 Probleme gefunden");
            assert_eq!(note.body, "rtkit läuft nicht\nexample");
            assert_eq!(note.actions, [("default".to_owned(), "Zeigen".to_owned()), ("show".to_owned(), "In Olo Doctor anzeigen".to_owned())]);
            let heal = Heal { why: "error 27".into(), rejoined: Some("O'Neil".into()), ..Default::default() };
            let note = heal_note(&heal).unwrap();
            assert_eq!(note.summary, "Olo hat das WLAN repariert");
            assert!(note.body.contains("error 27") && note.body.contains("O'Neil"), "{}", note.body);
            olo_kit::words::set("en");
            assert_eq!(finding_note(&report, &[&issue]).summary, "Olo Doctor found a problem");
            assert_eq!(finding_note(&report, &[&dock]).body, dock.title);
            assert_eq!(told_as(&issue), old);
        });
    }

    /// What's waiting: the critical and the problems; what's recommended
    /// or suggested isn't, nor what's ignored.
    #[test]
    fn only_problems_are_waiting() {
        let mut r = checks::Report::default();
        r.findings = vec![finding("c", Severity::Critical), finding("p", Severity::Problem), finding("a", Severity::Advice), finding("s", Severity::Suggestion)];
        assert_eq!(waiting(&r), 2);
        r.move_ignored("p", true);
        assert_eq!(waiting(&r), 1, "ignored, it isn't waiting");
        r.move_ignored("c", true);
        assert_eq!(waiting(&r), 0);
    }

    #[test]
    fn problems_are_told_once_and_again_when_they_come_back() {
        let now = [finding("remapper:keyd", Severity::Problem), finding("login", Severity::Advice), finding("rule:input", Severity::Critical), finding("tool:just", Severity::Suggestion)];
        let told = Told { ids: ["remapper:keyd".to_owned(), "autosuspend:3-1.1".to_owned()].into(), ..Told::default() };
        let (new, remember) = news(&now, &told);
        assert_eq!(new.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(), ["rule:input"], "keyd was told; advice never is");
        assert_eq!(remember.ids, ["remapper:keyd".to_owned(), "rule:input".to_owned()].into(), "the receiver's, gone, is forgotten");
        let (new, _) = news(&now, &remember);
        assert!(new.is_empty());
    }

    #[test]
    fn a_suggestion_is_told_once_ever() {
        use crate::checks::Fix;
        let applicable = |id: &str, title: &str| Finding {
            id: id.into(),
            severity: Severity::Suggestion,
            title: title.into(),
            detail: String::new(),
            fix: Some(Fix { label: "Do".into(), root: false, steps: vec![] }),
        };
        let mut told = Told::default();
        let mut fixable_problem = applicable("rtkit", "rtkit isn't running");
        fixable_problem.severity = Severity::Problem;
        let now = [applicable("tool:just", "Install just"), applicable("brush-shell", "Use brush as your shell"), finding("tool:uv", Severity::Suggestion), fixable_problem];
        let new = new_suggestions(&now, &mut told);
        assert_eq!(new.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(), ["tool:just", "brush-shell"], "uv has nothing to apply yet; a problem isn't a suggestion");
        assert!(new_suggestions(&now, &mut told).is_empty(), "told once");
        // Gone (installed) and back: not told again.
        assert!(new_suggestions(&now[..1], &mut told).is_empty());
        assert!(new_suggestions(&now, &mut told).is_empty());
        // Another suggestion under brush's id is.
        let update = [applicable("brush-shell", "Update brush")];
        assert_eq!(new_suggestions(&update, &mut told).len(), 1);
        // A problem's look keeps what's been suggested.
        let (_, remember) = news(&[], &told);
        assert_eq!(remember.suggested, told.suggested);
    }

    #[test]
    fn a_crash_is_told_once_and_forgotten_when_its_report_goes() {
        let crash = |file: &str| crate::crashes::Crash {
            file: file.into(),
            path: file.into(),
            program: "olo-viewer".into(),
            pid: 1,
            at_ms: 0,
            started_ms: 0,
            kind: "panic".into(),
            thread: "main".into(),
            what: "boom".into(),
            place: String::new(),
            backtrace: String::new(),
        };
        let mut told = Told::default();
        let (new, remember) = new_crashes(&[crash("a.json"), crash("b.json")], &told);
        assert_eq!(new.len(), 2);
        told.crashes = remember;
        let (new, remember) = new_crashes(&[crash("b.json"), crash("c.json")], &told);
        assert_eq!(new.iter().map(|c| c.file.as_str()).collect::<Vec<_>>(), ["c.json"], "b was told");
        assert_eq!(remember, ["b.json".to_owned(), "c.json".to_owned()].into(), "a's report went: forgotten");

        let bar = |file, at_ms| crate::crashes::Crash { program: "olo-deskbar".into(), at_ms, ..crash(file) };
        let burst = [bar("second", 2000), bar("first", 1000)];
        let (new, crashes) = new_crashes(&burst, &Told::default());
        assert_eq!(new.len(), 1);
        let more = [bar("later", 63000), crash("viewer"), bar("third", 3000), burst[0].clone()];
        let (new, remembered) = new_crashes(&more, &Told { crashes, ..Told::default() });
        assert_eq!(new.iter().map(|c| c.file.as_str()).collect::<Vec<_>>(), ["later", "viewer"]);
        assert_eq!(remembered.len(), more.len());
    }
}
