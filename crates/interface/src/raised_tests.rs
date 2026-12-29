//! What is raised (`InteractiveElement::raised`) in something that
//! scrolls is drawn over the rest and under the pointer wherever that is
//! scrolled to, cut by the window alone: what a field at the foot of a
//! scrolled pane suggests. On a real window of the headless program.

use std::{cell::Cell, rc::Rc, sync::mpsc, time::Duration};

use crate::{Cx, Element, InteractiveElement as _, IntoElement as _, MouseButton, ParentElement as _, ScrollHandle, Styled as _, View, WindowCx, WindowSpec, div, point, px, rgb, uniform_rows};

const HANG_GUARD: Duration = Duration::from_secs(20);
const LIST: u32 = 0xff0000;

/// A view 60 points tall in a window of 700, over 300 points of content:
/// a field at 160 with a list raised under it, 60 rows of 10 points.
struct Pane {
    scroll: ScrollHandle,
    pressed: Rc<Cell<u32>>,
}

impl View for Pane {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        let pressed = self.pressed.clone();
        let list = div()
            .id("list")
            .raised()
            .occlude()
            .absolute()
            .top(px(20.0))
            .left(px(0.0))
            .w(px(80.0))
            .h(px(600.0))
            .agent("ListBox", "Tags")
            .on_mouse_down(MouseButton::Left, move |_, _| pressed.set(pressed.get() + 1))
            .child(uniform_rows(60, px(10.0), |rows| rows.map(|_| div().w_full().bg(rgb(LIST)).into_element()).collect()));
        let field = div().id("field").relative().h(px(20.0)).flex_shrink_0().child(list);
        let content = div().flex().flex_col().h(px(300.0)).flex_shrink_0().child(div().h(px(160.0)).flex_shrink_0()).child(field);
        div().size_full().flex().flex_col().child(div().id("pane").h(px(60.0)).flex_shrink_0().overflow_y_scroll().track_scroll(&self.scroll).child(content))
    }
}

type Span = Option<(f32, f32)>;

/// Where the list shows, top and bottom, in points: in a frame, and to
/// an agent.
fn list_now(cx: &mut WindowCx) -> (Span, Span) {
    let read = cx.agent_nodes().into_iter().find(|n| n.name.as_ref().is_some_and(|name| name == "Tags")).and_then(|n| {
        let shown = n.bounds.intersect(&n.clip?);
        (!shown.is_empty()).then(|| (shown.top().0.round(), shown.bottom().0.round()))
    });
    let scale = cx.scale_factor();
    let red = crate::Hsla::from(rgb(LIST));
    let frame = crate::stage::tests::frame(&cx.core.items, &cx.core.layers, scale);
    let shown = frame.quads.iter().filter(|q| q.background.solid == red).map(|q| q.bounds.intersect(&q.content_mask.bounds)).filter(|b| !b.is_empty()).reduce(|a, b| a.union(&b));
    (shown.map(|b| ((b.top().0 / scale).round(), (b.bottom().0 / scale).round())), read)
}

/// The list is under the field wherever the pane is scrolled to, every
/// row of it that fits the window, though the pane ends at 60. A press
/// down there is the list's.
#[test]
fn a_list_raised_in_a_scrolled_pane_is_drawn_and_pressed_where_it_shows() {
    crate::clock_tests::program();
    let window = crate::open_window(WindowSpec::new("raised", 100.0, 700.0), |_| Pane { scroll: ScrollHandle::new(), pressed: Rc::new(Cell::new(0)) });
    let ask = |down: f32| {
        let (tx, rx) = mpsc::channel();
        window.update(move |pane, cx| {
            pane.scroll.set_offset(cx, point(px(0.0), px(-down)));
            let _ = tx.send(());
        });
        rx.recv_timeout(HANG_GUARD).expect("the window answers");
        let (tx, rx) = mpsc::channel();
        window.with(move |cx| {
            cx.flush_then(move |cx| {
                let _ = tx.send(list_now(cx));
            })
        });
        rx.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the window to draw")
    };
    assert_eq!(ask(0.0), (Some((180.0, 700.0)), Some((180.0, 700.0))), "to the window's foot");
    assert_eq!(ask(120.0), (Some((60.0, 660.0)), Some((60.0, 660.0))));
    let (tx, rx) = mpsc::channel();
    window.with(move |cx| {
        let _ = tx.send(cx.headless_click(point(px(40.0), px(600.0))));
    });
    rx.recv_timeout(HANG_GUARD).expect("the window answers").recv_timeout(HANG_GUARD).expect("the display took the click");
    let (tx, rx) = mpsc::channel();
    window.update(move |pane, _| {
        let _ = tx.send(pane.pressed.get());
    });
    assert_eq!(rx.recv_timeout(HANG_GUARD).expect("the window answers"), 1, "a press on the list where it shows");
    window.close();
}
