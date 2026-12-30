//! Remote Desktop's remote state (`remote_desktop`), in an isolated
//! app_server with two panels: what a connected device takes and gives
//! back, and what the computer's own keys and displays do meanwhile. The
//! service is a stand-in on a socket pair; the socket's own peer check is
//! tested end to end in `tests/remote_desktop.rs`.
use std::{
    io::{BufRead, BufReader},
    os::unix::net::UnixStream,
};

use olo_protocol::remote_desktop::{Ask, Device, Ending, Input, OUTPUT, Said, Size};
use smithay::{
    backend::input::{DeviceCapability, InputEvent, Keycode, Switch},
    wayland::session_lock::SessionLockHandler,
};

use super::{Rig, Window, isolated};
use crate::{
    input_thread::{Button, Ev, Key, Threaded, Toggle, test_device},
    test_panels::{HEIGHT, WIDTH, isolated_with_env},
};

const SIZE: Size = Size { width: 1600, height: 1000, scale: 1.25 };

/// The service's end of its connection, in process.
fn service(rig: &mut Rig) -> BufReader<UnixStream> {
    let (ours, theirs) = UnixStream::pair().unwrap();
    rig.state.remote_test_client(ours);
    theirs.set_nonblocking(true).unwrap();
    BufReader::new(theirs)
}

/// What app_server has said to the service since last asked.
fn said(from: &mut BufReader<UnixStream>) -> Vec<Said> {
    let (mut out, mut line) = (Vec::new(), String::new());
    while from.read_line(&mut line).is_ok_and(|n| n > 0) {
        out.push(serde_json::from_str(&line).unwrap());
        line.clear();
    }
    out
}

fn enter(rig: &mut Rig) {
    rig.state.remote_ask(Ask::Enter { device: Device { name: "sam-macbook".into(), network: "Tailscale".into() }, size: SIZE });
}

fn displays(rig: &Rig) -> Vec<String> {
    let mut names: Vec<String> = rig.state.space.outputs().map(|o| o.name()).collect();
    names.sort();
    names
}

fn key(code: u32, pressed: bool) -> InputEvent<Threaded> {
    let device = test_device(1, "keyboard", DeviceCapability::Keyboard);
    InputEvent::Keyboard { event: Ev { time: 1000, device, data: Key { code: Keycode::new(code + 8), pressed, count: u32::from(pressed) } } }
}

fn click(pressed: bool) -> InputEvent<Threaded> {
    let device = test_device(2, "mouse", DeviceCapability::Pointer);
    InputEvent::PointerButton { event: Ev { time: 1000, device, data: Button { code: 0x110, pressed } } }
}

fn lid(closed: bool) -> InputEvent<Threaded> {
    let device = test_device(3, "lid", DeviceCapability::Switch);
    InputEvent::SwitchToggle { event: Ev { time: 1000, device, data: Toggle { switch: Some(Switch::Lid), on: closed } } }
}

#[test]
fn the_panel_regains_its_refresh_when_saver_ends_on_a_remote_display() {
    use olo_protocol::power_mode::{Mode, Modes, State};
    isolated("input_handler::touch_input_tests::remote_desktop_tests::the_panel_regains_its_refresh_when_saver_ends_on_a_remote_display", || {
        let mut rig = Rig::start();
        let _locker = rig.locker();
        let _service = service(&mut rig);
        let panel = rig.panels[0].clone();
        let slow = panel.current_mode().unwrap();
        let fast = smithay::output::Mode { refresh: 120_000, ..slow };
        panel.add_mode(fast);
        panel.change_current_state(Some(fast), None, None, None);
        let modes = Modes { active: Mode::PowerSaver, available: Mode::ALL.to_vec(), degraded: None, drivers: vec![] };
        rig.state.apply_power_policy(State { modes: Some(modes), ..Default::default() });
        assert_eq!(panel.current_mode(), Some(slow));
        enter(&mut rig);
        assert_eq!(displays(&rig), [OUTPUT]);
        rig.state.apply_power_policy(State::default());
        rig.state.remote_ask(Ask::Leave);
        assert!(rig.state.space.outputs().any(|o| o == &panel));
        assert_eq!(panel.current_mode(), Some(fast));
    });
}

