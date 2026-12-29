use super::*;

/// A note the service gave a new number (it sent the note again as
/// its number before was closing) is closed only by a close of its new
/// number: a close of the one before closes nothing. Before, that close
/// let go of the new number and said the note was closed, and the app's
/// own close of it after did nothing.
#[test]
fn a_close_of_a_notes_number_before_closes_nothing() {
    let mut ids = Ids::default();
    let note = NoteId(7);
    ids.sent(note, 4);
    ids.tokens.insert(4, "token".into());
    ids.sent(note, 9);
    assert_eq!(ids.closed(4), None, "a close of the note's number before closed it");
    assert_eq!((ids.server.get(&note), ids.tokens.get(&4)), (Some(&9), None));
    assert_eq!(ids.closed(9), Some(note));
    assert!(ids.server.is_empty() && ids.ours.is_empty());
}

/// The service that had a note gone from the bus (started again): its numbers are forgotten, and the
/// note is sent anew to whichever service there is, never by a number another note may have now.
#[test]
fn a_service_gone_from_the_bus_has_its_numbers_forgotten() {
    assert!(no_such_peer(&zbus::Error::FDO(Box::new(zbus::fdo::Error::ServiceUnknown(":1.42".into())))));
    assert!(no_such_peer(&zbus::Error::FDO(Box::new(zbus::fdo::Error::NameHasNoOwner(":1.42".into())))));
    assert!(!no_such_peer(&zbus::Error::Failure("refused".into())));
    let ids = Mutex::new(Ids::default());
    {
        let mut i = ids.lock().unwrap();
        i.answered_by(Some(":1.42".into()));
        i.server.insert(NoteId(3), 7);
        i.ours.insert(7, NoteId(3));
    }
    assert_eq!(known(&ids, NoteId(3)), (7, Some(":1.42".to_owned())));
    assert!(forget_if_gone(&ids, Err(zbus::Error::FDO(Box::new(zbus::fdo::Error::ServiceUnknown(":1.42".into()))))).is_ok());
    assert_eq!(known(&ids, NoteId(3)), (0, None));
}

/// The caller can time out before connect returns. A full accept queue
/// must let the worker go too, even if the bus never accepts anything.
#[test]
fn a_put_away_does_not_leave_a_worker_in_a_full_bus_queue() {
    use std::os::{
        fd::AsRawFd as _,
        linux::net::SocketAddrExt as _,
        unix::net::{SocketAddr, UnixListener, UnixStream},
    };
    let thread = std::thread::current();
    let test = thread.name().unwrap();
    let invocation = crate::test_invocation::Invocation { marker: "OLO_TEST_PUT_AWAY", test, args: &["--exact", test, "--nocapture"] };
    if invocation.is_child() {
        let (done, wait) = mpsc::channel();
        let connect = move |deadline| {
            let socket = session_stream(deadline);
            let _ = done.send(());
            socket
        };
        assert!(put_away_via(connect, "olo-screenshot", Duration::from_millis(200), false).is_none());
        wait.recv_timeout(Duration::from_secs(3)).expect("the worker was still waiting for room on the bus");
        return;
    }
    let dir = crate::test_dir::with_limit("notify-", 107 - "/bus".len());
    let path = dir.path().join("bus");
    let file = SocketAddr::from_pathname(&path).unwrap();
    let abstract_name = SocketAddr::from_abstract_name(path.as_os_str().as_encoded_bytes()).unwrap();
    for (kind, address) in [("path", file), ("abstract", abstract_name)] {
        let listener = UnixListener::bind_addr(&address).unwrap();
        // SAFETY: the listener stays open. Linux permits one pending
        // connection with a backlog of zero.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let _first = UnixStream::connect_addr(&address).unwrap();
        let mut app = std::process::Command::new(std::env::current_exe().unwrap());
        app.env_clear().env("HOME", dir.path()).env("XDG_RUNTIME_DIR", dir.path()).env("TMPDIR", dir.path()).env("DBUS_SESSION_BUS_ADDRESS", format!("unix:{kind}={}", path.display()));
        let mut child = invocation.prepare(&mut app).spawn().unwrap();
        assert!(crate::test_child::wait(&mut child, Instant::now() + Duration::from_secs(15)).success(), "{kind}");
    }
}

