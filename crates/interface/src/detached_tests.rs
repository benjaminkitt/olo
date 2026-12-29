//! A view inside another that is out of the window, changed meanwhile,
//! shows what it is now once the outer one is placed again: a field
//! cleared in a form that was closed at the time. On a real window of the
//! headless program.

use std::{sync::mpsc, time::Duration};

use crate::{Child, Cx, Element, IntoElement as _, ParentElement as _, Styled as _, View, WindowCx, WindowSpec, div, px, rgb};

const HANG_GUARD: Duration = Duration::from_secs(20);
const RED: u32 = 0xff0000;

/// A red bar `width` points wide.
struct Bar {
    width: f32,
}

impl View for Bar {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        div().w(px(self.width)).h(px(10.0)).bg(rgb(RED)).into_element()
    }
}

struct Form {
    bar: Child<Bar>,
}

impl View for Form {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        div().size_full().child(&self.bar).into_element()
    }
}

struct Page {
    form: Child<Form>,
    open: bool,
}

impl View for Page {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        let page = div().size_full();
        if self.open { page.child(&self.form) } else { page }.into_element()
    }
}

/// How wide the bar is where the window shows it.
fn bar_now(cx: &mut WindowCx) -> Option<f32> {
    let scale = cx.scale_factor();
    let red = crate::Hsla::from(rgb(RED));
    cx.core.items.iter().flat_map(|item| item.list.scene.quads.iter()).find(|q| q.background.solid == red).map(|q| (q.bounds.size.width.0 / scale).round())
}

#[test]
fn a_view_changed_while_what_holds_it_is_out_of_the_window_is_right_when_it_comes_back() {
    crate::clock_tests::program();
    let window = crate::open_window(WindowSpec::new("detached", 100.0, 40.0), |cx| {
        let form = cx.new_view(|cx| Form { bar: cx.new_view(|_| Bar { width: 20.0 }) });
        Page { form, open: true }
    });
    let step = |change: fn(&mut Page, &mut Cx<Page>)| {
        let (tx, rx) = mpsc::channel();
        window.update(move |page, cx| {
            change(page, cx);
            cx.flush_then(move |cx| {
                let _ = tx.send(bar_now(cx));
            });
        });
        rx.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the window to draw")
    };
    let open = |page: &mut Page, cx: &mut Cx<Page>| {
        page.open = !page.open;
        cx.invalidate();
    };
    assert_eq!(step(|_, _| ()), Some(20.0));
    assert_eq!(step(open), None, "the form is closed");
    let widen = |page: &mut Page, cx: &mut Cx<Page>| {
        page.form.update(cx, |form, cx| {
            form.bar.update(cx, |bar, cx| {
                bar.width = 60.0;
                cx.invalidate();
            });
        });
    };
    assert_eq!(step(widen), None);
    assert_eq!(step(open), Some(60.0), "opened again");
    window.close();
}
