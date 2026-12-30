//! A security key's touches, as the events of its own keyboard come
//! (`security_key`): which of them type, what starts the count of them
//! again, and what becomes of one the screen locks on. Each event has a
//! time made up here, so nothing waits: what was typed is read as soon as
//! its keys are in.
use std::sync::Arc;

use olo_protocol::SyntheticEvent;
use smithay::{backend::input::DeviceCapability, input::keyboard::xkb};
use wayland_protocols::ext::session_lock::v1::client::{ext_session_lock_surface_v1::ExtSessionLockSurfaceV1, ext_session_lock_v1::ExtSessionLockV1};

use super::*;
use crate::{
    input_handler::places_ask_tests::pen,
    input_thread::{Button, Key, test_device},
};

const SECOND: u64 = 1_000_000;
const ENTER: u32 = 28;
/// What the key holds: S, then Right.
const CODE: [u32; 2] = [31, 106];
/// The same, as each key goes down and comes up.
const TYPED: [(u32, bool); 4] = [(31, true), (31, false), (106, true), (106, false)];
/// Keys of the ordinary keyboard's: A, and a power button.
const OTHER: u32 = 30;
const POWER: u32 = 116;

/// The person's keyboards at the moment `now`, in microseconds.
struct Hands {
    yubikey: Dev,
    keyboard: Dev,
    now: u64,
}

impl Hands {
    fn new(rig: &mut Rig) -> Self {
        let yubikey = yubikey("event1");
        let keyboard = test_device(2, "keyboard", DeviceCapability::Keyboard);
        for device in [&yubikey, &keyboard] {
            rig.state.on_device_added::<Threaded>(device.clone());
        }
        Self { yubikey, keyboard, now: 100 * SECOND }
    }

    /// A key, 4 ms after the last.
    fn key(&mut self, rig: &mut Rig, on_yubikey: bool, key: u32, pressed: bool) {
        self.now += 4_000;
        self.key_now(rig, on_yubikey, key, pressed);
    }

    fn key_now(&mut self, rig: &mut Rig, on_yubikey: bool, key: u32, pressed: bool) {
        let device = if on_yubikey { &self.yubikey } else { &self.keyboard };
        let data = Key { code: (key + 8).into(), pressed, count: u32::from(pressed) };
        rig.state.keyboard_key_to_action::<Threaded>(Ev { time: self.now, device: device.clone(), data });
    }

    fn strokes(&mut self, rig: &mut Rig, on_yubikey: bool, keys: &[u32]) {
        for key in keys {
            for pressed in [true, false] {
                self.key(rig, on_yubikey, *key, pressed);
            }
        }
    }

    /// The security key touched, a second after the last thing done.
    fn touch(&mut self, rig: &mut Rig, enter: bool) {
        self.now += SECOND;
        self.strokes(rig, true, &CODE);
        if enter {
            self.strokes(rig, true, &[ENTER]);
        }
    }
}

/// A security key's keyboard, one of a model, as the device `name`.
fn yubikey(name: &str) -> Dev {
    let mut yubikey = test_device(1, "Yubico YubiKey OTP+FIDO+CCID", DeviceCapability::Keyboard);
    let device = Arc::get_mut(&mut yubikey.0).unwrap();
    (device.vendor, device.product, device.sysname) = (0x1050, 0x0407, name.into());
    yubikey
}

/// Chooses how many touches type, as Preferences does.
fn choose(rig: &mut Rig, touches: u8) {
    let mut settings = rig.state.settings.clone();
    settings.security.keys.set_touches(touches);
    rig.request_ok(Request::SetSettings { settings });
}

/// The keys held down, as the programs have them.
fn down(rig: &Rig) -> usize {
    rig.state.seat.get_keyboard().unwrap().pressed_keys().len()
}

fn presses(strokes: Vec<(u32, bool)>) -> Vec<(u32, bool)> {
    strokes.into_iter().filter(|(_, pressed)| *pressed).collect()
}

/// A window that has the keyboard.
fn window(rig: &mut Rig) -> Window {
    let mut window = Window::framed(rig, 0);
    let id = rig.state.space.elements().next().unwrap().id();
    rig.request_ok(Request::Activate { id });
    rig.state.warp_pointer((f64::from(WIDTH / 2), f64::from(HEIGHT / 2)).into());
    window.take_strokes(rig);
    window
}