/// Once the handshake begins, the caller's timeout must close the
/// socket even if the bus never answers.
#[test]
fn a_put_away_given_up_on_keeps_nothing() {
    use std::io::Read as _;
    let (mut bus, client) = std::os::unix::net::UnixStream::pair().unwrap();
    let guard = Duration::from_secs(10);
    bus.set_read_timeout(Some(guard)).unwrap();
    let (done, wait) = mpsc::channel();
    std::thread::spawn(move || done.send(put_away_via(move |_| Ok(client), "olo-screenshot", Duration::from_secs(1), true).is_some()));
    let mut greeting = [0; 5];
    bus.read_exact(&mut greeting).unwrap();
    assert_eq!(&greeting, b"\0AUTH");
    assert!(!wait.recv_timeout(guard).unwrap());
    bus.read_to_end(&mut Vec::new()).expect("the socket was kept open after the caller gave up");
}

#[test]
fn volume_applies_only_to_a_requested_sound_and_never_overrides_silence() {
    use zbus::zvariant::Value;
    let note = Note::new("Ready");
    let (_, _, hints, _) = args(&note, "olo-rex");
    assert!(!hints.contains_key("sound-name") && !hints.contains_key(hint::SOUND_VOLUME));
    let mut note = note.cue("bell", 0.35);
    let (_, _, hints, _) = args(&note, "olo-rex");
    assert_eq!(hints["sound-name"], Value::from("bell"));
    assert_eq!(hints[hint::SOUND_VOLUME], Value::from(35u8));
    note.silent = true;
    for silent in [note, Note::new("Done").cue("bell", 0.0)] {
        let (_, _, hints, _) = args(&silent, "olo-rex");
        assert_eq!(hints["suppress-sound"], Value::from(true));
        assert!(!hints.contains_key("sound-name") && !hints.contains_key(hint::SOUND_VOLUME));
    }
}

#[test]
fn a_live_target_adds_no_launch_arguments_or_urgency() {
    use zbus::zvariant::Value;
    let note = Note::new("Waiting").action("default", "Show Pane");
    let (_, _, normal, _) = args(&note, "olo.otalk.private");
    assert!(!normal.contains_key(hint::LIVE_TARGET));
    let live = note.live_target();
    let (_, _, mut marked, _) = args(&live, "olo.otalk.private");
    assert_eq!(marked.remove(hint::LIVE_TARGET), Some(Value::from(true)));
    assert_eq!(marked, normal);
    assert!(live.shows.is_empty() && live.runs.is_empty());
}

