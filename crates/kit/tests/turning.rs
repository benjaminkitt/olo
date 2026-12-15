//! What turns in the kit's drawings asks the window's clock itself: a
//! drawing that draws `style::spinner` and nothing else, and never asks
//! to be drawn again, is drawn again at the clock's next tick, further
//! round. (Preview's rich view drew a spinner and never asked: drawn at
//! the clock's moment, it stood still.)

use std::{
    sync::{Arc, Mutex, OnceLock, mpsc},
    time::Duration,
};

use olo_kit::{Cx, Element, IntoElement as _, Styled as _, View, WindowCx, WindowHandle, WindowOptions, canvas, style};

/// The program the test's window belongs to: started once, headless.
fn program() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        // SAFETY: said before the display thread (which reads it) starts;
        // this is the only program this test's binary starts.
        unsafe { std::env::set_var("OLO_HEADLESS", "1") };
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("turning-test-app".into())
            .spawn(move || {
                olo_interface::run("olo.turning-test", |_| {
                    olo_interface::stay_resident();
                    let _ = tx.send(());
                })
            })
            .expect("a thread");
        rx.recv_timeout(Duration::from_secs(20)).expect("the program started");
    });
}

/// A spinner over the whole window, and each moment it was drawn at.
struct Spinning {
    drawn_at: Arc<Mutex<Vec<Duration>>>,
}

impl View for Spinning {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        let drawn_at = self.drawn_at.clone();
        canvas(move |g, b| {
            drawn_at.lock().unwrap().push(g.moment());
            style::spinner(g, b.center(), 9.0, style::c([0x5e, 0x6e, 0x84, 0xff]));
        })
        .size_full()
        .into_any_element()
    }
}

/// Runs `f` on the window's looper and shows what it changed; what `f`
/// gave.
fn on<R: Send + 'static>(window: &WindowHandle<Spinning>, f: impl FnOnce(&mut WindowCx) -> R + Send + 'static) -> R {
    let (tx, rx) = mpsc::channel();
    window.with(move |cx| {
        let got = f(cx);
        assert!(cx.flush_now());
        let _ = tx.send(got);
    });
    rx.recv_timeout(Duration::from_secs(20)).expect("the window's looper answered")
}

#[test]
fn a_spinner_is_drawn_again_further_round_at_the_clocks_next_tick_though_its_drawing_never_asks() {
    program();
    let drawn_at = Arc::new(Mutex::new(Vec::new()));
    let kept = drawn_at.clone();
    let window = olo_kit::open_window(WindowOptions::new("Spinning", 120.0, 120.0), move |_| Spinning { drawn_at: kept });
    on(&window, |_| ());
    let shown = drawn_at.lock().unwrap().clone();
    let was = *shown.last().expect("drawn as it was shown");
    on(&window, |cx| cx.headless_tick());
    let ticked = drawn_at.lock().unwrap().clone();
    assert_eq!(ticked.len(), shown.len() + 1, "drawn again at the clock's next tick: the spinner asked for it");
    // (A turn a second: drawn at a later moment, less than a second on,
    // it's further round.)
    let is = *ticked.last().unwrap();
    assert!(is > was && is - was < Duration::from_secs(1), "drawn at {was:?}, then at {is:?}");
}
