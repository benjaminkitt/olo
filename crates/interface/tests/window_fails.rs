//! A program ends when its only requested window cannot be created.
//! Before `app::Asked`, such a window was never counted in or out, so
//! the program stayed alive with nothing on screen and no way to quit.
//! Counted as soon as it is requested, the guard releases the count if
//! creating the window fails, calling `window_closed()` as a closing
//! window does.
//!
//! A window that fails while the program's startup is still opening
//! windows must not end the windows opened after it. The count reaches
//! zero for a moment, and StyledEdit restores its documents in a loop
//! after an upgrade: a quit decided when the first one failed would
//! discard the rest. The app's looper reads the count again before the
//! program ends (`quit_if_empty`), and a check stands down when a
//! window was counted after it was queued. Otherwise the check for the
//! failed window would end the program ahead of a message, queued before
//! the last window closed, that opens another.
//!
//! Here the failure happens while building the view (`build` panics and
//! unwinds the window's thread). A display refusing to create a surface
//! drops the same guard on the same path, though the headless display
//! cannot simulate that. `olo_interface::run` runs once in a process and
//! this file holds four programs, so each test runs itself again as a
//! child process (`own_program`). Each starts the headless display.

use std::{sync::mpsc, time::Duration};

use olo_interface::{Cx, Element, IntoElement as _, Styled as _, View, WindowHandle, WindowSpec, div};

/// Hang guard: if reached, the program failed to exit, not a timing
/// bound.
const WAIT: Duration = Duration::from_secs(30);

/// Expected panic payload from `build`; the hook suppresses only this message.
const PANIC: &str = "a window's view couldn't be made (the window_fails test's own)";

/// Set in the child process that runs one test as its own program.
const CHILD: &str = "OLO_TEST_WINDOW_FAILS";

/// The view of the window that fails. `build` panics before making one.
struct Note;

impl View for Note {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        div().size_full().into_element()
    }

    fn message(&mut self, _: (), _: &mut Cx<Self>) {}
}

/// A window that answers a message, refuses to close when asked, and
/// tells the test that it was asked.
struct Keeper {
    asked: mpsc::Sender<()>,
}

impl View for Keeper {
    type Message = mpsc::Sender<()>;

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        div().size_full().into_element()
    }

    fn message(&mut self, answered: mpsc::Sender<()>, _: &mut Cx<Self>) {
        let _ = answered.send(());
    }

    fn close_requested(&mut self, _: &mut Cx<Self>) -> bool {
        let _ = self.asked.send(());
        false
    }
}

/// Runs the test named `test` in a child process and checks that it
/// passed there. Returns true in that child, where the caller runs the
/// test's body.
fn own_program(test: &str) -> bool {
    if std::env::var_os(CHILD).is_some() {
        // SAFETY: the child runs one test, and this is before it starts any thread.
        unsafe { std::env::set_var("OLO_HEADLESS", "1") };
        let said = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if info.payload_as_str() != Some(PANIC) {
                said(info)
            }
        }));
        return true;
    }
    let child = std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact", test, "--nocapture"]).env(CHILD, "1").output().unwrap();
    let (out, err) = (String::from_utf8_lossy(&child.stdout), String::from_utf8_lossy(&child.stderr));
    assert!(child.status.success() && out.contains("1 passed"), "{test} failed in its own program:\n{out}\n{err}");
    false
}

/// Asks for a window whose `build` panics and waits for its thread to
/// end, so its count is back at zero before the caller goes on.
fn fail_a_window(title: &'static str) {
    let failed = olo_interface::open_window(WindowSpec::new(title, 240.0, 160.0), |_| -> Note { panic!("{PANIC}") });
    ended(&failed, "the failed window's thread never ended");
}

/// Waits until a window's looper has ended.
fn ended<V: View>(window: &WindowHandle<V>, or: &str) {
    let (ended_tx, ended) = mpsc::channel();
    window.looper().on_end(move || {
        let _ = ended_tx.send(());
    });
    ended.recv_timeout(WAIT).expect(or);
}

/// Checks that a window takes a message and answers it.
fn answers(window: &WindowHandle<Keeper>, or: &str) {
    let (tx, answered) = mpsc::channel();
    window.messenger().send(tx);
    answered.recv_timeout(WAIT).expect(or);
}

#[test]
fn a_program_whose_only_window_cant_be_made_ends() {
    if !own_program("a_program_whose_only_window_cant_be_made_ends") {
        return;
    }
    let (gone_tx, gone) = mpsc::channel();
    std::thread::spawn(move || {
        olo_interface::run("olo.window-fails-test", |_| {
            let _ = olo_interface::open_window(WindowSpec::new("Sam's notes", 240.0, 160.0), |_| -> Note { panic!("{PANIC}") });
        });
        let _ = gone_tx.send(());
    });
    gone.recv_timeout(WAIT).expect("the program runs on with no window, the only one it asked for never made");
    assert_eq!(olo_interface::window_count(), 0, "a window that couldn't be made is counted out once");
}

