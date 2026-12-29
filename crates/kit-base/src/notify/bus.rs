//! Drive the bus side of the notifier over socket pairs. The client makes
//! the Hello and AddMatch calls that peer connections skip.
use super::tests_seam::{Point, Step};
use super::*;
use std::os::unix::net::UnixStream;
use zbus::blocking::connection::Builder;

// A deadlock guard only. Calls, replies and EOF order the assertions.
const GUARD: Duration = Duration::from_secs(30);

fn notifier(events: Events) -> (Notifier, mpsc::Receiver<UnixStream>) {
    let (sockets, incoming) = mpsc::channel();
    let (to, from) = mpsc::channel();
    let delivery = Delivery::new(events);
    let told = delivery.told.clone();
    std::thread::spawn(move || {
        serve(from, delivery, "Screenshot".into(), "olo-screenshot".into(), || {
            let (a, b) = UnixStream::pair()?;
            sockets.send(a).unwrap();
            Builder::async_io_unix_stream(b).build()
        });
    });
    (Notifier { to, next: Arc::new(AtomicU64::new(1)), told }, incoming)
}

struct Bus {
    socket: UnixStream,
    conn: Connection,
    calls: mpsc::Receiver<zbus::Result<zbus::Message>>,
}

impl Bus {
    fn accept(incoming: &mpsc::Receiver<UnixStream>) -> Self {
        let socket = incoming.recv_timeout(GUARD).unwrap();
        let calls = Builder::async_io_unix_stream(socket.try_clone().unwrap()).server(zbus::Guid::generate()).unwrap().p2p().build_message_iterator().unwrap();
        let conn = Connection::from(&calls);
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for call in calls {
                if tx.send(call).is_err() {
                    break;
                }
            }
        });
        let mut bus = Bus { socket, conn, calls: rx };
        let hello = bus.call("Hello");
        bus.conn.reply(&hello.header(), &":1.8").unwrap();
        bus
    }

    fn call(&mut self, name: &str) -> zbus::Message {
        let call = self.calls.recv_timeout(GUARD).unwrap().unwrap();
        assert_eq!(call.header().member().unwrap().as_str(), name);
        call
    }

    fn subscribe(&mut self) {
        let add = self.call("AddMatch");
        let rule = add.body().deserialize::<String>().unwrap();
        assert!(rule.contains(NAME) && rule.contains(PATH));
        self.conn.reply(&add.header(), &()).unwrap();
    }

    fn notify(&mut self, destination: &str, replaces: u32) -> zbus::Message {
        let note = self.call("Notify");
        assert_eq!(note.header().destination().unwrap().as_str(), destination);
        let body = note.body();
        let args = body.deserialize::<zbus::zvariant::Structure>().unwrap();
        assert_eq!(u32::try_from(&args.fields()[1]).unwrap(), replaces);
        note
    }

    fn answer(&mut self, sender: &str) {
        let note = self.notify(NAME, 0);
        self.conn.send(&zbus::Message::method_return(&note.header()).unwrap().sender(sender).unwrap().build(&7u32).unwrap()).unwrap();
    }

    /// The service's answer to `note`: its number there.
    fn number(&self, note: &zbus::Message, sender: &str, number: u32) {
        self.conn.send(&zbus::Message::method_return(&note.header()).unwrap().sender(sender).unwrap().build(&number).unwrap()).unwrap();
    }

    /// `sender` refuses `call`, as a service does one about a note it has closed.
    fn refuse(&self, call: &zbus::Message, sender: &str) {
        self.conn.send(&zbus::Message::error(&call.header(), "org.freedesktop.DBus.Error.Failed").unwrap().sender(sender).unwrap().build(&()).unwrap()).unwrap();
    }

    /// `sender` did what `call` asked, with nothing to say of it.
    fn done(&self, call: &zbus::Message, sender: &str) {
        self.conn.send(&zbus::Message::method_return(&call.header()).unwrap().sender(sender).unwrap().build(&()).unwrap()).unwrap();
    }

    fn clicked(&self, sender: &str, number: u32, key: &str) {
        self.conn.send(&zbus::Message::signal(PATH, NAME, "ActionInvoked").unwrap().sender(sender).unwrap().build(&(number, key)).unwrap()).unwrap();
    }

    fn closed(&self, sender: &str, number: u32) {
        self.conn.send(&zbus::Message::signal(PATH, NAME, "NotificationClosed").unwrap().sender(sender).unwrap().build(&(number, 2u32)).unwrap()).unwrap();
    }

    fn signal(&self, sender: &str, member: &str, text: &str) {
        let msg = zbus::Message::signal(PATH, NAME, member).unwrap().sender(sender).unwrap().build(&(7u32, text)).unwrap();
        self.conn.send(&msg).unwrap();
    }

    fn disconnected(&mut self) {
        match self.calls.recv_timeout(GUARD) {
            Ok(Err(zbus::Error::InputOutput(_))) | Err(mpsc::RecvTimeoutError::Disconnected) => {}
            Ok(Ok(call)) => panic!("unexpected call on disconnect: {:?}", call.header().member()),
            other => panic!("expected disconnect, got {other:?}"),
        }
    }
}

