//! The window's clock (`Painter::paint_again_within`) draws again only
//! what can be seen. A drawing that moves with time (a working agent's
//! turning ring) and is out of sight at a tick (scrolled out of its
//! list, in a tab page not chosen) isn't drawn; it is drawn in the flush
//! it comes back into sight in; and one that is gone is forgotten. And
//! what it draws is drawn at the moment it last ticked, whenever it's
//! drawn. Each on a real window of a headless program.

use std::{
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};

use crate::{Cx, Element, InteractiveElement as _, ParentElement as _, ScrollHandle, Styled as _, View, WindowHandle, WindowSpec, canvas, div, point, px};

/// The program the windows belong to: started once, headless (never on
/// the display of whoever runs the tests); the offscreen drawing's tests
/// share it.
pub(crate) fn program() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        // SAFETY: said before the display thread (which reads it) starts;
        // this is the only place in this crate's tests that starts it.
        unsafe { std::env::set_var("OLO_HEADLESS", "1") };
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("clock-test-app".into())
            .spawn(move || {
                crate::run("olo.clock-test", |_| {
                    crate::stay_resident();
                    let _ = tx.send(());
                })
            })
            .expect("a thread");
        rx.recv_timeout(Duration::from_secs(20)).expect("the headless program started");
    });
}

/// A mark that moves with time, at the top of a list 100 points tall
/// whose content is 400: it counts each time it is drawn, and asks to be
/// drawn again in an hour (so only a tick the test makes draws it).
struct Marked {
    list: ScrollHandle,
    drawn: Arc<AtomicUsize>,
    /// The moment it was last drawn at (`Painter::moment`).
    at: Arc<Mutex<Duration>>,
    /// What it shows besides (a row's words): changed, it's drawn again.
    words: u64,
    /// The page it is in isn't the one chosen.
    hidden: bool,
    /// It is there at all.
    there: bool,
}

impl View for Marked {
    type Message = ();

    fn body(&mut self, _cx: &mut Cx<Self>) -> Element {
        let (drawn, at) = (self.drawn.clone(), self.at.clone());
        // (Its drawing kept as the view says what it shows again: only the
        // clock, coming into sight or its words changing draw it.)
        let mark = canvas(move |g, _| {
            drawn.fetch_add(1, Ordering::SeqCst);
            *at.lock().unwrap() = g.moment();
            g.paint_again_within(3600.0);
        })
        .paint_key(self.words)
        .w(px(10.0))
        .h(px(10.0));
        let mut content = div().flex().flex_col().w(px(100.0)).h(px(400.0));
        if self.there {
            content = content.child(mark);
        }
        let list = div().overflow_y_scroll().track_scroll(&self.list).w(px(100.0)).h(px(100.0)).child(content);
        let page = div().w(px(100.0)).h(px(100.0)).child(list);
        let page = if self.hidden { page.invisible() } else { page };
        div().size_full().child(page)
    }
}

fn open() -> (WindowHandle<Marked>, Arc<AtomicUsize>) {
    program();
    let drawn = Arc::new(AtomicUsize::new(0));
    let counted = drawn.clone();
    let window = crate::open_window(WindowSpec::new("clock", 200.0, 200.0), move |_| Marked { list: ScrollHandle::new(), drawn: counted, at: Arc::default(), words: 1, hidden: false, there: true });
    (window, drawn)
}

/// The moment its mark was last drawn at.
fn drawn_at(window: &WindowHandle<Marked>) -> Duration {
    on(window, |view, _| *view.at.lock().unwrap())
}

/// Runs `f` on the window's looper, its view to hand, the view saying
/// what it shows again; then the window's flush (once the view is back in
/// its place: while `f` runs it's out of it, and a flush then would pass
/// over its body). What `f` gave.
fn on<R: Send + 'static>(window: &WindowHandle<Marked>, f: impl FnOnce(&mut Marked, &mut Cx<Marked>) -> R + Send + 'static) -> R {
    let (tx, rx) = mpsc::channel();
    window.update(move |view, cx| {
        let _ = tx.send(f(view, cx));
        cx.invalidate();
    });
    let (flushed, done) = mpsc::channel();
    window.with(move |cx| {
        assert!(cx.flush_now());
        let _ = flushed.send(());
    });
    done.recv_timeout(Duration::from_secs(20)).expect("the window's looper flushed");
    rx.recv_timeout(Duration::from_secs(20)).expect("the window's looper answered")
}

