//! A window dragged from inside with the drag key held (Preferences ▸
//! Windows ▸ Dragging a Window), driven through the same input path as
//! the IPC's synthetic events: where its top may go, where it comes back
//! out of a tile or a zoom, and what happens when it is put away while
//! the press is still down. And the zoom it comes out of: however the
//! glide into or out of it ends, its app is told it's resized no longer,
//! is never given the zoom's size as its own, and is zoomed on the
//! display it was gliding to.
use super::touch_input_tests::{Touch, Window};
use crate::{
    input_thread::test_touch_device,
    shell::{PointerResizeSurfaceGrab, WindowElement},
    test_panels::{HEIGHT, Rig, TestBackend, WIDTH, isolated},
};
use olo_protocol::{DragKey, Frame, OutputConfig, Request, SyntheticEvent as Input, Tile};
use smithay::utils::{Logical, Point, Rectangle};
use wayland_protocols::xdg::shell::client::xdg_toplevel::ResizeEdge;

const ALT: u32 = 56;
const ESC: u32 = 1;
const Q: u32 = 16;
const J: u32 = 36;
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;

fn input(rig: &mut Rig, event: Input) {
    assert!(rig.state.synthetic_input(event), "the synthetic input was taken");
}

fn to(rig: &mut Rig, x: f64, y: f64) {
    input(rig, Input::Move { x, y });
}

fn button(rig: &mut Rig, button: u32, pressed: bool) {
    input(rig, Input::Button { button, pressed });
}

/// Alt held, and the left button pressed at `from`.
fn press_with_alt(rig: &mut Rig, from: (f64, f64)) {
    input(rig, Input::Key { key: ALT, pressed: true });
    to(rig, from.0, from.1);
    button(rig, BTN_LEFT, true);
}

fn let_go(rig: &mut Rig) {
    button(rig, BTN_LEFT, false);
    input(rig, Input::Key { key: ALT, pressed: false });
}

/// A framed window that draws the size it is asked, placed at `frame`,
/// with Alt as the drag key.
fn framed_at(rig: &mut Rig, frame: Frame) -> (Window, WindowElement) {
    let app = Window::framed(rig, 0);
    placed(rig, app, 0, frame)
}

/// `app`, the `n`th test window, drawing the size it is asked and
/// placed at `frame`, with Alt as the drag key.
fn placed(rig: &mut Rig, mut app: Window, n: i32, frame: Frame) -> (Window, WindowElement) {
    rig.state.settings.keyboard.drag_windows = Some(DragKey::Alt);
    app.follow_sizes(rig);
    let window = rig.state.all_windows().into_iter().find(|w| w.app_id() == format!("olo.test.touch-{n}")).unwrap();
    window.meta().placed.set(true);
    rig.request_ok(Request::Place { id: window.id(), frame });
    settle(rig, &mut app, &window);
    (app, window)
}

/// Its glide landed and the size it was asked drawn.
fn settle(rig: &mut Rig, app: &mut Window, window: &WindowElement) {
    rig.state.glide_finish(window);
    app.sync(rig);
    app.sync(rig);
}

fn frame(rig: &Rig, window: &WindowElement) -> Rectangle<i32, Logical> {
    rig.state.space.element_geometry(window).expect("the window is on screen")
}

fn top(rig: &Rig, window: &WindowElement) -> Point<i32, Logical> {
    rig.state.space.element_location(window).expect("the window is on screen")
}

#[test]
fn a_drag_from_inside_keeps_the_window_top_on_the_display() {
    isolated("input_handler::press_drag_tests::a_drag_from_inside_keeps_the_window_top_on_the_display", || {
        let mut rig = Rig::start();
        let (_app, window) = framed_at(&mut rig, Frame { x: 100, y: 60, width: 300, height: 200 });
        assert_eq!(top(&rig, &window), (100, 60).into());

        // Already above the display (its app or an agent put it there),
        // it comes down to the top as soon as it moves.
        rig.state.space.map_element(window.clone(), (100, -50), false);
        press_with_alt(&mut rig, (250.0, 100.0));
        to(&mut rig, 250.0, 110.0);
        assert_eq!(top(&rig, &window), (100, 0).into(), "a window above the display comes down to its top");
        to(&mut rig, 250.0, 200.0);
        assert_eq!(top(&rig, &window), (100, 50).into());
        let_go(&mut rig);

        // Dragged up past the top, its tab stops there while the pointer
        // goes on, and the window comes away again only once the pointer
        // is back where it took hold.
        press_with_alt(&mut rig, (250.0, 150.0));
        to(&mut rig, 250.0, 0.0);
        assert_eq!(top(&rig, &window), (100, 0).into(), "its tab stays on the display");
        to(&mut rig, 250.0, 100.0);
        assert_eq!(top(&rig, &window), (100, 0).into(), "the pointer isn't back where it took hold");
        to(&mut rig, 250.0, 160.0);
        assert_eq!(top(&rig, &window), (100, 60).into());
        let_go(&mut rig);

        // With a display directly above the pointer, it may go up onto it.
        // Beside that display, over a panel with nothing above it, its top
        // stays on the panel. (Set above the first panel as Displays sets
        // it, the arrangement moves down, the window with its panel.)
        let above = rig.attach_sized("DP-1", 640, 480);
        rig.request_ok(Request::ConfigureOutput { name: "DP-1".into(), config: OutputConfig { position: Some((0, -480)), ..OutputConfig::default() } });
        let geometry = |rig: &Rig, o: &smithay::output::Output| rig.state.space.output_geometry(o).unwrap();
        let (first, second, over) = (geometry(&rig, &rig.panels[0]), geometry(&rig, &rig.panels[1]), geometry(&rig, &above));
        assert!(over.loc.y + over.size.h == first.loc.y && over.loc.x == first.loc.x && second.loc.y == first.loc.y, "DP-1 is above the first panel: {over:?} {first:?} {second:?}");
        let at = top(&rig, &window);
        assert_eq!(at, first.loc + Point::from((100, 60)), "the window went with its panel");
        press_with_alt(&mut rig, (f64::from(at.x + 150), f64::from(at.y + 100)));
        to(&mut rig, f64::from(at.x + 150), f64::from(first.loc.y + 10));
        assert_eq!(top(&rig, &window), (at.x, first.loc.y - 90).into(), "up onto the display above the pointer");
        to(&mut rig, f64::from(second.loc.x + 160), f64::from(first.loc.y + 10));
        assert_eq!(top(&rig, &window), (second.loc.x + 10, second.loc.y).into(), "nothing lies above the pointer on the second panel");
        let_go(&mut rig);
    });
}