#[test]
fn capture_waits_on_its_own_connection_and_can_still_ask_an_older_service() {
    for (hold, legacy) in [(true, false), (true, true), (false, true)] {
        let (client, peer) = UnixStream::pair().unwrap();
        let (to, incoming) = mpsc::channel();
        to.send(peer).unwrap();
        let (done, result) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(put_away_via(move |_| Ok(client), "olo-screenshot", GUARD, hold));
        });
        let mut bus = Bus::accept(&incoming);
        let mut call = bus.call(if hold { "BeginCapture" } else { "PutAway" });
        if hold && legacy {
            bus.conn.reply_error(&call.header(), "org.freedesktop.DBus.Error.UnknownMethod", &"older service").unwrap();
            call = bus.call("PutAway");
        }
        assert_eq!(call.body().deserialize::<String>().unwrap(), "olo-screenshot");
        bus.done(&call, ":1.5");
        let capture = result.recv_timeout(GUARD).unwrap().expect("banners hidden");
        drop(capture);
        bus.disconnected();
    }
}

#[test]
fn a_share_waits_for_quiet_and_distinguishes_an_old_service_from_a_refusal() {
    for (error, allowed) in [(None, true), (Some("org.freedesktop.DBus.Error.UnknownMethod"), true), (Some("org.freedesktop.DBus.Error.Failed"), false)] {
        let (client, peer) = UnixStream::pair().unwrap();
        let (to, incoming) = mpsc::channel();
        to.send(peer).unwrap();
        let (done, result) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(wait_via(move |_| Ok(client), GUARD, Barrier::Sharing).is_ok());
        });
        let mut bus = Bus::accept(&incoming);
        let call = bus.call("BeforeSharing");
        if let Some(error) = error {
            bus.conn.reply_error(&call.header(), error, &"the screen is not ready").unwrap();
        } else {
            bus.done(&call, ":1.5");
        }
        assert_eq!(result.recv_timeout(GUARD).unwrap(), allowed);
        bus.disconnected();
    }
}

#[test]
fn a_saved_capture_goes_only_to_the_service_that_can_hide_it() {
    let (notes, incoming) = notifier(Arc::new(|_| {}));
    notes.show_after_capture(Note::new("A capture on an older desktop"));
    let mut bus = Bus::accept(&incoming);
    bus.subscribe();
    let old = bus.call("GetCapabilities");
    bus.conn.send(&zbus::Message::method_return(&old.header()).unwrap().sender(":1.5").unwrap().build(&vec!["body"]).unwrap()).unwrap();
    notes.show(None, Note::new("An ordinary notification"));
    bus.answer(":1.5");
    assert!(notes.sync(GUARD));
    notes.show_after_capture(Note::new("Saved after upgrade"));
    let new = bus.call("GetCapabilities");
    bus.conn.send(&zbus::Message::method_return(&new.header()).unwrap().sender(":1.6").unwrap().build(&vec![olo_protocol::notifications::CAPTURE_HOLD]).unwrap()).unwrap();
    let saved = bus.notify(":1.6", 0);
    bus.number(&saved, ":1.6", 8);
    assert!(notes.sync(GUARD));
    drop(notes);
    bus.disconnected();
}