// Security invariants 4 and 7 (#152): the session is locked before
// REMOTE-1 goes, and every window is back where it was, on its own
// display and workspace. A display plugged in meanwhile stays out.
#[test]
fn a_device_takes_every_window_and_gives_them_back_locked() {
    isolated("input_handler::touch_input_tests::remote_desktop_tests::a_device_takes_every_window_and_gives_them_back_locked", || {
        let mut rig = Rig::start();
        let _locker = rig.locker();
        let _clients = [Window::framed(&mut rig, 0), Window::framed(&mut rig, 1)];
        let [left, right] = rig.panels.each_ref().map(|o| {
            let w = rig.state.space.elements().find(|w| rig.state.display_of(w).as_ref() == Some(o)).unwrap().clone();
            w.meta().placed.set(true);
            w
        });
        rig.state.settings.workspace_count = 2;
        rig.state.move_to_workspace(&right, 1);
        let mut service = service(&mut rig);

        enter(&mut rig);
        let remote = rig.state.remote_desktop.output().cloned().expect("a display for the device");
        assert_eq!(displays(&rig), [OUTPUT]);
        assert!(rig.state.lock.locked(), "the device begins at the lock screen");
        assert_eq!(rig.state.backend_data.displays, [false], "the computer's own displays are dark");
        assert_eq!(remote.current_scale().fractional_scale(), 1.25);
        for w in [&left, &right] {
            assert_eq!(rig.state.display_of(w).as_ref(), Some(&remote));
        }
        assert_eq!(rig.state.workspace_of(&right), 1);
        assert_eq!(said(&mut service), [Said::Entered { size: SIZE }, Said::Locked { locked: true }]);
        rig.attach("DP-1");
        assert_eq!(displays(&rig), [OUTPUT], "a monitor plugged in shows nothing of the session");
        // (The device signs in at the lock screen.)
        rig.state.unlock();
        assert_eq!(said(&mut service), [Said::Locked { locked: false }]);
        // Its window made larger: REMOTE-1 follows, offering programs only
        // the size it has.
        let larger = Size { width: 2560, height: 1600, scale: 2.0 };
        rig.state.remote_ask(Ask::Resize { size: larger });
        assert_eq!(said(&mut service), [Said::Resized { size: larger }]);
        assert_eq!(remote.modes().len(), 1);
        assert_eq!(remote.current_mode().map(|m| (m.size.w, m.size.h)), Some((2560, 1600)));
        assert_eq!(remote.current_scale().fractional_scale(), 2.0);

        rig.state.remote_ask(Ask::Leave);
        assert_eq!(displays(&rig), ["DP-1", "DSI-1", "DSI-2"]);
        assert!(rig.state.lock.locked());
        assert_eq!(rig.state.display_of(&left).as_ref(), Some(&rig.panels[0]));
        assert_eq!(rig.state.display_of(&right).as_ref(), Some(&rig.panels[1]));
        assert_eq!(rig.state.workspace_of(&right), 1);
        assert!(rig.state.backend_data.remote.is_none(), "nothing more is drawn for it");
        assert_eq!(rig.state.backend_data.displays, [false, true], "the lock screen lit");
    });
}

// A monitor that drops off while a device has the session (its link can
// go down while the displays are off) stays gone when the device leaves,
// and comes back once when it is plugged in again, with its windows. It
// came back as well as the new output udev gave it, two outputs of one
// name, and the lock screen, asked to cover one of them twice, was ended
// for it: the computer stayed locked with nothing on its screens
// (2026-12-22). And as REMOTE-1 went, its windows were given REMOTE-1 as
// their home instead of the monitor, and stayed on the panel.
#[test]
fn a_monitor_unplugged_during_a_remote_session_comes_back_once() {
    isolated("input_handler::touch_input_tests::remote_desktop_tests::a_monitor_unplugged_during_a_remote_session_comes_back_once", || {
        let mut rig = Rig::start();
        let _locker = rig.locker();
        let monitor = rig.attach("HDMI-A-1");
        let _client = Window::framed(&mut rig, 0);
        let w = rig.state.space.elements().next().unwrap().clone();
        w.meta().placed.set(true);
        let at = rig.state.space.output_geometry(&monitor).unwrap().loc;
        rig.state.space.map_element(w.clone(), (at.x + 40, at.y + 40), false);
        assert_eq!(rig.state.display_of(&w).as_ref(), Some(&monitor));
        let _service = service(&mut rig);
        enter(&mut rig);
        assert_eq!(displays(&rig), [OUTPUT]);
        rig.detach("HDMI-A-1");
        rig.state.remote_ask(Ask::Leave);
        assert_eq!(displays(&rig), ["DSI-1", "DSI-2"], "a monitor unplugged meanwhile came back");
        let monitor = rig.attach("HDMI-A-1");
        assert_eq!(displays(&rig), ["DSI-1", "DSI-2", "HDMI-A-1"]);
        assert_eq!(rig.state.display_of(&w).as_ref(), Some(&monitor), "its window goes back to it");
    });
}

