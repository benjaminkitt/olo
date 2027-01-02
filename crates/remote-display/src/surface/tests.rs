use std::{cell::Cell, sync::mpsc};

use olo_kit::{
    Child, Cx, Element, KeyDownEvent, Keystroke, Modifiers, MouseButton, ParentElement as _, Styled as _, View, WindowHandle, WindowOptions, app_kit, div,
    lint::{self, DRAWN_GUARD, drawn},
    point, px,
};
use olo_rdp_client::{Frame, Input};

use super::{Dimensions, RemoteSurface, dimensions};
use crate::tests::set_shown;

struct Host(Child<RemoteSurface>);

impl View for Host {
    type Message = ();

    fn window_shown(&mut self, shown: bool, cx: &mut Cx<Self>) {
        self.0.update(cx, |v, cx| v.window_shown(shown, cx));
    }

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        div().size_full().child(&self.0)
    }
}

fn desktop() -> (WindowHandle<Host>, mpsc::Receiver<Input>) {
    let (send, events) = mpsc::channel();
    let window = olo_kit::open_window(WindowOptions::new("Remote Desktop", 324., 244.), move |cx| {
        let surface = cx.new_view(RemoteSurface::new);
        cx.subscribe(&surface, move |_: &mut Host, event: &Input, _| send.send(*event).unwrap());
        surface.update(cx, |v, cx| v.set_frame(Frame { width: 640, height: 320, bgra: vec![255; 640 * 320 * 4] }, cx));
        Host(surface)
    });
    (window, events)
}

#[test]
fn a_drag_can_leave_the_picture_and_losing_focus_releases_everything() {
    let _lint = lint::Lint::new();
    let (window, events) = desktop();
    let image = drawn(&window, |cx| olo_kit::agent::tree(cx).nodes.into_iter().find(|n| n.role == "Image").unwrap());
    let middle = point(px(image.x + image.width / 2.), px(image.y + image.height / 2.));
    let margin = point(middle.x, px(image.y - 8.));
    let right = MouseButton::Right;
    for down in [true, false] {
        drawn(&window, move |cx| cx.headless_button(margin, right, down)).recv_timeout(DRAWN_GUARD).unwrap();
    }
    drawn(&window, move |cx| cx.headless_button(middle, right, true)).recv_timeout(DRAWN_GUARD).unwrap();
    drawn(&window, move |cx| cx.headless_wheel(middle, point(px(24.), px(-48.)))).recv_timeout(DRAWN_GUARD).unwrap();
    drawn(&window, |cx| {
        let keystroke = Keystroke { key: "A".into(), key_char: Some("A".into()), ..Keystroke::parse("a").unwrap() };
        cx.headless_key_event(KeyDownEvent { keystroke, is_held: false })
    })
    .recv_timeout(DRAWN_GUARD)
    .unwrap();
    drawn(&window, |cx| cx.headless_key_event(KeyDownEvent { keystroke: Keystroke::parse("ctrl-a").unwrap(), is_held: false })).recv_timeout(DRAWN_GUARD).unwrap();
    drawn(&window, move |cx| cx.headless_move(point(px(400.), px(-10.)), Some(right), Modifiers::secondary_key())).recv_timeout(DRAWN_GUARD).unwrap();
    drawn(&window, |cx| cx.blur());
    for expected in [
        Input::Button { x: 320, y: 160, button: 0x111, pressed: true },
        Input::Wheel { x: 320, y: 160, dx: 60, dy: -120 },
        Input::Character { ch: 'A', pressed: true },
        Input::Character { ch: 'A', pressed: false },
        Input::Key { key: 29, pressed: true },
        Input::Key { key: 30, pressed: true },
        Input::Pointer { x: 639, y: 0 },
        Input::Button { x: 639, y: 0, button: 0x111, pressed: false },
        Input::Key { key: 30, pressed: false },
        Input::Key { key: 29, pressed: false },
    ] {
        assert_eq!(events.recv_timeout(DRAWN_GUARD).unwrap(), expected);
    }
    drawn(&window, |cx| cx.headless_key("b")).recv_timeout(DRAWN_GUARD).unwrap();
    drawn(&window, |_| ());
    assert!(events.try_recv().is_err());
    window.close();
}