/// The strokes of the security key's code among `strokes`.
fn code(strokes: Vec<(u32, bool)>) -> Vec<(u32, bool)> {
    strokes.into_iter().filter(|(key, _)| CODE.contains(key)).collect()
}

/// A lock screen, up from `Locker::lock` until it unlocks.
struct Locker {
    connection: Connection,
    queue: EventQueue<Client>,
    client: Client,
    lock: ExtSessionLockV1,
    _shown: (wl_surface::WlSurface, ExtSessionLockSurfaceV1),
}

impl Locker {
    fn lock(rig: &mut Rig) -> Self {
        let connection = Connection::from_socket(rig.locker()).unwrap();
        let mut queue = connection.new_event_queue();
        let qh = queue.handle();
        let mut client = Client { frame: true, ..Client::default() };
        let _registry = connection.display().get_registry(&qh, ());
        Window::roundtrip(rig, &connection, &mut queue, &mut client);
        Window::roundtrip(rig, &connection, &mut queue, &mut client);
        let lock = client.locker.as_ref().unwrap().lock(&qh, ());
        let surface = client.compositor.as_ref().unwrap().create_surface(&qh, ());
        let output = &client.outputs.values().find(|o| o.name == rig.panels[0].name()).unwrap().wl;
        let role = lock.get_lock_surface(&surface, output, &qh, ());
        Window::roundtrip(rig, &connection, &mut queue, &mut client);
        assert!(rig.state.lock.locked());
        client.strokes.clear();
        Self { connection, queue, client, lock, _shown: (surface, role) }
    }

    fn take_strokes(&mut self, rig: &mut Rig) -> Vec<(u32, bool)> {
        Window::roundtrip(rig, &self.connection, &mut self.queue, &mut self.client);
        std::mem::take(&mut self.client.strokes)
    }

    fn unlock(mut self, rig: &mut Rig) {
        self.lock.unlock_and_destroy();
        Window::roundtrip(rig, &self.connection, &mut self.queue, &mut self.client);
        assert!(!rig.state.lock.locked());
    }
}

/// The last touch asked for types, whether or not the key types Enter
/// after its code, and no other does. (Faults: a key set to type no Enter
/// needed one touch more than was asked for, and once a timer ended its
/// touches, an Enter typed by hand soon after went ahead of the code.
/// Touches that came late, all at once, were taken for one.)
#[test]
fn the_last_touch_asked_for_types_at_once_and_no_other() {
    isolated("input_handler::touch_input_tests::security_key_tests::the_last_touch_asked_for_types_at_once_and_no_other", || {
        let mut rig = Rig::start();
        let mut window = window(&mut rig);
        let mut hands = Hands::new(&mut rig);
        for enter in [false, true] {
            for touches in 1..=3 {
                rig.state.settings.security.keys.set_touches(touches);
                hands.now += 10 * SECOND;
                for touch in 1..=2 * touches {
                    hands.touch(&mut rig, enter);
                    // By hand, 50 ms later, for a key that types none.
                    if !enter && touch == 2 * touches {
                        hands.now += 50_000;
                        hands.strokes(&mut rig, false, &[ENTER]);
                    }
                    let mut expected = if touch % touches == 0 { TYPED.to_vec() } else { Vec::new() };
                    if touch % touches == 0 && (enter || touch == 2 * touches) {
                        expected.extend([(ENTER, true), (ENTER, false)]);
                    }
                    assert_eq!(window.take_strokes(&mut rig), expected, "touch {touch} where {touches} type, Enter: {enter}");
                }
                if touches > 1 {
                    for _ in 0..4 {
                        hands.now += 4 * SECOND;
                        hands.touch(&mut rig, enter);
                    }
                    assert_eq!(window.take_strokes(&mut rig), [], "touches seconds apart are no row of {touches}, Enter: {enter}");
                }
            }
            rig.state.settings.security.keys.set_touches(0);
            for _ in 0..4 {
                hands.touch(&mut rig, enter);
            }
            assert_eq!(window.take_strokes(&mut rig), [], "typed with typing off, Enter: {enter}");
        }
    });
}