// Keep reading after EOF so a cleanup call on the dead subscription
// is observable even when the kernel would normally discard it.
#[test]
fn bus_loss_retires_the_subscription_before_another_note() {
    let (events, heard) = mpsc::channel();
    let (notes, incoming) = notifier(Arc::new(move |e| events.send(e).unwrap()));
    let id = notes.show(None, Note::new("Saved"));
    let mut bus = Bus::accept(&incoming);
    bus.subscribe();
    bus.answer(":1.5");
    assert!(notes.sync(GUARD));
    bus.signal(":1.5", "ActivationToken", "old");
    bus.socket.shutdown(std::net::Shutdown::Write).unwrap();
    bus.disconnected();

    // A new bus can reuse both the sender name and the notification ID.
    notes.show(Some(id), Note::new("Saved again"));
    let mut new = Bus::accept(&incoming);
    new.subscribe();
    new.answer(":1.5");
    assert!(notes.sync(GUARD));
    new.signal(":1.5", "ActionInvoked", "copy");
    assert!(matches!(heard.recv_timeout(GUARD).unwrap(), NoteEvent::Action { id: i, token: None, .. } if i == id));
    drop(notes);
    new.disconnected();
    assert!(matches!(heard.recv_timeout(GUARD), Err(mpsc::RecvTimeoutError::Disconnected)), "the listener outlived its connection");
}

#[test]
fn refused_subscription_and_replacement_service() {
    let (events, heard) = mpsc::channel();
    let (notes, incoming) = notifier(Arc::new(move |e| events.send(e).unwrap()));
    let id = notes.show(None, Note::new("Saved"));
    let mut refused = Bus::accept(&incoming);
    let add = refused.call("AddMatch");
    refused.conn.reply_error(&add.header(), "org.freedesktop.DBus.Error.AccessDenied", &"denied").unwrap();
    assert!(!notes.sync(GUARD));
    refused.disconnected();

    // One subscription across all the service changes. Every owner
    // reuses number 7. Only the connection answering Notify can act.
    notes.show(Some(id), Note::new("Saved"));
    let mut bus = Bus::accept(&incoming);
    bus.subscribe();
    bus.answer(":1.5");
    for (old, new) in [(":1.5", ":1.6"), (":1.6", ":1.7")] {
        notes.show(Some(id), Note::new("Update"));
        let update = bus.notify(old, 7);
        bus.conn.reply_error(&update.header(), "org.freedesktop.DBus.Error.NameHasNoOwner", &"gone").unwrap();
        bus.answer(new);
        assert!(notes.sync(GUARD));
        bus.signal(old, "ActionInvoked", "delete");
        let unrelated = zbus::Message::signal("/other", NAME, "ActionInvoked").unwrap().sender(new).unwrap().build(&(7u32, "delete")).unwrap();
        bus.conn.send(&unrelated).unwrap();
        bus.signal(new, "ActionInvoked", "copy");
        assert!(matches!(heard.recv_timeout(GUARD).unwrap(), NoteEvent::Action { id: i, key, .. } if i == id && key == "copy"));
    }
    bus.closed(":1.7", 7);
    assert!(matches!(heard.recv_timeout(GUARD).unwrap(), NoteEvent::Closed { id: i } if i == id));

    // A service that closes the note as its update is about to go, and
    // leaves the bus: the note is still open where the next service shows
    // the update, though with the same number, and closed where none does.
    // Before, the app was never told of the second.
    notes.show(Some(id), Note::new("Saved"));
    bus.answer(":1.7");
    assert!(notes.sync(GUARD));
    for (gone, next) in [(":1.7", Some(":1.9")), (":1.9", None)] {
        let chosen = notes.told.seams.hold(Point::Chosen);
        // (Another program's, after the close: the close is handled once
        // the listener is there.)
        let after = notes.told.seams.hold(Point::Message(":1.6".into()));
        notes.show(Some(id), Note::new("Update"));
        chosen.reached.recv_timeout(GUARD).unwrap();
        bus.closed(gone, 7);
        bus.clicked(":1.6", 7, "another's");
        after.reached.recv_timeout(GUARD).unwrap();
        drop((chosen, after));
        let update = bus.notify(gone, 7);
        bus.conn.reply_error(&update.header(), "org.freedesktop.DBus.Error.NameHasNoOwner", &"gone").unwrap();
        if let Some(next) = next {
            bus.answer(next);
            assert!(notes.delivered(GUARD));
            bus.clicked(next, 7, "copy");
            assert_eq!(heard.recv_timeout(GUARD).unwrap(), clicked(id, "copy"), "a note the next service shows was said closed");
        } else {
            let anew = bus.notify(NAME, 0);
            bus.refuse(&anew, ":1.10");
            assert!(!notes.delivered(GUARD));
            assert_eq!(heard.try_iter().collect::<Vec<_>>(), [NoteEvent::Closed { id }], "a note no service shows wasn't said closed");
        }
    }
    drop(notes);
    bus.disconnected();
    assert!(matches!(heard.recv_timeout(GUARD), Err(mpsc::RecvTimeoutError::Disconnected)));
}