// Security invariant 6: while a device has the session, a key, a click
// or a touch at the computer reaches no program. A press shows the
// curtain; Return ends the remote session, locked, and its release
// reaches nobody either. A key whose release went by unseen doesn't
// swallow a later one.
#[test]
fn at_the_computer_a_key_shows_the_curtain_and_return_ends_it() {
    isolated("input_handler::touch_input_tests::remote_desktop_tests::at_the_computer_a_key_shows_the_curtain_and_return_ends_it", || {
        let mut rig = Rig::start();
        let _locker = rig.locker();
        let _client = Window::framed(&mut rig, 0);
        let mut service = service(&mut rig);
        enter(&mut rig);
        said(&mut service);

        assert!(rig.state.remote_console_event(&key(30, true)), "a key at the computer reaches no program");
        assert!(rig.state.remote_desktop.curtain_up());
        assert_eq!(rig.state.backend_data.displays, [false, true], "the curtain lights the computer's displays");
        assert!(rig.state.remote_console_event(&key(30, false)));
        assert!(rig.state.remote_console_event(&click(true)), "a click at the computer reaches no program");
        assert!(rig.state.remote_console_event(&click(false)));
        assert!(!rig.state.remote_console_event(&lid(true)), "the lid goes on as ever");
        assert_eq!(displays(&rig), [OUTPUT]);
        // (Its release never comes: the keyboard is unplugged.)
        assert!(rig.state.remote_console_event(&key(31, true)));

        assert!(rig.state.remote_console_event(&key(28, true)));
        assert_eq!(displays(&rig), ["DSI-1", "DSI-2"]);
        assert!(rig.state.lock.locked());
        assert_eq!(said(&mut service), [Said::Ended { why: Ending::Console }]);
        assert!(rig.state.remote_console_event(&key(28, false)), "Return's release reaches nobody");
        assert!(!rig.state.remote_console_event(&key(30, true)), "the computer's keys reach the lock screen again");
        assert!(!rig.state.remote_console_event(&key(31, true)));
        assert!(!rig.state.remote_console_event(&key(31, false)), "a key pressed again is let go of again");
    });
}

