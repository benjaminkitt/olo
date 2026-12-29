//! A key held while something else is done: the Hyper key, Super and
//! Control each do something tapped alone, and Olo Rescue's keys are three
//! held and one more. Pressed through the same dispatch as a keyboard's.
use std::path::Path;

use olo_protocol::{
    SyntheticEvent as Input, TouchPhase,
    shortcuts::{Hyper, HyperKey, HyperTap},
};
use smithay::backend::input::{AxisSource, DeviceCapability};

use super::{places_ask_tests::pen, touch_input_tests::Window};
use crate::{
    desktop::started_by_tests,
    input_thread::{Begin, End, Ev, Key, Pinch, Scroll, Threaded, test_device, test_touch_device},
    power::keys,
    test_panels::{Rig, isolated},
};

const ESC: u32 = 1;
const CTRL: u32 = 29;
const SHIFT: u32 = 42;
const CAPS: u32 = 58;
const DELETE: u32 = 111;
const SUPER: u32 = 125;

fn key(rig: &mut Rig, key: u32, pressed: bool) {
    assert!(rig.state.synthetic_input(Input::Key { key, pressed }));
}

#[test]
fn hyper_waits_for_the_last_keyboard_to_let_go() {
    isolated("input_handler::held_key_tests::hyper_waits_for_the_last_keyboard_to_let_go", || {
        let mut rig = Rig::start();
        let mut window = Window::framed(&mut rig, 0);
        let element = rig.state.all_windows().pop().unwrap();
        rig.state.focus_window(&element);
        let mut settings = rig.state.settings.clone();
        settings.keyboard.profile.hyper = Hyper { key: HyperKey::CapsLock, tap: HyperTap::Escape, ..Default::default() };
        settings.keyboard.record("overview", "Ctrl+Alt+Cmd+F9".parse().ok());
        rig.state.set_settings(settings);
        let laptop = test_device(1, "laptop", DeviceCapability::Keyboard);
        let desk = test_device(2, "desk", DeviceCapability::Keyboard);
        let caps = |rig: &mut Rig, device, pressed| {
            let data = Key { code: (CAPS + 8).into(), pressed, count: u32::from(pressed) };
            rig.state.keyboard_key_to_action::<Threaded>(Ev { time: 1000, device, data });
        };
        caps(&mut rig, laptop.clone(), true);
        caps(&mut rig, desk.clone(), true);
        caps(&mut rig, laptop, false);
        assert!(!window.take_keys(&mut rig).contains(&ESC), "one release typed Escape");
        rig.state.press_physical(&[67]); // F9
        assert!(rig.state.overview.is_some(), "the second keyboard lost Hyper");
        caps(&mut rig, desk, false);
    });
}

#[test]
fn a_shortcut_pressed_for_a_program_leaves_shift_held_by_hand() {
    isolated("input_handler::held_key_tests::a_shortcut_pressed_for_a_program_leaves_shift_held_by_hand", || {
        let mut rig = Rig::start();
        let mut window = Window::framed(&mut rig, 0);
        let element = rig.state.all_windows().pop().unwrap();
        rig.state.focus_window(&element);
        key(&mut rig, SHIFT, true);
        rig.state.press_physical(&[SHIFT, 30]); // Shift+A
        let first = window.take_strokes(&mut rig);
        assert!(first.contains(&(30, true)), "{first:?}");
        assert!(!first.contains(&(SHIFT, false)), "Shift went up before its keyboard released it");
        key(&mut rig, SHIFT, false);
        assert_eq!(window.take_strokes(&mut rig), [(SHIFT, false)]);
    });
}