#[test]
fn closing_during_a_callback_keeps_the_next_action() {
    let (events, heard) = mpsc::channel();
    let (resume, paused) = mpsc::channel();
    let paused = Mutex::new(paused);
    let (notes, incoming) = notifier(Arc::new(move |event| {
        let first = matches!(event, NoteEvent::Replied { .. });
        events.send(event).unwrap();
        if first {
            paused.lock().unwrap().recv_timeout(GUARD).unwrap();
        }
    }));
    let id = notes.show(None, Note::new("Message"));
    let mut bus = Bus::accept(&incoming);
    bus.subscribe();
    bus.answer(":1.5");
    assert!(notes.sync(GUARD));
    bus.signal(":1.5", "NotificationReplied", "hello");
    assert!(matches!(heard.recv_timeout(GUARD).unwrap(), NoteEvent::Replied { text, .. } if text == "hello"));

    // The reply to CloseNotification puts both signals in the reader's
    // queue before shutdown. Leave the first callback blocked until EOF.
    bus.signal(":1.5", "ActivationToken", "here");
    bus.signal(":1.5", "ActionInvoked", "open");
    notes.close(id);
    let close = bus.call("CloseNotification");
    bus.conn.reply(&close.header(), &()).unwrap();
    assert!(notes.sync(GUARD));
    drop(notes);
    bus.disconnected();
    resume.send(()).unwrap();
    assert!(matches!(heard.recv_timeout(GUARD).unwrap(), NoteEvent::Action { id: i, key, token: Some(t) } if i == id && key == "open" && t == "here"));
    assert!(matches!(heard.recv_timeout(GUARD), Err(mpsc::RecvTimeoutError::Disconnected)));
}

// A callback the app hasn't returned from holds up no note: another is
// sent, the click the service sent before its number is kept for it, and
// `sync` answers while the first callback still runs; the app hears both
// clicks, in order, once it returns. Before, the listener held the app's
// deliveries across each callback, and the sender waited for it to hand
// over the next note's early click: `sync` hit its guard.
#[test]
fn a_callback_that_waits_holds_up_no_note() {
    const SERVICE: &str = ":1.5";
    let (events, heard) = mpsc::channel();
    let (resume, paused) = mpsc::channel::<()>();
    let paused = Mutex::new(paused);
    let (notes, incoming) = notifier(Arc::new(move |event| {
        let first = matches!(&event, NoteEvent::Action { key, .. } if key == "first");
        events.send(event).unwrap();
        // (Held for longer than the test waits for anything: only the
        // test lets it go.)
        if first {
            let _ = paused.lock().unwrap().recv_timeout(Duration::from_secs(75));
        }
    }));
    let first = notes.show(None, Note::new("Saved"));
    let mut bus = Bus::accept(&incoming);
    bus.subscribe();
    bus.answer(SERVICE);
    assert!(notes.sync(GUARD));
    bus.signal(SERVICE, "ActionInvoked", "first");
    assert_eq!(heard.recv_timeout(GUARD).unwrap(), NoteEvent::Action { id: first, key: "first".into(), token: None });
    // (The app still in its callback for the first.)
    let second = notes.show(None, Note::new("Saved again"));
    let note = bus.notify(NAME, 0);
    bus.clicked(SERVICE, 8, "second");
    bus.number(&note, SERVICE, 8);
    assert!(notes.sync(GUARD), "a note was held up by a callback the app hadn't returned from");
    resume.send(()).unwrap();
    assert_eq!(heard.recv_timeout(GUARD).unwrap(), NoteEvent::Action { id: second, key: "second".into(), token: None });
    drop(notes);
    bus.disconnected();
}

fn clicked(id: NoteId, key: &str) -> NoteEvent {
    NoteEvent::Action { id, key: key.into(), token: None }
}

