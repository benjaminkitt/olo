//! Keyboard capture through the same key dispatch as a keyboard's, with
//! real Wayland clients. The dialog is the test's end of its socket.
use std::io::{BufRead, BufReader, Write};

use olo_protocol::{
    Event, EventKind, Reply, Request, SyntheticEvent as Input,
    keyboard_capture::{Answer, Menu, Question, State},
    shortcuts::{self, Chord, CommandShortcut, KeyboardProfile, Keys, Platform, SHORTCUTS},
};

use super::{
    program_key_tests::gone,
    touch_input_tests::{KeyboardLayer, Window},
};
use crate::{
    desktop::started_by_tests,
    keyboard_capture::DIALOGS,
    osd::{Indicator, SHOWN_BY_TESTS},
    power::{PALETTE_LAYER, keys},
    test_panels::{Rig, isolated},
};

const ESC: u32 = 1;
const BACKSPACE: u32 = 14;
const RETURN: u32 = 28;
const CTRL: u32 = 29;
const A: u32 = 30;
const C: u32 = 46;
const SHIFT: u32 = 42;
const ALT: u32 = 56;
const SUPER: u32 = 125;
/// The keys Release keyboard capture comes with.
const RELEASE: [u32; 4] = [CTRL, ALT, SUPER, ESC];

/// The dialog, as olo-palette has it.
struct Dialog(BufReader<std::os::unix::net::UnixStream>);

impl Dialog {
    /// The one app_server started since this was last called, if any.
    fn started(rig: &mut Rig) -> Option<Self> {
        rig.step();
        let mut started = DIALOGS.with_borrow_mut(std::mem::take);
        assert!(started.len() < 2, "{} dialogs at once", started.len());
        started.pop().map(|s| Self(BufReader::new(s)))
    }