/// The pointer at `at` is as far across and down `frame` as `share` says,
/// to the point.
fn keeps_share(frame: Rectangle<i32, Logical>, at: (f64, f64), share: (f64, f64), what: &str) {
    let across = at.0 - f64::from(frame.loc.x) - share.0 * f64::from(frame.size.w);
    let down = at.1 - f64::from(frame.loc.y) - share.1 * f64::from(frame.size.h);
    assert!(across.abs() <= 1.0 && down.abs() <= 1.0, "{what}: the pointer at {at:?} is off its place on {frame:?} by ({across}, {down})");
}

/// A press at about (½, ¾) of `window` where it is now, and a drag of 10
/// points: where the pointer is, and its share of the frame it was on.
fn drag_from_inside(rig: &mut Rig, window: &WindowElement) -> ((f64, f64), (f64, f64)) {
    let from = frame(rig, window);
    let pressed = (f64::from(from.loc.x + from.size.w / 2), f64::from(from.loc.y + from.size.h * 3 / 4));
    let share = ((pressed.0 - f64::from(from.loc.x)) / f64::from(from.size.w), (pressed.1 - f64::from(from.loc.y)) / f64::from(from.size.h));
    press_with_alt(rig, pressed);
    let at = (pressed.0 + 10.0, pressed.1 + 10.0);
    to(rig, at.0, at.1);
    (at, share)
}

#[test]
fn a_drag_from_inside_out_of_a_tile_or_zoom_keeps_the_pointer_on_the_window() {
    isolated("input_handler::press_drag_tests::a_drag_from_inside_out_of_a_tile_or_zoom_keeps_the_pointer_on_the_window", || {
        let mut rig = Rig::start();
        let (mut app, window) = framed_at(&mut rig, Frame { x: 40, y: 40, width: 300, height: 200 });
        let own = frame(&rig, &window).size;

        rig.state.tile_window(&window, Tile::Left);
        settle(&mut rig, &mut app, &window);
        assert_ne!(frame(&rig, &window).size, own, "tiled into the left half");
        let (at, share) = drag_from_inside(&mut rig, &window);
        settle(&mut rig, &mut app, &window);
        assert_eq!(frame(&rig, &window).size, own, "out of the tile, its own size again");
        keeps_share(frame(&rig, &window), at, share, "out of a tile");
        let_go(&mut rig);

        rig.state.toggle_zoom(&window);
        settle(&mut rig, &mut app, &window);
        assert!(rig.state.is_zoomed(&window), "zoomed");
        let (at, share) = drag_from_inside(&mut rig, &window);
        settle(&mut rig, &mut app, &window);
        assert_eq!(frame(&rig, &window).size, own, "out of the zoom, its own size again");
        keeps_share(frame(&rig, &window), at, share, "out of a zoom");
        let_go(&mut rig);

        // With the guide off for moves, a drag does the same, the guide
        // just not shown.
        rig.state.settings.tiling.snap = false;
        rig.state.tile_window(&window, Tile::Left);
        settle(&mut rig, &mut app, &window);
        let (at, share) = drag_from_inside(&mut rig, &window);
        settle(&mut rig, &mut app, &window);
        assert_eq!(rig.state.snap_info().window, None, "no guide shown");
        assert_eq!(frame(&rig, &window).size, own, "out of the tile with the guide off, its own size again");
        keeps_share(frame(&rig, &window), at, share, "out of a tile with the guide off");
        let_go(&mut rig);

        rig.state.toggle_zoom(&window);
        settle(&mut rig, &mut app, &window);
        assert!(rig.state.is_zoomed(&window), "zoomed");
        let (at, share) = drag_from_inside(&mut rig, &window);
        settle(&mut rig, &mut app, &window);
        assert_eq!(frame(&rig, &window).size, own, "out of the zoom with the guide off, its own size again");
        keeps_share(frame(&rig, &window), at, share, "out of a zoom with the guide off");
        let_go(&mut rig);
    });
}

