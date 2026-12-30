//! Armada keeps Files alive when an agent takes its place. The window
//! must still hear shortcuts and the hidden list must stop hearing
//! keys and pointer events.

use std::{sync::mpsc, time::Duration};

use olo_interface::{Child, Cx, Element, FocusHandle, InteractiveElement as _, IntoElement as _, MouseButton, ParentElement as _, Styled as _, View, WindowSpec, div, point, px};

const WAIT: Duration = Duration::from_secs(10);

struct Pane(mpsc::Sender<&'static str>);

impl View for Pane {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        let heard = self.0.clone();
        let [down, drag, up, outside, enter] = std::array::from_fn(|_| heard.clone());
        div()
            .size_full()
            .focusable()
            .default_key()
            .on_click(move |_, _| enter.send("open").unwrap())
            .on_key_down(move |_, _| heard.send("pane").unwrap())
            .on_window_mouse_down(move |_, _| down.send("down").unwrap())
            .on_drag_move(move |_, _| drag.send("drag").unwrap())
            .on_window_mouse_up(move |_, _| up.send("up").unwrap())
            .on_mouse_up_out(MouseButton::Left, move |_, _| outside.send("outside").unwrap())
            .into_element()
    }
}

struct Pages {
    pane: Child<Pane>,
    position: Option<usize>,
    hidden: bool,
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
            let slot = if self.position == Some(i) { div().w(px(80.)).h(px(80.)).child(&self.pane) } else { div() };
            page = page.child(if self.hidden { slot.invisible() } else { slot });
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
    let window =
        olo_interface::open_window(WindowSpec::new("Pages", 240.0, 160.0), move |cx| Pages { pane: cx.new_view(|_| Pane(heard)), position: Some(0), hidden: false, fallback: FocusHandle::new() });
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

    assert_eq!(press("enter"), ["capture", "fallback", "bubble", "open"], "Return invokes the visible default button");
    // An unselected tab keeps its children in the tree for layout.
    window.update(|v, cx| v.pane.focus(cx));
    assert_eq!(press("down"), ["capture", "pane", "bubble"], "the pane has the keyboard before the tab changes");
    window.update(|v, cx| {
        v.hidden = true;
        cx.invalidate();
    });
    assert_eq!(press("down"), ["capture", "fallback", "bubble"], "the invisible page took the first key");
    assert_eq!(press("enter"), ["capture", "fallback", "bubble"], "Return invoked an invisible page's default button");
    window.update(|v, cx| {
        v.hidden = false;
        cx.invalidate();
    });
    assert_eq!(press("down"), ["capture", "fallback", "bubble"], "the returning page took the keyboard back");

    let drag = || {
        let (tx, rx) = mpsc::channel();
        window.with(move |cx| {
            assert!(cx.flush_now());
            let end = point(px(170.), px(120.));
            let button = MouseButton::Left;
            tx.send([cx.headless_button(point(px(20.), px(20.)), button, true), cx.headless_move(end, Some(button), Default::default()), cx.headless_button(end, button, false)]).unwrap();
        });
        for queued in rx.recv_timeout(WAIT).unwrap() {
            queued.recv_timeout(WAIT).unwrap();
        }
        let (tx, rx) = mpsc::channel();
        window.with(move |_| tx.send(()).unwrap());
        rx.recv_timeout(WAIT).unwrap();
        keys.try_iter().collect::<Vec<_>>()
    };
    assert_eq!(drag(), ["down", "drag", "up", "outside"]);
    place(None);
    assert_eq!(drag(), Vec::<&str>::new(), "a detached list handled a drag");
    window.update(|v, cx| {
        v.hidden = true;
        cx.invalidate();
    });
    place(Some(1));
    assert_eq!(drag(), Vec::<&str>::new(), "a list under a hidden tab handled a drag");
    window.update(|v, cx| {
        v.hidden = false;
        cx.invalidate();
    });
    assert_eq!(drag(), ["down", "drag", "up", "outside"]);
    window.close();
}
