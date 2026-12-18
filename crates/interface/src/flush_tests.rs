//! A window isn't drawn while one of its views is in use. A view is out
//! of its place while its handler runs (`update_view`). A flush asked for
//! then passed over the view's body, drew its canvases as nothing,
//! marked both as done and answered true, so the window kept what it
//! showed before (or nothing, before its first frame) until something
//! else changed. A kit menu flushed from its own view before its first
//! frame kept an empty window for a test's whole hang guard
//! (2026-12-17). On a real window of the headless program.

use std::{sync::mpsc, time::Duration};

use crate::{Cx, Element, ParentElement as _, Styled as _, View, WindowSpec, canvas, div};

const HANG_GUARD: Duration = Duration::from_secs(20);

/// A number, drawn by a canvas that names it for agents.
struct Counter(u64);

impl View for Counter {
    type Message = ();

    fn body(&mut self, _cx: &mut Cx<Self>) -> Element {
        let count = self.0;
        div().size_full().child(canvas(move |g, bounds| g.agent(crate::agent::Node::label(count.to_string(), bounds))).paint_key(count).size_full())
    }
}

#[test]
fn a_flush_asked_for_from_a_view_s_own_handler_waits_for_the_view() {
    crate::clock_tests::program();
    let window = crate::open_window(WindowSpec::new("flush", 100.0, 100.0), |_| Counter(1));
    // The view changes what it shows and asks for the flush itself.
    let (tx, inside) = mpsc::channel();
    window.update(move |counter, cx| {
        counter.0 = 2;
        cx.invalidate();
        let _ = tx.send(cx.flush_now());
    });
    let inside = inside.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the view's handler");
    // Once the view is back the window draws what it said.
    let (tx, drawn) = mpsc::channel();
    window.with(move |cx| {
        cx.flush_then(move |cx| {
            let _ = tx.send(cx.agent_nodes().into_iter().filter_map(|node| node.name).map(|name| name.to_string()).collect::<Vec<_>>());
        })
    });
    let drawn = drawn.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the window to draw");
    assert_eq!((inside, drawn), (false, vec!["2".to_owned()]), "whether it said it drew with its view out, and what it shows once the view is back");
    window.close();
}
