//! A view asked to take the keyboard while what takes it is turned off
//! (a password field waiting for its prompt) waits for it without being
//! made again: asked again at every pass of every flush, it was made
//! eight times a flush for as long as it stayed off, and the window's
//! fallback never had the keyboard (Neon's review, 2026-11-29). The
//! fallback has the keyboard meanwhile. Turned on in a page that isn't
//! showing (a tab not chosen: laid out, hidden), it still waits, the
//! fallback keeping the keyboard; shown, it takes it then (Astra's
//! review, 2026-11-29: it took the keyboard unseen).
//!
//! Of two that ask before either is shown, the last to ask has the
//! keyboard once they are, whether each asked as a view or by its focus
//! handle. (The view had it whichever came last: the messages Armada opens
//! at one from its Activity page left it with the field under them,
//! 2026-12-26.) What asks by its handle before it is there waits behind
//! the fallback as a view does. (Forgotten as the fallback took the
//! keyboard, it never had it.)
//!
//! Every step is on the window's looper, in order: what changes, a flush
//! made there (`flush_now`), then what came of it read there. The first
//! build, the ask, five flushes apart from each other, and each turn, so
//! nothing is read before it's made. (Read from the test's thread once
//! the looper had looked quiet for a while, a slow looper could be read
//! before it had made what was asked, and the five changes could share
//! one flush: Astra's review of the test, 2026-11-29.) Its own test
//! program: it starts the headless display.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};

use olo_interface::{Child, Cx, Element, FocusHandle, InteractiveElement as _, IntoElement as _, ParentElement as _, Styled as _, View, WindowHandle, WindowSpec, div, px};

/// A field that takes the keyboard while it's on, counting its bodies.
struct Field {
    on: bool,
    bodies: Arc<AtomicUsize>,
}

impl View for Field {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        self.bodies.fetch_add(1, Ordering::SeqCst);
        div().w(px(120.0)).h(px(24.0)).focusable().disabled(!self.on).into_element()
    }
}

/// A window: a fallback that has the keys while nothing else asks for
/// them, the field on a page that may be hidden (as a tab's page not
/// chosen is: laid out, not shown), a well that is there or not, and a
/// line that changes (other flushes).
struct Holder {
    fallback: FocusHandle,
    field: Child<Field>,
    hidden: bool,
    well: Option<FocusHandle>,
    line: u32,
}

impl View for Holder {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        let page = div().child(&self.field);
        let page = if self.hidden { page.invisible() } else { page };
        let well = self.well.as_ref().map(|well| {
            let control = div().w(px(80.)).h(px(24.)).track_focus(well);
            if self.hidden { control.invisible() } else { control }
        });
        div().size_full().flex().flex_col().child(div().w(px(80.0)).h(px(24.0)).track_focus(&self.fallback)).child(page).children(well).child(format!("Line {}", self.line)).into_element()
    }
}

const WAIT: Duration = Duration::from_secs(10);

/// What the window says after a step: the field's bodies made so far, and
/// whether the field or the fallback has the keyboard.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Seen {
    bodies: usize,
    field: bool,
    fallback: bool,
}

/// Runs `change` on the window's own view, flushes the window, and reads
/// it: three things posted to its looper, run in that order.
fn step(window: &WindowHandle<Holder>, bodies: &Arc<AtomicUsize>, change: impl FnOnce(&mut Holder, &mut Cx<Holder>) + Send + 'static) -> Seen {
    window.update(change);
    window.with(|cx| assert!(cx.flush_now()));
    let (tx, rx) = mpsc::channel();
    let counted = bodies.clone();
    window.update(move |holder, cx| {
        let _ = tx.send(Seen { bodies: counted.load(Ordering::SeqCst), field: holder.field.is_focused(cx), fallback: holder.fallback.is_focused(cx) });
    });
    rx.recv_timeout(WAIT).expect("the window answers")
}

