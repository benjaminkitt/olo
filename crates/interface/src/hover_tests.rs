//! A node lit by a style that also sets the look of its text goes dark
//! when what lit it ends. Its new look draws nothing, and when the text's
//! look changed only the nodes that draw something were drawn again, so
//! the light stayed where it was. Every row the pointer crossed in a
//! popover's list stayed lit (its rows' hover style sets a background and
//! the text's colour), 2026-12-18. On a real window of the headless
//! program.
//!
//! The same fault kept a border. An element with no id is given the node
//! of the next old element with no id, so an error note shown after a
//! failed send took the node of the dimmed offer before it. That node lost
//! its dashed border and its dimming in one rebuild, and the note was
//! drawn inside the offer's frame (the same popover, the same day).

use std::{sync::mpsc, time::Duration};

use crate::{Cx, Element, InteractiveElement as _, ParentElement as _, Styled as _, View, WindowCx, WindowHandle, WindowSpec, div, point, px, rgb};

const HANG_GUARD: Duration = Duration::from_secs(20);
const LIT: u32 = 0xff0000;

/// Three rows 20 points tall, each lit by its style alone (a background
/// and its text's colour): under the pointer, and when the view chooses
/// it.
struct Rows {
    chosen: Option<usize>,
}

impl View for Rows {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        let rows = (0..3usize).map(|i| {
            let row = div().id(("row", i)).h(px(20.0)).flex_shrink_0().hover(|s| s.bg(rgb(LIT)).text_color(rgb(0xffffff))).child(format!("Row {i}"));
            if self.chosen == Some(i) { row.bg(rgb(LIT)).text_color(rgb(0xffffff)) } else { row }
        });
        div().size_full().flex().flex_col().children(rows)
    }
}

/// An offer 16 points tall in a dashed frame, dimmed and without an id
/// while a send is held, and an error note without an id under it once
/// the send has failed.
struct Offer {
    held: bool,
    failed: bool,
}

impl View for Offer {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        let offer = div().h(px(16.0)).flex_shrink_0().border_1().border_dashed().border_color(rgb(LIT)).child("Add the window");
        let offer = if self.held { offer.opacity(0.6) } else { offer.id("offer") };
        let page = div().size_full().flex().flex_col().child(offer);
        let page = if self.failed { page.child(div().child("The message wasn't sent")) } else { page };
        page.child("Return sends")
    }
}

/// What `read` finds in the window once it has drawn what changed.
fn drawn<V: View, R: Send + 'static>(window: &WindowHandle<V>, read: fn(&mut WindowCx) -> R) -> R {
    let (tx, rx) = mpsc::channel();
    window.with(move |cx| {
        cx.flush_then(move |cx| {
            let _ = tx.send(read(cx));
        })
    });
    rx.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the window to draw")
}

/// The tops of what the window shows lit, in points.
fn lit_now(cx: &mut WindowCx) -> Vec<f32> {
    let scale = cx.scale_factor();
    let red = crate::Hsla::from(rgb(LIT));
    let mut tops: Vec<f32> =
        cx.core.items.iter().flat_map(|item| item.list.scene.quads.iter().filter(|q| q.background.solid == red).map(move |q| ((q.bounds.origin.y.0 + item.by.y.0) / scale).round())).collect();
    tops.sort_by(f32::total_cmp);
    tops
}

/// The tops of what the window shows framed in the offer's colour, dimmed
/// or not, in points. (A dashed frame is drawn a side at a time, each the
/// whole frame's quad, so one top for each frame.)
fn framed_now(cx: &mut WindowCx) -> Vec<f32> {
    let scale = cx.scale_factor();
    let red = crate::Hsla::from(rgb(LIT));
    let framed = move |q: &&crate::scene::Quad| q.border_widths.top.0 > 0.0 && (q.border_color.h, q.border_color.s, q.border_color.l) == (red.h, red.s, red.l);
    let mut tops: Vec<f32> = cx.core.items.iter().flat_map(|item| item.list.scene.quads.iter().filter(framed).map(move |q| ((q.bounds.origin.y.0 + item.by.y.0) / scale).round())).collect();
    tops.sort_by(f32::total_cmp);
    tops.dedup();
    tops
}