#[test]
fn a_window_that_fails_during_startup_leaves_the_windows_opened_after_it() {
    if !own_program("a_window_that_fails_during_startup_leaves_the_windows_opened_after_it") {
        return;
    }
    let (opened_tx, opened) = mpsc::channel();
    let (asked_tx, asked) = mpsc::channel();
    let (after_tx, after) = mpsc::channel();
    let (gone_tx, gone) = mpsc::channel();
    std::thread::spawn(move || {
        olo_interface::run("olo.window-fails-test", move |app| {
            // The first window fails, and the next is requested with
            // the count back at zero.
            fail_a_window("Sam's notes");
            let kept: WindowHandle<Keeper> = olo_interface::open_window(WindowSpec::new("Ana's list", 240.0, 160.0), move |_| Keeper { asked: asked_tx });
            // Queued on the app's looper behind whatever the failure
            // queued there.
            app.looper().handle().post(move |_| {
                let _ = after_tx.send(());
            });
            let _ = opened_tx.send(kept);
        });
        let _ = gone_tx.send(());
    });
    let kept = opened.recv_timeout(WAIT).expect("the program starts");
    after.recv_timeout(WAIT).expect("the app's looper ended with startup: the failed window's quit ended the program");
    answers(&kept, "the window opened after the failure doesn't answer");
    assert!(!olo_interface::is_quitting(), "the program is ending with a window open");
    assert_eq!(olo_interface::window_count(), 1, "the failed window is counted out once and the open one counts");
    assert_eq!(asked.try_recv(), Err(mpsc::TryRecvError::Empty), "the failure asked the other window to close");

    // The program still ends with its last window.
    kept.close();
    gone.recv_timeout(WAIT).expect("the program runs on after its last window closed");
    assert_eq!(olo_interface::window_count(), 0);
}

/// Starts a program whose startup fails Sam's window, opens Ana's and
/// closes it again before it returns. Two checks are then queued on the
/// app's looper: one for Sam's failure and one for Ana's closing. With
/// `open_jo`, a message that opens Jo's window is queued between them,
/// before Ana's closes. Returns Jo's window, when the message ran, and a
/// receiver that hears when the program has ended.
fn two_checks(open_jo: bool) -> (mpsc::Receiver<WindowHandle<Keeper>>, mpsc::Receiver<()>) {
    let (opened_tx, opened) = mpsc::channel();
    let (asked_tx, _) = mpsc::channel();
    let (gone_tx, gone) = mpsc::channel();
    std::thread::spawn(move || {
        olo_interface::run("olo.window-fails-test", move |app| {
            fail_a_window("Sam's notes");
            let asked = asked_tx.clone();
            let ana: WindowHandle<Keeper> = olo_interface::open_window(WindowSpec::new("Ana's list", 240.0, 160.0), move |_| Keeper { asked });
            if open_jo {
                app.looper().handle().post(move |_| {
                    let jo: WindowHandle<Keeper> = olo_interface::open_window(WindowSpec::new("Jo's plan", 240.0, 160.0), move |_| Keeper { asked: asked_tx });
                    let _ = opened_tx.send(jo);
                });
            }
            ana.close();
            ended(&ana, "the closed window's thread never ended");
        });
        let _ = gone_tx.send(());
    });
    (opened, gone)
}

#[test]
fn a_message_queued_before_the_last_window_closed_still_opens_its_window() {
    if !own_program("a_message_queued_before_the_last_window_closed_still_opens_its_window") {
        return;
    }
    let (opened, gone) = two_checks(true);
    let jo = opened.recv_timeout(WAIT).expect("the program ended ahead of a message that was queued before its last window closed");
    answers(&jo, "the window the message opened doesn't answer");
    assert!(!olo_interface::is_quitting(), "the program is ending with a window open");
    assert_eq!(olo_interface::window_count(), 1);
    jo.close();
    gone.recv_timeout(WAIT).expect("the program runs on after its last window closed");
}

#[test]
fn the_check_for_the_last_window_ends_the_program_after_an_older_one_stood_down() {
    if !own_program("the_check_for_the_last_window_ends_the_program_after_an_older_one_stood_down") {
        return;
    }
    let (_, gone) = two_checks(false);
    gone.recv_timeout(WAIT).expect("the program runs on with no window: the check for its last window didn't end it");
    assert_eq!(olo_interface::window_count(), 0);
}