#[test]
fn a_disconnected_controller_leaves_the_key_held_on_the_keyboard_alone() {
    use olo_protocol::{Reply, Request};
    isolated("input_handler::held_key_tests::a_disconnected_controller_leaves_the_key_held_on_the_keyboard_alone", || {
        let mut rig = Rig::start();
        let mut window = Window::framed(&mut rig, 0);
        let element = rig.state.all_windows().pop().unwrap();
        rig.state.focus_window(&element);
        let mut settings = rig.state.settings.clone();
        settings.keyboard.profile.hyper.key = HyperKey::Off;
        settings.keyboard.profile.caps_lock_control = true;
        rig.state.set_settings(settings);
        let keyboard = test_device(1, "laptop", DeviceCapability::Keyboard);
        let mut overlap = |physical: u32, synthetic, keyboard_first| {
            let by_hand = |rig: &mut Rig, pressed| {
                let data = Key { code: (physical + 8).into(), pressed, count: u32::from(pressed) };
                rig.state.keyboard_key_to_action::<Threaded>(Ev { time: 1000, device: keyboard.clone(), data });
            };
            let (owner, _peer) = crate::ipc::Conn::test_pair();
            assert_eq!(rig.state.handle_ipc(Request::OwnInput, &owner), Some(Reply::Ok));
            if keyboard_first {
                by_hand(&mut rig, true);
            }
            let events = vec![Input::Key { key: synthetic, pressed: true }];
            assert_eq!(rig.state.handle_ipc(Request::Synthetic { events }, &owner), Some(Reply::Ok));
            if !keyboard_first {
                by_hand(&mut rig, true);
            }
            rig.state.ipc_closed(&owner);
            let held = window.take_strokes(&mut rig);
            by_hand(&mut rig, false);
            (held, window.take_strokes(&mut rig))
        };
        // Caps Lock and Ctrl emit the same modifier but have separate releases.
        let strokes = [overlap(SHIFT, SHIFT, false), overlap(CAPS, CAPS, true), overlap(CAPS, CTRL, true)];
        assert_eq!(strokes, [SHIFT, CTRL, CTRL].map(|k| (vec![(k, true)], vec![(k, false)])));
    });
}

#[test]
fn a_disconnected_controller_keeps_raw_and_translated_shift_releases_separate() {
    use olo_protocol::{Reply, Request};
    isolated("input_handler::held_key_tests::a_disconnected_controller_keeps_raw_and_translated_shift_releases_separate", || {
        let mut rig = Rig::start();
        let mut window = Window::framed(&mut rig, 0);
        let element = rig.state.all_windows().pop().unwrap();
        rig.state.focus_window(&element);
        let symbol = |pressed| Input::Keysym { keysym: 0xffe1, pressed };
        let press = |rig: &mut Rig, event| {
            let (owner, _peer) = crate::ipc::Conn::test_pair();
            assert_eq!(rig.state.handle_ipc(Request::OwnInput, &owner), Some(Reply::Ok));
            assert_eq!(rig.state.handle_ipc(Request::Synthetic { events: vec![event] }, &owner), Some(Reply::Ok));
            owner
        };
        rig.state.synthetic_input(symbol(true));
        let duplicate = press(&mut rig, symbol(true));
        rig.state.ipc_closed(&duplicate);
        let held = window.take_strokes(&mut rig);
        rig.state.synthetic_input(symbol(false));
        let released = window.take_strokes(&mut rig);
        let first = press(&mut rig, symbol(true));
        let second = press(&mut rig, Input::Key { key: SHIFT, pressed: true });
        rig.state.ipc_closed(&first);
        let raw = window.take_strokes(&mut rig);
        rig.state.ipc_closed(&second);
        assert_eq!([held, released, raw, window.take_strokes(&mut rig)], [true, false, true, false].map(|down| vec![(SHIFT, down)]));
    });
}

fn button(rig: &mut Rig) {
    for pressed in [true, false] {
        assert!(rig.state.synthetic_input(Input::Button { button: 0x110, pressed }));
    }
}

/// A mouse's wheel turned by `amount`, or with 0 a touchpad's fingers lifted.
fn wheel(rig: &mut Rig, amount: f64) {
    let source = if amount == 0.0 { AxisSource::Finger } else { AxisSource::Wheel };
    let data = Scroll { source, amount: [None, Some(amount)], v120: [None, (amount != 0.0).then_some(amount * 8.0)], inverted: false };
    rig.state.on_pointer_axis::<Threaded>(Ev { time: 1000, device: test_device(2, "mouse", DeviceCapability::Pointer), data });
}