// What is held down at the computer as a device connects holds nothing
// for it. A mouse button held there stayed down for the seat, and the
// device's clicks of it reached no window. The power button's hold went
// on with nobody holding it, its let go taken while the device had the
// session, and ten seconds later it shut the computer down. (A hold due
// at once stands in for those ten seconds: its time is up at the loop's
// next turn.)
#[test]
fn what_the_computer_holds_down_as_a_device_connects_holds_nothing() {
    isolated("input_handler::touch_input_tests::remote_desktop_tests::what_the_computer_holds_down_as_a_device_connects_holds_nothing", || {
        use olo_protocol::{
            Event, EventKind, Reply, Request, SyntheticEvent,
            power_button::{Hold, PowerAction, PowerButton},
        };
        use wayland_client::protocol::wl_pointer::ButtonState::{Pressed, Released};
        let mut rig = Rig::start();
        let _locker = rig.locker();
        let mut window = Window::on_panel(&mut rig, 0, false);
        rig.state.settings.keyboard.power_button = PowerButton { press: PowerAction::Nothing, holds: vec![Hold { seconds: 0, action: PowerAction::ShutDownNow }] };
        let mut told = rig.request_ok(Request::SubscribeTo { events: vec![EventKind::PowerButton] });
        let mut service = service(&mut rig);
        rig.state.synthetic_input(SyntheticEvent::Move { x: f64::from(WIDTH / 2), y: f64::from(HEIGHT / 2) });
        assert!(!rig.state.remote_console_event(&click(true)));
        let InputEvent::PointerButton { event } = click(true) else { unreachable!() };
        rig.state.on_pointer_button::<Threaded>(event);
        assert_eq!(window.take_buttons(&mut rig), [Pressed]);
        // (As `keyboard_key_to_action` hands on the computer's own button.)
        rig.state.power_button(true);

        enter(&mut rig);
        rig.state.unlock();
        said(&mut service);
        let remote = rig.state.remote_desktop.output().cloned().unwrap();
        let area = rig.state.space.output_geometry(&remote).unwrap();
        let w = rig.state.space.elements().next().unwrap().clone();
        let at = rig.state.space.element_geometry(&w).unwrap();
        let centre = |from: i32, by: i32| f64::from(from + by / 2) * SIZE.scale;
        let (x, y) = (centre(at.loc.x - area.loc.x, at.size.w), centre(at.loc.y - area.loc.y, at.size.h));
        rig.state.remote_ask(Ask::Input { events: vec![Input::Pointer { x, y }, Input::Button { button: 0x110, pressed: true }, Input::Button { button: 0x110, pressed: false }] });
        assert_eq!(window.take_buttons(&mut rig), [Released, Pressed, Released], "the computer's press let go of, and the device's click reaches the window");
        assert!(rig.state.remote_console_event(&click(false)));
        assert!(rig.state.remote_console_event(&key(crate::power_button::KEY_POWER, false)), "the power button's let go reaches nothing");

        rig.state.remote_ask(Ask::Leave);
        // (A hold still going is done now.)
        rig.step();
        rig.state.power_button(true);
        rig.state.power_button(false);
        let Reply::Event { event } = rig.read_reply(&mut told) else { panic!("not an event") };
        assert!(matches!(event, Event::PowerButton { action: PowerAction::Nothing, done: true }), "the first the power button did was the press after the session: {event:?}");
    });
}

// Security invariant 5: the device's input wakes none of the computer's
// displays, even once they slept for idleness, but counts as use of the
// session; and the keys it held down are let go when it leaves, the
// Shift a typed capital took too (it stayed down for the next device and
// the computer).
#[test]
fn a_devices_input_wakes_none_of_the_computers_displays() {
    isolated("input_handler::touch_input_tests::remote_desktop_tests::a_devices_input_wakes_none_of_the_computers_displays", || {
        let mut rig = Rig::start();
        let _locker = rig.locker();
        let mut service = service(&mut rig);
        enter(&mut rig);
        said(&mut service);
        rig.state.power.test_displays_asleep();

        let typed =
            vec![Input::Pointer { x: 800.0, y: 500.0 }, Input::Key { key: 46, pressed: true }, Input::Keysym { keysym: 'A'.into(), pressed: true }, Input::Button { button: 0x110, pressed: true }];
        rig.state.remote_ask(Ask::Input { events: typed });
        assert_eq!(rig.state.backend_data.displays, [false], "no display of the computer's lit");
        assert!(!rig.state.power.displays_asleep(), "the session counts it as use");
        let at = rig.state.pointer.current_location();
        assert_eq!((at.x, at.y), (640.0, 400.0), "the device's pixels, in the session's points");
        let keyboard = rig.state.seat.get_keyboard().unwrap();
        assert_eq!(keyboard.pressed_keys().len(), 3, "C, and A with its Shift");

        rig.state.remote_ask(Ask::Leave);
        assert!(keyboard.pressed_keys().is_empty(), "its keys let go");
    });
}

// Security invariant 7: an app_server that restarts during a remote
// session comes back locked, dark and held until the service is back.
#[test]
fn a_restart_during_a_remote_session_comes_back_locked_and_dark() {
    isolated_with_env(
        "input_handler::touch_input_tests::remote_desktop_tests::a_restart_during_a_remote_session_comes_back_locked_and_dark",
        &[("OLO_SESSION_PID", "4242"), ("WAYLAND_DISPLAY", "wayland-remote")],
        || {
            let mut rig = Rig::start();
            let _locker = rig.locker();
            let marker = olo_protocol::remote_desktop::restart_marker(std::path::Path::new(&std::env::var_os("XDG_RUNTIME_DIR").unwrap()), "wayland-remote");
            std::fs::write(&marker, "4242").unwrap();
            rig.state.remote_desktop_start();
            assert!(rig.state.lock.locked());
            assert!(rig.state.remote_desktop.holds(), "the computer's own input held off");
            assert_eq!(rig.state.backend_data.displays, [false]);

            let mut service = service(&mut rig);
            enter(&mut rig);
            assert_eq!(said(&mut service), [Said::Entered { size: SIZE }, Said::Locked { locked: true }]);
            rig.state.remote_ask(Ask::Leave);
            assert!(!marker.exists(), "the next start isn't held");
        },
    );
}