#[test]
fn a_window_put_away_before_its_edge_drag_starts_is_left_alone() {
    isolated("input_handler::press_drag_tests::a_window_put_away_before_its_edge_drag_starts_is_left_alone", || {
        let mut rig = Rig::start();
        let mut app = Window::framed(&mut rig, 0);
        let window = rig.state.all_windows().into_iter().find(|w| w.app_id() == "olo.test.touch-0").unwrap();
        window.meta().placed.set(true);
        let at = frame(&rig, &window);
        // On its frame's left edge, halfway down: the resize begins once
        // the press has been handled (`start_resize`).
        to(&mut rig, f64::from(at.loc.x + 2), f64::from(at.loc.y + at.size.h / 2));
        button(&mut rig, BTN_LEFT, true);
        // Put away in the same dispatch, before the resize begins, as an
        // agent's request read with the press would.
        let (conn, _peer) = crate::ipc::Conn::test_pair();
        rig.state.handle_ipc(Request::Minimize { id: window.id() }, &conn);
        rig.step();
        assert!(window.meta().minimized.get() && rig.state.space.element_location(&window).is_none(), "the window stays put away");
        let resizing = rig.state.pointer.with_grab(|_, g| g.is::<PointerResizeSurfaceGrab<TestBackend>>()).unwrap_or(false);
        assert!(!resizing, "no resize began on a window that is away");
        button(&mut rig, BTN_LEFT, false);
        assert!(!rig.state.pointer.is_grabbed(), "the release ends the press");

        // Put away and back before the deferred resize, or the move by its
        // tab, begins: neither begins, and the pointer takes nothing along.
        rig.state.restore(&window);
        app.follow_sizes(&mut rig);
        rig.request_ok(Request::Place { id: window.id(), frame: Frame { x: 100, y: 60, width: 300, height: 200 } });
        settle(&mut rig, &mut app, &window);
        for what in ["a resize", "a move"] {
            let at = frame(&rig, &window);
            let from = if what == "a resize" {
                (f64::from(at.loc.x + 2), f64::from(at.loc.y + at.size.h / 2))
            } else {
                let tab = window.decoration().tab_layout(&window.window_label(), window.content_size());
                (f64::from(at.loc.x + tab.x + tab.width / 2), f64::from(at.loc.y + 8))
            };
            to(&mut rig, from.0, from.1);
            button(&mut rig, BTN_LEFT, true);
            // (In the press's own dispatch, as in the first part: the
            // deferred start runs at the next step.)
            let (conn, _peer) = crate::ipc::Conn::test_pair();
            rig.state.handle_ipc(Request::Minimize { id: window.id() }, &conn);
            rig.state.restore(&window);
            rig.step();
            settle(&mut rig, &mut app, &window);
            let back = frame(&rig, &window);
            let held = rig.state.pointer.with_grab(|_, g| g.is::<PointerResizeSurfaceGrab<TestBackend>>() || g.is::<crate::shell::PointerMoveSurfaceGrab<TestBackend>>()).unwrap_or(false);
            to(&mut rig, from.0 - 40.0, from.1 + 30.0);
            to(&mut rig, from.0 - 60.0, from.1 + 40.0);
            settle(&mut rig, &mut app, &window);
            assert!(!held, "{what} began on a window put away and back");
            assert_eq!(frame(&rig, &window), back, "{what}: the pointer took along a window put away and back");
            button(&mut rig, BTN_LEFT, false);
            assert!(!rig.state.pointer.is_grabbed(), "{what}: the release ends the press");
        }
    });
}

#[test]
fn a_window_put_away_while_it_is_dragged_stays_away() {
    isolated("input_handler::press_drag_tests::a_window_put_away_while_it_is_dragged_stays_away", || {
        let mut rig = Rig::start();
        let (mut app, window) = framed_at(&mut rig, Frame { x: 100, y: 60, width: 300, height: 200 });
        // Another app's window on the second panel, under the pointer
        // when the drag is let go.
        let mut other = Window::framed(&mut rig, 1);
        other.take_buttons(&mut rig);
        press_with_alt(&mut rig, (250.0, 150.0));
        to(&mut rig, 290.0, 170.0);
        assert_eq!(top(&rig, &window), (140, 80).into(), "the drag moves it");
        rig.request_ok(Request::Minimize { id: window.id() });
        to(&mut rig, 800.0, 200.0);
        to(&mut rig, 820.0, 220.0);
        assert!(window.meta().minimized.get(), "minimized");
        assert_eq!(rig.state.space.element_location(&window), None, "the drag doesn't bring it back");
        let_go(&mut rig);
        assert!(!rig.state.pointer.is_grabbed(), "letting go ends the press");
        assert!(other.take_buttons(&mut rig).is_empty(), "the release reached the window under the pointer");
        rig.state.restore(&window);
        assert_eq!(top(&rig, &window), (140, 80).into(), "restored where it was put away");

        // Restored while the press is still down, it stays where it is:
        // the drag was over when it went.
        press_with_alt(&mut rig, (290.0, 170.0));
        to(&mut rig, 300.0, 180.0);
        assert_eq!(top(&rig, &window), (150, 90).into());
        rig.request_ok(Request::Minimize { id: window.id() });
        to(&mut rig, 310.0, 190.0);
        rig.state.restore(&window);
        to(&mut rig, 400.0, 300.0);
        assert_eq!(top(&rig, &window), (150, 90).into(), "the drag doesn't take it up again");
        let_go(&mut rig);
        assert_eq!(top(&rig, &window), (150, 90).into());

        // The right button resizes. Put away, its resize ends there, the
        // release reaches no other window, and once restored it doesn't
        // follow the pointer.
        let at = frame(&rig, &window);
        input(&mut rig, Input::Key { key: ALT, pressed: true });
        to(&mut rig, f64::from(at.loc.x + at.size.w - 20), f64::from(at.loc.y + at.size.h - 20));
        button(&mut rig, BTN_RIGHT, true);
        to(&mut rig, f64::from(at.loc.x + at.size.w + 20), f64::from(at.loc.y + at.size.h + 20));
        rig.request_ok(Request::Minimize { id: window.id() });
        to(&mut rig, 800.0, 200.0);
        assert_eq!(rig.state.space.element_location(&window), None, "still away");
        rig.state.restore(&window);
        let back = frame(&rig, &window);
        to(&mut rig, 820.0, 300.0);
        assert_eq!(frame(&rig, &window), back, "the resize doesn't take it up again");
        button(&mut rig, BTN_RIGHT, false);
        input(&mut rig, Input::Key { key: ALT, pressed: false });
        assert!(!rig.state.pointer.is_grabbed(), "letting go ends the press");
        assert!(other.take_buttons(&mut rig).is_empty(), "the release reached the window under the pointer");

        // Put away and back before the pointer moves again: the move and
        // the resize are over all the same.
        settle(&mut rig, &mut app, &window);
        let at = frame(&rig, &window);
        let middle = (f64::from(at.loc.x + at.size.w / 2), f64::from(at.loc.y + at.size.h / 2));
        press_with_alt(&mut rig, middle);
        to(&mut rig, middle.0 + 10.0, middle.1 + 10.0);
        let held = top(&rig, &window);
        rig.request_ok(Request::Minimize { id: window.id() });
        rig.state.restore(&window);
        to(&mut rig, middle.0 + 80.0, middle.1 + 60.0);
        assert_eq!(top(&rig, &window), held, "back before the pointer moved, the drag doesn't take it up again");
        let_go(&mut rig);
        let at = frame(&rig, &window);
        let corner = (f64::from(at.loc.x + at.size.w - 20), f64::from(at.loc.y + at.size.h - 20));
        input(&mut rig, Input::Key { key: ALT, pressed: true });
        to(&mut rig, corner.0, corner.1);
        button(&mut rig, BTN_RIGHT, true);
        to(&mut rig, corner.0 + 20.0, corner.1 + 20.0);
        settle(&mut rig, &mut app, &window);
        rig.request_ok(Request::Minimize { id: window.id() });
        rig.state.restore(&window);
        settle(&mut rig, &mut app, &window);
        let back = frame(&rig, &window);
        to(&mut rig, corner.0 + 60.0, corner.1 + 50.0);
        settle(&mut rig, &mut app, &window);
        assert_eq!(frame(&rig, &window), back, "back before the pointer moved, the resize doesn't take it up again");
        button(&mut rig, BTN_RIGHT, false);
        input(&mut rig, Input::Key { key: ALT, pressed: false });

        // Escape with the window away, the pointer over the other window:
        // the press stays in hand till it's let go, and neither Escape nor
        // the release reaches the other window.
        let at = frame(&rig, &window);
        press_with_alt(&mut rig, (f64::from(at.loc.x + 40), f64::from(at.loc.y + 40)));
        to(&mut rig, 800.0, 200.0);
        input(&mut rig, Input::Key { key: ALT, pressed: false });
        rig.request_ok(Request::Minimize { id: window.id() });
        other.take_buttons(&mut rig);
        other.take_keys(&mut rig);
        input(&mut rig, Input::Key { key: ESC, pressed: true });
        input(&mut rig, Input::Key { key: ESC, pressed: false });
        assert!(rig.state.pointer.is_grabbed(), "Escape doesn't end a press the person still holds");
        button(&mut rig, BTN_LEFT, false);
        assert!(!rig.state.pointer.is_grabbed(), "letting go ends the press");
        assert!(other.take_buttons(&mut rig).is_empty(), "after Escape, the release reached the window under the pointer");
        assert!(!other.take_keys(&mut rig).contains(&ESC), "Escape reached the other window");
        assert_eq!(rig.state.space.element_location(&window), None, "still away");
    });
}

