use super::*;

#[test]
fn changing_rows_cancels_a_held_row_but_leaves_the_header_alone() {
    let list = ListModel::new(false);
    for (row, band, open) in [(Some(1), false, true), (Some(1), false, false), (None, true, false)] {
        let base = list.state().band(Mods::default());
        list.0.borrow_mut().drag = Some(Drag::Press { from: Point::default(), at: Point::default(), row, base, band, now: Point::default(), defer: row.is_some(), open, click: !open && !band });
        list.cancel_row_press();
        assert!(list.0.borrow().drag.is_none());
    }
    let revision = list.0.borrow().rows_revision;
    list.0.borrow_mut().drag = Some(Drag::Title { column: 0, x: px(6.), moved: false });
    list.cancel_row_press();
    assert!(matches!(list.0.borrow().drag, Some(Drag::Title { column: 0, .. })));
    list.0.borrow_mut().drag = Some(Drag::Divider { column: 1, x: px(86.), width: 80. });
    list.cancel_row_press();
    assert!(matches!(list.0.borrow().drag, Some(Drag::Divider { column: 1, .. })));
    assert_eq!(list.0.borrow().rows_revision, revision);
}

#[test]
fn a_cell_is_where_its_column_is_shown() {
    let model = ListModel::new(false);
    let columns = [Column::new("Name", 220.0), Column::new("Size", 80.0), Column::new("Kind", 120.0)];
    let row = m::LIST_ROW;
    // As given: Size is the second, on the third row.
    let b = model.cell_bounds(&columns, 2, 1);
    assert_eq!((b.left(), b.top(), b.size.width, b.size.height), (px(220.0), px(2.0 * row), px(80.0), px(row)));
    // Moved first and widened by the person: Name follows it.
    {
        let mut m = model.0.borrow_mut();
        m.order = vec!["Size".into(), "Name".into(), "Kind".into()];
        m.widths.insert("Size".into(), 100.0);
    }
    let b = model.cell_bounds(&columns, 0, 0);
    assert_eq!((b.left(), b.top(), b.size.width), (px(100.0), px(0.0), px(220.0)));
}

#[cfg(feature = "lint")]
#[test]
fn ui_lint_a_shorter_list_keeps_a_visible_selection_without_undoing_a_scroll() {
    use crate::{WindowHandle, WindowOptions, lint};

    fn ask<R: Send + 'static>(w: &WindowHandle<Tracks>, f: impl FnOnce(&mut Tracks, &mut Cx<Tracks>) -> R + Send + 'static) -> R {
        lint::drawn(w, move |cx| cx.update_main_view(f).unwrap())
    }

    struct Tracks {
        list: ListModel,
        height: f32,
    }

    impl View for Tracks {
        type Message = ();

        fn body(&mut self, cx: &mut Cx<Self>) -> Element {
            let list = ColumnListView::new(cx, "tracks", &self.list, vec![Column::new("Name", 140.)], 26, |_: &Tracks, cell, g| cell.text(g, format!("Track {}", cell.row + 1)));
            div().size_full().child(div().w_full().h(px(self.height)).child(list))
        }
    }

    let _lint = lint::Lint::new();
    let w = crate::open_window(WindowOptions::new("Tracks", 320., 480.), |_| Tracks { list: ListModel::new(false), height: 440. });
    let resize = |height| {
        ask(&w, move |v, cx| {
            v.height = height;
            cx.invalidate();
        });
        lint::settle(&w);
    };
    let visible = || {
        ask(&w, |v, _| {
            let view = v.list.rows_bounds();
            let row = v.list.row_bounds(23);
            row.top() >= view.top() - px(0.5) && row.bottom() <= view.bottom() + px(0.5)
        })
    };
    for scale in [1., 1.25, 1.5, 1.75, 2.] {
        ask(&w, move |_, cx| cx.set_headless_scale(scale));
        resize(440.);
        ask(&w, |v, cx| {
            v.list.select_row(23);
            v.list.reveal(cx, 23);
            cx.invalidate();
        });
        assert!(visible(), "reveal at {scale}");
        resize(238.);
        assert!(visible(), "shorter list at {scale}");
        // A hosted panel can shrink before its footer folds. The list
        // has less than one row of space on that intermediate pass.
        resize(26.);
        resize(68.);
        assert!(visible(), "after folding the footer at {scale}");
        // A new layout clamps the offset to a fractional bottom.
        // The next pass draws on the nearest whole device pixel.
        resize(387.);
        ask(&w, |v, cx| {
            v.height = 302.;
            let handle = v.list.scroll();
            let at = handle.offset();
            handle.set_offset(cx, point(at.x, at.y + px(0.003)));
            cx.invalidate();
        });
        lint::settle(&w);
        assert!(visible(), "after opening the footer at {scale}");
        resize(26.);
        resize(63.);
        assert!(visible(), "after returning to the short layout at {scale}");
        ask(&w, |v, cx| v.list.reveal(cx, 0));
        assert!(!visible(), "browsing other rows at {scale}");
        resize(146.);
        resize(26.);
        resize(68.);
        assert!(!visible(), "preserve the user's scroll at {scale}");
        assert_eq!(ask(&w, |v, _| v.list.selected_row()), Some(23));
    }
    w.close();
}