/// The clock ticks (as its timer would), and the window flushes.
fn tick(window: &WindowHandle<Marked>) {
    on(window, |_, cx| cx.tick_clock());
}

#[test]
fn a_moving_drawing_scrolled_out_of_sight_is_drawn_again_only_once_it_is_back() {
    let (window, drawn) = open();
    on(&window, |_, _| ());
    // In sight: drawn at a tick.
    let first = drawn.load(Ordering::SeqCst);
    assert!(first >= 1, "drawn as it was first shown");
    tick(&window);
    assert_eq!(drawn.load(Ordering::SeqCst), first + 1, "in sight, drawn at a tick");
    // Scrolled out of sight (the list's content 400 points, 100 shown):
    // not drawn at a tick.
    on(&window, |view, cx| {
        let list = view.list.clone();
        list.set_offset(cx, point(px(0.0), px(-200.0)));
    });
    let out = drawn.load(Ordering::SeqCst);
    tick(&window);
    tick(&window);
    assert_eq!(drawn.load(Ordering::SeqCst), out, "out of sight, drawn at a tick");
    // Scrolled back: drawn in the flush it came back in, with nothing
    // else asking.
    on(&window, |view, cx| {
        let list = view.list.clone();
        list.set_offset(cx, point(px(0.0), px(0.0)));
    });
    assert_eq!(drawn.load(Ordering::SeqCst), out + 1, "back in sight, not drawn");
    // And it moves on with the clock.
    tick(&window);
    assert_eq!(drawn.load(Ordering::SeqCst), out + 2, "back in sight, not drawn at a tick");
    window.close();
}

#[test]
fn a_moving_drawing_in_a_page_not_chosen_is_drawn_again_only_once_it_is_chosen() {
    let (window, drawn) = open();
    on(&window, |_, _| ());
    let first = drawn.load(Ordering::SeqCst);
    assert!(first >= 1, "drawn as it was first shown");
    on(&window, |view, _| view.hidden = true);
    let hidden = drawn.load(Ordering::SeqCst);
    tick(&window);
    tick(&window);
    assert_eq!(drawn.load(Ordering::SeqCst), hidden, "its page hidden, drawn at a tick");
    on(&window, |view, _| view.hidden = false);
    assert_eq!(drawn.load(Ordering::SeqCst), hidden + 1, "its page chosen, not drawn");
    tick(&window);
    assert_eq!(drawn.load(Ordering::SeqCst), hidden + 2, "its page chosen, not drawn at a tick");
    window.close();
}

#[test]
fn a_moving_drawing_set_aside_and_then_gone_is_forgotten() {
    let (window, _) = open();
    on(&window, |_, _| ());
    on(&window, |view, cx| {
        let list = view.list.clone();
        list.set_offset(cx, point(px(0.0), px(-200.0)));
    });
    tick(&window);
    let aside = on(&window, |_, cx| cx.core.clock.aside.len());
    assert_eq!(aside, 1, "out of sight at a tick, set aside");
    on(&window, |view, _| view.there = false);
    let aside = on(&window, |_, cx| cx.core.clock.aside.len());
    assert_eq!(aside, 0, "gone, and still kept aside");
    window.close();
}

#[test]
fn a_moving_drawing_drawn_again_between_ticks_is_drawn_at_the_last_ticks_moment() {
    let (window, drawn) = open();
    on(&window, |_, _| ());
    tick(&window);
    let ticked = drawn_at(&window);
    // Drawn again for its words, later, before the next tick: at the
    // tick's moment still, so the same picture (no frame).
    std::thread::sleep(Duration::from_millis(30));
    let before = drawn.load(Ordering::SeqCst);
    on(&window, |view, _| view.words += 1);
    assert_eq!(drawn.load(Ordering::SeqCst), before + 1, "its words changed, not drawn again");
    assert_eq!(drawn_at(&window), ticked, "drawn again between ticks at another moment than the tick's");
    // The next tick moves it on.
    tick(&window);
    assert!(drawn_at(&window) >= ticked + Duration::from_millis(30), "a tick 30 ms on drew it at the moment before");
    window.close();
}