#[test]
fn notify_arguments() {
    let n = Note::progress("Copying", 0.425);
    let (_, actions, hints, timeout) = args(&n, "olo-tracker");
    assert!(actions.is_empty() && timeout == -1);
    assert_eq!(hints["value"], zbus::zvariant::Value::from(43i32));
    assert_eq!(hints["x-olo-type"], zbus::zvariant::Value::from("progress"));
    assert_eq!(hints["transient"], zbus::zvariant::Value::from(true));
    let e = Note::new("Couldn't copy").body("a < b").kind(NoteKind::Error).action("default", "Show");
    let (body, actions, hints, timeout) = args(&e, "olo-tracker");
    assert_eq!(body, "a &lt; b");
    assert_eq!(actions, vec!["default".to_owned(), "Show".to_owned()]);
    assert_eq!((hints["urgency"].clone(), timeout), (zbus::zvariant::Value::from(2u8), 0));
    assert!(!hints.contains_key(hint::ACCENT), "no look unless asked");
    let shot = Note::new("Screenshot").accent([0x25, 0xd3, 0x66]).badge("PNG").field("Size", "1.2 MB").image("/tmp/a.png").size(CardSize::Large);
    let (_, _, hints, _) = args(&shot, "olo-screenshot");
    assert_eq!(hints[hint::ACCENT], zbus::zvariant::Value::from("#25d366"));
    assert_eq!(hints[hint::IMAGE], zbus::zvariant::Value::from("/tmp/a.png"));
    assert_eq!(hints[hint::SIZE], zbus::zvariant::Value::from("large"));
    assert_eq!(hints[hint::FIELDS], zbus::zvariant::Value::from(vec![("Size".to_owned(), "1.2 MB".to_owned())]));
    let chat = Note::new("Ann").body("lunch?").action("default", "Show").reply("Reply to Ann");
    let (_, actions, hints, _) = args(&chat, "olo-telegram");
    assert_eq!(actions, ["default", "Show", "inline-reply", "Reply"]);
    assert_eq!(hints["x-kde-reply-placeholder-text"], zbus::zvariant::Value::from("Reply to Ann"));
    // What shows the thing it's about: only when said.
    assert!(!hints.contains_key(hint::SHOW));
    let agent = Note::new("Claude Code needs your answer").action("default", "Show").shows(["--show-shell", "17"]);
    let (_, _, hints, _) = args(&agent, "olo-terminal");
    assert_eq!(hints[hint::SHOW], zbus::zvariant::Value::from(vec!["--show-shell".to_owned(), "17".to_owned()]));
    assert!(!hints.contains_key(hint::RUNS) && !hints.contains_key(hint::FILE));
    // What each action does once the app has gone (the last said for a key is what's kept), and the file
    // it's about.
    let saved = Note::new("screenshot4.png")
        .image("/p/screenshot4.png")
        .file("/p/screenshot4.png")
        .action("copy", "Copy")
        .runs("copy", ["--saved", "copy"])
        .runs("copy", ["--saved", "copy", "/p/screenshot4.png"])
        .action("delete", "Delete")
        .runs("delete", ["--saved", "delete", "/p/screenshot4.png"]);
    let (_, actions, hints, _) = args(&saved, "olo-screenshot");
    assert_eq!(actions, ["copy", "Copy", "delete", "Delete"]);
    assert_eq!(hints[hint::FILE], zbus::zvariant::Value::from("/p/screenshot4.png"));
    let runs: HashMap<String, Vec<String>> = HashMap::try_from(hints[hint::RUNS].try_clone().unwrap()).unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs["copy"], ["--saved", "copy", "/p/screenshot4.png"]);
    assert_eq!(runs["delete"], ["--saved", "delete", "/p/screenshot4.png"]);
}

/// `sync` is answered by the notifier's thread in its turn, without a connection made for it (a test
/// asks nothing else of it, so no bus is reached: nothing goes to a desktop's notifications), and a
/// notifier whose thread has gone doesn't wait.
#[test]
fn sync_is_answered_in_its_turn() {
    let (to, from) = mpsc::channel();
    let delivery = Delivery::new(Arc::new(|_| {}));
    let thread = std::thread::spawn(move || run(from, delivery, "Screenshot".into(), "olo-screenshot".into()));
    let notes = Notifier { to, next: Arc::new(AtomicU64::new(1)), told: Arc::default() };
    assert!(notes.sync(Duration::from_secs(5)), "sync said nothing");
    assert!(notes.sync(Duration::from_secs(5)));
    let (to, from) = mpsc::channel::<Ask>();
    drop(from);
    assert!(!Notifier { to, next: Arc::new(AtomicU64::new(1)), told: Arc::default() }.sync(Duration::from_secs(5)));
    drop(notes);
    thread.join().unwrap();
}

/// A note that couldn't be sent (no bus to send it on: a test's, which reaches none) is said by the next
/// `sync`, and only by it.
#[test]
fn sync_says_a_note_went_unsent() {
    let (to, from) = mpsc::channel();
    let delivery = Delivery::new(Arc::new(|_| {}));
    let thread = std::thread::spawn(move || serve(from, delivery, "Screenshot".into(), "olo-screenshot".into(), || Err(zbus::Error::Failure("no bus".into()))));
    let notes = Notifier { to, next: Arc::new(AtomicU64::new(1)), told: Arc::default() };
    notes.show(None, Note::new("screenshot1.png"));
    assert!(!notes.sync(Duration::from_secs(5)), "an unsent note was said sent");
    assert!(notes.sync(Duration::from_secs(5)), "nothing asked since");
    drop(notes);
    thread.join().unwrap();
}
