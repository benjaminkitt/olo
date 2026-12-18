//! A program runs on for a window it expects (`expect_window`).
//! `open_window` counts a window from the call. Nothing counted the
//! stretch before that call, while a worker reads the file the window
//! will show: StyledEdit chose Import as its last document closed, and
//! the program ended before the document, or the alert that it couldn't
//! be read, could open (2026-12-18). An expected window counts as a
//! window from `expect_window` until it is dropped.
//!
//! The test takes the app's looper's handle from the program's startup.
//! A message posted there and answered shows the program still runs, and
//! one that waits on a channel holds the looper while the test queues
//! what it wants behind it. Each window signals when its thread ends.
//! This file is its own test binary because a program runs once in a
//! process, and it starts the headless display.

use std::{cell::RefCell, sync::mpsc, time::Duration};

use olo_interface::{Cx, Element, IntoElement as _, LooperHandle, Styled as _, View, WindowHandle, WindowSpec, div};

/// Hang guard: if reached, the test failed to make progress, not a timing
/// bound.
const WAIT: Duration = Duration::from_secs(30);

struct Note;

impl View for Note {
    type Message = mpsc::Sender<()>;

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        div().size_full().into_element()
    }

    fn message(&mut self, answered: mpsc::Sender<()>, _: &mut Cx<Self>) {
        let _ = answered.send(());
    }
}

/// Notifies the test when a window's thread exits, after dropping its state.
struct Ended(&'static str, mpsc::Sender<&'static str>);

impl Drop for Ended {
    fn drop(&mut self) {
        let _ = self.1.send(self.0);
    }
}

thread_local! {
    static ENDS: RefCell<Option<Ended>> = const { RefCell::new(None) };
}

fn open(title: &'static str, ended: &mpsc::Sender<&'static str>) -> WindowHandle<Note> {
    let ended = ended.clone();
    olo_interface::open_window(WindowSpec::new(title, 240.0, 160.0), move |_| {
        // (On the window's own thread.)
        ENDS.with(|ends| *ends.borrow_mut() = Some(Ended(title, ended)));
        Note
    })
}

/// Whether a window takes a message and answers it.
fn answers(window: &WindowHandle<Note>) -> bool {
    let (tx, rx) = mpsc::channel();
    window.messenger().send(tx);
    rx.recv_timeout(WAIT).is_ok()
}

/// Whether the app's looper takes a message posted now, behind what is
/// queued on it. A program that has decided to end takes nothing more.
fn runs(app: &LooperHandle) -> bool {
    let (tx, rx) = mpsc::channel();
    app.post(move |_| {
        let _ = tx.send(());
    });
    rx.recv_timeout(WAIT).is_ok()
}

#[test]
fn a_program_runs_on_for_a_window_it_expects_and_ends_when_none_comes() {
    // SAFETY: this program's only test, before it starts any thread.
    unsafe { std::env::set_var("OLO_HEADLESS", "1") };
    // Taken before the program runs, an expected window counts nothing.
    let early = olo_interface::expect_window();
    let (ended_tx, ended) = mpsc::channel();
    let (running_tx, running) = mpsc::channel();
    let (gone_tx, gone) = mpsc::channel();
    std::thread::spawn(move || {
        olo_interface::run("olo.window-expected-test", move |app| {
            let _ = running_tx.send(app.looper().handle());
        });
        let _ = gone_tx.send(());
    });
    let app = running.recv_timeout(WAIT).expect("the program runs");

    let ana = open("Ana's list", &ended_tx);
    assert!(answers(&ana), "the first window opens");
    drop(early);
    assert_eq!(olo_interface::window_count(), 1, "an expected window taken before the program ran was counted out of it");

    // A file is being read for a window of its own, and Ana's list, the
    // only window open, closes meanwhile: the program runs on.
    let expected = olo_interface::expect_window();
    assert_eq!(olo_interface::window_count(), 2, "an expected window counts as a window");
    ana.close();
    assert_eq!(ended.recv_timeout(WAIT), Ok("Ana's list"), "a closed window's thread ends");
    assert!(runs(&app), "the program ended with a window expected");
    assert!(!olo_interface::is_quitting(), "the program is ending with a window expected");
    assert_eq!(olo_interface::window_count(), 1);

    // That read found nothing to show, and a check for the last window is
    // queued while the app's looper is busy. Before the looper takes it,
    // a second file is read, and its answer opens Jo's plan. The check
    // was queued ahead of that answer, and stands down for the window
    // expected since.
    let (release, held) = mpsc::channel::<()>();
    app.post(move |_| {
        let _ = held.recv_timeout(WAIT);
    });
    drop(expected);
    let expected = olo_interface::expect_window();
    let (opened_tx, opened) = mpsc::channel();
    let jo_ended = ended_tx.clone();
    app.post(move |_| {
        let _ = opened_tx.send(open("Jo's plan", &jo_ended));
    });
    drop(expected);
    let _ = release.send(());
    let jo = opened.recv_timeout(WAIT).expect("a check queued before a window was expected ended the program ahead of the answer that opens the window");
    assert!(answers(&jo), "the window the answer opened doesn't answer");
    assert_eq!(olo_interface::window_count(), 1, "an expected window is counted out once, and the open one counts");

    // A third file is being read as Jo's plan closes, and nothing comes
    // of it: the program ends when the expected window is given up.
    let expected = olo_interface::expect_window();
    jo.close();
    assert_eq!(ended.recv_timeout(WAIT), Ok("Jo's plan"), "a closed window's thread ends");
    assert!(runs(&app), "the program ended with a window expected");
    drop(expected);
    gone.recv_timeout(WAIT).expect("the program runs on with no window open and none expected");
    assert_eq!(olo_interface::window_count(), 0);
}