// A session begun from a login over Remote Desktop (`OLO_REMOTE_HELD`)
// waits dark and held for the device that signed in, which finds it
// unlocked. The computer's own displays never show it. `olo-session`
// writes the restart marker before it starts that first app_server, so
// that one which ends before it has written its own is followed by one
// that comes back locked and held (the test above), not by the desktop.
#[test]
fn a_session_signed_in_to_remotely_waits_dark_for_its_device() {
    isolated_with_env(
        "input_handler::touch_input_tests::remote_desktop_tests::a_session_signed_in_to_remotely_waits_dark_for_its_device",
        &[("OLO_SESSION_PID", "4242"), ("WAYLAND_DISPLAY", "wayland-remote")],
        || {
            let mut rig = Rig::start();
            let _locker = rig.locker();
            let marker = olo_protocol::remote_desktop::restart_marker(std::path::Path::new(&std::env::var_os("XDG_RUNTIME_DIR").unwrap()), "wayland-remote");
            std::fs::write(&marker, "4242").unwrap();
            crate::remote_desktop::start_held();
            rig.state.remote_desktop_start();
            assert!(!rig.state.lock.locked());
            assert!(rig.state.remote_desktop.holds());
            assert_eq!(rig.state.backend_data.displays, [false]);

            let mut service = service(&mut rig);
            enter(&mut rig);
            assert!(!rig.state.lock.locked(), "the device that signed in isn't asked again");
            assert_eq!(said(&mut service), [Said::Entered { size: SIZE }, Said::Locked { locked: false }]);
            rig.state.remote_ask(Ask::Leave);
            assert!(rig.state.lock.locked(), "locked once it leaves");
            assert!(!marker.exists());
        },
    );
}

// A session signed in to remotely whose restart marker can't be written
// (a folder has its name) waits for its device locked. An app_server that
// ended before the device came would have come back with no marker and
// nothing locked: the desktop on the computer's own displays.
#[test]
fn a_session_signed_in_to_remotely_that_cant_note_its_hold_waits_locked() {
    isolated_with_env(
        "input_handler::touch_input_tests::remote_desktop_tests::a_session_signed_in_to_remotely_that_cant_note_its_hold_waits_locked",
        &[("OLO_SESSION_PID", "4242"), ("WAYLAND_DISPLAY", "wayland-remote")],
        || {
            let mut rig = Rig::start();
            let _locker = rig.locker();
            let marker = olo_protocol::remote_desktop::restart_marker(std::path::Path::new(&std::env::var_os("XDG_RUNTIME_DIR").unwrap()), "wayland-remote");
            std::fs::create_dir(&marker).unwrap();
            crate::remote_desktop::start_held();
            rig.state.remote_desktop_start();
            assert!(rig.state.lock.locked(), "the device signs in at the lock screen");
            assert!(rig.state.remote_desktop.holds());
            assert_eq!(rig.state.backend_data.displays, [false]);
        },
    );
}

// A key held down at the computer as a device connects is let go of by
// the keymap too, its release never coming: the device's own press of it
// was taken for a repeat of the computer's and reached no program.
#[test]
fn a_key_held_at_the_computer_as_a_device_connects_is_the_devices_to_press() {
    isolated("input_handler::touch_input_tests::remote_desktop_tests::a_key_held_at_the_computer_as_a_device_connects_is_the_devices_to_press", || {
        const KEY_LEFTCTRL: u32 = 29;
        let mut rig = Rig::start();
        let _locker = rig.locker();
        let mut service = service(&mut rig);
        let _ = rig.state.physical_key(KEY_LEFTCTRL, true, smithay::backend::input::InputTime::now());
        let keyboard = rig.state.seat.get_keyboard().unwrap();
        assert_eq!(keyboard.pressed_keys().len(), 1, "Ctrl down at the computer");

        enter(&mut rig);
        rig.state.unlock();
        said(&mut service);
        assert!(keyboard.pressed_keys().is_empty(), "let go of as the device came");
        rig.state.remote_ask(Ask::Input { events: vec![Input::Key { key: KEY_LEFTCTRL, pressed: true }] });
        assert_eq!(keyboard.pressed_keys().len(), 1, "the device's Ctrl reaches the session");
        rig.state.remote_ask(Ask::Leave);
        assert!(keyboard.pressed_keys().is_empty());
    });
}

