//! Armada keeps Files alive when an agent takes its place. The window
//! must still hear shortcuts and the hidden list must stop hearing Down.

use std::{sync::mpsc, time::Duration};

use olo_interface::{Child, Cx, Element, FocusHandle, InteractiveElement as _, IntoElement as _, ParentElement as _, Styled as _, View, WindowSpec, div};

const WAIT: Duration = Duration::from_secs(10);

struct Pane(mpsc::Sender<&'static str>);

impl View for Pane {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        let heard = self.0.clone();
        div().size_full().focusable().on_key_down(move |_, _| heard.send("pane").unwrap()).into_element()
    }
}

struct Pages {
    pane: Child<Pane>,
    position: Option<usize>,
    fallback: FocusHandle,
}

impl View for Pages {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let capture = self.pane.read(cx).0.clone();
        let bubble = capture.clone();
        let fallback = capture.clone();
        let mut page = div().size_full().capture_key_down(move |_, _| capture.send("capture").unwrap()).on_key_down(move |_, _| bubble.send("bubble").unwrap());
        // Moving from the first slot to the second detaches the pane
        // before the second slot puts it back in the same pass.
        for i in 0..2 {
            page = page.child(if self.position == Some(i) { div().child(&self.pane) } else { div() });
        }
        page.child(div().track_focus(&self.fallback).on_key_down(move |_, _| fallback.send("fallback").unwrap())).into_element()
    }
}

#[test]
fn a_retained_view_taken_out_of_its_window_gives_up_the_keyboard() {
    // SAFETY: this program's only test, before it starts any thread.
    unsafe { std::env::set_var("OLO_HEADLESS", "1") };
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        olo_interface::run("olo.focus-detached-test", |_| {
            olo_interface::stay_resident();
            let _ = tx.send(());
        })
    });
    rx.recv_timeout(WAIT).expect("the program runs");
    let (heard, keys) = mpsc::channel();
    let window = olo_interface::open_window(WindowSpec::new("Pages", 240.0, 160.0), move |cx| Pages { pane: cx.new_view(|_| Pane(heard)), position: Some(0), fallback: FocusHandle::new() });
    let press = |key: &'static str| {
        let (tx, rx) = mpsc::channel();
        window.with(move |cx| {
            assert!(cx.flush_now());
            tx.send(cx.headless_key(key)).unwrap();
        });
        rx.recv_timeout(WAIT).unwrap().recv_timeout(WAIT).unwrap();
        let (tx, rx) = mpsc::channel();
        window.with(move |_| tx.send(()).unwrap());
        rx.recv_timeout(WAIT).unwrap();
        keys.try_iter().collect::<Vec<_>>()
    };
    let place = |position| {
        window.update(move |v, cx| {
            v.position = position;
            cx.invalidate();
        })
    };
    window.update(|v, cx| v.pane.focus(cx));
    assert_eq!(press("down"), ["capture", "pane", "bubble"], "the pane starts with the keyboard in the first slot");
    place(Some(1));
    assert_eq!(press("down"), ["capture", "pane", "bubble"], "the pane keeps the keyboard when it moves between parents in one pass");
    place(None);
    assert_eq!(press("ctrl-shift-1"), ["capture", "bubble"], "after the pane leaves the page, the first command reaches the window");
    assert_eq!(press("down"), ["capture", "bubble"], "Down after the command skips the detached pane");
    window.update(|v, cx| v.fallback.focus_if_none(cx));
    assert_eq!(press("down"), ["capture", "fallback", "bubble"], "the fallback takes the keyboard");
    place(Some(0));
    assert_eq!(press("down"), ["capture", "fallback", "bubble"], "the fallback keeps the keyboard when the pane is shown again");
    window.close();
}
