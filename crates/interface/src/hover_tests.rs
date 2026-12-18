//! A node lit by a style that also sets the look of its text goes dark
//! when what lit it ends. Its new look draws nothing, and when the text's
//! look changed only the nodes that draw something were drawn again, so
//! the light stayed where it was. Every row the pointer crossed in a
//! popover's list stayed lit (its rows' hover style sets a background and
//! the text's colour), 2026-12-18. On a real window of the headless
//! program.

use std::{sync::mpsc, time::Duration};

use crate::{Cx, Element, InteractiveElement as _, ParentElement as _, Styled as _, View, WindowCx, WindowSpec, div, point, px, rgb};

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

/// The tops of what the window shows lit, in points.
fn lit_now(cx: &mut WindowCx) -> Vec<f32> {
    let scale = cx.scale_factor();
    let red = crate::Hsla::from(rgb(LIT));
    let mut tops: Vec<f32> =
        cx.core.items.iter().flat_map(|item| item.list.scene.quads.iter().filter(|q| q.background.solid == red).map(move |q| ((q.bounds.origin.y.0 + item.by.y.0) / scale).round())).collect();
    tops.sort_by(f32::total_cmp);
    tops
}

#[test]
fn a_row_lit_by_a_style_that_sets_its_text_goes_dark_when_that_ends() {
    crate::clock_tests::program();
    let window = crate::open_window(WindowSpec::new("lit", 100.0, 60.0), |_| Rows { chosen: None });
    let lit = || {
        let (tx, rx) = mpsc::channel();
        window.with(move |cx| {
            cx.flush_then(move |cx| {
                let _ = tx.send(lit_now(cx));
            })
        });
        rx.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the window to draw")
    };
    // (Drawn first: a move reaches the window only where what it shows
    // says the move matters.)
    assert_eq!(lit(), Vec::<f32>::new(), "nothing is lit before the pointer comes");
    // The pointer down the rows: the row under it is lit, it alone.
    for (row, y) in [(0, 10.0), (1, 30.0), (2, 50.0)] {
        let (tx, rx) = mpsc::channel();
        window.with(move |cx| {
            let _ = tx.send(cx.headless_move(point(px(50.0), px(y)), None, Default::default()));
        });
        rx.recv_timeout(HANG_GUARD).expect("the window answers").recv_timeout(HANG_GUARD).expect("the display took the move");
        assert_eq!(lit(), [row as f32 * 20.0], "the pointer on row {row}: it alone is lit");
    }
    // The view chooses the first row, then lets it go.
    for (chosen, shown) in [(Some(0), vec![0.0, 40.0]), (None, vec![40.0])] {
        window.update(move |rows, cx| {
            rows.chosen = chosen;
            cx.invalidate();
        });
        assert_eq!(lit(), shown, "with {chosen:?} chosen, and the pointer on the last row");
    }
    window.close();
}