// A key the device holds by its keysym is let go of as the key it went
// down as, whatever the layout became meanwhile. Resolved again after a
// switch from US to German, `y` let go of Z, and Y stayed down for the
// computer and the next device.
#[test]
fn a_keysym_held_across_a_layout_change_is_let_go_of() {
    isolated("input_handler::touch_input_tests::remote_desktop_tests::a_keysym_held_across_a_layout_change_is_let_go_of", || {
        let mut rig = Rig::start();
        let _locker = rig.locker();
        let mut service = service(&mut rig);
        enter(&mut rig);
        rig.state.unlock();
        said(&mut service);
        rig.state.remote_ask(Ask::Input { events: vec![Input::Keysym { keysym: 'y'.into(), pressed: true }] });
        let keyboard = rig.state.seat.get_keyboard().unwrap();
        assert_eq!(keyboard.pressed_keys().len(), 1, "y down");

        rig.state.settings.keyboard.layout = "de".into();
        rig.state.apply_input_settings();
        rig.state.remote_ask(Ask::Leave);
        assert!(keyboard.pressed_keys().is_empty(), "the key y went down as let go of");
    });
}

// A shifted character pressed repeatedly (key repeat over RDP Unicode
// input or libei) must not leave Shift stuck down once released.
#[test]
fn a_repeated_shifted_keysym_releases_shift() {
    isolated("input_handler::touch_input_tests::remote_desktop_tests::a_repeated_shifted_keysym_releases_shift", || {
        let mut rig = Rig::start();
        let _locker = rig.locker();
        let mut service = service(&mut rig);
        enter(&mut rig);
        rig.state.unlock();
        said(&mut service);
        rig.state.remote_ask(Ask::Input {
            events: vec![Input::Keysym { keysym: 'A'.into(), pressed: true }, Input::Keysym { keysym: 'A'.into(), pressed: true }, Input::Keysym { keysym: 'A'.into(), pressed: false }],
        });
        let keyboard = rig.state.seat.get_keyboard().unwrap();
        assert!(keyboard.pressed_keys().is_empty(), "Shift stayed down after releasing repeated 'A'");
    });
}

/// A controller can press a second uppercase letter before releasing the
/// first. The person can press Shift while the controller is typing too.
#[test]
fn shifted_keysyms_hold_shift_until_the_last_release() {
    use olo_protocol::SyntheticEvent::Keysym;
    use smithay::backend::input::InputTime;
    isolated("input_handler::touch_input_tests::remote_desktop_tests::shifted_keysyms_hold_shift_until_the_last_release", || {
        let mut rig = Rig::start();
        let keyboard = rig.state.seat.get_keyboard().unwrap();
        let letter = |rig: &mut Rig, c: char, pressed| assert!(rig.state.synthetic_input(Keysym { keysym: c.into(), pressed }));
        for physical in [false, true] {
            letter(&mut rig, 'A', true);
            if physical {
                let _ = rig.state.physical_key(42, true, InputTime::now());
            } else {
                letter(&mut rig, 'B', true);
            }
            letter(&mut rig, 'A', false);
            assert!(keyboard.modifier_state().shift, "Shift went up with the first letter, physical Shift {physical}");
            if physical {
                let _ = rig.state.physical_key(42, false, InputTime::now());
            } else {
                letter(&mut rig, 'B', false);
            }
            assert!(!keyboard.modifier_state().shift && keyboard.pressed_keys().is_empty());
        }
        // The right Shift was down first. It can come up before the letter.
        let _ = rig.state.physical_key(54, true, InputTime::now());
        letter(&mut rig, 'A', true);
        assert_eq!(keyboard.pressed_keys().len(), 2);
        let _ = rig.state.physical_key(54, false, InputTime::now());
        assert!(keyboard.modifier_state().shift);
        letter(&mut rig, 'A', false);
        assert!(keyboard.pressed_keys().is_empty());
    });
}