/// Two touches with something else done between them are no row, and one
/// cut into by it doesn't count. What an agent does meanwhile changes
/// nothing, and a touch that types is typed whole. (Fault: with two
/// touches asked for, a stray touch now and one after a click typed the
/// password into whatever had been clicked.)
#[test]
fn a_key_or_a_click_between_two_touches_starts_the_count_again() {
    isolated("input_handler::touch_input_tests::security_key_tests::a_key_or_a_click_between_two_touches_starts_the_count_again", || {
        let mut rig = Rig::start();
        let mut window = window(&mut rig);
        let mut hands = Hands::new(&mut rig);
        let screen = test_touch_device(3, "panel", "DSI-1");
        rig.add(&screen);
        let keymap = xkb::Keymap::new_from_names(&xkb::Context::new(xkb::CONTEXT_NO_FLAGS), "", "", "us", "", None, xkb::KEYMAP_COMPILE_NO_FLAGS).unwrap();
        let program = window.virtual_keyboard(&mut rig, &keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1));
        rig.state.settings.security.keys.set_touches(2);

        type Done<'a> = &'a dyn Fn(&mut Rig, &mut Hands, &mut Window);
        let key: Done<'_> = &|rig, hands, _| hands.strokes(rig, false, &[OTHER]);
        // (One set to do nothing, as another keyboard's always is.)
        let power: Done<'_> = &|rig, hands, _| hands.strokes(rig, false, &[POWER]);
        let click: Done<'_> = &|rig, hands, _| {
            for pressed in [true, false] {
                let device = test_device(4, "mouse", DeviceCapability::Pointer);
                rig.state.on_pointer_button::<Threaded>(Ev { time: hands.now, device, data: Button { code: 0x110, pressed } });
            }
        };
        let finger: Done<'_> = &|rig, _, _| {
            rig.down(&screen, None, 0.5, 0.5);
            rig.up(&screen, None);
        };
        let pen_down: Done<'_> = &|rig, _, _| {
            let tablet = test_device(5, "tablet", DeviceCapability::TabletTool);
            for down in [true, false] {
                rig.state.on_tablet_tool_tip::<Threaded>(pen(&tablet, down));
            }
        };
        let agents: Done<'_> = &|rig, _, _| {
            for pressed in [true, false] {
                assert!(rig.state.synthetic_input(SyntheticEvent::Key { key: OTHER, pressed }));
                assert!(rig.state.synthetic_input(SyntheticEvent::Button { button: 0x110, pressed }));
            }
        };
        let programs: Done<'_> = &|rig, _, window| {
            program.key(0, OTHER, 1);
            program.key(0, OTHER, 0);
            window.sync(rig);
        };
        let moved: Done<'_> = &|rig, _, _| rig.state.warp_pointer((f64::from(WIDTH / 2 + 3), f64::from(HEIGHT / 2)).into());
        for (what, done, counts) in [
            ("a key", key, false),
            ("the power button", power, false),
            ("a click", click, false),
            ("a finger", finger, false),
            ("a pen", pen_down, false),
            ("an agent's key and click", agents, true),
            ("a program's key", programs, true),
            ("the pointer moving", moved, true),
        ] {
            // Between two touches: the second types only if it still counts.
            hands.now += 10 * SECOND;
            hands.touch(&mut rig, true);
            done(&mut rig, &mut hands, &mut window);
            hands.touch(&mut rig, true);
            let second = !code(window.take_strokes(&mut rig)).is_empty();
            hands.touch(&mut rig, true);
            let third = !code(window.take_strokes(&mut rig)).is_empty();
            assert_eq!((second, third), (counts, !counts), "{what} between two touches");

            // In the middle of the first, which then isn't one of two.
            hands.now += 10 * SECOND;
            for (n, at) in CODE.into_iter().enumerate() {
                hands.strokes(&mut rig, true, &[at]);
                if n == 0 {
                    done(&mut rig, &mut hands, &mut window);
                }
            }
            hands.touch(&mut rig, false);
            assert_eq!(!code(window.take_strokes(&mut rig)).is_empty(), counts, "{what} during a touch that types nothing");

            // In the middle of one that types.
            rig.state.settings.security.keys.set_touches(1);
            hands.now += 10 * SECOND;
            for at in CODE {
                hands.strokes(&mut rig, true, &[at]);
                done(&mut rig, &mut hands, &mut window);
            }
            assert_eq!(code(window.take_strokes(&mut rig)), TYPED, "{what} during a touch that types");
            rig.state.settings.security.keys.set_touches(2);
        }
    });
}