// What a program about to end is told of its notes (`delivered`), its
// listener held `behind` what the service sent until the sender waits for
// it. One told before the sender waits is told with the listener still
// held: what the app has heard by then is what this leaves it.
fn delivered_from(notes: &Notifier, behind: &tests_seam::Held, (steps, step): (mpsc::Sender<Step>, mpsc::Receiver<Step>)) -> bool {
    let ending = notes.clone();
    std::thread::spawn(move || {
        let _ = steps.send(Step::Delivered(ending.delivered(GUARD)));
    });
    loop {
        match step.recv_timeout(GUARD).expect("neither the sender nor the wait for the notes said anything") {
            // (Let go already where the sender waits again.)
            Step::Waiting => {
                let _ = behind.go.send(());
            }
            Step::Telling => {}
            Step::Delivered(all) => return all,
        }
    }
}

// A click on a note and its close, sent by the service before its answer
// to Notify (the note's number there), reach the app, in order, before a
// program about to end hears that its notes were delivered, however far
// behind the bus the listener is. Before, when the listener was still
// behind as the number came, the program heard its notes delivered with
// the click not yet the app's, and ended without doing what it asked
// (Viewer's Show in Tracker).
#[test]
fn a_click_before_the_notes_number_reaches_the_app_before_it_hears_the_note_delivered() {
    const SERVICE: &str = ":1.5";
    let (events, heard) = mpsc::channel();
    let (notes, incoming) = notifier(Arc::new(move |e| events.send(e).unwrap()));
    let steps = notes.told.seams.steps();
    let behind = notes.told.seams.hold(Point::Message(SERVICE.into()));
    let id = notes.show(None, Note::new("Saved"));
    let mut bus = Bus::accept(&incoming);
    bus.subscribe();
    let note = bus.notify(NAME, 0);
    bus.clicked(SERVICE, 7, "default");
    bus.closed(SERVICE, 7);
    bus.number(&note, SERVICE, 7);
    assert!(delivered_from(&notes, &behind, steps));
    let got: Vec<NoteEvent> = heard.try_iter().collect();
    assert_eq!(got, [clicked(id, "default"), NoteEvent::Closed { id }], "the notes were said delivered before the app heard the click");
    drop(notes);
    bus.disconnected();
}

// The same of what the service sent before its answer to a close, given
// or refused (the note had closed already), and to a note seen in its app,
// which a service other than Olo's closes without knowing what that is.
// Before, only the answer to a new note was waited for.
#[test]
fn a_click_before_a_close_is_answered_reaches_the_app_before_it_hears_its_notes_delivered() {
    const SERVICE: &str = ":1.5";
    let (events, heard) = mpsc::channel();
    let (notes, incoming) = notifier(Arc::new(move |e| events.send(e).unwrap()));
    let mut bus = None;
    let mut got = Vec::new();
    for asked in ["closed", "closed, refused", "seen", "seen, not Olo's service"] {
        let id = notes.show(None, Note::new("Saved"));
        let bus = bus.get_or_insert_with(|| {
            let mut bus = Bus::accept(&incoming);
            bus.subscribe();
            bus
        });
        bus.answer(SERVICE);
        assert!(notes.sync(GUARD));
        let steps = notes.told.seams.steps();
        let behind = notes.told.seams.hold(Point::Message(SERVICE.into()));
        if asked.starts_with("seen") {
            notes.seen(id);
            let read = bus.call("SetRead");
            // (By another name, as the listener is held at the service's.)
            if asked == "seen" {
                bus.done(&read, ":1.6");
            } else {
                bus.refuse(&read, ":1.6");
            }
        } else {
            notes.close(id);
        }
        let close = bus.call("CloseNotification");
        bus.clicked(SERVICE, 7, "default");
        bus.closed(SERVICE, 7);
        if asked == "closed, refused" {
            bus.refuse(&close, SERVICE);
        } else {
            bus.done(&close, SERVICE);
        }
        delivered_from(&notes, &behind, steps);
        let by_then: Vec<NoteEvent> = heard.try_iter().collect();
        // (What it was told too soon to hear is heard before the next.)
        drop(behind);
        for _ in by_then.len()..2 {
            heard.recv_timeout(GUARD).unwrap();
        }
        got.push((asked, by_then == [clicked(id, "default"), NoteEvent::Closed { id }]));
    }
    assert_eq!(got, [("closed", true), ("closed, refused", true), ("seen", true), ("seen, not Olo's service", true)], "the notes were said delivered before the app heard the click and the close");
    drop(notes);
    bus.unwrap().disconnected();
}