#[test]
fn a_resize_releases_keys_and_waits_for_the_new_picture_before_typing() {
    let _lint = lint::Lint::new();
    let (window, events) = desktop();
    window.update(|host, cx| host.0.update(cx, RemoteSurface::focus));
    lint::until_drawn(&window, "the focused desktop", |host, cx| host.0.is_focused(cx));
    drawn(&window, |cx| cx.headless_key_event(KeyDownEvent { keystroke: Keystroke::parse("left").unwrap(), is_held: false })).recv_timeout(DRAWN_GUARD).unwrap();
    assert_eq!(events.recv_timeout(DRAWN_GUARD).unwrap(), Input::Key { key: 105, pressed: true });

    window.update(|host, cx| host.0.update(cx, RemoteSurface::clear));
    assert_eq!(events.recv_timeout(DRAWN_GUARD).unwrap(), Input::Key { key: 105, pressed: false });
    drawn(&window, |cx| cx.headless_key("ctrl-a")).recv_timeout(DRAWN_GUARD).unwrap();
    drawn(&window, |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("東京".into())));
    drawn(&window, |_| ());
    assert!(events.try_recv().is_err());

    window.update(|host, cx| host.0.update(cx, |v, cx| v.set_frame(Frame { width: 800, height: 600, bgra: vec![255; 800 * 600 * 4] }, cx)));
    lint::until_drawn(&window, "the new desktop", |_, cx| olo_kit::agent::tree(cx).nodes.iter().any(|n| n.role == "Image" && n.value.as_deref() == Some("800 × 600")));
    drawn(&window, |cx| cx.headless_key("right")).recv_timeout(DRAWN_GUARD).unwrap();
    for pressed in [true, false] {
        assert_eq!(events.recv_timeout(DRAWN_GUARD).unwrap(), Input::Key { key: 106, pressed });
    }
    window.close();
}

#[test]
fn actual_size_tracks_the_scrolled_origin_at_fractional_scale() {
    let _lint = lint::Lint::new();
    let (window, events) = desktop();
    window.update(|host, cx| {
        host.0.update(cx, |v, cx| v.set_fit(false, cx));
        cx.set_headless_scale(1.5);
    });
    lint::until_drawn(&window, "the new display scale", |_, cx| cx.scale_factor() == 1.5);
    let nodes = lint::nodes(&window);
    let picture = nodes.iter().find(|n| n.role == "Image").unwrap();
    let arrow = nodes.iter().find(|n| n.name.as_deref() == Some("Scroll Right") && n.enabled).unwrap();
    let at = point(px(picture.x + 20.25), px(picture.y + 20.25));
    let pan = point(px(arrow.x + arrow.width / 2.), px(arrow.y + arrow.height / 2.));
    for down in [true, false] {
        drawn(&window, move |cx| cx.headless_button(pan, MouseButton::Left, down)).recv_timeout(DRAWN_GUARD).unwrap();
    }
    drawn(&window, move |cx| cx.headless_move(at, None, Modifiers::default())).recv_timeout(DRAWN_GUARD).unwrap();
    // One 16 pt step of the local scroll bar moves the desktop by 24 pixels.
    assert_eq!(events.recv_timeout(DRAWN_GUARD).unwrap(), Input::Pointer { x: 54, y: 30 });
    window.close();
}