/// `(x, y)` on the first panel, as its touch screen reports it.
fn on_screen(x: f64, y: f64) -> (f64, f64) {
    (x / f64::from(WIDTH), y / f64::from(HEIGHT))
}

#[test]
fn a_window_is_resized_by_one_device_at_a_time() {
    isolated("input_handler::press_drag_tests::a_window_is_resized_by_one_device_at_a_time", || {
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        let app = Window::framed_touch(&mut rig, 0);
        let (mut app, window) = placed(&mut rig, app, 0, Frame { x: 100, y: 60, width: 300, height: 200 });
        let at = frame(&rig, &window);

        // A finger on it asks for a resize, as an app's own edge does. The
        // pointer on its frame's edge then begins no second one.
        let (fx, fy) = on_screen(250.0, 150.0);
        rig.down(&screen, Some(0), fx, fy);
        app.ask_resize(&mut rig, ResizeEdge::BottomRight);
        to(&mut rig, f64::from(at.loc.x + 2), f64::from(at.loc.y + at.size.h / 2));
        button(&mut rig, BTN_LEFT, true);
        rig.step();
        let second = rig.state.pointer.with_grab(|_, g| g.is::<PointerResizeSurfaceGrab<TestBackend>>()).unwrap_or(false);
        let (fx, fy) = on_screen(270.0, 170.0);
        rig.motion(&screen, Some(0), fx, fy);
        to(&mut rig, f64::from(at.loc.x - 10), f64::from(at.loc.y + at.size.h / 2));

        // Put away with both still down, then both moved and let go.
        rig.request_ok(Request::Minimize { id: window.id() });
        let (fx, fy) = on_screen(290.0, 190.0);
        rig.motion(&screen, Some(0), fx, fy);
        to(&mut rig, f64::from(at.loc.x - 20), f64::from(at.loc.y + at.size.h / 2));
        rig.up(&screen, Some(0));
        button(&mut rig, BTN_LEFT, false);
        assert!(!second, "a second device began a resize of a window already being resized");
        assert_eq!(rig.state.space.element_location(&window), None, "still away");

        // Back, its edge resizes again.
        rig.state.restore(&window);
        settle(&mut rig, &mut app, &window);
        let at = frame(&rig, &window);
        to(&mut rig, f64::from(at.loc.x + 2), f64::from(at.loc.y + at.size.h / 2));
        button(&mut rig, BTN_LEFT, true);
        rig.step();
        let resizing = rig.state.pointer.with_grab(|_, g| g.is::<PointerResizeSurfaceGrab<TestBackend>>()).unwrap_or(false);
        button(&mut rig, BTN_LEFT, false);
        assert!(resizing, "its edge resizes once the first resize is over");
    });
}

