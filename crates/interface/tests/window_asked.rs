//! A window counts as open as soon as `open_window` is called.
//! `open_window` returns immediately, while the window's looper creates
//! its surface and view a few milliseconds later. When the count only
//! happened there, a program whose last other window closed in between
//! quit before the new window appeared (an alert StyledEdit opened as
//! its last document closed never showed, 2026-12-17). Because
//! `close_all_and_quit` counts such a window too, it must also reach it
//! and ask it to close once built.
//!
//! The test pauses view creation (its `build` closure waits on a
//! channel), keeping a window in its building state as long as needed.
//! Each window signals when its thread ends, and the test waits for
//! that signal. This file is its own test binary because it starts the
//! headless display.

use std::{cell::RefCell, sync::mpsc, time::Duration};

use olo_interface::{Cx, Element, IntoElement as _, Styled as _, View, WindowHandle, WindowSpec, div};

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

/// Asks for a window. Its view isn't made until the test says so on the
/// sender returned.
fn ask(title: &'static str, ended: &mpsc::Sender<&'static str>) -> (WindowHandle<Note>, mpsc::Sender<()>) {
    let (build, held) = mpsc::channel::<()>();
    let ended = ended.clone();
    let window = olo_interface::open_window(WindowSpec::new(title, 240.0, 160.0), move |_| {
        // (On the window's own thread.)
        ENDS.with(|ends| *ends.borrow_mut() = Some(Ended(title, ended)));
        let _ = held.recv_timeout(WAIT);
        Note
    });
    (window, build)
}

/// Whether a window takes a message and answers it.
fn answers(window: &WindowHandle<Note>) -> bool {
    let (tx, rx) = mpsc::channel();
    window.messenger().send(tx);
    rx.recv_timeout(WAIT).is_ok()
}

#[test]
fn a_window_asked_for_counts_while_it_is_built_and_quit_reaches_it() {
    // SAFETY: this program's only test, before it starts any thread.
    unsafe { std::env::set_var("OLO_HEADLESS", "1") };
    let (ended_tx, ended) = mpsc::channel();
    let (running_tx, running) = mpsc::channel();
    let (gone_tx, gone) = mpsc::channel();
    std::thread::spawn(move || {
        olo_interface::run("olo.window-asked-test", move |_| {
            let _ = running_tx.send(());
        });
        let _ = gone_tx.send(());
    });
    running.recv_timeout(WAIT).expect("the program runs");

    // Ana's list is open. Jo's plan is asked for, and still being built
    // when Ana's, the only window there is, closes: the program runs on
    // for the window on its way.
    let (ana, build) = ask("Ana's list", &ended_tx);
    let _ = build.send(());
    assert!(answers(&ana), "the first window opens");
    let (jo, build) = ask("Jo's plan", &ended_tx);
    assert_eq!(olo_interface::window_count(), 2, "a window asked for isn't counted until it is built");
    ana.close();
    assert_eq!(ended.recv_timeout(WAIT), Ok("Ana's list"), "a closed window's thread ends");
    assert_eq!(olo_interface::window_count(), 1, "the program's last built window closed, and nothing counts the one on its way");
    let _ = build.send(());
    assert!(answers(&jo), "the program quit with a window on its way");
    assert_eq!(olo_interface::window_count(), 1, "a window is counted once, asked for and then built");

    // Quit, with a window being built. Sam's notes is asked for and the
    // program told to quit, as Deskbar's Quit tells it. Jo's closes.
    // Sam's is counted, so the program waits for it, and Quit asks it to
    // close once it is built: the program ends then.
    let (_sam, build) = ask("Sam's notes", &ended_tx);
    olo_interface::close_all_and_quit();
    assert_eq!(ended.recv_timeout(WAIT), Ok("Jo's plan"), "Quit closes the window that is open");
    assert_eq!(olo_interface::window_count(), 1, "the window being built counts until it has closed");
    let _ = build.send(());
    assert_eq!(ended.recv_timeout(WAIT), Ok("Sam's notes"), "Quit didn't reach a window that was being built, and the program runs on");
    gone.recv_timeout(WAIT).expect("the program ends once its last window has closed");
    assert_eq!(olo_interface::window_count(), 0);
}