#[test]
fn a_view_turned_off_waits_for_the_keyboard_without_being_made_again() {
    // SAFETY: this program's only test, before it starts any thread.
    unsafe { std::env::set_var("OLO_HEADLESS", "1") };
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        olo_interface::run("olo.focus-waits-test", |_| {
            olo_interface::stay_resident();
            let _ = tx.send(());
        })
    });
    rx.recv_timeout(WAIT).expect("the program runs");
    let bodies = Arc::new(AtomicUsize::new(0));
    let counted = bodies.clone();
    let window: WindowHandle<Holder> = olo_interface::open_window(WindowSpec::new("Focus waits", 240.0, 120.0), move |cx| {
        let fallback = FocusHandle::new();
        fallback.focus_if_none(cx);
        Holder { fallback, field: cx.new_view(|_| Field { on: false, bodies: counted }), hidden: false, well: None, line: 0 }
    });
    // Built: the fallback has the keys.
    let built = step(&window, &bodies, |_, _| {});
    assert!(built.bodies >= 1 && built.fallback && !built.field, "built: {built:?}");
    // Asked for the keyboard while it's off: made once more at most, not
    // eight times a flush; the fallback keeps the keys.
    let asked = step(&window, &bodies, |holder, cx| holder.field.focus(cx));
    assert!(asked.bodies - built.bodies <= 1, "asked while off, the field was made {} times", asked.bodies - built.bodies);
    assert!(asked.fallback && !asked.field, "the fallback has the keys while it waits: {asked:?}");
    // Five flushes of the window, each its own: the waiting field isn't
    // made again.
    for line in 1..=5 {
        let seen = step(&window, &bodies, move |holder, cx| {
            holder.line = line;
            cx.invalidate();
        });
        assert_eq!(seen.bodies, asked.bodies, "flush {line} made the waiting field again");
        assert!(seen.fallback && !seen.field, "flush {line}: {seen:?}");
    }
    // Turned on in a page that isn't showing: it waits still.
    let hidden = step(&window, &bodies, |holder, cx| {
        holder.hidden = true;
        cx.invalidate();
        holder.field.update(cx, |field, cx| {
            field.on = true;
            cx.invalidate();
        });
    });
    assert!(hidden.fallback && !hidden.field, "on, but on a page not showing: no keyboard yet: {hidden:?}");
    // Shown: it takes the keyboard it asked for.
    let shown = step(&window, &bodies, |holder, cx| {
        holder.hidden = false;
        cx.invalidate();
    });
    assert!(shown.field && !shown.fallback, "shown, it has the keyboard it asked for: {shown:?}");
    // The field and a new well both ask before they are shown: the last has it.
    for well_last in [true, false] {
        step(&window, &bodies, |holder, cx| {
            (holder.hidden, holder.well) = (true, None);
            holder.fallback.focus(cx);
            cx.invalidate();
        });
        let both = step(&window, &bodies, move |holder, cx| {
            let well = FocusHandle::new();
            if well_last {
                holder.field.focus(cx);
                well.focus(cx);
            } else {
                well.focus(cx);
                holder.field.focus(cx);
            }
            (holder.hidden, holder.well) = (false, Some(well));
            cx.invalidate();
        });
        assert!(!both.fallback && both.field != well_last, "asked for by both, the well last: {well_last}: {both:?}");
    }
    window.close();
    // A window opened whose well asks before it is there: the fallback has
    // the keyboard till it is, then the well.
    let (counted, well) = (bodies.clone(), FocusHandle::new());
    let asks = well.clone();
    let window: WindowHandle<Holder> = olo_interface::open_window(WindowSpec::new("Focus waits", 240.0, 120.0), move |cx| {
        let fallback = FocusHandle::new();
        fallback.focus_if_none(cx);
        asks.focus(cx);
        Holder { fallback, field: cx.new_view(|_| Field { on: false, bodies: counted }), hidden: false, well: None, line: 0 }
    });
    assert!(step(&window, &bodies, |_, _| {}).fallback, "nothing has the keyboard while the well isn't there");
    let hidden = step(&window, &bodies, move |holder, cx| {
        holder.well = Some(well);
        holder.hidden = true;
        cx.invalidate();
    });
    assert!(hidden.fallback, "the hidden well took the keyboard before it was shown");
    let there = step(&window, &bodies, |holder, cx| {
        holder.hidden = false;
        cx.invalidate();
    });
    assert!(!there.fallback, "the fallback kept the keyboard the well had asked for: {there:?}");
    window.close();
}
