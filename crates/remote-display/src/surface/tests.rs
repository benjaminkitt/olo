use std::sync::mpsc;

use olo_kit::{
    Child, Cx, Element, KeyDownEvent, Keystroke, Modifiers, MouseButton, ParentElement as _, Styled as _, View, WindowHandle, WindowOptions, div,
    lint::{self, DRAWN_GUARD, drawn},
    point, px,
};
use olo_rdp_client::{Frame, Input};

use super::RemoteSurface;

struct Host(Child<RemoteSurface>);

impl View for Host {
    type Message = ();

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
