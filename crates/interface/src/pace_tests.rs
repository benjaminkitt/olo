//! When a window on a display draws what asks for a frame
//! (`Cx::invalidate_at_frame`). Out of sight, it draws a flood of changes
//! once a second at most. Nobody sees what it draws there, but each drawing
//! still lays the view out and uploads its pictures. A Remote Desktop out
//! of sight drew every picture its worker brought, which helped it fill
//! 42 GB of GPU memory.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::SeqCst},
        mpsc,
    },
    time::{Duration, Instant},
};

use raw_window_handle as rwh;

use crate::{
    Bounds, Cx, Element, FrameRegion, GpuSpecs, Pixels, PlatformAtlas, PlatformDisplay, PlatformInput, PlatformWindow, RequestFrameOptions, ScaledPixels, Scene, Size, Styled as _, View, WindowHandle,
    WindowId, WindowSpec,
    agent::Node,
    canvas,
    display::display,
    div, fill, rgb,
    stage::{Stage, WindowLink},
};

const HANG_GUARD: Duration = Duration::from_secs(20);

/// A picture replaced faster than frames are shown. It reports the number
/// of each one it draws, which also names it for agents, and when its
/// window goes out of sight or returns.
struct Picture {
    number: u32,
    drawn: mpsc::Sender<u32>,
    shown: mpsc::Sender<bool>,
}

impl View for Picture {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        let (number, drawn) = (self.number, self.drawn.clone());
        canvas(move |g, bounds| {
            let _ = drawn.send(number);
            g.agent(Node::label(number.to_string(), bounds));
            g.paint_quad(fill(bounds, rgb(number)));
        })
        .paint_key(number.into())
        .size_full()
    }

    fn window_shown(&mut self, shown: bool, _: &mut Cx<Self>) {
        let _ = self.shown.send(shown);
    }
}

/// Asks for its next frame each time it is made, while `asks` is set. It
/// always shows the same thing, so nothing else brings it a frame.
struct Restless {
    asks: bool,
    made: mpsc::Sender<()>,
}

impl View for Restless {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let _ = self.made.send(());
        if self.asks {
            cx.invalidate_at_frame();
        }
        div().size_full()
    }
}

/// The display a window is on. It asks for the window's next frame once it
/// has shown the last.
#[derive(Default)]
struct Screen {
    /// The test says when a frame shows (`show`). Otherwise each shows as
    /// soon as it is drawn.
    by_hand: bool,
    /// The window drew a frame, or asked for one with nothing new to draw,
    /// and it hasn't been shown.
    due: AtomicBool,
    /// It has been shown, so the next frame starts.
    shown: AtomicBool,
}

impl Screen {
    /// Shows the last frame of window `id` and asks it for the next. False
    /// if no frame was waiting to be shown.
    fn show(self: &Arc<Self>, id: WindowId) -> bool {
        let screen = self.clone();
        let shown = display().ask(move |on| {
            let due = screen.due.load(SeqCst);
            let wake = on.stage(id).and_then(|stage| stage.with_window(|window| window.frame_waker())).flatten();
            if let Some(wake) = wake.filter(|_| due) {
                screen.shown.store(true, SeqCst);
                wake(false);
            }
            due
        });
        shown.expect("the display thread runs")
    }
}

/// How the stage draws a frame. It says whether it drew one.
type DrawFrame = Box<dyn FnMut(RequestFrameOptions) -> bool>;

/// A window on a display, as the stage knows the Wayland one. A headless
/// window is never asked for a frame, so nothing is kept for one there.
/// This one is asked when it has something new, and it can't draw while
/// it is out of sight.
struct OnScreen {
    id: WindowId,
    size: Size<Pixels>,
    atlas: Arc<dyn PlatformAtlas>,
    screen: Arc<Screen>,
    suspended: Cell<bool>,
    draw_frame: Rc<RefCell<Option<DrawFrame>>>,
}

impl PlatformWindow for OnScreen {
    fn on_request_frame(&self, draw_frame: DrawFrame) {
        *self.draw_frame.borrow_mut() = Some(draw_frame);
    }

    /// What is new is drawn at once. While the display has yet to show the
    /// last frame, it waits until the display asks for the next.
    fn frame_waker(&self) -> Option<Rc<dyn Fn(bool)>> {
        let (slot, screen) = (self.draw_frame.clone(), self.screen.clone());
        Some(Rc::new(move |_| {
            let mut started = screen.shown.swap(false, SeqCst);
            if screen.due.load(SeqCst) && !started {
                return;
            }
            loop {
                let Some(mut draw_frame) = slot.borrow_mut().take() else { return };
                screen.due.store(false, SeqCst);
                if draw_frame(RequestFrameOptions { started, ..Default::default() }) {
                    screen.due.store(true, SeqCst);
                }
                *slot.borrow_mut() = Some(draw_frame);
                if screen.by_hand || !screen.due.load(SeqCst) {
                    return;
                }
                started = true;
            }
        }))
    }