// Two notes clicked, the later one while its number is still on its way:
// the app hears the clicks in the order they were made. A click made while
// nothing waits is heard at once, however long the service takes to answer.
// Before, a click on the note already numbered went ahead of the other's.
#[test]
fn clicks_made_while_a_note_is_on_its_way_reach_the_app_in_order() {
    const SERVICE: &str = ":1.5";
    let (events, heard) = mpsc::channel();
    let (notes, incoming) = notifier(Arc::new(move |e| events.send(e).unwrap()));
    let older = notes.show(None, Note::new("Saved"));
    let mut bus = Bus::accept(&incoming);
    bus.subscribe();
    bus.answer(SERVICE);
    let newer = notes.show(None, Note::new("Saved again"));
    let note = bus.notify(NAME, 0);
    bus.clicked(SERVICE, 7, "at once");
    assert_eq!(heard.recv_timeout(GUARD).expect("a click waited for another note's number"), clicked(older, "at once"));
    bus.clicked(SERVICE, 8, "first");
    bus.clicked(SERVICE, 7, "second");
    bus.number(&note, SERVICE, 8);
    assert!(notes.delivered(GUARD));
    let got: Vec<NoteEvent> = heard.try_iter().collect();
    assert_eq!(got, [clicked(newer, "first"), clicked(older, "second")], "the clicks reached the app out of order");
    drop(notes);
    bus.disconnected();
}

// A note that closes as its update is answered, with the number it had,
// is closed: its next update is a note of its own. Before, the answer
// brought the closed note's number back, and the next update named it. A
// close of a note whose number the service then gives another closes the
// first, and the other is live.
#[test]
fn a_close_before_an_answer_with_the_same_number_closes_the_note_it_was_of() {
    const SERVICE: &str = ":1.5";
    let (events, heard) = mpsc::channel();
    let (notes, incoming) = notifier(Arc::new(move |e| events.send(e).unwrap()));
    let first = notes.show(None, Note::new("Copying"));
    let mut bus = Bus::accept(&incoming);
    bus.subscribe();
    bus.answer(SERVICE);
    notes.show(Some(first), Note::new("Copied"));
    let update = bus.notify(SERVICE, 7);
    bus.closed(SERVICE, 7);
    bus.number(&update, SERVICE, 7);
    assert!(notes.delivered(GUARD));
    assert_eq!(heard.try_iter().collect::<Vec<_>>(), [NoteEvent::Closed { id: first }]);
    notes.show(Some(first), Note::new("Copied again"));
    // (Sent anew: to whichever service there is, replacing none.)
    bus.answer(SERVICE);

    let second = notes.show(None, Note::new("Saved"));
    let note = bus.notify(NAME, 0);
    bus.closed(SERVICE, 7);
    bus.number(&note, SERVICE, 7);
    assert!(notes.sync(GUARD));
    bus.clicked(SERVICE, 7, "default");
    assert_eq!(heard.recv_timeout(GUARD).unwrap(), NoteEvent::Closed { id: first });
    assert_eq!(heard.recv_timeout(GUARD).unwrap(), clicked(second, "default"));
    drop(notes);
    bus.disconnected();
}

#[test]
fn a_close_while_an_update_is_queued_waits_for_its_result() {
    const SERVICE: &str = ":1.5";
    for accepted in [true, false] {
        let (events, heard) = mpsc::channel();
        let (notes, incoming) = notifier(Arc::new(move |e| events.send(e).unwrap()));
        let id = notes.show(None, Note::new("Copying"));
        let mut bus = Bus::accept(&incoming);
        bus.subscribe();
        bus.answer(SERVICE);
        assert!(notes.sync(GUARD));
        // The service hasn't answered another note yet, so the update
        // is in the sender's queue when the original card goes away.
        let other = notes.show(None, Note::new("Another copy"));
        let in_flight = bus.notify(NAME, 0);
        notes.show(Some(id), Note::new("Copied"));
        bus.closed(SERVICE, 7);
        bus.number(&in_flight, SERVICE, 8);
        let update = bus.notify(NAME, 0);
        bus.clicked(SERVICE, 8, "other");
        if accepted {
            bus.clicked(SERVICE, 9, "shown");
            bus.number(&update, SERVICE, 9);
        } else {
            bus.refuse(&update, SERVICE);
        }
        assert_eq!(notes.delivered(GUARD), accepted);
        let got = heard.try_iter().collect::<Vec<_>>();
        if accepted {
            assert_eq!(got, [clicked(other, "other"), clicked(id, "shown")]);
        } else {
            assert_eq!(got, [NoteEvent::Closed { id }, clicked(other, "other")]);
        }
        drop(notes);
        bus.disconnected();
    }
}