#[test]
fn switching_to_view_only_releases_held_input_and_blocks_new_events() {
    let _lint = lint::Lint::new();
    let (window, events) = desktop();
    let picture = drawn(&window, |cx| olo_kit::agent::tree(cx).nodes).into_iter().find(|n| n.role == "Image").unwrap();
    let at = point(px(picture.x + picture.width / 2.), px(picture.y + picture.height / 2.));
    drawn(&window, move |cx| cx.headless_button(at, MouseButton::Left, true)).recv_timeout(DRAWN_GUARD).unwrap();
    assert!(matches!(events.recv_timeout(DRAWN_GUARD).unwrap(), Input::Button { pressed: true, .. }));
    window.update(|host, cx| host.0.update(cx, |v, cx| v.set_view_only(true, cx)));
    assert!(matches!(events.recv_timeout(DRAWN_GUARD).unwrap(), Input::Button { pressed: false, .. }));
    drawn(&window, move |cx| cx.headless_button(at, MouseButton::Left, false)).recv_timeout(DRAWN_GUARD).unwrap();
    drawn(&window, move |cx| cx.headless_move(at, None, Modifiers::default())).recv_timeout(DRAWN_GUARD).unwrap();
    for down in [true, false] {
        drawn(&window, move |cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(DRAWN_GUARD).unwrap();
    }
    drawn(&window, move |cx| cx.headless_wheel(at, point(px(10.), px(48.)))).recv_timeout(DRAWN_GUARD).unwrap();
    drawn(&window, |cx| cx.headless_key("ctrl-a")).recv_timeout(DRAWN_GUARD).unwrap();
    drawn(&window, |_| ());
    assert!(events.try_recv().is_err());
    window.close();
}

/// Keep every worker busy until the senders drop. By the time this
/// returns, each job that came before has ended and sent its result.
fn hold_workers() -> Vec<mpsc::Sender<()>> {
    let (busy, began) = mpsc::channel();
    let hold = |_| {
        let (release, held) = mpsc::channel::<()>();
        let busy = busy.clone();
        app_kit::pool::run(move || {
            busy.send(()).unwrap();
            let _ = held.recv();
        })
        .detach();
        began.recv_timeout(DRAWN_GUARD).expect("a worker took the job");
        release
    };
    (0..std::thread::available_parallelism().map_or(4, usize::from).max(2)).map(hold).collect()
}

/// A screen in one shade of gray, which tells its number. Scaling can
/// change the shade a little.
fn screen(number: u8) -> Frame {
    let shade = number * 30 + 15;
    Frame { width: 640, height: 320, bgra: [shade, shade, shade, 255].repeat(640 * 320) }
}

/// The size of the picture on the canvas and the number of its screen.
fn showing(surface: &RemoteSurface) -> (Dimensions, u8) {
    let picture = surface.image(surface.frame.as_ref().unwrap());
    (dimensions(picture), picture.as_bytes(0).unwrap()[0] / 30)
}

#[test]
fn a_fitted_desktop_rests_out_of_sight_and_returns_with_its_newest_screen() {
    // This holds every worker in the program, so it needs one of its own.
    if lint::own_program("surface::tests::a_fitted_desktop_rests_out_of_sight_and_returns_with_its_newest_screen").is_some() {
        return;
    }
    const ACTUAL: Dimensions = (640, 320);
    const FITTED: Dimensions = (320, 160);
    let _lint = lint::Lint::new();
    let (window, _events) = desktop();
    lint::until_drawn(&window, "the first fitted screen", |host, cx| showing(host.0.read(cx)).0 == FITTED);
    let send = |number: u8| window.update(move |host, cx| host.0.update(cx, |v, cx| v.set_frame(screen(number), cx)));
    // How often the window has drawn, what it shows and whether a worker
    // has a screen to scale for it.
    let state = || {
        drawn(&window, |cx| {
            let drawings = cx.commit_count();
            cx.update_main_view(|host: &mut Host, cx| {
                let surface = host.0.read(cx);
                (drawings, showing(surface), surface.resizing.is_some())
            })
            .unwrap()
        })
    };
    // A worker still has a screen to scale as the window goes out of
    // sight. Its result comes after the return, then before it.
    for (first, before_return) in [(1, false), (4, true)] {
        let newest = first + 2;
        let mut held = hold_workers();
        send(first);
        set_shown(&window, false);
        let (drawings, ..) = state();
        send(first + 1);
        if before_return {
            drop(held);
            held = hold_workers();
        }
        send(newest);
        let (now, _, scaling) = state();
        assert_eq!(now, drawings, "The desktop drew while nobody could see it");
        // Only the resize from before can still be waiting.
        assert_eq!(scaling, !before_return, "A worker got a screen to scale while nobody could see it");

        // No other screen comes, and the workers are still busy.
        set_shown(&window, true);
        let (now, shows, _) = state();
        assert_eq!((now, shows), (drawings + 1, (ACTUAL, newest)), "The return didn't show the newest screen at once");
        let held = Cell::new(held);
        let (saw, seen) = mpsc::channel();
        lint::until_drawn(&window, "the newest screen scaled to fit", move |host, cx| {
            drop(held.take());
            let (size, number) = showing(host.0.read(cx));
            saw.send(number).unwrap();
            size == FITTED && number == newest
        });
        let seen: Vec<u8> = seen.try_iter().collect();
        assert!(seen.iter().all(|number| *number == newest), "An older screen came back: {seen:?}");
    }

    // With nothing new to show, the return keeps the scaled screen.
    set_shown(&window, false);
    set_shown(&window, true);
    let (_, shows, scaling) = state();
    assert_eq!((shows, scaling), ((FITTED, 6), false), "The return scaled the same screen again");

    // The client sends no screens out of sight, so the current one can
    // come after the return. The workers are busy again.
    let held = hold_workers();
    send(7);
    let (_, shows, _) = state();
    assert_eq!(shows, (ACTUAL, 7), "The screen from before stayed up while the current one waited for a worker");
    drop(held);
    window.close();
}