    fn want_frame(&self) {
        self.screen.due.store(true, SeqCst);
    }

    fn begin_frame(&self, _: Option<&[Bounds<ScaledPixels>]>) -> FrameRegion {
        if self.suspended.get() { FrameRegion::None } else { FrameRegion::All }
    }

    fn is_suspended(&self) -> bool {
        self.suspended.get()
    }

    fn headless_suspended(&self, suspended: bool) {
        self.suspended.set(suspended);
        // The Wayland window asks for a frame as it comes back. So does
        // this one, once the stage has let go of it.
        if !suspended {
            let id = self.id;
            display().post(move |on| {
                let wake = on.stage(id).and_then(|stage| stage.with_window(|window| window.frame_waker())).flatten();
                if let Some(wake) = wake {
                    wake(true);
                }
            });
        }
    }

    fn content_size(&self) -> Size<Pixels> {
        self.size
    }

    fn scale_factor(&self) -> f32 {
        1.0
    }

    fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        self.atlas.clone()
    }

    fn draw(&self, _: &Scene) -> bool {
        true
    }

    fn is_maximized(&self) -> bool {
        false
    }

    fn is_fullscreen(&self) -> bool {
        false
    }

    fn display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        None
    }

    fn gpu_specs(&self) -> Option<GpuSpecs> {
        None
    }

    fn resize(&mut self, _: Size<Pixels>) {}
    fn activate(&self) {}
    fn set_title(&mut self, _: &str) {}
    fn toggle_fullscreen(&self) {}
    fn on_input(&self, _: Box<dyn FnMut(PlatformInput)>) {}
    fn on_active_status_change(&self, _: Box<dyn FnMut(bool)>) {}
    fn on_hover_status_change(&self, _: Box<dyn FnMut(bool)>) {}
    fn on_resize(&self, _: Box<dyn FnMut(Size<Pixels>, f32)>) {}
    fn on_moved(&self, _: Box<dyn FnMut()>) {}
    fn on_should_close(&self, _: Box<dyn FnMut() -> bool>) {}
    fn on_close(&self, _: Box<dyn FnOnce()>) {}
    fn on_appearance_changed(&self, _: Box<dyn FnMut()>) {}
    fn update_ime_position(&self, _: Bounds<Pixels>) {}
}

impl rwh::HasWindowHandle for OnScreen {
    fn window_handle(&self) -> Result<rwh::WindowHandle<'_>, rwh::HandleError> {
        Err(rwh::HandleError::Unavailable)
    }
}

impl rwh::HasDisplayHandle for OnScreen {
    fn display_handle(&self) -> Result<rwh::DisplayHandle<'_>, rwh::HandleError> {
        Err(rwh::HandleError::Unavailable)
    }
}

/// Runs `f` on the view, then waits until the looper has next drawn what
/// it will and the display thread has taken it. The looper decides when
/// to draw. Nothing here asks it to.
fn settled<V: View>(window: &WindowHandle<V>, f: impl FnOnce(&mut V, &mut Cx<V>) + Send + 'static) {
    let (tx, done) = mpsc::channel();
    window.update(move |view, cx| {
        f(view, cx);
        cx.after_flush(move |_| {
            display().post(move |_| {
                let _ = tx.send(());
            });
        });
    });
    done.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the window to draw");
}

/// Puts `window`, which opened with no display, on `screen`.
fn put_on<V: View>(screen: &Arc<Screen>, window: &WindowHandle<V>) {
    let screen = screen.clone();
    settled(window, move |_, cx| {
        let (id, looper) = (cx.window_id(), cx.looper.handle());
        let (size, atlas) = (cx.core.size, cx.core.gfx.sprite_atlas.clone());
        let pace = display().ask(move |on| {
            let window = OnScreen { id, size, atlas, screen, suspended: Cell::default(), draw_frame: Rc::default() };
            let (stage, opened) = Stage::new(id, Box::new(window), WindowLink { looper, id });
            on.stages.insert(id, stage);
            opened.pace
        });
        cx.core.pace = pace.expect("the display thread runs");
        cx.refresh();
    });
}