#[test]
fn a_window_put_away_mid_drag_takes_no_place_from_the_guide() {
    isolated("input_handler::press_drag_tests::a_window_put_away_mid_drag_takes_no_place_from_the_guide", || {
        let mut rig = Rig::start();
        let (_app, window) = framed_at(&mut rig, Frame { x: 40, y: 40, width: 300, height: 200 });
        let other_app = Window::framed(&mut rig, 2);
        let (mut other_app, other) = placed(&mut rig, other_app, 2, Frame { x: 320, y: 220, width: 280, height: 200 });
        let theirs = frame(&rig, &other);
        // Taken by the drag key, then held by the button alone, as a drag
        // by the tab is: the guide takes its letters.
        press_with_alt(&mut rig, (190.0, 140.0));
        to(&mut rig, 230.0, 160.0);
        input(&mut rig, Input::Key { key: ALT, pressed: false });
        let pads = rig.state.snap_info().pads;
        assert!(pads.iter().any(|p| p.letter == "J" && p.place == format!("Window {}", other.id())), "the other window to swap with: {pads:?}");
        other_app.take_keys(&mut rig);

        // Put away before the pointer moves again, then J.
        rig.request_ok(Request::Minimize { id: window.id() });
        input(&mut rig, Input::Key { key: J, pressed: true });
        input(&mut rig, Input::Key { key: J, pressed: false });
        assert_eq!(rig.state.snap_info().window, None, "the guide went with the window");
        button(&mut rig, BTN_LEFT, false);
        settle(&mut rig, &mut other_app, &other);
        assert_eq!(frame(&rig, &other), theirs, "the other window stays where it was");
        assert_eq!(rig.state.space.element_location(&window), None, "still away");
        assert!(other_app.take_keys(&mut rig).contains(&J), "J reached the window with the keyboard");

        // Put away and back with no frame between, then J.
        rig.state.restore(&window);
        let at = frame(&rig, &window);
        press_with_alt(&mut rig, (f64::from(at.loc.x + 150), f64::from(at.loc.y + 100)));
        to(&mut rig, f64::from(at.loc.x + 190), f64::from(at.loc.y + 120));
        input(&mut rig, Input::Key { key: ALT, pressed: false });
        let pads = rig.state.snap_info().pads;
        assert!(pads.iter().any(|p| p.letter == "J"), "the other window to swap with: {pads:?}");
        let held = frame(&rig, &window);
        rig.request_ok(Request::Minimize { id: window.id() });
        rig.state.restore(&window);
        input(&mut rig, Input::Key { key: J, pressed: true });
        input(&mut rig, Input::Key { key: J, pressed: false });
        assert_eq!(rig.state.snap_info().window, None, "the guide went as the window went");
        button(&mut rig, BTN_LEFT, false);
        settle(&mut rig, &mut other_app, &other);
        assert_eq!(frame(&rig, &other), theirs, "back before a frame, the other window stays where it was");
        assert_eq!(frame(&rig, &window), held, "back before a frame, the window stays where it was");
    });
}

#[test]
fn a_window_put_away_while_a_finger_drags_it_hears_no_more() {
    isolated("input_handler::press_drag_tests::a_window_put_away_while_a_finger_drags_it_hears_no_more", || {
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        let app = Window::framed_touch(&mut rig, 0);
        let (mut app, window) = placed(&mut rig, app, 0, Frame { x: 20, y: 20, width: 300, height: 200 });
        let other_app = Window::framed_touch(&mut rig, 2);
        let (mut other_app, _other) = placed(&mut rig, other_app, 2, Frame { x: 340, y: 240, width: 280, height: 200 });
        for (asked, moved_meanwhile) in [("a move", true), ("a resize", true), ("a move", false), ("a resize", false)] {
            let asked = if moved_meanwhile { asked.to_string() } else { format!("{asked} put away and back before the finger moved") };
            let start = frame(&rig, &window).loc;
            let (fx, fy) = on_screen(f64::from(start.x + 150), f64::from(start.y + 100));
            rig.down(&screen, Some(0), fx, fy);
            if asked.starts_with("a move") {
                app.ask_move(&mut rig);
            } else {
                app.ask_resize(&mut rig, ResizeEdge::BottomRight);
            }
            let (fx, fy) = on_screen(f64::from(start.x + 180), f64::from(start.y + 130));
            rig.motion(&screen, Some(0), fx, fy);
            app.take_touch(&mut rig);
            other_app.take_touch(&mut rig);

            // Put away with the finger still down, which goes on over the
            // other window.
            rig.request_ok(Request::Minimize { id: window.id() });
            if moved_meanwhile {
                for (x, y) in [(480.0, 340.0), (500.0, 360.0)] {
                    let (fx, fy) = on_screen(x, y);
                    rig.motion(&screen, Some(0), fx, fy);
                }
                let heard = app.take_touch(&mut rig);
                assert!(!heard.iter().any(|t| matches!(t, Touch::Motion(_))), "{asked}: the window away heard the finger move: {heard:?}");
                assert!(other_app.take_touch(&mut rig).is_empty(), "{asked}: the window under the finger heard it");
            }

            // Restored with the finger still down, it stays as it is.
            rig.state.restore(&window);
            settle(&mut rig, &mut app, &window);
            let back = frame(&rig, &window);
            let (fx, fy) = on_screen(520.0, 380.0);
            rig.motion(&screen, Some(0), fx, fy);
            settle(&mut rig, &mut app, &window);
            assert_eq!(frame(&rig, &window), back, "{asked}: the finger doesn't take it up again");
            rig.up(&screen, Some(0));
            let heard = app.take_touch(&mut rig);
            assert!(matches!(heard.as_slice(), [Touch::Up(_)]), "{asked}: lifting the finger ends its touch: {heard:?}");
        }
    });
}