#[test]
fn a_row_lit_by_a_style_that_sets_its_text_goes_dark_when_that_ends() {
    crate::clock_tests::program();
    let window = crate::open_window(WindowSpec::new("lit", 100.0, 60.0), |_| Rows { chosen: None });
    // (Drawn first: a move reaches the window only where what it shows
    // says the move matters.)
    assert_eq!(drawn(&window, lit_now), Vec::<f32>::new(), "nothing is lit before the pointer comes");
    // The pointer down the rows: the row under it is lit, it alone.
    for (row, y) in [(0, 10.0), (1, 30.0), (2, 50.0)] {
        let (tx, rx) = mpsc::channel();
        window.with(move |cx| {
            let _ = tx.send(cx.headless_move(point(px(50.0), px(y)), None, Default::default()));
        });
        rx.recv_timeout(HANG_GUARD).expect("the window answers").recv_timeout(HANG_GUARD).expect("the display took the move");
        assert_eq!(drawn(&window, lit_now), [row as f32 * 20.0], "the pointer on row {row}: it alone is lit");
    }
    // The view chooses the first row, then lets it go.
    for (chosen, shown) in [(Some(0), vec![0.0, 40.0]), (None, vec![40.0])] {
        window.update(move |rows, cx| {
            rows.chosen = chosen;
            cx.invalidate();
        });
        assert_eq!(drawn(&window, lit_now), shown, "with {chosen:?} chosen, and the pointer on the last row");
    }
    window.close();
}

#[test]
fn a_note_given_a_framed_offers_node_is_drawn_without_its_frame() {
    crate::clock_tests::program();
    let window = crate::open_window(WindowSpec::new("framed", 200.0, 80.0), |_| Offer { held: true, failed: false });
    assert_eq!(drawn(&window, framed_now), [0.0], "while the send is held, the offer is framed");
    // The send fails: the offer has its id again, and the note comes
    // under it, given the node the dimmed offer had.
    window.update(|offer, cx| {
        offer.held = false;
        offer.failed = true;
        cx.invalidate();
    });
    assert_eq!(drawn(&window, framed_now), [0.0], "after the failed send, the offer is framed and the note at 16 points isn't");
    window.close();
}

#[test]
fn pressing_a_control_without_mouse_listeners_keeps_typing_in_the_field() {
    struct Form(String);

    impl View for Form {
        type Message = ();

        fn body(&mut self, cx: &mut Cx<Self>) -> Element {
            let cell = || div().w(px(20.)).h(px(20.));
            let field = cell().focusable().tab_stop().on_text_input(cx.listener(|form: &mut Self, event: &crate::TextInputEvent, _| {
                if let crate::TextInputEvent::Insert(text) = event {
                    form.0.push_str(text);
                }
            }));
            div().size_full().flex().flex_row().focusable().child(field).child(cell().keeps_focus()).child(cell().tab_stop())
        }
    }

    crate::clock_tests::program();
    let window = crate::open_window(WindowSpec::new("Form", 100., 40.), |_| Form(String::new()));
    // The field takes focus, a toolbar spacer and a Tab-only control
    // leave it there, and the blank part of the form takes it back.
    let inputs = drawn(&window, |cx| [(10., "a->a"), (30., "b->b"), (50., "c->c"), (70., "d->d")].map(|(x, key)| (cx.headless_click(point(px(x), px(10.))), cx.headless_key(key))));
    for (click, key) in inputs {
        click.recv_timeout(HANG_GUARD).unwrap();
        key.recv_timeout(HANG_GUARD).unwrap();
    }
    let text = drawn(&window, |cx| cx.update_main_view(|form: &mut Form, _| form.0.clone()).unwrap());
    window.close();
    assert_eq!(text, "abc");
}

#[test]
fn a_browser_picture_only_offers_copy_over_a_file_receiver() {
    use crate::{DropOffer, FileDropEvent};

    struct Bar;
    impl View for Bar {
        type Message = ();

        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            div().size_full().child(div().w(px(40.0)).h(px(40.0)).on_drop(|_, _| panic!("the drag was canceled")))
        }
    }
    crate::clock_tests::program();
    let window = crate::open_window(WindowSpec::new("Drop", 100., 80.), |_| Bar);
    drawn(&window, |_| ());
    let accepts = |event| {
        let (tx, rx) = mpsc::channel();
        window.with(move |cx| {
            let _ = tx.send(cx.headless_drop(event));
        });
        rx.recv_timeout(HANG_GUARD).expect("window answers").recv_timeout(HANG_GUARD).expect("display queues drag");
        drawn(&window, |cx| cx.core.drop_accept_sent.as_ref().is_some_and(Option::is_some))
    };
    let bar = point(px(10.), px(10.));
    let blank = point(px(80.), px(10.));
    let offer = DropOffer { types: vec![r#"application/octet-stream;name="sun.png""#.into()], copy: true, ..Default::default() };
    assert!(!accepts(FileDropEvent::Offered { offer: offer.clone(), position: blank }));
    assert!(accepts(FileDropEvent::Pending { position: bar }), "no Copy over the bar");
    assert!(!accepts(FileDropEvent::Pending { position: blank }), "Copy stayed on after leaving the bar");
    assert!(!accepts(FileDropEvent::Exited));
    assert!(!accepts(FileDropEvent::Offered { offer: DropOffer { copy: false, move_: true, ..offer }, position: bar }), "a move-only source was offered Copy");
    window.close();
}