#[test]
fn a_window_out_of_sight_draws_a_flood_once_a_second_and_catches_up_when_it_is_back() {
    crate::clock_tests::program();
    let (drawn_tx, drawn) = mpsc::channel();
    let (shown_tx, shown) = mpsc::channel();
    let window = crate::open_window(WindowSpec::new("pace", 100.0, 100.0), move |_| Picture { number: 0, drawn: drawn_tx, shown: shown_tx });
    put_on(&Arc::default(), &window);
    drawn.try_iter().for_each(drop);
    let bring = |number: u32| {
        settled(&window, move |view, cx| {
            view.number = number;
            cx.invalidate_at_frame();
        });
    };

    (1..=20).for_each(bring);
    assert_eq!(drawn.try_iter().collect::<Vec<_>>(), (1..=20).collect::<Vec<u32>>(), "in sight, with no frame waiting to show, each is drawn as it comes");

    window.with(|cx| cx.headless_suspended(true));
    assert_eq!(shown.recv_timeout(HANG_GUARD), Ok(false), "told that it went out of sight");
    let began = Instant::now();
    (21..=40).for_each(bring);
    let (took, count) = (began.elapsed(), drawn.try_iter().count());
    assert!(count <= 1 + took.as_secs() as usize, "out of sight, {count} of the 20 pictures that came in {took:?} were drawn");

    // The test moves the start of the wait back a second, so it needn't
    // wait one out.
    settled(&window, |view, cx| {
        cx.core.held_since = Some(Instant::now() - Duration::from_secs(1));
        view.number = 41;
        cx.invalidate_at_frame();
    });
    assert_eq!(drawn.try_iter().collect::<Vec<_>>(), [41], "after a second the next to come is drawn, and none of those before it");

    bring(42);
    let (tx, read) = mpsc::channel();
    window.with(move |cx| {
        cx.flush_then(move |cx| {
            let _ = tx.send(cx.agent_nodes().into_iter().filter_map(|node| node.name).map(|name| name.to_string()).collect::<Vec<_>>());
        });
    });
    assert_eq!(read.recv_timeout(HANG_GUARD), Ok(vec!["42".to_owned()]), "an agent reading the window out of sight finds the last to come");
    drawn.try_iter().for_each(drop);

    bring(43);
    window.with(|cx| cx.headless_suspended(false));
    assert_eq!(drawn.recv_timeout(HANG_GUARD), Ok(43), "back in sight, the last is drawn with nothing else asking");
    window.close();
}

// Token Manager asks for a second pass from its `body`, to scroll to the
// account just signed in. It got one only when something else happened in
// its window.
#[test]
fn a_view_that_asks_in_its_body_is_made_again_once_a_frame_until_it_stops() {
    crate::clock_tests::program();
    let (made_tx, made) = mpsc::channel();
    let window = crate::open_window(WindowSpec::new("restless", 100.0, 100.0), move |_| Restless { asks: true, made: made_tx });
    let (id, screen) = (window.id(), Arc::new(Screen { by_hand: true, ..Default::default() }));
    put_on(&screen, &window);
    made.try_iter().for_each(drop);
    let other_messages = || (0..5).for_each(|_| settled(&window, |_, _| {}));

    for _ in 0..3 {
        let began = Instant::now();
        assert!(screen.show(id), "the window gave the display no frame to show");
        // Nothing but the view has asked for this.
        made.recv_timeout(HANG_GUARD).expect("the view asked for its next frame and was never made again");
        other_messages();
        // (What is kept for a frame is drawn without one after a second.)
        let (took, count) = (began.elapsed(), made.try_iter().count());
        assert!(count <= took.as_secs() as usize, "made {count} more times in {took:?}, before its next frame");
    }

    settled(&window, |view, _| view.asks = false);
    assert!(screen.show(id), "the window gave the display no frame to show");
    made.recv_timeout(HANG_GUARD).expect("the view wasn't made for the last frame it asked for");
    other_messages();
    assert!(!screen.show(id) && made.try_recv().is_err(), "the window went on working for a view that had stopped asking");

    // The looper knows that it is out of sight by the second message.
    window.with(|cx| cx.headless_suspended(true));
    other_messages();
    made.try_iter().for_each(drop);
    let began = Instant::now();
    settled(&window, |view, cx| {
        view.asks = true;
        cx.invalidate();
    });
    other_messages();
    let (took, count) = (began.elapsed(), made.try_iter().count());
    assert!(count <= 1 + took.as_secs() as usize, "out of sight, the view was made {count} times in {took:?}");
    assert!(!screen.show(id), "out of sight, the window asks for frames");

    window.with(|cx| cx.headless_suspended(false));
    made.recv_timeout(HANG_GUARD).expect("back in sight, the view wasn't made for the frame it asked for");
    window.close();
}