#[test]
fn a_bundle_tab_held_while_its_window_is_put_away_opens_nothing() {
    isolated("input_handler::press_drag_tests::a_bundle_tab_held_while_its_window_is_put_away_opens_nothing", || {
        use super::{InputTime, SYNTHETIC_DEVICE, bundle_input_tests::click, wl_pointer::ButtonState};
        let mut rig = Rig::start();
        let (_clients, _) = super::bundle_input_tests::bundle(&mut rig);
        // Its panel open, a row chosen, as the strip's own test does: the
        // panel closes, and the bundle tab is on the frame's tab.
        let front = rig.state.focused_bundle().expect("the bundle's panel is open");
        let at = top(&rig, &front) + crate::shell::deco::content_offset();
        let face = front.decoration().bundle.as_ref().unwrap().face.clone();
        // The fixture's process guard catches a stuck painter.
        while !face.ready() {
            rig.step();
        }
        let (_, row, _) = face.layout().rows[0];
        click(&mut rig, (at + Point::from((row.x + row.w / 2, row.y + row.h / 2))).to_f64());
        rig.state.sync_groups();
        assert_eq!(rig.state.focused_bundle(), None, "the panel closed");
        let window = rig.state.focused_window().unwrap();
        let tab = (top(&rig, &window) + Point::from((12, 8))).to_f64();

        // Pressed, put away and back, and let go where it was pressed.
        rig.state.warp_pointer(tab);
        rig.state.pointer_button(SYNTHETIC_DEVICE, BTN_LEFT, ButtonState::Pressed, InputTime::now());
        rig.request_ok(Request::Minimize { id: window.id() });
        rig.state.restore(&window);
        // Its bundle tab back, as the next frame's tick brings it.
        let infos = rig.state.window_infos();
        rig.state.sync_bundles(&infos, false);
        rig.state.pointer_button(SYNTHETIC_DEVICE, BTN_LEFT, ButtonState::Released, InputTime::now());
        rig.step();
        assert_eq!(rig.state.focused_bundle(), None, "a press its window was put away under opened the bundle");
        // A click of its own opens it.
        click(&mut rig, tab);
        assert!(rig.state.focused_bundle().is_some(), "a click on the bundle tab opens it");
    });
}

/// Settled (`settle`), and the size its app drew since taken in.
fn drawn(rig: &mut Rig, app: &mut Window, window: &WindowElement) {
    settle(rig, app, window);
    app.sync(rig);
}

#[test]
fn a_window_put_away_mid_resize_keeps_where_it_is_placed_next() {
    isolated("input_handler::press_drag_tests::a_window_put_away_mid_resize_keeps_where_it_is_placed_next", || {
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        let app = Window::framed_touch(&mut rig, 0);
        let (mut app, window) = placed(&mut rig, app, 0, Frame { x: 260, y: 100, width: 300, height: 200 });
        for by in ["the pointer", "a finger"] {
            // Widened by its left edge, which keeps its right edge where it
            // was while the app draws each size.
            let at = frame(&rig, &window);
            let middle = (f64::from(at.loc.x + at.size.w / 2), f64::from(at.loc.y + at.size.h / 2));
            if by == "the pointer" {
                to(&mut rig, f64::from(at.loc.x + 2), middle.1);
                button(&mut rig, BTN_LEFT, true);
                rig.step();
                to(&mut rig, f64::from(at.loc.x - 40), middle.1);
            } else {
                let (fx, fy) = on_screen(middle.0, middle.1);
                rig.down(&screen, Some(0), fx, fy);
                app.ask_resize(&mut rig, ResizeEdge::Left);
                let (fx, fy) = on_screen(middle.0 - 40.0, middle.1);
                rig.motion(&screen, Some(0), fx, fy);
            }
            drawn(&mut rig, &mut app, &window);
            assert!(frame(&rig, &window).size.w > at.size.w, "{by}: the resize widens it");

            // Put away and back, then placed further left at the same size.
            rig.request_ok(Request::Minimize { id: window.id() });
            rig.state.restore(&window);
            drawn(&mut rig, &mut app, &window);
            let now = frame(&rig, &window);
            rig.request_ok(Request::Place { id: window.id(), frame: Frame { x: 20, y: now.loc.y, width: now.size.w, height: now.size.h } });
            drawn(&mut rig, &mut app, &window);
            let size = window.0.geometry().size;
            app.resize(&mut rig, size.w, size.h);
            assert_eq!(top(&rig, &window).x, 20, "{by}: the app's next drawing took it back to the resize's edge");
            if by == "the pointer" {
                button(&mut rig, BTN_LEFT, false);
            } else {
                rig.up(&screen, Some(0));
            }
            drawn(&mut rig, &mut app, &window);
            assert_eq!(top(&rig, &window).x, 20, "{by}: letting go took it back to the resize's edge");
            rig.request_ok(Request::Place { id: window.id(), frame: Frame { x: 260, y: 100, width: 300, height: 200 } });
            drawn(&mut rig, &mut app, &window);
        }
    });
}

