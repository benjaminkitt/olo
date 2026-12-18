//! `close_window_seen` tells a worker when a closed window's surface has
//! gone from the display. The Palette waits for it before it asks
//! app_server for the guide of places: its layer keeps the keyboard while
//! it shows, and app_server refuses the guide under such a layer.
//!
//! A window closes when its handler returns, not when it asks, so a wait
//! started inside the handler can end with the window still showing. The
//! test holds the handler open after it has asked: nothing is heard while
//! the window shows, and what is heard afterwards comes with the surface
//! gone. This file is its own test binary because it starts the headless
//! display.

use std::{sync::mpsc, time::Duration};

use olo_interface::{Cx, Element, IntoElement as _, Styled as _, View, WindowHandle, WindowSpec, div};

/// Hang guard: if reached, the test failed to make progress, not a timing
/// bound.
const WAIT: Duration = Duration::from_secs(30);

/// Close the window, return the `close_window_seen` receiver, and stay in
/// the handler until released.
struct Close {
    hears: mpsc::Sender<mpsc::Receiver<()>>,
    hold: mpsc::Receiver<()>,
}

struct Note;

impl View for Note {
    type Message = Close;

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        div().size_full().into_element()
    }

    fn message(&mut self, close: Close, cx: &mut Cx<Self>) {
        let _ = close.hears.send(cx.close_window_seen());
        let _ = close.hold.recv_timeout(WAIT);
    }
}

/// Returns the window ids currently holding a display surface, queried on
/// the display thread after all prior tasks have run.
fn on_display() -> Vec<olo_interface::WindowId> {
    olo_interface::take_frame_stats().into_iter().map(|w| w.id).collect()
}

#[test]
fn a_closed_window_is_heard_of_once_its_surface_has_gone() {
    // SAFETY: this program's only test, before it starts any thread.
    unsafe { std::env::set_var("OLO_HEADLESS", "1") };
    let (opened_tx, opened) = mpsc::channel();
    std::thread::spawn(move || {
        olo_interface::run("olo.close-seen-test", move |_| {
            let open = |title: &'static str| olo_interface::open_window(WindowSpec::new(title, 240.0, 160.0), |_| Note);
            let _ = opened_tx.send([open("Ana's list"), open("Jo's plan")]);
        });
    });
    // (Jo's stays open, so the program runs on once Ana's has closed.)
    let [ana, _jo]: [WindowHandle<Note>; 2] = opened.recv_timeout(WAIT).expect("the program runs and opens its windows");

    let (hears, heard) = mpsc::channel();
    let (go, hold) = mpsc::channel();
    ana.messenger().send(Close { hears, hold });
    let gone = heard.recv_timeout(WAIT).expect("the handler asked to close its window");
    assert!(on_display().contains(&ana.id()), "the window went before its handler returned");
    assert_eq!(gone.try_recv(), Err(mpsc::TryRecvError::Empty), "heard of with the window still showing");

    go.send(()).unwrap();
    assert_eq!(gone.recv_timeout(WAIT), Ok(()), "never heard of");
    assert!(!on_display().contains(&ana.id()), "heard of with its surface still on the display");
}
