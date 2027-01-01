//! A terminal can let one Alt key compose text and keep the other for
//! programs. The decision travels with the press to the window's looper.

use super::{AltKeys, PhysicalKey};
use crate::{Cx, Element, InteractiveElement as _, KeyDownEvent, Keystroke, PlatformInput, Styled as _, View, WindowSpec, div, stage::WindowEvent};
use std::{sync::mpsc, time::Duration};

#[test]
fn a_queued_alt_key_keeps_its_original_side_and_shortcut_modifier() {
    struct Terminal(mpsc::Sender<(bool, bool, Option<u32>)>);
    impl View for Terminal {
        type Message = ();

        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            let saw = self.0.clone();
            div().size_full().on_key_down(move |event, cx| {
                let _ = saw.send((event.keystroke.modifiers.alt, cx.alt_as_text(), cx.physical_keycode()));
            })
        }
    }

    crate::clock_tests::program();
    let (saw, events) = mpsc::channel();
    let window = crate::open_window(WindowSpec::new("Alt", 100., 80.), move |_| Terminal(saw));
    window.with(|cx| {
        cx.flush_then(|cx| {
            let mut held = AltKeys::from_enter(&100_u32.to_ne_bytes());
            let key = Keystroke::parse("alt-a").unwrap();
            let id = cx.window_id();
            let mut queue = |physical: PhysicalKey| {
                let input = PlatformInput::KeyDown(KeyDownEvent { keystroke: key.clone(), is_held: false });
                cx.looper().defer(move |looper| crate::window::deliver(looper, id, WindowEvent::Input(input, 0, false, Some(super::InputDetail::Key(physical)))));
            };
            queue(held.key(30, key.modifiers, AltKeys::default()));
            let right = AltKeys { left: false, right: true };
            let press = held.key(30, key.modifiers, right);
            held.update(100, false);
            held.update(56, true);
            queue(press);
            queue(held.key(30, key.modifiers, right));
            held.update(100, true);
            queue(held.key(30, key.modifiers, right));
        });
    });
    for compose in [false, true, false, false] {
        assert_eq!(events.recv_timeout(Duration::from_secs(10)).unwrap(), (true, compose, Some(30)));
    }
    window.close();
}