/// A touch types into the lock screen as into a window, and into no window
/// behind it. One is never split between the two, nor are the touches of
/// one row. (Faults: a touch as the screen locked typed the end of a
/// password into the lock screen, a wrong password there. One as it
/// unlocked typed it into the app in front. A key pressed twice across the
/// lock stayed down for good.)
#[test]
fn a_touch_types_on_the_lock_screen_and_never_on_both_sides_of_it() {
    isolated("input_handler::touch_input_tests::security_key_tests::a_touch_types_on_the_lock_screen_and_never_on_both_sides_of_it", || {
        let mut rig = Rig::start();
        let mut window = window(&mut rig);
        let mut hands = Hands::new(&mut rig);
        rig.state.settings.security.keys.set_touches(1);
        let mut locker = Locker::lock(&mut rig);
        hands.touch(&mut rig, false);
        assert_eq!(locker.take_strokes(&mut rig), TYPED, "the lock screen didn't get the touch");
        assert_eq!(window.take_strokes(&mut rig), [], "a window behind the lock screen got the touch");
        locker.unlock(&mut rig);

        // One touch, on both sides of the lock and then of the unlock.
        hands.now += SECOND;
        hands.key(&mut rig, true, CODE[0], true);
        assert_eq!(window.take_strokes(&mut rig), [(CODE[0], true)]);
        let mut locker = Locker::lock(&mut rig);
        // (The key it holds down comes as pressed once more, and is let go
        // of once.)
        let rest = |rig: &mut Rig, hands: &mut Hands| {
            hands.key(rig, true, CODE[0], true);
            hands.key(rig, true, CODE[0], false);
            hands.strokes(rig, true, &[CODE[1], ENTER]);
        };
        rest(&mut rig, &mut hands);
        assert_eq!(presses(locker.take_strokes(&mut rig)), [], "the rest of a touch went to the lock screen");
        assert_eq!((presses(window.take_strokes(&mut rig)), down(&rig)), (vec![], 0), "and a window behind it");
        hands.now += SECOND;
        hands.key(&mut rig, true, CODE[0], true);
        assert_eq!(locker.take_strokes(&mut rig), [(CODE[0], true)], "the next touch types");
        locker.unlock(&mut rig);
        rest(&mut rig, &mut hands);
        assert_eq!((presses(window.take_strokes(&mut rig)), down(&rig)), (vec![], 0), "the rest of a touch went to the app in front");

        // Two touches, one on each side.
        rig.state.settings.security.keys.set_touches(2);
        hands.touch(&mut rig, true);
        let mut locker = Locker::lock(&mut rig);
        hands.touch(&mut rig, true);
        assert_eq!(locker.take_strokes(&mut rig), [], "a touch before the lock counted after it");
        locker.unlock(&mut rig);
        hands.touch(&mut rig, true);
        assert_eq!(window.take_strokes(&mut rig), [], "a touch on the lock screen counted after it");
    });
}

/// A touch while none types is no part of a row, nor is one from before the
/// number was changed. (Fault: a touch with Never chosen counted. Once two
/// touches were chosen, a single one typed the code.)
#[test]
fn touches_before_the_number_changed_do_not_count() {
    isolated("input_handler::touch_input_tests::security_key_tests::touches_before_the_number_changed_do_not_count", || {
        let mut rig = Rig::start();
        let mut window = window(&mut rig);
        let mut hands = Hands::new(&mut rig);
        for enter in [false, true] {
            for (before, meanwhile) in [(0, 0), (3, 3), (2, 0)] {
                choose(&mut rig, before);
                hands.now += 10 * SECOND;
                hands.touch(&mut rig, enter);
                choose(&mut rig, meanwhile);
                choose(&mut rig, 2);
                hands.touch(&mut rig, enter);
                assert_eq!(code(window.take_strokes(&mut rig)), [], "one touch typed: {before}, {meanwhile} and then two asked for, Enter: {enter}");
                hands.touch(&mut rig, enter);
                assert_eq!(code(window.take_strokes(&mut rig)), TYPED, "the second types: {before}, {meanwhile} and then two asked for, Enter: {enter}");
            }
        }
        // As one types: the rest of it doesn't, and the key it holds down
        // is let go of.
        choose(&mut rig, 1);
        hands.now += 10 * SECOND;
        hands.key(&mut rig, true, CODE[0], true);
        choose(&mut rig, 0);
        hands.key(&mut rig, true, CODE[0], false);
        hands.strokes(&mut rig, true, &[CODE[1], ENTER]);
        assert_eq!((window.take_strokes(&mut rig), down(&rig)), (TYPED[..2].to_vec(), 0));
    });
}