/// Finger `slot` put down, moved to or lifted from a point of window `n`.
fn finger(rig: &mut Rig, n: usize, slot: u32, phase: TouchPhase, (x, y): (f64, f64)) {
    let window = rig.state.all_windows().into_iter().find(|w| w.app_id() == format!("olo.test.touch-{n}")).map(|w| w.id());
    assert!(window.is_some() && rig.state.synthetic_input(Input::Touch { slot, phase, x, y, window }));
}

/// Two fingers put down on, or lifted from, the window that hears of no
/// touches: app_server scrolls or pinches it for them.
fn two_fingers(rig: &mut Rig, phase: TouchPhase) {
    finger(rig, 1, 0, phase, (20.0, 20.0));
    finger(rig, 1, 1, phase, (100.0, 20.0));
}

/// An event of the touchpad's.
fn pad<T>(data: T) -> Ev<T> {
    Ev { time: 1000, device: test_device(5, "touchpad", DeviceCapability::Gesture), data }
}

/// The keys the windows heard since the last call.
fn heard(rig: &mut Rig, windows: &mut [Window]) -> Vec<u32> {
    windows.iter_mut().flat_map(|window| window.take_keys(rig)).collect()
}

/// What the keys let go since the last call did as taps of theirs.
fn taps(rig: &mut Rig, windows: &mut [Window]) -> Vec<String> {
    let mut did = started_by_tests();
    if rig.state.hints.active() {
        rig.state.hints.close();
        did.push("keyboard hints".into());
    }
    did.extend(heard(rig, windows).into_iter().filter(|key| [ESC, CAPS].contains(key)).map(|key| format!("key {key}")));
    did
}

