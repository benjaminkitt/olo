//! A view drawn where nothing shows it (`WindowCx::draw_offscreen`) is no
//! window of the program's to whoever asks about them (`ask_windows`: an
//! agent's tree, the app's review, the windows kept over an upgrade), and
//! still one of every window (`all_windows`: a look changed, a picture
//! come). On real windows of the headless program the clock's tests start.

use std::{
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

use crate::{Cx, Element, IntoElement as _, Styled as _, View, WindowSpec, div, px, size};

struct Plain;

impl View for Plain {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        div().w(px(240.0)).h(px(300.0)).into_element()
    }
}

/// Asked about its windows as a review asks (each drawn again, then
/// answered for) every 10 ms while a drawing is alive, the program
/// answers its window and never the drawing; the drawing, drawn again by
/// none of those asks, settles as soon as it would with nobody asking,
/// well before its deadline; and what is done to every window reaches it.
/// (Fault: Agent Armada's pin drawn for its agent was reviewed as a window
/// with no title under each tab the layout lint walked, a button 3 points
/// past its box found as the app's; and each review drew it again, so with
/// the lint asking every 60 ms it settled only between two reviews, or at
/// its deadline: the lead's A3, 2026-12-09.)
#[test]
fn a_view_drawn_offscreen_is_no_window_of_the_programs_to_whoever_asks() {
    crate::clock_tests::program();
    let host = crate::open_window(WindowSpec::new("offscreen's host", 200.0, 100.0), |_| Plain);
    let done = Arc::new(Mutex::new(false));
    let reached = Arc::new(Mutex::new(false));
    let (tx, rx) = mpsc::channel();
    let (into, seen) = (done.clone(), reached.clone());
    host.with(move |cx| {
        let drawing = cx.draw_offscreen(size(px(240.0), px(100.0)), 1.0, |_| Plain, move |_, _| *into.lock().unwrap() = true);
        // (Posted now, run while the drawing waits for its first quiet: it is alive.)
        if let Some(drawing) = drawing {
            crate::all_windows(move |cx| {
                if cx.window_id() == drawing {
                    *seen.lock().unwrap() = true;
                }
            });
        }
        let _ = tx.send((cx.window_id(), drawing));
    });
    let (host_id, drawing) = rx.recv_timeout(Duration::from_secs(20)).expect("the host's looper answers");
    let drawing = drawing.expect("the drawing opened");
    let began = Instant::now();
    let mut asked = 0;
    while !*done.lock().unwrap() {
        // (This test's windows alone: the clock's share the program.)
        let ids = crate::ask_windows(Duration::from_secs(3), move |cx| {
            let id = cx.window_id();
            (id == host_id || id == drawing).then(|| {
                cx.refresh();
                assert!(cx.flush_now());
                id
            })
        });
        assert_eq!(ids, [host_id], "asked about its windows with a drawing alive ({asked} times before)");
        asked += 1;
        assert!(began.elapsed() < Duration::from_secs(10), "the drawing never answered");
        std::thread::sleep(Duration::from_millis(10));
    }
    let took = began.elapsed();
    assert!(asked > 0, "the drawing was done before the program was asked: the test proves nothing");
    assert!(took < crate::window::OFFSCREEN_DEADLINE, "the drawing settled only at its deadline ({took:?}): each ask drew it again");
    assert!(*reached.lock().unwrap(), "what is done to every window never reached the drawing");
    host.close();
}