/// What a touch types goes to one window: when the keyboard moves to
/// another meanwhile, the rest is dropped. (Fault: a window that opened in
/// the middle of a password got the end of it, and Enter.)
#[test]
fn the_rest_of_a_touch_never_goes_to_another_window() {
    isolated("input_handler::touch_input_tests::security_key_tests::the_rest_of_a_touch_never_goes_to_another_window", || {
        let mut rig = Rig::start();
        let mut other = Window::framed(&mut rig, 1);
        let opened = rig.state.space.elements().next().unwrap().id();
        let mut first = Window::framed(&mut rig, 0);
        let id = rig.state.space.elements().map(|w| w.id()).find(|id| *id != opened).unwrap();
        rig.request_ok(Request::Activate { id });
        let mut hands = Hands::new(&mut rig);
        choose(&mut rig, 1);
        for window in [&mut first, &mut other] {
            window.take_strokes(&mut rig);
        }
        hands.key(&mut rig, true, CODE[0], true);
        assert_eq!(first.take_strokes(&mut rig), [(CODE[0], true)]);
        rig.request_ok(Request::Activate { id: opened });
        hands.key(&mut rig, true, CODE[0], false);
        hands.strokes(&mut rig, true, &[CODE[1], ENTER]);
        assert_eq!((presses(other.take_strokes(&mut rig)), down(&rig)), (vec![], 0), "the rest of a touch went to another window");
        assert_eq!(presses(first.take_strokes(&mut rig)), []);
        hands.touch(&mut rig, false);
        assert_eq!(other.take_strokes(&mut rig), TYPED, "the next touch types there");
    });
}