// A note's update given a new number, as its card before was closing: the
// close of the number before closes nothing, whether it is read before the
// update is sent, its number chosen, or with the answer here and the new
// number not yet the note's. A click on the card before is still the
// note's, and so is one on the new card. Before, the app was told that the
// note had closed, with its update on the screen.
#[test]
fn a_close_of_the_number_an_update_replaced_leaves_the_note_open() {
    const SERVICE: &str = ":1.5";
    let (events, heard) = mpsc::channel();
    let (notes, incoming) = notifier(Arc::new(move |e| events.send(e).unwrap()));
    let id = notes.show(None, Note::new("Copying"));
    let mut bus = Bus::accept(&incoming);
    bus.subscribe();
    bus.answer(SERVICE);
    assert!(notes.sync(GUARD));
    for (closes, old, new) in [(Point::Chosen, 7, 8), (Point::Answered, 8, 9)] {
        let before_sent = closes == Point::Chosen;
        let sender = notes.told.seams.hold(closes);
        // (Another program's, after the close: the close is handled once
        // the listener is there.)
        let after = notes.told.seams.hold(Point::Message(":1.6".into()));
        notes.show(Some(id), Note::new("Copied"));
        if !before_sent {
            let update = bus.notify(SERVICE, old);
            bus.number(&update, SERVICE, new);
        }
        sender.reached.recv_timeout(GUARD).unwrap();
        bus.clicked(SERVICE, old, "old");
        bus.closed(SERVICE, old);
        bus.clicked(":1.6", new, "another's");
        after.reached.recv_timeout(GUARD).unwrap();
        drop((sender, after));
        if before_sent {
            let update = bus.notify(SERVICE, old);
            bus.number(&update, SERVICE, new);
        }
        assert!(notes.sync(GUARD));
        bus.clicked(SERVICE, new, "new");
        let got = [heard.recv_timeout(GUARD).unwrap(), heard.recv_timeout(GUARD).unwrap()];
        assert_eq!(got, [clicked(id, "old"), clicked(id, "new")], "a note on the screen was said closed, or a click on it was lost (before it was sent: {before_sent})");
    }
    drop(notes);
    bus.disconnected();
}

// The bus gone, or no longer making sense, before it answers: a click it
// had sent on another note still reaches the app before a program about to
// end hears that not all was delivered. Before, that program heard it at
// once, and ended with the click not yet the app's.
#[test]
fn a_click_before_the_bus_goes_reaches_the_app_before_it_hears_its_notes_undelivered() {
    use std::io::Write as _;
    use std::net::Shutdown;
    const SERVICE: &str = ":1.5";
    let mut got = Vec::new();
    let cases = ["updated", "updated, then nonsense", "closed", "closed, then nonsense", "seen", "seen, then nonsense", "counted"];
    for asked in cases {
        let (events, heard) = mpsc::channel();
        let (notes, incoming) = notifier(Arc::new(move |e| events.send(e).unwrap()));
        let other = notes.show(None, Note::new("Saved"));
        let mut bus = Bus::accept(&incoming);
        bus.subscribe();
        bus.answer(SERVICE);
        let id = notes.show(None, Note::new("Copying"));
        let note = bus.notify(NAME, 0);
        bus.number(&note, SERVICE, 8);
        assert!(notes.sync(GUARD));
        let steps = notes.told.seams.steps();
        let behind = notes.told.seams.hold(Point::Message(SERVICE.into()));
        let (what, nonsense) = asked.split_once(", ").map_or((asked, false), |(what, _)| (what, true));
        match what {
            "updated" => {
                notes.show(Some(id), Note::new("Copied"));
                bus.notify(SERVICE, 8);
            }
            "closed" => {
                notes.close(id);
                bus.call("CloseNotification");
            }
            "seen" => {
                notes.seen(id);
                let read = bus.call("SetRead");
                // (By another name, as the listener is held at the
                // service's: at the click after this.)
                bus.done(&read, ":1.6");
                bus.call("CloseNotification");
            }
            _ => {}
        }
        bus.clicked(SERVICE, 7, "default");
        behind.reached.recv_timeout(GUARD).unwrap();
        if what == "counted" {
            // (The bus reads no more: the count can't be sent, with the
            // connection still open the other way.)
            bus.socket.shutdown(Shutdown::Read).unwrap();
            notes.badge(1);
        } else if nonsense {
            (&bus.socket).write_all(&[0; 64]).unwrap();
        } else {
            bus.socket.shutdown(Shutdown::Write).unwrap();
        }
        let all = delivered_from(&notes, &behind, steps);
        got.push((asked, all, heard.try_iter().collect::<Vec<_>>() == [clicked(other, "default")]));
    }
    assert_eq!(got, cases.map(|asked| (asked, false, true)), "the notes were said undelivered before the app heard the click, or said delivered");
}

