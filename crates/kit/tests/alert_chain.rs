//! An `AlertChain`'s alerts in a headless program: when a set counts as
//! open, and what closes with the window it was opened over.
#![cfg(feature = "lint")]

use std::{
    sync::mpsc,
    time::{Duration, Instant},
};

use olo_kit::{
    Cx, Element, RaiseGroup, RaisePlace, Styled as _, View, WindowHandle, WindowOptions, div,
    lint::Lint,
    widgets::{Alert, AlertChain, AppAlert},
};

/// What a hang guard waits at most: it only ends a broken test.
const HANG_GUARD: Duration = Duration::from_secs(60);

struct Folder;

impl View for Folder {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        div().size_full()
    }
}

fn alert(message: &str) -> AppAlert {
    AppAlert::new("Test", "warning", message, &["OK"], |_| {})
}

/// The display thread held by another act's step (`add_chain_over`'s
/// `then` runs there) until the sender returned is dropped: no window
/// opens on the display meanwhile.
fn hold_display() -> mpsc::Sender<()> {
    let (release, held) = mpsc::channel::<()>();
    let (entered_tx, entered) = mpsc::channel();
    RaiseGroup::add_chain_over(Vec::<(RaisePlace, WindowHandle<Alert>)>::new(), None::<&WindowHandle<Alert>>, || true, move |_| {
        let _ = entered_tx.send(());
        let _ = held.recv_timeout(HANG_GUARD);
    });
    entered.recv_timeout(HANG_GUARD).expect("hang guard: the display thread wasn't held");
    release
}

/// Waits (a hang guard of `HANG_GUARD`) for `chain` to list no alert.
fn until_none(chain: &AlertChain, what: &str) {
    let since = Instant::now();
    while !chain.alerts().is_empty() {
        assert!(since.elapsed() < HANG_GUARD, "hang guard: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A set of one alert with no window to go over counts as open only once
/// its window is open on the display: an act's step that comes after it
/// (Tracker giving it the request's folder) finds it there. And an alert
/// opened over a window closes with it, headless too.
#[test]
fn a_chains_alert_is_open_once_its_window_is_and_closes_with_its_folder() {
    let _lint = Lint::new();
    let chain = AlertChain::new();

    // Alone, while the display thread is held: not open yet.
    let release = hold_display();
    chain.open(None::<&WindowHandle<Alert>>, vec![alert("Nothing at the first path.")]);
    let (idle_tx, idle) = mpsc::channel();
    chain.when_idle(move || {
        let _ = idle_tx.send(());
    });
    assert!(idle.try_recv().is_err(), "idle before its window was open on the display");
    assert!(chain.alerts().is_empty(), "listed before its window was open on the display");
    drop(release);
    idle.recv_timeout(HANG_GUARD).expect("hang guard: never idle");
    let alone = chain.alerts();
    assert_eq!(alone.len(), 1);
    alone[0].close();
    until_none(&chain, "the lone alert never closed");

    // Over a folder: it closes when the folder does.
    let folder = olo_kit::open_window(WindowOptions::new("Folder", 360., 240.), |_| Folder);
    chain.open(Some(&folder), vec![alert("Nothing at the second path.")]);
    let (idle_tx, idle) = mpsc::channel();
    chain.when_idle(move || {
        let _ = idle_tx.send(());
    });
    idle.recv_timeout(HANG_GUARD).expect("hang guard: never idle");
    assert_eq!(chain.alerts().len(), 1);
    folder.close();
    until_none(&chain, "the alert stayed open after its folder closed");
}