/// Each security key has a row of its own, also beside one of the same
/// model. (Fault: with two touches asked for, a touch of one key and then
/// one of another typed the second key's code.)
#[test]
fn touches_of_two_security_keys_are_no_row() {
    isolated("input_handler::touch_input_tests::security_key_tests::touches_of_two_security_keys_are_no_row", || {
        let mut rig = Rig::start();
        let mut window = window(&mut rig);
        let mut hands = Hands::new(&mut rig);
        let mut other = yubikey("event7");
        rig.state.on_device_added::<Threaded>(other.clone());
        choose(&mut rig, 2);
        for enter in [false, true] {
            hands.now += 10 * SECOND;
            for turn in 0..4 {
                hands.touch(&mut rig, enter);
                assert_eq!(window.take_strokes(&mut rig), [], "touch {turn}, on the keys by turns, Enter: {enter}");
                std::mem::swap(&mut hands.yubikey, &mut other);
            }
            // The other one touched in the middle of two.
            for turn in 0..2 {
                hands.now += SECOND;
                hands.strokes(&mut rig, true, &CODE[..1]);
                std::mem::swap(&mut hands.yubikey, &mut other);
                hands.strokes(&mut rig, true, &CODE);
                std::mem::swap(&mut hands.yubikey, &mut other);
                hands.strokes(&mut rig, true, &CODE[1..]);
                assert_eq!(window.take_strokes(&mut rig), [], "touch {turn} of both keys at once, Enter: {enter}");
            }
        }
        // A touch of one key that ends after the other's first is none of
        // the other's row.
        choose(&mut rig, 3);
        hands.now += 10 * SECOND;
        hands.strokes(&mut rig, true, &CODE);
        std::mem::swap(&mut hands.yubikey, &mut other);
        hands.strokes(&mut rig, true, &[CODE[0], ENTER]);
        std::mem::swap(&mut hands.yubikey, &mut other);
        hands.strokes(&mut rig, true, &[ENTER]);
        std::mem::swap(&mut hands.yubikey, &mut other);
        hands.touch(&mut rig, true);
        assert_eq!(window.take_strokes(&mut rig), [], "the second of three typed");
        hands.touch(&mut rig, true);
        assert_eq!(code(window.take_strokes(&mut rig)), TYPED, "the third types");
        // One that types is typed whole.
        choose(&mut rig, 1);
        hands.now += 10 * SECOND;
        hands.strokes(&mut rig, true, &CODE[..1]);
        std::mem::swap(&mut hands.yubikey, &mut other);
        hands.strokes(&mut rig, true, &[ENTER]);
        std::mem::swap(&mut hands.yubikey, &mut other);
        hands.strokes(&mut rig, true, &CODE[1..]);
        assert_eq!(code(window.take_strokes(&mut rig)), TYPED);
        // One unplugged, and another that gets its name, in the first three
        // seconds the computer is on.
        choose(&mut rig, 2);
        hands.now = 0;
        hands.yubikey = yubikey("event9");
        rig.state.on_device_added::<Threaded>(hands.yubikey.clone());
        hands.touch(&mut rig, true);
        rig.state.on_device_removed::<Threaded>(hands.yubikey.clone());
        rig.state.on_device_added::<Threaded>(hands.yubikey.clone());
        hands.touch(&mut rig, true);
        assert!(hands.now < 3 * SECOND);
        assert_eq!(window.take_strokes(&mut rig), [], "a touch of the key unplugged counted");
        // Unplugged as it types.
        choose(&mut rig, 1);
        hands.now += 10 * SECOND;
        hands.key(&mut rig, true, CODE[0], true);
        assert_eq!(down(&rig), 1);
        rig.state.on_device_removed::<Threaded>(hands.yubikey.clone());
        assert_eq!((window.take_strokes(&mut rig), down(&rig)), (TYPED[..2].to_vec(), 0), "a key stayed down");
    });
}

/// Where one touch ends and how far apart two may be, to the microsecond,
/// and a key whose time is before the last one's. (Fault: after such a key,
/// the next in the same touch was taken for a touch of its own, and typed.)
#[test]
fn touches_are_told_apart_by_the_times_of_their_keys() {
    isolated("input_handler::touch_input_tests::security_key_tests::touches_are_told_apart_by_the_times_of_their_keys", || {
        let mut rig = Rig::start();
        let mut window = window(&mut rig);
        let mut hands = Hands::new(&mut rig);
        choose(&mut rig, 2);
        // Two keys, so far apart: one touch, two in a row, or two that
        // aren't.
        for (apart, typed) in [(0, false), (400_000, false), (400_001, true), (3 * SECOND, true), (3 * SECOND + 1, false)] {
            hands.now += 10 * SECOND;
            hands.strokes(&mut rig, true, &CODE[..1]);
            hands.now += apart;
            for pressed in [true, false] {
                hands.key_now(&mut rig, true, CODE[1], pressed);
            }
            let expected = if typed { TYPED[2..].to_vec() } else { vec![] };
            assert_eq!(window.take_strokes(&mut rig), expected, "keys {apart} µs apart");
        }
        for earlier in [1, SECOND, 100 * SECOND] {
            hands.now += 10 * SECOND;
            hands.key(&mut rig, true, CODE[0], true);
            hands.now -= earlier;
            hands.key_now(&mut rig, true, CODE[0], false);
            hands.now += earlier;
            hands.strokes(&mut rig, true, &CODE[1..]);
            assert_eq!(window.take_strokes(&mut rig), [], "a key let go of {earlier} µs before it was pressed");
        }
        // A reset splits a row. The next two touches still work even
        // when the key sends no Enter to separate them.
        for enter in [true, false] {
            hands.now += 200 * SECOND;
            hands.touch(&mut rig, enter);
            assert_eq!(window.take_strokes(&mut rig), []);
            hands.now = 0;
            hands.touch(&mut rig, enter);
            assert_eq!(window.take_strokes(&mut rig), [], "a touch before the reset counted");
            hands.touch(&mut rig, enter);
            assert_eq!(code(window.take_strokes(&mut rig)), TYPED, "no second touch after the reset");
        }
    });
}