#[test]
fn a_move_put_away_leaves_a_newer_move_alone() {
    isolated("input_handler::press_drag_tests::a_move_put_away_leaves_a_newer_move_alone", || {
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        let app = Window::framed_touch(&mut rig, 0);
        let (mut app, window) = placed(&mut rig, app, 0, Frame { x: 100, y: 60, width: 300, height: 200 });
        // Another app's window on the second panel.
        let mut other = Window::framed(&mut rig, 1);

        // A finger's move, put away and back with the finger still down,
        // then a move by the pointer: the finger lifting leaves the
        // pointer's move its guide.
        let at = frame(&rig, &window);
        let middle = (f64::from(at.loc.x + at.size.w / 2), f64::from(at.loc.y + at.size.h / 2));
        let (fx, fy) = on_screen(middle.0, middle.1);
        rig.down(&screen, Some(0), fx, fy);
        app.ask_move(&mut rig);
        let (fx, fy) = on_screen(middle.0 + 30.0, middle.1 + 20.0);
        rig.motion(&screen, Some(0), fx, fy);
        rig.request_ok(Request::Minimize { id: window.id() });
        rig.state.restore(&window);
        let at = frame(&rig, &window);
        let middle = (f64::from(at.loc.x + at.size.w / 2), f64::from(at.loc.y + at.size.h / 2));
        press_with_alt(&mut rig, middle);
        to(&mut rig, middle.0 + 40.0, middle.1 + 20.0);
        assert_eq!(rig.state.snap_info().window, Some(window.id()), "the pointer's move has its guide");
        rig.up(&screen, Some(0));
        assert_eq!(rig.state.snap_info().window, Some(window.id()), "the finger lifting took the pointer's move's guide");
        let_go(&mut rig);
        settle(&mut rig, &mut app, &window);

        // The other way round: a move by the pointer, put away and back
        // with the button still down and the pointer then over the other
        // window, and a finger's move whose guide takes a letter. The
        // letter ends the finger's move, not the press still held.
        let at = frame(&rig, &window);
        let middle = (f64::from(at.loc.x + at.size.w / 2), f64::from(at.loc.y + at.size.h / 2));
        press_with_alt(&mut rig, middle);
        to(&mut rig, middle.0 + 30.0, middle.1 + 20.0);
        input(&mut rig, Input::Key { key: ALT, pressed: false });
        rig.request_ok(Request::Minimize { id: window.id() });
        rig.state.restore(&window);
        to(&mut rig, 800.0, 200.0);
        other.take_buttons(&mut rig);
        let at = frame(&rig, &window);
        let middle = (f64::from(at.loc.x + at.size.w / 2), f64::from(at.loc.y + at.size.h / 2));
        let (fx, fy) = on_screen(middle.0, middle.1);
        rig.down(&screen, Some(0), fx, fy);
        app.ask_move(&mut rig);
        let (fx, fy) = on_screen(middle.0 + 30.0, middle.1 + 20.0);
        rig.motion(&screen, Some(0), fx, fy);
        assert_eq!(rig.state.snap_info().window, Some(window.id()), "the finger's move has its guide");
        input(&mut rig, Input::Key { key: Q, pressed: true });
        input(&mut rig, Input::Key { key: Q, pressed: false });
        assert!(rig.state.pointer.is_grabbed(), "a letter on the finger's guide let go of the pointer's press");
        button(&mut rig, BTN_LEFT, false);
        assert!(other.take_buttons(&mut rig).is_empty(), "the release reached the window under the pointer");
        rig.up(&screen, Some(0));
    });
}

#[test]
fn a_resize_put_away_leaves_another_windows_split_alone() {
    isolated("input_handler::press_drag_tests::a_resize_put_away_leaves_another_windows_split_alone", || {
        let mut rig = Rig::start();
        let screen = test_touch_device(1, "left", "DSI-1");
        rig.add(&screen);
        // Two windows tiled side by side, and a third over them.
        let left = Window::framed(&mut rig, 2);
        let (mut left, b) = placed(&mut rig, left, 2, Frame { x: 0, y: 0, width: 300, height: 200 });
        let right = Window::framed(&mut rig, 4);
        let (mut right, c) = placed(&mut rig, right, 4, Frame { x: 320, y: 0, width: 300, height: 200 });
        rig.state.tile_window(&b, Tile::Left);
        rig.state.tile_window(&c, Tile::Right);
        settle(&mut rig, &mut left, &b);
        settle(&mut rig, &mut right, &c);
        let app = Window::framed_touch(&mut rig, 0);
        let (mut app, window) = placed(&mut rig, app, 0, Frame { x: 120, y: 120, width: 260, height: 180 });

        // A finger resizes the window over them, which is put away with
        // the finger still down.
        let at = frame(&rig, &window);
        let middle = (f64::from(at.loc.x + at.size.w / 2), f64::from(at.loc.y + at.size.h / 2));
        let (fx, fy) = on_screen(middle.0, middle.1);
        rig.down(&screen, Some(0), fx, fy);
        app.ask_resize(&mut rig, ResizeEdge::Right);
        let (fx, fy) = on_screen(middle.0 + 20.0, middle.1);
        rig.motion(&screen, Some(0), fx, fy);
        assert!(app.resizing(&mut rig), "its app is told it's being resized");
        rig.request_ok(Request::Minimize { id: window.id() });

        // The pointer drags the edge between the tiled two, then the old
        // finger moves.
        let theirs = frame(&rig, &b);
        let edge = (f64::from(theirs.loc.x + theirs.size.w - 2), f64::from(theirs.loc.y + theirs.size.h / 2));
        to(&mut rig, edge.0, edge.1);
        button(&mut rig, BTN_LEFT, true);
        rig.step();
        to(&mut rig, edge.0 + 30.0, edge.1);
        assert!(rig.state.drag_in_rounds(), "the edge between the two moves them both");
        let (fx, fy) = on_screen(middle.0 + 40.0, middle.1);
        rig.motion(&screen, Some(0), fx, fy);
        assert!(rig.state.drag_in_rounds(), "the old finger ended the other windows' drag");
        assert!(!app.resizing(&mut rig), "the window put away was never told its resize ended");
        button(&mut rig, BTN_LEFT, false);
        rig.up(&screen, Some(0));
    });
}

/// A step of `window`'s glide, the longest there is, drawn by its app.
fn glide_step(rig: &mut Rig, app: &mut Window) {
    rig.state.glides_later();
    rig.state.glide_tick();
    app.sync(rig);
}

/// `window`'s glide, step by step to its end, each drawn by its app.
fn glide_to_end(rig: &mut Rig, app: &mut Window, window: &WindowElement) {
    for _ in 0..40 {
        if !rig.state.gliding(window) {
            return;
        }
        glide_step(rig, app);
    }
    panic!("still gliding after 40 of its longest steps");
}