/// Volume Up with Super held changed the volume and opened the palette, and
/// with Control held twice it showed the keyboard hints. The same keys and
/// clicks typed the Hyper key's Escape. Do Not Disturb on an Apple keyboard
/// is taken before any of them hear of it. A window clicked in the Overview
/// was given the Escape, and a finger, a pen and a scroll were taken for
/// nothing done. So were fingers already down as the key was pressed, which
/// scrolled, pinched or swiped with it held.
#[test]
fn a_key_held_for_something_else_is_no_tap() {
    isolated("input_handler::held_key_tests::a_key_held_for_something_else_is_no_tap", || {
        let mut rig = Rig::start();
        rig.add(&test_touch_device(4, "panel", "DSI-1"));
        let mut windows = [Window::framed_touch(&mut rig, 0), Window::framed(&mut rig, 1)];
        let element = rig.state.all_windows().pop().unwrap();
        rig.state.focus_window(&element);
        let mut settings = rig.state.settings.clone();
        settings.keyboard.hints = true;
        settings.keyboard.profile.palette_on_tap = true;
        settings.keyboard.profile.hyper = Hyper { key: HyperKey::CapsLock, tap: HyperTap::Escape, ..Default::default() };
        rig.state.set_settings(settings.clone());
        const MAGIC_KEYBOARD: (u32, u32) = (0x029c, 0x05ac);
        assert!(rig.state.apple_rows.add(Path::new("/nonexistent"), "magic".into(), MAGIC_KEYBOARD));
        heard(&mut rig, &mut windows);

        let volume_up: fn(&mut Rig) = |rig| [true, false].into_iter().for_each(|p| key(rig, keys::VOLUME_UP, p));
        let pick_in_overview: fn(&mut Rig) = |rig| {
            rig.state.open_overview();
            let f = rig.state.overview_info().windows[0].frame;
            rig.state.warp_pointer((f64::from(f.x + f.width / 2), f64::from(f.y + f.height / 2)).into());
            button(rig);
            assert!(!rig.state.overview_info().shown, "the click picked no window");
        };
        let touch: fn(&mut Rig) = |rig| [TouchPhase::Down, TouchPhase::Up].into_iter().for_each(|phase| finger(rig, 0, 0, phase, (9.0, 9.0)));
        let pen_tip: fn(&mut Rig) = |rig| {
            let tablet = test_device(3, "tablet", DeviceCapability::TabletTool);
            for down in [true, false] {
                rig.state.on_tablet_tool_tip::<Threaded>(pen(&tablet, down));
            }
        };
        let agents_scroll: fn(&mut Rig) = |rig| assert!(rig.state.synthetic_input(Input::Scroll { dx: 0.0, dy: 9.0, at_us: None }));
        let agents_wheel: fn(&mut Rig) = |rig| assert!(rig.state.synthetic_input(Input::Wheel { dx: 0, dy: 1 }));
        let do_not_disturb: fn(&mut Rig) = |rig| {
            for pressed in [true, false] {
                let data = Key { code: (crate::apple_keys::KEY_SLEEP + 8).into(), pressed, count: 1 };
                rig.state.keyboard_key_to_action::<Threaded>(Ev { time: 1000, device: test_device(1, "magic", DeviceCapability::Keyboard), data });
            }
        };
        let mut tapped = Vec::new();
        for (what, done) in [
            ("Volume Up", volume_up),
            ("a click", button as fn(&mut Rig)),
            ("Do Not Disturb", do_not_disturb),
            ("a window picked in the Overview", pick_in_overview),
            ("a finger", touch),
            ("a pen", pen_tip),
            ("a wheel", |rig| wheel(rig, 15.0)),
            ("an agent's scroll", agents_scroll),
            ("an agent's wheel", agents_wheel),
        ] {
            for held in [SUPER, CAPS, CTRL, CTRL] {
                rig.until("the Overview stays out", |rig| {
                    rig.state.overview_tick();
                    rig.state.overview.is_none()
                });
                key(&mut rig, held, true);
                done(&mut rig);
                key(&mut rig, held, false);
            }
            tapped.push((what, taps(&mut rig, &mut windows)));
        }
        // Fingers down before the key is, which move with it held.
        type Fingers = (&'static str, fn(&mut Rig), fn(&mut Rig, f64), fn(&mut Rig));
        let begun: [Fingers; 5] = [
            ("two fingers scrolling", |rig| two_fingers(rig, TouchPhase::Down), |rig, by| finger(rig, 1, 0, TouchPhase::Motion, (20.0, 20.0 + by)), |rig| two_fingers(rig, TouchPhase::Up)),
            ("two fingers pinching", |rig| two_fingers(rig, TouchPhase::Down), |rig, by| finger(rig, 1, 1, TouchPhase::Motion, (100.0 + by, 20.0)), |rig| two_fingers(rig, TouchPhase::Up)),
            (
                "a finger in a window that hears of it",
                |rig| finger(rig, 0, 0, TouchPhase::Down, (9.0, 9.0)),
                |rig, by| finger(rig, 0, 0, TouchPhase::Motion, (9.0, 9.0 + by)),
                |rig| finger(rig, 0, 0, TouchPhase::Up, (9.0, 9.0)),
            ),
            (
                "a swipe",
                |rig| assert!(rig.state.synthetic_input(Input::SwipeBegin { fingers: 5 })),
                |rig, by| assert!(rig.state.synthetic_input(Input::SwipeMove { dx: 0.0, dy: by, ms: None })),
                |rig| assert!(rig.state.synthetic_input(Input::SwipeEnd { cancelled: false, ms: None })),
            ),
            (
                "a pinch on the touchpad",
                |rig| rig.state.on_gesture_pinch_begin::<Threaded>(pad(Begin { fingers: 2 })),
                |rig, by| rig.state.on_gesture_pinch_update::<Threaded>(pad(Pinch { dx: 0.0, dy: 0.0, scale: 1.0 + by / 100.0, rotation: 0.0 })),
                |rig| rig.state.on_gesture_pinch_end::<Threaded>(pad(End { cancelled: false })),
            ),
        ];
        for (what, begin, moved, end) in begun {
            begin(&mut rig);
            for (held, by) in [(SUPER, 20.0), (CAPS, 40.0), (CTRL, 60.0), (CTRL, 80.0)] {
                key(&mut rig, held, true);
                moved(&mut rig, by);
                key(&mut rig, held, false);
            }
            end(&mut rig);
            tapped.push((what, taps(&mut rig, &mut windows)));
        }
        // Another tap chosen as it is held: neither the old nor the new.
        // Nor the old when it is chosen again.
        for (what, chosen) in [("another setting", &[HyperTap::Key][..]), ("another setting and back", &[HyperTap::Key, HyperTap::Escape])] {
            settings.keyboard.profile.hyper.tap = HyperTap::Escape;
            rig.state.set_settings(settings.clone());
            key(&mut rig, CAPS, true);
            for tap in chosen {
                settings.keyboard.profile.hyper.tap = *tap;
                rig.state.set_settings(settings.clone());
            }
            key(&mut rig, CAPS, false);
            tapped.push((what, taps(&mut rig, &mut windows)));
        }
        // The Hyper key, which does nothing tapped and no one hears of.
        settings.keyboard.profile.hyper.tap = HyperTap::Nothing;
        rig.state.set_settings(settings.clone());
        for held in [SUPER, CTRL, CTRL] {
            key(&mut rig, held, true);
            rig.state.press_physical(&[CAPS]);
            key(&mut rig, held, false);
        }
        tapped.push(("the Hyper key", taps(&mut rig, &mut windows)));
        // Pressed again while down (a second keyboard's), it does nothing,
        // and Super tapped meanwhile is a tap. (Tried a few times: a slow
        // machine can hold Super for longer than a tap.)
        let palette = (0..20).any(|_| {
            for (k, pressed) in [(CAPS, true), (SUPER, true), (CAPS, true), (SUPER, false), (CAPS, false)] {
                key(&mut rig, k, pressed);
            }
            started_by_tests() == ["olo-palette --toggle"]
        });
        if !palette {
            tapped.push(("Super with the Hyper key pressed again", vec!["no palette".into()]));
        }
        tapped.retain(|(_, did)| !did.is_empty());
        assert_eq!(tapped, []);

        // Alone, each is a tap still. So is Super as a scroll before it
        // ends, and the Hyper key with Super held.
        settings.keyboard.profile.hyper.tap = HyperTap::Escape;
        rig.state.set_settings(settings);
        rig.until("Super alone opens no palette", |rig| {
            rig.state.press_physical(&[SUPER]);
            started_by_tests() == ["olo-palette --toggle"]
        });
        rig.until("Super as a scroll ends opens no palette", |rig| {
            key(rig, SUPER, true);
            wheel(rig, 0.0);
            key(rig, SUPER, false);
            started_by_tests() == ["olo-palette --toggle"]
        });
        for held in [&[][..], &[SUPER]] {
            rig.until("the Hyper key types no Escape", |rig| {
                held.iter().for_each(|&k| key(rig, k, true));
                rig.state.press_physical(&[CAPS]);
                held.iter().for_each(|&k| key(rig, k, false));
                heard(rig, &mut windows).contains(&ESC)
            });
        }
    });
}

/// Three of Olo Rescue's keys held at the computer as another device takes
/// its keyboard over: they come up unheard, and Delete pressed there next
/// opened Rescue.
#[test]
fn keys_let_go_unheard_are_no_part_of_rescues() {
    isolated("input_handler::held_key_tests::keys_let_go_unheard_are_no_part_of_rescues", || {
        let mut rig = Rig::start();
        for held in [CTRL, SHIFT, SUPER] {
            key(&mut rig, held, true);
        }
        rig.state.release_every_key();
        rig.state.press_physical(&[DELETE]);
        assert!(rig.state.rescue.is_none(), "Delete alone opened Rescue");
        rig.state.press_physical(&[CTRL, SHIFT, SUPER, DELETE]);
        assert!(rig.state.rescue.is_some());
    });
}