// A note refused, and others clicked: the clicks still reach the app
// before the program about to end hears that not all was delivered, one of
// them read behind one on no note of ours as the note was refused. Before,
// the refusal ended the wait at once, with the app still in its callback.
#[test]
fn a_refused_note_ends_no_wait_for_the_clicks_on_others() {
    const SERVICE: &str = ":1.5";
    let (events, heard) = mpsc::channel();
    let (resume, paused) = mpsc::channel::<()>();
    let paused = Mutex::new(paused);
    let (notes, incoming) = notifier(Arc::new(move |event| {
        let last = matches!(&event, NoteEvent::Action { key, .. } if key == "last");
        events.send(event).unwrap();
        if last {
            let _ = paused.lock().unwrap().recv_timeout(Duration::from_secs(75));
        }
    }));
    let first = notes.show(None, Note::new("Saved"));
    let mut bus = Bus::accept(&incoming);
    bus.subscribe();
    bus.answer(SERVICE);
    notes.show(None, Note::new("Refused"));
    let refused = bus.notify(NAME, 0);
    bus.clicked(SERVICE, 99, "unknown");
    bus.clicked(SERVICE, 7, "first");
    bus.refuse(&refused, SERVICE);
    let last = notes.show(None, Note::new("Saved again"));
    let note = bus.notify(NAME, 0);
    bus.clicked(SERVICE, 8, "last");
    bus.number(&note, SERVICE, 8);
    assert_eq!(heard.recv_timeout(GUARD).unwrap(), clicked(first, "first"));
    assert_eq!(heard.recv_timeout(GUARD).unwrap(), clicked(last, "last"));
    // (The app still in its callback for the last.)
    let (steps, step) = notes.told.seams.steps();
    let ending = notes.clone();
    std::thread::spawn(move || {
        let _ = steps.send(Step::Delivered(ending.delivered(GUARD)));
    });
    assert_eq!(step.recv_timeout(GUARD).unwrap(), Step::Telling, "the wait for the notes ended with the app still in its callback");
    resume.send(()).unwrap();
    assert_eq!(step.recv_timeout(GUARD).unwrap(), Step::Delivered(false), "a refused note was said delivered");
    drop(notes);
    bus.disconnected();
}

// More signals about no note of ours than are kept while a note is on its
// way: one may have been a click on that note, so the program about to end
// hears, once, that not all was delivered, while the note was still sent.
// A click on a note already numbered is kept, however many there are.
// Before, it heard that everything had been.
#[test]
fn signals_past_those_kept_are_said_undelivered_once() {
    const SERVICE: &str = ":1.5";
    let (events, heard) = mpsc::channel();
    let (notes, incoming) = notifier(Arc::new(move |e| events.send(e).unwrap()));
    let id = notes.show(None, Note::new("Saved"));
    let mut bus = Bus::accept(&incoming);
    bus.subscribe();
    bus.answer(SERVICE);
    notes.show(None, Note::new("Saved again"));
    let note = bus.notify(NAME, 0);
    for number in 0..=EARLY_KEPT as u32 {
        bus.clicked(":1.6", 100 + number, "default");
    }
    bus.clicked(SERVICE, 7, "default");
    bus.number(&note, SERVICE, 8);
    assert!(notes.sync(GUARD), "a note that was sent was said not to be");
    assert!(!notes.delivered(GUARD), "a signal that wasn't kept was said delivered");
    assert_eq!(heard.try_iter().collect::<Vec<_>>(), [clicked(id, "default")]);
    assert!(notes.delivered(GUARD), "one missed signal was said undelivered twice");
    drop(notes);
    bus.disconnected();
}