#[test]
fn a_glide_into_or_out_of_a_zoom_ends_with_its_window_resized_no_longer() {
    isolated("input_handler::press_drag_tests::a_glide_into_or_out_of_a_zoom_ends_with_its_window_resized_no_longer", || {
        let mut rig = Rig::start();
        let (mut app, window) = framed_at(&mut rig, Frame { x: 40, y: 40, width: 300, height: 200 });
        let own = frame(&rig, &window).size;

        // Into the zoom, step by step to its end.
        rig.state.toggle_zoom(&window);
        glide_step(&mut rig, &mut app);
        assert!(app.resizing(&mut rig), "on its way into the zoom, it's told it's being resized");
        glide_to_end(&mut rig, &mut app, &window);
        assert!(rig.state.is_zoomed(&window), "zoomed at its glide's end");
        assert!(!app.resizing(&mut rig), "zoomed at its glide's end, it's still told it's being resized");

        // Out of it, landed at once (its workspace put away, an edge
        // taken in hand).
        rig.state.toggle_zoom(&window);
        glide_step(&mut rig, &mut app);
        assert!(app.resizing(&mut rig), "on its way out of the zoom, it's told it's being resized");
        settle(&mut rig, &mut app, &window);
        assert_eq!(frame(&rig, &window).size, own, "landed out of the zoom, its own size");
        assert!(!app.resizing(&mut rig), "landed out of the zoom at once, it's still told it's being resized");

        // Into it, landed at once.
        rig.state.toggle_zoom(&window);
        glide_step(&mut rig, &mut app);
        settle(&mut rig, &mut app, &window);
        assert!(rig.state.is_zoomed(&window), "landed in the zoom");
        assert!(!app.resizing(&mut rig), "landed in the zoom at once, it's still told it's being resized");

        // Out of it, and zoomed again on its way, as its app's own
        // maximize does (`maximize_request`).
        rig.state.toggle_zoom(&window);
        glide_step(&mut rig, &mut app);
        rig.state.zoom_window(&window);
        app.sync(&mut rig);
        assert!(rig.state.is_zoomed(&window), "zoomed again on its way out");
        assert!(!app.resizing(&mut rig), "zoomed on its way out of a zoom, it's still told it's being resized");
    });
}

#[test]
fn a_window_glided_into_and_out_of_a_zoom_keeps_its_own_size() {
    isolated("input_handler::press_drag_tests::a_window_glided_into_and_out_of_a_zoom_keeps_its_own_size", || {
        let mut rig = Rig::start();
        let (mut app, window) = framed_at(&mut rig, Frame { x: 40, y: 40, width: 300, height: 200 });
        let own = app.own_size(&mut rig);
        assert!(own.is_some(), "placed, its app was given a size of its own");

        // Into the zoom, to its end, and the sides it's held by told.
        rig.state.toggle_zoom(&window);
        glide_to_end(&mut rig, &mut app, &window);
        rig.state.sync_held_sides();
        assert!(rig.state.is_zoomed(&window), "zoomed");
        assert_eq!(app.own_size(&mut rig), own, "gliding into the zoom, its app was given the zoom's size as its own");

        // Out of it, the sides it was held by told before its first step.
        rig.state.toggle_zoom(&window);
        rig.state.sync_held_sides();
        assert_eq!(app.own_size(&mut rig), own, "leaving the zoom, its app was given the zoom's size as its own");

        // Zoomed again on its way out.
        glide_step(&mut rig, &mut app);
        rig.state.toggle_zoom(&window);
        glide_to_end(&mut rig, &mut app, &window);
        rig.state.sync_held_sides();
        assert!(rig.state.is_zoomed(&window), "zoomed again");
        assert_eq!(app.own_size(&mut rig), own, "zoomed again on its way out, its app was given another size as its own");
    });
}

#[test]
fn a_glide_into_a_zoom_on_the_other_display_zooms_it_there() {
    isolated("input_handler::press_drag_tests::a_glide_into_a_zoom_on_the_other_display_zooms_it_there", || {
        let mut rig = Rig::start();
        let start = Frame { x: 40, y: 40, width: 300, height: 200 };
        let (mut app, window) = framed_at(&mut rig, start);
        let other = rig.state.space.outputs().find(|o| rig.state.space.output_geometry(o).is_some_and(|g| g.loc.x == WIDTH)).cloned().expect("a display right of the first");
        let area = rig.state.tile_area(&other).expect("the other display's tiling area");
        let display = |rig: &Rig| rig.state.window_output(&window).map(|o| o.name());
        // As the guide's Whole on the other display does (`snap_arrange`).
        let zoom_on_other = |rig: &mut Rig| {
            rig.state.glided(|s| s.set_frame(&window, area, false));
            rig.state.glide_then_zoom(&window);
        };

        // Landed at once, before its first step, as when it's put away
        // (`park`).
        zoom_on_other(&mut rig);
        rig.state.glide_finish(&window);
        assert!(rig.state.is_zoomed(&window), "landed in the zoom");
        assert_eq!(display(&rig), Some(other.name()), "landed at once, it was zoomed on the display it came from");

        // Back on the first display, then gliding there again with an app
        // that draws none of the sizes on the way.
        rig.request_ok(Request::Place { id: window.id(), frame: start });
        settle(&mut rig, &mut app, &window);
        assert!(!rig.state.is_zoomed(&window) && display(&rig) != Some(other.name()), "back on the first display");
        zoom_on_other(&mut rig);
        for _ in 0..40 {
            if !rig.state.gliding(&window) {
                break;
            }
            rig.state.glides_later();
            rig.state.glide_tick();
        }
        assert!(rig.state.is_zoomed(&window), "zoomed at its glide's end");
        assert_eq!(display(&rig), Some(other.name()), "its app slow to draw, it was zoomed on the display it came from");
        app.sync(&mut rig);
        assert_eq!(frame(&rig, &window).loc, area.loc, "drawn, it is in the other display's zoom");
    });
}
