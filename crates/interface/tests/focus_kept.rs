//! What has the keyboard keeps it when the view that shows it makes it
//! again in another place: a line shown again above a list re-makes the
//! list (what's unkeyed is matched by its place), and the keyboard went
//! with the old one. Armada's Vault hid its line while a confirmation was
//! open; cancelled, the line came back, the list given the keyboard back
//! was made again, and the next key went nowhere (its focus check,
//! 2026-12-08). Gone for good, nothing has it, and the window's fallback
//! takes it as before.
//!
//! Every step is on the window's looper, in order: what changes, a flush
//! made there (`flush_now`), then what came of it read there (as in
//! `focus_waits.rs`). Its own test program: it starts the headless
//! display.

use std::{sync::mpsc, time::Duration};

use olo_interface::{Cx, Element, FocusHandle, InteractiveElement as _, IntoElement as _, ParentElement as _, Styled as _, View, WindowHandle, WindowSpec, div, px};

/// A window: a fallback that takes the keys when nothing has them, a line
/// that comes and goes above a list, and the list, which may go too.
struct Holder {
    fallback: FocusHandle,
    list: FocusHandle,
    line: bool,
    /// A banner above the list, made as the list is: a box in a box.
    banner: bool,
    /// What in the banner takes keys, if it asks something.
    answer: FocusHandle,
    asks: bool,
    list_shown: bool,
    /// The list is given a new focus handle each time it's made.
    fresh: bool,
}

impl View for Holder {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        let mut page = div().size_full().flex().flex_col().child(div().w(px(80.0)).h(px(24.0)).track_focus(&self.fallback));
        if self.line {
            page = page.child(div().child("The lead has every item."));
        }
        if self.banner {
            page = page.child(div().w(px(200.0)).h(px(20.0)).child(if self.asks { div().size_full().track_focus(&self.answer) } else { div().size_full() }));
        }
        if self.fresh {
            self.list = FocusHandle::new();
        }
        if self.list_shown {
            page = page.child(div().w(px(200.0)).h(px(60.0)).child(div().size_full().track_focus(&self.list)));
        }
        page.into_element()
    }
}

const WAIT: Duration = Duration::from_secs(10);

/// Who has the keyboard after a step: the list, the fallback.
fn step(window: &WindowHandle<Holder>, change: impl FnOnce(&mut Holder, &mut Cx<Holder>) + Send + 'static) -> (bool, bool) {
    window.update(change);
    window.with(|cx| assert!(cx.flush_now()));
    let (tx, rx) = mpsc::channel();
    window.update(move |holder, cx| {
        let _ = tx.send((holder.list.is_focused(cx), holder.fallback.is_focused(cx)));
    });
    rx.recv_timeout(WAIT).expect("the window answers")
}

#[test]
fn what_has_the_keyboard_keeps_it_when_made_again_elsewhere() {
    // SAFETY: this program's only test, before it starts any thread.
    unsafe { std::env::set_var("OLO_HEADLESS", "1") };
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        olo_interface::run("olo.focus-kept-test", |_| {
            olo_interface::stay_resident();
            let _ = tx.send(());
        })
    });
    rx.recv_timeout(WAIT).expect("the program runs");
    let window: WindowHandle<Holder> = olo_interface::open_window(WindowSpec::new("Focus kept", 240.0, 160.0), move |cx| {
        let fallback = FocusHandle::new();
        fallback.focus_if_none(cx);
        Holder { fallback, list: FocusHandle::new(), line: false, banner: false, answer: FocusHandle::new(), asks: false, list_shown: true, fresh: false }
    });
    // The list given the keyboard, with no line above it.
    let given = step(&window, |holder, cx| holder.list.focus(cx));
    assert_eq!(given, (true, false), "the list has the keyboard");
    // The line shown above it: the list is made again, and keeps it.
    let line = step(&window, |holder, cx| {
        holder.line = true;
        cx.invalidate();
    });
    assert_eq!(line, (true, false), "a line shown above the list: the list keeps the keyboard");
    // And again as the line goes.
    let gone = step(&window, |holder, cx| {
        holder.line = false;
        cx.invalidate();
    });
    assert_eq!(gone, (true, false), "the line gone: the list keeps the keyboard");
    // A banner of the same make above it takes the list's place, and the
    // list is made after it.
    let banner = step(&window, |holder, cx| {
        holder.banner = true;
        cx.invalidate();
    });
    assert_eq!(banner, (true, false), "a banner shown above the list: the list keeps the keyboard");
    let gone = step(&window, |holder, cx| {
        holder.banner = false;
        cx.invalidate();
    });
    assert_eq!(gone, (true, false), "the banner gone: the list keeps the keyboard");
    // A banner given the keyboard as it comes has it, though the list had
    // it in that place.
    let asked = step(&window, |holder, cx| {
        holder.banner = true;
        holder.asks = true;
        holder.answer.focus(cx);
        cx.invalidate();
    });
    assert_eq!(asked, (false, false), "a banner that asked for the keyboard: the list gave it up");
    let (tx, rx) = mpsc::channel();
    window.update(move |holder, cx| {
        let _ = tx.send(holder.answer.is_focused(cx));
    });
    assert!(rx.recv_timeout(WAIT).expect("the window answers"), "and the banner has it");
    let answered = step(&window, |holder, cx| {
        holder.banner = false;
        holder.list.focus(cx);
        cx.invalidate();
    });
    assert_eq!(answered, (true, false), "the list given the keyboard back");
    // Made again in its place with a new handle, it's the same list.
    let fresh = step(&window, |holder, cx| {
        holder.fresh = true;
        cx.invalidate();
    });
    assert_eq!(fresh, (true, false), "the list with a new handle: it keeps the keyboard");
    // The list itself gone: not held for it; the fallback has the keys.
    let away = step(&window, |holder, cx| {
        holder.list_shown = false;
        cx.invalidate();
    });
    assert_eq!(away, (false, true), "the list gone: the fallback has the keyboard");
    // Shown again later, it doesn't take the keyboard back unasked.
    let back = step(&window, |holder, cx| {
        holder.list_shown = true;
        cx.invalidate();
    });
    assert_eq!(back, (false, true), "the list shown again later: the fallback keeps the keyboard");
    // Gone with a banner in its place that takes no keys: not the
    // banner's, so the fallback has it.
    let given = step(&window, |holder, cx| holder.list.focus(cx));
    assert_eq!(given, (true, false), "the list has the keyboard again");
    let replaced = step(&window, |holder, cx| {
        holder.list_shown = false;
        holder.banner = true;
        holder.asks = false;
        cx.invalidate();
    });
    assert_eq!(replaced, (false, true), "a banner in the list's place: the fallback has the keyboard");
    window.close();
}
