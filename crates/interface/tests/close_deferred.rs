//! One resident app, two document windows and one immediate veto.

use std::{sync::mpsc, time::Duration};

use olo_interface::{Cx, Element, IntoElement as _, Styled as _, View, WindowSpec, div};

const WAIT: Duration = Duration::from_secs(30);

struct Draft {
    id: u8,
    veto: bool,
    asked: mpsc::Sender<u8>,
}

impl View for Draft {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        div().size_full().into_element()
    }

    fn close_requested(&mut self, cx: &mut Cx<Self>) -> bool {
        if !std::mem::take(&mut self.veto) {
            cx.defer_close();
        }
        let (asked, id) = (self.asked.clone(), self.id);
        // The decision takes effect when the handler returns.
        cx.looper().defer(move |_| {
            let _ = asked.send(id);
        });
        false
    }
}

#[test]
fn a_pending_close_preserves_another_windows_veto_and_allows_retry() {
    // SAFETY: The only test in this program sets the display before starting it.
    unsafe { std::env::set_var("OLO_HEADLESS", "1") };
    let (ready, windows) = mpsc::channel();
    let (asked, received) = mpsc::channel();
    let (quit, ended) = mpsc::channel();
    std::thread::spawn(move || {
        olo_interface::run("olo.test.deferred-close", move |_| {
            olo_interface::stay_resident();
            let pair = [1, 2].map(|id| {
                let asked = asked.clone();
                olo_interface::open_window(WindowSpec::new("Note", 250., 140.), move |_| Draft { id, veto: id == 2, asked })
            });
            ready.send(pair).unwrap();
        });
        quit.send(()).unwrap();
    });
    let [first, second] = windows.recv_timeout(WAIT).unwrap();
    let ask = || {
        olo_interface::close_all_and_quit();
        let mut replies = [received.recv_timeout(WAIT).unwrap(), received.recv_timeout(WAIT).unwrap()];
        replies.sort();
        assert_eq!(replies, [1, 2]);
    };
    let decline = || {
        let (sent, done) = mpsc::channel();
        first.with(move |cx| {
            cx.cancel_deferred_close();
            sent.send(()).unwrap();
        });
        done.recv_timeout(WAIT).unwrap();
    };

    ask();
    assert!(olo_interface::is_resident(), "the second window declined Quit");
    decline();
    assert!(olo_interface::is_resident());
    ask();
    assert!(!olo_interface::is_resident());
    ask();
    assert!(!olo_interface::is_resident(), "a repeat must wait for the same two drafts");
    decline();
    assert!(olo_interface::is_resident(), "the deferred refusal must count on retry");

    ask();
    assert!(!olo_interface::is_resident());
    first.close();
    second.close();
    ended.recv_timeout(WAIT).unwrap();
    assert_eq!(olo_interface::window_count(), 0);
}