    fn question(&mut self) -> Question {
        let mut line = String::new();
        self.0.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn answer(mut self, rig: &mut Rig, answer: Answer) {
        writeln!(self.0.get_mut(), "{}", serde_json::to_string(&answer).unwrap()).unwrap();
        rig.until("the answer isn't taken", |rig| rig.state.keyboard_capture_apps().iter().all(|a| a.state != State::Asking));
    }

    /// Whether app_server let go of it, which closes it.
    fn closed(&mut self) -> bool {
        self.0.get_ref().set_nonblocking(true).unwrap();
        matches!(self.0.read_line(&mut String::new()), Ok(0))
    }
}

/// The person allows what the dialog asks.
pub(super) fn allow(rig: &mut Rig) {
    // (Not while the overview is still closing.)
    rig.until("no dialog", |_| DIALOGS.with_borrow(|d| !d.is_empty()));
    Dialog::started(rig).expect("a dialog").answer(rig, Answer::Allow);
}

fn focus(rig: &mut Rig, n: i32) -> u64 {
    let w = rig.state.all_windows().into_iter().find(|w| w.app_id() == format!("olo.test.touch-{n}")).unwrap();
    rig.state.focus_window(&w);
    rig.step();
    w.id()
}

fn states(rig: &mut Rig) -> Vec<State> {
    rig.state.keyboard_capture_apps().iter().map(|a| a.state).collect()
}

fn notices() -> Vec<Indicator> {
    SHOWN_BY_TESTS.with_borrow_mut(std::mem::take).into_iter().map(|(_, i)| i).collect()
}

fn key(rig: &mut Rig, key: u32, pressed: bool) {
    rig.state.synthetic_input(Input::Key { key, pressed });
}

/// `keys` pressed in turn and let go of, the last first, as a program sees
/// them.
fn strokes(keys: &[u32]) -> Vec<(u32, bool)> {
    keys.iter().map(|k| (*k, true)).chain(keys.iter().rev().map(|k| (*k, false))).collect()
}

/// The window menu's connection.
fn menu(rig: &mut Rig, request: Request) -> (std::rc::Rc<crate::ipc::Conn>, Option<Reply>) {
    let (conn, _peer) = crate::ipc::Conn::test_pair();
    conn.test_peer(Some(1), true);
    let reply = rig.state.handle_ipc(request, &conn);
    (conn, reply)
}

/// A window that captured the keyboard gets every shortcut of the desktop
/// as it is pressed, in every profile, and none of them does anything: a
/// shortcut added later must not be Olo's there by mistake. Olo Rescue and
/// Release never reach it, nor do the volume and brightness keys, and it
/// can't be left with a key down.
#[test]
fn every_key_but_olos_own_reaches_the_window_that_captured() {
    isolated("input_handler::keyboard_capture_tests::every_key_but_olos_own_reaches_the_window_that_captured", || {
        let mut rig = Rig::start();
        let mut window = Window::framed(&mut rig, 0);
        focus(&mut rig, 0);
        let _inhibitor = window.inhibit_shortcuts(&mut rig);
        allow(&mut rig);
        let command = CommandShortcut { name: "Mine".into(), command: "/bin/true".into(), keys: vec!["Shift+Cmd+F9".into()], ..Default::default() };
        assert_eq!(rig.replace_commands(vec![command]), Reply::Ok);
        rig.wait_for_commands();
        let (talk, _peer) = crate::ipc::Conn::test_pair();
        assert_eq!(rig.state.grab_keys(&talk, vec![("talk".into(), "Shift+Cmd+F10".into())]), Reply::KeysGrabbed { refused: vec![] });

        for platform in Platform::ALL {
            let mut settings = rig.state.settings.clone();
            settings.keyboard.profile = KeyboardProfile::builtin(platform);
            rig.state.set_settings(settings);
            window.take_strokes(&mut rig);
            let shortcuts = SHORTCUTS.iter().filter(|i| i.id != shortcuts::RELEASE).flat_map(|i| i.default_keys(platform));
            let others = ["Shift+Cmd+F9", "Shift+Cmd+F10", "Ctrl+Alt+Backspace", "Cmd+C", "Shift+A"].map(|k| k.parse::<Keys>().unwrap());
            for keys in shortcuts.chain(others) {
                for chord in std::iter::once(keys.first).chain(keys.seconds().map(|(then, _)| then)) {
                    let pressed = chord.physical();
                    rig.state.press_physical(&pressed);
                    assert_eq!(window.take_strokes(&mut rig), strokes(&pressed), "{platform:?}: {keys}");
                }
            }
            for opens in [keys::CONFIG, keys::FILE, keys::SEARCH, keys::SCALE] {
                rig.state.press_physical(&[opens]);
                assert_eq!(window.take_strokes(&mut rig), strokes(&[opens]));
            }
            for lone in [SUPER, CTRL, CTRL] {
                rig.state.press_physical(&[lone]);
                assert_eq!(window.take_strokes(&mut rig), strokes(&[lone]), "a tap");
            }
            assert_eq!((started_by_tests(), rig.state.overview.is_some(), rig.state.hints.active()), (vec![], false, false), "{platform:?}");

            let brightness = rig.state.power_status().brightness;
            rig.state.press_physical(&[keys::BRIGHTNESS_DOWN]);
            assert!(rig.state.power_status().brightness < brightness);
            rig.state.press_physical(&[keys::BRIGHTNESS_UP]);
            assert_eq!(window.take_strokes(&mut rig), []);
        }

        rig.state.press_physical(&[CTRL, SHIFT, SUPER, BACKSPACE]);
        assert!(rig.state.rescue.is_some(), "the Rescue keys work");
        assert!(!window.take_strokes(&mut rig).iter().any(|(k, _)| *k == BACKSPACE), "and the window doesn't see the last of them");
    });
}

/// Ctrl+Alt+Backspace ends the session and Ctrl+Alt+F5 switches to a text
/// console, and neither does with ⌘ held, by itself or as well. On a Mac
/// profile, where ⌘ is passed on as Ctrl, ⌥⌘⌫ ended the session at once
/// with work unsaved, and so did ⌃⌥⌘⌫ where no shortcut had it.
#[test]
fn an_emergency_exit_is_pressed_without_command() {
    isolated("input_handler::keyboard_capture_tests::an_emergency_exit_is_pressed_without_command", || {
        let mut rig = Rig::start();
        let mut window = Window::framed(&mut rig, 0);
        focus(&mut rig, 0);
        let exits = |rig: &mut Rig, platform, keys: &str| {
            let mut settings = rig.state.settings.clone();
            settings.keyboard.profile = KeyboardProfile::builtin(platform);
            settings.keyboard.profile.shortcuts.insert("swap-main".into(), vec![]);
            rig.state.set_settings(settings);
            let mut out = None;
            for (key, pressed) in strokes(&keys.parse::<Chord>().unwrap().physical()) {
                match rig.state.physical_key(key, pressed, super::InputTime::now()) {
                    super::KeyAction::None => {}
                    action => out = Some(action),
                }
            }
            out
        };
        for platform in [Platform::Mac, Platform::Windows] {
            for keys in ["Alt+Cmd+Backspace", "Ctrl+Alt+Cmd+Backspace", "Alt+Cmd+F5", "Ctrl+Alt+Cmd+F5"] {
                assert!(exits(&mut rig, platform, keys).is_none(), "{platform:?}: {keys}");
            }
            assert!(matches!(exits(&mut rig, platform, "Ctrl+Alt+F5"), Some(super::KeyAction::VtSwitch(5))), "{platform:?}");
        }
        assert!(matches!(exits(&mut rig, Platform::Windows, "Ctrl+Alt+Backspace"), Some(super::KeyAction::Quit)));

        // The same for a window that captured the keyboard, which gets the
        // keys that are no exit.
        let _inhibitor = window.inhibit_shortcuts(&mut rig);
        allow(&mut rig);
        window.take_strokes(&mut rig);
        assert!(exits(&mut rig, Platform::Mac, "Ctrl+Alt+Cmd+F5").is_none());
        assert_eq!(window.take_strokes(&mut rig), strokes(&"Ctrl+Alt+Cmd+F5".parse::<Chord>().unwrap().physical()));
        assert!(matches!(exits(&mut rig, Platform::Mac, "Ctrl+Alt+F5"), Some(super::KeyAction::VtSwitch(5))));
    });
}

/// Release gives the keyboard back at once, with every key up that the
/// window saw go down: Ctrl held down in a virtual machine turns each
/// letter typed there next into a command. The keyboard is Olo's until the
/// person has been at another window. What Olo itself puts over the window
/// doesn't count.
#[test]
fn release_lasts_until_the_person_comes_back_to_the_window() {
    isolated("input_handler::keyboard_capture_tests::release_lasts_until_the_person_comes_back_to_the_window", || {
        let mut rig = Rig::start();
        let mut guest = Window::framed(&mut rig, 0);
        let _other = Window::framed(&mut rig, 1);
        focus(&mut rig, 0);
        let _inhibitor = guest.inhibit_shortcuts(&mut rig);
        notices();
        allow(&mut rig);
        rig.until("it isn't captured", |rig| states(rig) == [State::Captured]);
        assert_eq!(notices(), [Indicator::KeyboardCaptured { keys: "⌃⌥⌘ Esc".into() }]);
        assert_eq!(guest.take_captured(&mut rig), [true]);

        guest.take_strokes(&mut rig);
        for k in [A, CTRL, ALT, SUPER, ESC] {
            key(&mut rig, k, true);
        }
        assert_eq!(guest.take_strokes(&mut rig), [(A, true), (CTRL, true), (ALT, true), (SUPER, true), (A, false), (CTRL, false), (ALT, false), (SUPER, false)]);
        assert_eq!((states(&mut rig), notices(), guest.take_captured(&mut rig)), (vec![State::Released], vec![Indicator::KeyboardReleased], vec![false]));
        for k in [ESC, SUPER, ALT, CTRL, A] {
            key(&mut rig, k, false);
        }
        assert_eq!(guest.take_strokes(&mut rig), [], "the window heard of keys it never saw go down");
        assert_eq!(started_by_tests(), Vec::<String>::new(), "letting go of Super was taken for a tap");

        // ⌘C is Ctrl+C there again, and ⌘Space the Palette's.
        rig.state.press_physical(&[SUPER, C]);
        assert_eq!(guest.take_strokes(&mut rig), [(97, true), (C, true), (C, false), (97, false)]);
        rig.state.press_physical(&[SUPER, 57]);
        assert_eq!(started_by_tests(), ["olo-palette --toggle"]);
        let palette = KeyboardLayer::open(&mut rig, PALETTE_LAYER);
        gone(&mut rig, palette, PALETTE_LAYER);
        focus(&mut rig, 0);
        rig.state.press_physical(&RELEASE);
        assert_eq!((states(&mut rig), notices()), (vec![State::Released], vec![]), "with nothing captured, Release does nothing");

        focus(&mut rig, 1);
        focus(&mut rig, 0);
        assert_eq!((states(&mut rig), notices()), (vec![State::Captured], vec![Indicator::KeyboardCaptured { keys: "⌃⌥⌘ Esc".into() }]));

        // Its own menu isn't another place, and tells nobody anything.
        let open = guest.open_menu(&mut rig);
        rig.step();
        guest.close_menu(&mut rig, open);
        rig.step();
        assert_eq!((states(&mut rig), notices()), (vec![State::Captured], vec![]));
        // The Palette is: told again.
        let palette = KeyboardLayer::open(&mut rig, PALETTE_LAYER);
        rig.state.press_physical(&[A]);
        rig.step();
        assert_eq!(states(&mut rig), [State::Paused]);
        gone(&mut rig, palette, PALETTE_LAYER);
        focus(&mut rig, 0);
        assert_eq!((states(&mut rig), notices().len()), (vec![State::Captured], 1));
    });
}

/// With a Hyper key, the notice says the keys that release the keyboard as
/// they are pressed, and they release it. The window hears the modifiers
/// the Hyper key stands for, and nothing of the key itself: left with one
/// down, or with Caps Lock on, a virtual machine takes what is typed there
/// next for something else.
#[test]
fn the_hyper_key_releases_the_keyboard() {
    isolated("input_handler::keyboard_capture_tests::the_hyper_key_releases_the_keyboard", || {
        const CAPS: u32 = 58;
        let mut rig = Rig::start();
        let mut settings = rig.state.settings.clone();
        settings.keyboard.profile.hyper = shortcuts::Hyper { key: shortcuts::HyperKey::CapsLock, ..Default::default() };
        rig.state.set_settings(settings);
        let mut guest = Window::framed(&mut rig, 0);
        focus(&mut rig, 0);
        let _inhibitor = guest.inhibit_shortcuts(&mut rig);
        notices();
        allow(&mut rig);
        rig.until("it isn't captured", |rig| states(rig) == [State::Captured]);
        assert_eq!(notices(), [Indicator::KeyboardCaptured { keys: "✦ Esc".into() }]);
        guest.take_strokes(&mut rig);

        rig.state.press_physical(&[CAPS]);
        assert_eq!(guest.take_strokes(&mut rig), [], "the Hyper key alone");
        rig.state.press_physical(&[CAPS, A]);
        assert_eq!(guest.take_strokes(&mut rig), [(CTRL, true), (ALT, true), (SUPER, true), (A, true), (A, false), (SUPER, false), (ALT, false), (CTRL, false)]);
        rig.state.press_physical(&[CAPS, ESC]);
        assert_eq!(states(&mut rig), [State::Released]);
        let mut down = std::collections::BTreeSet::new();
        for (key, pressed) in guest.take_strokes(&mut rig) {
            assert!(![CAPS, ESC].contains(&key));
            if pressed {
                down.insert(key);
            } else {
                down.remove(&key);
            }
        }
        assert!(down.is_empty(), "left down: {down:?}");
    });
}

/// SDL gives up its request as its window loses the keyboard and makes
/// another as it has it back, and the dialog takes the keyboard. The
/// person is asked once all the same, and what they said holds.
#[test]
fn a_request_made_again_at_each_focus_asks_once() {
    isolated("input_handler::keyboard_capture_tests::a_request_made_again_at_each_focus_asks_once", || {
        for (answer, after) in [(Answer::Allow, State::Captured), (Answer::Refuse, State::Refused)] {
            let mut rig = Rig::start();
            let mut game = Window::framed(&mut rig, 0);
            let _dialog = Window::framed(&mut rig, 1);
            // Asked for behind another window: the question waits.
            focus(&mut rig, 1);
            let mut inhibitor = game.inhibit_shortcuts(&mut rig);
            assert!(Dialog::started(&mut rig).is_none(), "asked about a window that hasn't the keyboard");
            focus(&mut rig, 0);
            let mut dialog = Dialog::started(&mut rig).expect("a dialog");
            let question = dialog.question();
            assert_eq!((question.window.as_str(), question.release.as_str(), question.rescue.as_str()), ("Amber", "⌃⌥⌘ Esc", "⌃⇧⌘⌫"));
            for _ in 0..3 {
                focus(&mut rig, 1);
                inhibitor.destroy();
                game.take_keys(&mut rig);
                focus(&mut rig, 0);
                inhibitor = game.inhibit_shortcuts(&mut rig);
                assert!(Dialog::started(&mut rig).is_none(), "asked again");
            }
            assert_eq!(states(&mut rig), [State::Asking]);
            dialog.answer(&mut rig, answer);
            for _ in 0..3 {
                rig.until("the answer didn't hold", |rig| states(rig) == [after]);
                focus(&mut rig, 1);
                inhibitor.destroy();
                game.take_keys(&mut rig);
                focus(&mut rig, 0);
                inhibitor = game.inhibit_shortcuts(&mut rig);
                assert!(Dialog::started(&mut rig).is_none(), "asked again after the answer");
            }
            assert_eq!(game.take_captured(&mut rig).last().copied().unwrap_or_default(), answer == Answer::Allow);
        }
    });
}

/// The dialog goes with the window it asks about, says new keys as they
/// change, and refuses when it ends with no answer (it crashed). Until the
/// person answers, every shortcut works as ever.
#[test]
fn the_dialog_follows_its_window_and_the_keys() {
    isolated("input_handler::keyboard_capture_tests::the_dialog_follows_its_window_and_the_keys", || {
        let mut rig = Rig::start();
        let mut first = Window::framed(&mut rig, 0);
        let mut second = Window::framed(&mut rig, 1);
        focus(&mut rig, 0);
        let _one = first.inhibit_shortcuts(&mut rig);
        let mut dialog = Dialog::started(&mut rig).expect("a dialog");
        assert_eq!(dialog.question().release, "⌃⌥⌘ Esc");
        let mut settings = rig.state.settings.clone();
        settings.keyboard.profile = KeyboardProfile::builtin(Platform::Windows);
        rig.state.set_settings(settings);
        let question = dialog.question();
        assert_eq!((question.release.as_str(), question.rescue.as_str()), ("Win+Ctrl+Alt+Esc", "Win+Ctrl+Shift+Del"));
        assert!(!dialog.closed());
        first.accept_close(&mut rig);
        rig.until("the dialog outlived its window", |_| dialog.closed());

        focus(&mut rig, 1);
        let _two = second.inhibit_shortcuts(&mut rig);
        let dialog = Dialog::started(&mut rig).expect("asked anew: it had no answer");
        assert_eq!(states(&mut rig), [State::Asking]);
        rig.state.press_physical(&[keys::FILE]);
        assert_eq!(started_by_tests(), ["olo-tracker"]);
        drop(dialog);
        rig.until("no answer was taken for a yes", |rig| states(rig) == [State::Refused]);
    });
}

/// A program's dialog is about the window it opened over, whatever other
/// window of the program comes in front before the person answers. It
/// outlived its own window when another had been in front since, and went
/// with that other one.
#[test]
fn a_dialog_is_about_the_window_it_opened_over() {
    isolated("input_handler::keyboard_capture_tests::a_dialog_is_about_the_window_it_opened_over", || {
        let mut rig = Rig::start();
        let mut asks = Window::framed(&mut rig, 0);
        let mut passing = Window::framed(&mut rig, 1);
        let mut last = Window::framed(&mut rig, 3);
        focus(&mut rig, 0);
        let _one = asks.inhibit_shortcuts(&mut rig);
        let mut dialog = Dialog::started(&mut rig).expect("a dialog");
        assert_eq!(dialog.question().window, "Amber");

        focus(&mut rig, 1);
        let _two = passing.inhibit_shortcuts(&mut rig);
        assert!(Dialog::started(&mut rig).is_none(), "two questions at once");
        let mut settings = rig.state.settings.clone();
        settings.keyboard.profile = KeyboardProfile::builtin(Platform::Windows);
        rig.state.set_settings(settings);
        assert_eq!(dialog.question().window, "Amber", "the question is over Amber still");
        assert_eq!(rig.state.keyboard_capture_apps()[0].window_title, "Amber");
        passing.accept_close(&mut rig);
        rig.step();
        assert!(!dialog.closed(), "it went with a window it wasn't about");

        focus(&mut rig, 3);
        let _three = last.inhibit_shortcuts(&mut rig);
        assert!(Dialog::started(&mut rig).is_none());
        asks.accept_close(&mut rig);
        rig.until("the dialog outlived its window", |_| dialog.closed());
        let title = rig.state.focused_window().unwrap().title();
        let mut again = Dialog::started(&mut rig).expect("the program is asked about again");
        assert_eq!(again.question().window, title);

        // Yes is for the program, so the window in front has the keyboard.
        let mut front = Window::framed(&mut rig, 4);
        focus(&mut rig, 4);
        let _four = front.inhibit_shortcuts(&mut rig);
        again.answer(&mut rig, Answer::Allow);
        rig.until("it isn't captured", |rig| states(rig) == [State::Captured]);
        assert_eq!((last.take_captured(&mut rig), front.take_captured(&mut rig)), (vec![], vec![true]));
    });
}

/// A program is told of each window by itself: that its keys are all its
/// own as it captures the keyboard, and no longer when Olo reads them with
/// the keyboard still in it, or for good. A window that has never had the
/// keyboard was told so along with the one that had. One that only loses
/// the keyboard is told nothing more: a viewer would take it for the
/// person's no.
#[test]
fn a_window_is_told_only_of_its_own_keys() {
    isolated("input_handler::keyboard_capture_tests::a_window_is_told_only_of_its_own_keys", || {
        let mut rig = Rig::start();
        let mut guest = Window::framed(&mut rig, 0);
        let mut second = Window::framed(&mut rig, 1);
        focus(&mut rig, 0);
        let _one = guest.inhibit_shortcuts(&mut rig);
        allow(&mut rig);
        rig.until("it isn't captured", |rig| states(rig) == [State::Captured]);
        let _two = second.inhibit_shortcuts(&mut rig);
        assert_eq!((guest.take_captured(&mut rig), second.take_captured(&mut rig)), (vec![true], vec![]), "the second is behind the first");

        focus(&mut rig, 1);
        assert_eq!((guest.take_captured(&mut rig), second.take_captured(&mut rig)), (vec![], vec![true]));
        focus(&mut rig, 0);
        assert_eq!((guest.take_captured(&mut rig), states(&mut rig)), (vec![], vec![State::Captured]), "it was never told otherwise");

        rig.state.toggle_overview();
        rig.step();
        assert_eq!((states(&mut rig), guest.take_captured(&mut rig)), (vec![State::Paused], vec![false]), "the overview reads the keys, and the keyboard is in the window still");
        rig.state.toggle_overview();
        rig.until("it isn't captured after the overview", |rig| states(rig) == [State::Captured]);
        assert_eq!(guest.take_captured(&mut rig), [true]);

        rig.state.press_physical(&RELEASE);
        assert_eq!((guest.take_captured(&mut rig), second.take_captured(&mut rig)), (vec![false], vec![false]));
    });
}

/// Olo Rescue and other programs that follow who has the keyboard hear
/// that the last program with it has quit, though its window wasn't in
/// front then. Rescue went on saying that it captures the keyboard.
#[test]
fn the_last_program_s_end_is_told() {
    isolated("input_handler::keyboard_capture_tests::the_last_program_s_end_is_told", || {
        let mut rig = Rig::start();
        let mut process = std::process::Command::new("/bin/cat").stdin(std::process::Stdio::piped()).spawn().unwrap();
        let mut guest = Window::framed_by(&mut rig, 0, process.id());
        let _other = Window::framed(&mut rig, 1);
        focus(&mut rig, 0);
        let _inhibitor = guest.inhibit_shortcuts(&mut rig);
        allow(&mut rig);
        focus(&mut rig, 1);
        assert_eq!(states(&mut rig), [State::Paused]);
        let mut events = rig.request_ok(Request::SubscribeTo { events: vec![EventKind::KeyboardCapture] });
        drop(process.stdin.take());
        let mut line = String::new();
        rig.until("its end was told to nobody", |_| {
            // (A read with nothing there keeps what it had of a line.)
            let _ = events.read_line(&mut line);
            let told = line.ends_with('\n').then(|| std::mem::take(&mut line));
            told.is_some_and(|told| matches!(serde_json::from_str(&told).unwrap(), Reply::Event { event: Event::KeyboardCapture { apps } } if apps.is_empty()))
        });
        process.wait().unwrap();
    });
}

#[test]
fn each_keyboard_capture_subscriber_gets_the_current_list_once() {
    isolated("input_handler::keyboard_capture_tests::each_keyboard_capture_subscriber_gets_the_current_list_once", || {
        let mut rig = Rig::start();
        let mut guest = Window::framed(&mut rig, 0);
        focus(&mut rig, 0);
        let _inhibitor = guest.inhibit_shortcuts(&mut rig);
        allow(&mut rig);
        let subscribe = |rig: &mut Rig| rig.request_ok(Request::SubscribeTo { events: vec![EventKind::KeyboardCapture] });
        let title = |events: &mut BufReader<std::os::unix::net::UnixStream>| {
            let mut line = String::new();
            events.read_line(&mut line).unwrap();
            let Reply::Event { event: Event::KeyboardCapture { apps } } = serde_json::from_str(&line).unwrap() else { panic!("expected keyboard capture") };
            apps[0].window_title.clone()
        };
        let mut first = subscribe(&mut rig);
        assert_eq!(title(&mut first), "Amber");
        rig.state.keyboard_capture_tell();
        assert_eq!(first.fill_buf().unwrap_err().kind(), std::io::ErrorKind::WouldBlock, "the first list came twice");

        // Another listener arrives between title changes, before the
        // next tick. Both must hear the title that follows.
        guest.title(&mut rig, "Violet");
        let mut second = subscribe(&mut rig);
        assert_eq!(title(&mut second), "Violet");
        assert_eq!(title(&mut first), "Violet");
        guest.title(&mut rig, "Amber");
        rig.state.keyboard_capture_tell();
        assert_eq!(title(&mut second), "Amber");
        assert_eq!(title(&mut first), "Amber");
    });
}

/// Rescue called a program by its app id for as long as it was up, and sent
/// the person to the menu of a tab that the window had given up. Neither
/// comes with an answer, a key or another window in front.
#[test]
fn a_late_name_and_a_tab_that_goes_are_told() {
    isolated("input_handler::keyboard_capture_tests::a_late_name_and_a_tab_that_goes_are_told", || {
        let entries = std::path::Path::new(&std::env::var_os("XDG_DATA_HOME").unwrap()).join("applications");
        std::fs::create_dir_all(&entries).unwrap();
        std::fs::write(entries.join("olo.test.touch-0.desktop"), "[Desktop Entry]\nType=Application\nName=Virtual Machines\nExec=true\n").unwrap();
        let mut rig = Rig::start();
        let mut events = rig.request_ok(Request::SubscribeTo { events: vec![EventKind::KeyboardCapture] });
        let mut line = String::new();
        let mut told = |rig: &mut Rig, never: &str, name: &str, has_tab: bool| {
            rig.until(never, |rig| {
                rig.state.tick();
                // (A read with nothing there keeps what it had of a line.)
                let _ = events.read_line(&mut line);
                if !line.ends_with('\n') {
                    return false;
                }
                let told = serde_json::from_str(&std::mem::take(&mut line)).unwrap();
                matches!(told, Reply::Event { event: Event::KeyboardCapture { apps } } if apps.iter().any(|a| (&*a.name, a.has_tab) == (name, has_tab)))
            });
        };
        let mut guest = Window::framed(&mut rig, 0);
        focus(&mut rig, 0);
        let _inhibitor = guest.inhibit_shortcuts(&mut rig);
        told(&mut rig, "the name in its desktop entry was told to nobody", "Virtual Machines", true);
        guest.drop_decoration(&mut rig);
        told(&mut rig, "nobody was told that it has no tab now", "Virtual Machines", false);
    });
}

/// Nobody gets keys that are typed to something else: over the lock
/// screen, in the Palette or in another program's window. The pointer is
/// over the window that captured all along, and it was the pointer that
/// decided whose keys they were before.
#[test]
fn only_the_window_in_front_captures() {
    isolated("input_handler::keyboard_capture_tests::only_the_window_in_front_captures", || {
        let mut rig = Rig::start();
        let mut guest = Window::framed(&mut rig, 0);
        let mut other_process = std::process::Command::new("/bin/cat").stdin(std::process::Stdio::piped()).spawn().unwrap();
        let mut other = Window::framed_by(&mut rig, 1, other_process.id());
        focus(&mut rig, 0);
        let _inhibitor = guest.inhibit_shortcuts(&mut rig);
        allow(&mut rig);
        rig.state.synthetic_input(Input::Move { x: 320.0, y: 240.0 });
        focus(&mut rig, 1);
        assert_eq!(states(&mut rig), [State::Paused]);
        other.take_strokes(&mut rig);
        guest.take_strokes(&mut rig);
        rig.state.press_physical(&[SUPER, C]);
        rig.state.press_physical(&[keys::FILE]);
        assert_eq!((other.take_strokes(&mut rig), started_by_tests()), (vec![(97, true), (C, true), (C, false), (97, false)], vec!["olo-tracker".to_owned()]));

        // Another program asks for itself, and its end forgets it.
        let _its_own = other.inhibit_shortcuts(&mut rig);
        assert_eq!(Dialog::started(&mut rig).expect("its own dialog").question().window, "Blue");
        assert_eq!(states(&mut rig), [State::Paused, State::Asking]);
        drop(other_process.stdin.take());
        rig.until("a program that ended is still listed", |rig| states(rig).len() == 1);
        other_process.wait().unwrap();

        focus(&mut rig, 0);
        assert_eq!(states(&mut rig), [State::Captured]);
        let _locker = rig.locker();
        rig.state.lock_screen();
        guest.take_strokes(&mut rig);
        rig.state.press_physical(&[A]);
        assert_eq!((guest.take_strokes(&mut rig), states(&mut rig)), (vec![], vec![State::Paused]), "a password typed at the lock screen went to the window");
    });
}

/// Ending capture (Olo Rescue's button) keeps the keyboard Olo's for as
/// long as the program runs, whatever window is in front next. Keyboard
/// Capture in the tab menu turns it on again without a question, and only
/// the window menu can choose it, once for each time it was offered.
#[test]
fn ended_for_good_until_the_tab_menu_allows_it() {
    isolated("input_handler::keyboard_capture_tests::ended_for_good_until_the_tab_menu_allows_it", || {
        let mut rig = Rig::start();
        let mut guest = Window::framed(&mut rig, 0);
        let mut other = Window::framed(&mut rig, 1);
        let id = focus(&mut rig, 0);
        let offer = |rig: &mut Rig| match menu(rig, Request::KeyboardCaptureMenu { id }) {
            (conn, Some(Reply::KeyboardCaptureMenu { menu })) => (conn, menu),
            (_, reply) => panic!("{reply:?}"),
        };
        assert_eq!(offer(&mut rig).1, None, "a program that never asked has no such item");
        let _inhibitor = guest.inhibit_shortcuts(&mut rig);
        allow(&mut rig);
        rig.until("it isn't captured", |rig| states(rig) == [State::Captured]);

        rig.state.press_physical(&[CTRL, SHIFT, SUPER, BACKSPACE]);
        rig.until("it is captured in Olo Rescue", |rig| states(rig) == [State::Paused]);
        assert!(matches!(rig.ask(&Request::ReleaseKeyboardCapture).0, Reply::KeyboardCapture { apps } if (apps[0].state, apps[0].has_tab) == (State::Refused, true)));
        rig.state.leave_rescue();
        focus(&mut rig, 1);
        focus(&mut rig, 0);
        assert_eq!((states(&mut rig), guest.take_captured(&mut rig)), (vec![State::Refused], vec![true, false]));
        assert!(Dialog::started(&mut rig).is_none());

        // (The test's own connection isn't the window menu's.)
        assert!(matches!(rig.ask(&Request::KeyboardCaptureMenu { id }).0, Reply::Error { .. }));
        let (stale, menu) = offer(&mut rig);
        assert_eq!(menu, Some(Menu { allowed: false }));
        let (conn, _) = offer(&mut rig);
        assert_eq!(rig.state.handle_ipc(Request::ChooseKeyboardCapture, &conn), Some(Reply::Ok));
        rig.until("the menu's yes isn't taken", |rig| states(rig) == [State::Captured]);
        for conn in [conn, stale] {
            assert!(matches!(rig.state.handle_ipc(Request::ChooseKeyboardCapture, &conn), Some(Reply::Error { .. })));
        }
        rig.step();
        assert_eq!(states(&mut rig), [State::Captured], "an old menu's choice was taken");
        assert_eq!(offer(&mut rig).1, Some(Menu { allowed: true }));

        // Rescue sends nobody to the menu of a tab that isn't there.
        other.drop_decoration(&mut rig);
        assert!(rig.state.keyboard_capture_apps()[0].has_tab, "one of its windows has a tab still");
        guest.drop_decoration(&mut rig);
        assert!(!rig.state.keyboard_capture_apps()[0].has_tab, "it draws its own title bars");
    });
}

/// Olo Rescue's keys pressed while Preferences waits for a shortcut's open
/// Rescue, and Preferences stops waiting. The first key typed in Rescue
/// became the shortcut.
#[test]
fn rescue_ends_the_recording_of_a_shortcut() {
    isolated("input_handler::keyboard_capture_tests::rescue_ends_the_recording_of_a_shortcut", || {
        let mut rig = Rig::start();
        rig.state.record_shortcut(true);
        rig.state.press_physical(&[CTRL, SHIFT, SUPER, BACKSPACE]);
        assert!(rig.state.rescue.is_some() && !rig.state.keymap.recording());
    });
}

/// The screen locks while Preferences waits for a shortcut's keys, and
/// Preferences stops waiting. The first letter of the password became the
/// shortcut, told to every program that follows them.
#[test]
fn a_locked_screen_records_no_shortcut() {
    isolated("input_handler::keyboard_capture_tests::a_locked_screen_records_no_shortcut", || {
        let mut rig = Rig::start();
        rig.state.record_shortcut(true);
        let _locker = rig.locker();
        rig.state.lock_screen();
        assert!(!rig.state.keymap.recording());
        rig.state.record_shortcut(true);
        assert!(!rig.state.keymap.recording(), "asked for over the lock screen");
    });
}

/// The answers go to the next version of the window server with the
/// programs they are about, and to no other: a process with the same
/// number that started later is asked, and so is another program that the
/// same process runs by then.
#[test]
fn the_answer_outlives_a_reload_in_place() {
    isolated("input_handler::keyboard_capture_tests::the_answer_outlives_a_reload_in_place", || {
        let kept = {
            let mut rig = Rig::start();
            let mut guest = Window::framed(&mut rig, 0);
            focus(&mut rig, 0);
            let _inhibitor = guest.inhibit_shortcuts(&mut rig);
            allow(&mut rig);
            serde_json::to_value(rig.state.keyboard_capture_kept()).unwrap()
        };
        for (n, change, asked) in [(0, None, false), (0, Some("started"), true), (1, None, true)] {
            let mut kept = kept.clone();
            if let Some(field) = change {
                kept[0][field] = 1.into();
            }
            let mut rig = Rig::start();
            rig.state.restore_keyboard_capture(serde_json::from_value(kept).unwrap());
            let mut window = Window::framed(&mut rig, n);
            focus(&mut rig, n);
            let _inhibitor = window.inhibit_shortcuts(&mut rig);
            let told = if asked { vec![] } else { vec![true] };
            assert_eq!((Dialog::started(&mut rig).is_some(), window.take_captured(&mut rig)), (asked, told), "window {n}, {change:?}");
        }
    });
}

/// Super and a drag move a window from anywhere inside it, but not one
/// that captured the keyboard: there they are its own.
#[test]
fn a_drag_with_super_is_the_window_s_that_captured() {
    isolated("input_handler::keyboard_capture_tests::a_drag_with_super_is_the_window_s_that_captured", || {
        let mut rig = Rig::start();
        let mut settings = rig.state.settings.clone();
        settings.keyboard.drag_windows = Some(olo_protocol::DragKey::Super);
        rig.state.set_settings(settings);
        let mut guest = Window::framed(&mut rig, 0);
        let _other = Window::framed(&mut rig, 1);
        focus(&mut rig, 0);
        let _inhibitor = guest.inhibit_shortcuts(&mut rig);
        let mut press = |rig: &mut Rig, x: f64| {
            rig.state.synthetic_input(Input::Move { x, y: 240.0 });
            guest.take_buttons(rig);
            key(rig, SUPER, true);
            rig.state.synthetic_input(Input::Button { button: 0x110, pressed: true });
            let seen = guest.take_buttons(rig).len();
            rig.state.synthetic_input(Input::Button { button: 0x110, pressed: false });
            key(rig, SUPER, false);
            (seen, rig.state.pointer.is_grabbed())
        };
        assert_eq!(press(&mut rig, 320.0).0, 0, "Olo drags the window until the keyboard is captured");
        focus(&mut rig, 0);
        allow(&mut rig);
        rig.until("it isn't captured", |rig| states(rig) == [State::Captured]);
        assert_eq!(press(&mut rig, 320.0).0, 1, "the press belongs to the window");
    });
}

/// Return is what someone may be typing as the dialog comes up. (The
/// dialog's own test has the keys that answer it.) Nothing typed goes to
/// the program's question, and the chord that would release it does
/// nothing yet.
#[test]
fn nothing_typed_while_asking_allows_it() {
    isolated("input_handler::keyboard_capture_tests::nothing_typed_while_asking_allows_it", || {
        let mut rig = Rig::start();
        let mut guest = Window::framed(&mut rig, 0);
        focus(&mut rig, 0);
        let _inhibitor = guest.inhibit_shortcuts(&mut rig);
        let _dialog = Dialog::started(&mut rig).expect("a dialog");
        guest.take_strokes(&mut rig);
        rig.state.press_physical(&[RETURN]);
        rig.state.press_physical(&RELEASE);
        assert_eq!(guest.take_strokes(&mut rig).iter().filter(|(k, _)| *k == RETURN).count(), 2);
        assert_eq!((states(&mut rig), notices()), (vec![State::Asking], vec![]));
        let taken: Chord = "Ctrl+Alt+Cmd+Escape".parse().unwrap();
        let (conn, _peer) = crate::ipc::Conn::test_pair();
        assert_eq!(rig.state.grab_keys(&conn, vec![("mine".into(), taken.to_string())]), Reply::KeysGrabbed { refused: vec!["mine".into()] }, "a program took Release's keys");
    });
}
