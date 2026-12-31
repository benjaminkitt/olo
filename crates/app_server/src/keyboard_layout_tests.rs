//! Keyboards that aren't US ones: whose layout the desktop starts with,
//! and which keys it sends programs for a shortcut of another profile's.
use std::{
    ffi::OsStr,
    io::Read as _,
    os::{
        fd::OwnedFd,
        unix::{
            fs::{FileExt, OpenOptionsExt},
            net::UnixStream,
        },
    },
    path::{Path, PathBuf},
    sync::{atomic::Ordering, mpsc},
};

use olo_protocol::{ComputerLayout, KeyboardLayouts, KeyboardSettings, Reply, Request, Settings, letters::Letters, shortcuts::CommandShortcut};
use smithay::{
    input::keyboard::{XkbConfig, xkb},
    reexports::reis::{PendingRequestResult, ei},
};

use super::touch_input_tests::Window;
use crate::{
    computer_layout::TAKEN_IN,
    desktop::{commands_path, config_path, load_commands},
    test_panels::{HANG_GUARD, Rig, hold_settings_read, isolated, isolated_with_env, settled, test_dir},
};

const COMMAND: u32 = 125;
const CAPS_LOCK: u32 = 58;
const BACKSPACE: u32 = 14;
const T: u32 = 20;
const Y: u32 = 21;
const F: u32 = 33;
const H: u32 = 35;
const J: u32 = 36;
const Z: u32 = 44;
const BRACKET_LEFT: u32 = 26;
const C: u32 = 46;
/// The key right of 0.
const MINUS: u32 = 12;

/// The keypad's -.
const KEYPAD_MINUS: u32 = 74;

/// Mac's ⌘ shortcuts in Chrome, on each layout by the letter its keys
/// type: ⌘F finds, ⌘Y is History (Chrome's Ctrl+H). By their places ⌘Z
/// opened History on a German keyboard, and nothing was undone.
#[test]
fn a_programs_shortcuts_go_by_the_letter_the_key_types() {
    isolated("input_handler::keyboard_layout_tests::a_programs_shortcuts_go_by_the_letter_the_key_types", || {
        let mut rig = Rig::start();
        let mut app = Window::framed(&mut rig, 0);
        let window = rig.state.all_windows().pop().unwrap();
        rig.state.focus_window(&window);
        let mut sends = |layout: &str, variant: &str, terminal: bool, key: u32| {
            app.app_id(&mut rig, if terminal { "olo.test.terminal" } else { "google-chrome" });
            let k = &mut rig.state.settings.keyboard;
            (k.layout, k.variant, k.terminal_apps) = (layout.into(), variant.into(), vec!["olo.test.terminal".into()]);
            rig.state.apply_input_settings();
            app.take_keys(&mut rig);
            rig.state.press_physical(&[COMMAND, key]);
            let mut seen = app.take_keys(&mut rig);
            seen.retain(|k| !olo_protocol::shortcuts::MODIFIER_KEYS.contains(k));
            seen
        };
        for (layout, variant, pressed, sent, what) in [
            ("us", "", F, F, "Find"),
            ("us", "", Y, H, "History"),
            ("us", "dvorak", Y, Y, "Find, on the key that types F"),
            ("us", "dvorak", T, J, "History, by the keys that type Y and H"),
            ("de", "", Y, Y, "Undo, not History"),
            ("de", "", Z, H, "History"),
            ("se", "", MINUS, MINUS, "Zoom In: + is there, not -"),
            ("fr", "", MINUS, KEYPAD_MINUS, "Zoom Out, which Chrome doesn't take from the key that types )"),
            ("ru", "", F, F, "Find, by the US places"),
            ("ru", "", Y, H, "History, by the US places"),
        ] {
            assert_eq!(sends(layout, variant, false, pressed), [sent, sent], "{layout} {variant}: {what}");
        }
        // ⌘⌫ deletes the line in a shell: Ctrl+U, which is on US F.
        assert_eq!(sends("us", "dvorak", true, BACKSPACE), [F, F]);
    });
}

fn xkb_keymap(layout: &str, variant: &str) -> xkb::Keymap {
    let XkbConfig { rules, model, options, .. } = XkbConfig::default();
    xkb::Keymap::new_from_names(&xkb::Context::new(xkb::CONTEXT_NO_FLAGS), rules, model, layout, variant, options, xkb::KEYMAP_COMPILE_NO_FLAGS).unwrap()
}

/// What the seat's keyboard types now.
fn typed(rig: &mut Rig) -> Vec<Letters> {
    rig.state.seat.get_keyboard().unwrap().with_xkb_state(&mut rig.state, |context| {
        let xkb = context.xkb().lock().unwrap();
        // SAFETY: read only, and not kept.
        crate::letters::layouts(unsafe { xkb.keymap() })
    })
}

/// A keyboard on the screen types by the keymap it brings, and the person's
/// own by the layout they chose, with its shortcuts and its Caps Lock. One
/// key typed on the screen's left the person on that one's keymap.
#[test]
fn a_virtual_keyboards_keymap_is_for_its_own_keys() {
    isolated("input_handler::keyboard_layout_tests::a_virtual_keyboards_keymap_is_for_its_own_keys", || {
        let [german, french, british] = ["de", "fr", "gb"].map(|layout| xkb_keymap(layout, ""));
        let [on_german, on_french, on_british] = [&german, &french, &british].map(crate::letters::layouts);
        let mut rig = Rig::start();
        let mut app = Window::framed(&mut rig, 0);
        app.app_id(&mut rig, "google-chrome");
        let window = rig.state.all_windows().pop().unwrap();
        rig.state.focus_window(&window);
        let mut settings = rig.state.told_settings();
        settings.keyboard.layout = "de".into();
        settings.keyboard.profile.caps_lock_control = false;
        rig.state.set_settings(settings);
        rig.state.press_physical(&[CAPS_LOCK]);
        app.take_keys(&mut rig);
        let caps_lock = |rig: &Rig| rig.state.seat.get_keyboard().unwrap().modifier_state().caps_lock;
        assert!(typed(&mut rig) == on_german && caps_lock(&rig));

        let screens = app.virtual_keyboard(&mut rig, &french.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1));
        let types = |rig: &mut Rig, app: &mut Window| {
            screens.key(0, Y, 1);
            screens.key(0, Y, 0);
            assert_eq!(app.take_keys(rig), [Y, Y]);
            assert!(typed(rig) == on_french, "the screen's keyboard isn't French");
        };
        // (A setting that changes meanwhile is the person's keyboard's.)
        for change in [None, Some(("repeat_rate_hz", 50.into()))] {
            types(&mut rig, &mut app);
            if let Some(change) = change {
                let settings = sent(&rig.state.told_settings(), &[change]);
                rig.state.set_settings(settings);
                types(&mut rig, &mut app);
            }
            // Undo, on the key that types Z. (Its place types Y on a French
            // keyboard, and ⌘Y is History.)
            rig.state.press_physical(&[COMMAND, Y]);
            let mut undo = app.take_keys(&mut rig);
            undo.retain(|k| !olo_protocol::shortcuts::MODIFIER_KEYS.contains(k));
            assert_eq!(undo, [Y, Y]);
            assert!(typed(&mut rig) == on_german && caps_lock(&rig), "the person types as the screen's keyboard does");
        }
        types(&mut rig, &mut app);
        let settings = sent(&rig.state.told_settings(), &[("layout", "gb".into())]);
        rig.state.set_settings(settings);
        types(&mut rig, &mut app);
        // It goes away with its keymap in use.
        screens.destroy();
        app.take_keys(&mut rig);
        assert!(typed(&mut rig) == on_british, "after the screen's keyboard");
    });
}

/// The person's own keymap comes back after a keyboard on the screen has
/// typed: when the file it was made from is gone, and when that keyboard has
/// brought another keymap, or none, and goes without a key typed on it. The
/// person was left typing as the screen's keyboard did.
#[test]
fn the_persons_keymap_comes_back_whatever_became_of_either() {
    isolated("input_handler::keyboard_layout_tests::the_persons_keymap_comes_back_whatever_became_of_either", || {
        let symbols = PathBuf::from(std::env::var_os("XDG_CONFIG_HOME").unwrap()).join("xkb/symbols");
        std::fs::create_dir_all(&symbols).unwrap();
        std::fs::write(symbols.join("mine"), "xkb_symbols \"basic\" { include \"de(basic)\" };\n").unwrap();
        let [french, british] = ["fr", "gb"].map(|layout| xkb_keymap(layout, "").get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1));
        let [on_german, on_french] = ["de", "fr"].map(|layout| crate::letters::layouts(&xkb_keymap(layout, "")));
        let mut rig = Rig::start();
        let mut app = Window::framed(&mut rig, 0);
        let window = rig.state.all_windows().pop().unwrap();
        rig.state.focus_window(&window);
        let settings = sent(&rig.state.told_settings(), &[("layout", "mine".into())]);
        rig.state.set_settings(settings);
        assert!(typed(&mut rig) == on_german);
        std::fs::remove_file(symbols.join("mine")).unwrap();
        for since in [None, Some(None), Some(Some(british.as_str()))] {
            let screens = app.virtual_keyboard(&mut rig, &french);
            screens.key(0, Y, 1);
            screens.key(0, Y, 0);
            app.take_keys(&mut rig);
            assert!(typed(&mut rig) == on_french);
            match since {
                None => rig.state.press_physical(&[Y]),
                Some(keymap) => app.bring_keymap(&mut rig, &screens, keymap),
            }
            screens.destroy();
            app.take_keys(&mut rig);
            assert!(typed(&mut rig) == on_german, "it brought {since:?} before it went");
        }
        // The program can also exit without destroying its keyboard.
        let screens = app.virtual_keyboard(&mut rig, &french);
        screens.key(0, Y, 1);
        app.take_keys(&mut rig);
        assert!(typed(&mut rig) == on_french);
        drop(screens);
        drop(app);
        rig.until("the virtual keyboard's window did not close", |rig| rig.state.all_windows().is_empty());
        assert!(typed(&mut rig) == on_german, "the disconnected keyboard kept its layout");
    });
}

/// A keyboard using the seat's own layout can hold Shift by sending a
/// modifier mask alone. Its Shift must go with it, even if it sent no key.
#[test]
fn a_virtual_keyboard_releases_its_own_shift() {
    isolated("input_handler::keyboard_layout_tests::a_virtual_keyboard_releases_its_own_shift", || {
        let mut rig = Rig::start();
        let mut app = Window::framed(&mut rig, 0);
        let window = rig.state.all_windows().pop().unwrap();
        rig.state.focus_window(&window);
        let keyboard = rig.state.seat.get_keyboard().unwrap();
        let keymap = keyboard.with_xkb_state(&mut rig.state, |context| {
            let xkb = context.xkb().lock().unwrap();
            // SAFETY: the state keeps the keymap alive while we copy it.
            unsafe { xkb.keymap() }.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1)
        });
        for no_keymap in [false, true] {
            for local in [false, true] {
                let screens = app.virtual_keyboard(&mut rig, &keymap);
                if no_keymap {
                    app.bring_keymap(&mut rig, &screens, None);
                }
                if local {
                    rig.state.synthetic_input(olo_protocol::SyntheticEvent::Key { key: 42, pressed: true });
                }
                screens.modifiers(1, 0, 0, 0);
                assert_eq!(app.take_modifiers(&mut rig).last(), Some(&1));
                screens.destroy();
                app.take_keys(&mut rig);
                assert_eq!(keyboard.modifier_state().shift, local, "no keymap {no_keymap}, physical Shift held {local}");
                if local {
                    rig.state.synthetic_input(olo_protocol::SyntheticEvent::Key { key: 42, pressed: false });
                    assert!(!keyboard.modifier_state().shift);
                }
            }
        }
    });
}

/// A keyboard on the screen says once which of its layouts it is on and that
/// its Shift is held. A key of the person's own in between took both away.
/// A group of shortcuts begun on it works too: the change of layout came
/// after the focused program's groups had been looked up, and dropped them.
#[test]
fn a_virtual_keyboard_keeps_its_layout_and_modifiers() {
    isolated("input_handler::keyboard_layout_tests::a_virtual_keyboard_keeps_its_layout_and_modifiers", || {
        const F9: u32 = 67;
        let mut rig = Rig::start();
        let mut app = Window::framed(&mut rig, 0);
        app.app_id(&mut rig, "google-chrome");
        let window = rig.state.all_windows().pop().unwrap();
        rig.state.focus_window(&window);
        let mut settings = rig.state.told_settings();
        settings.keyboard.profile.shortcuts.insert("chrome.new-tab".into(), vec!["F9 T".into()]);
        rig.state.set_settings(settings);
        let screens = app.virtual_keyboard(&mut rig, &xkb_keymap("us,de", "").get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1));
        let types = |rig: &mut Rig, app: &mut Window, key: u32| {
            screens.key(0, key, 1);
            screens.key(0, key, 0);
            let mut keys = app.take_keys(rig);
            keys.retain(|k| !olo_protocol::shortcuts::MODIFIER_KEYS.contains(k));
            keys
        };
        let has = |rig: &Rig| {
            let mods = rig.state.seat.get_keyboard().unwrap().modifier_state();
            (mods.shift, mods.serialized.layout_effective)
        };
        app.take_keys(&mut rig);
        screens.modifiers(0, 0, 0, 1);
        assert_eq!((types(&mut rig, &mut app, F9), types(&mut rig, &mut app, T)), (vec![], vec![T, T]), "a new tab");

        const SHIFT: u32 = 1;
        screens.modifiers(SHIFT, 0, 0, 1);
        for time in ["at first", "after the person's key"] {
            assert_eq!(types(&mut rig, &mut app, Y), [Y, Y]);
            assert_eq!(has(&rig), (true, 1), "{time}");
            rig.state.press_physical(&[Y]);
            assert_eq!((app.take_keys(&mut rig), has(&rig)), (vec![Y, Y], (false, 0)), "the person's own");
        }
    });
}

/// Ctrl+Alt+Backspace on a keyboard on the screen ends the session, and
/// doesn't with ⌘ held on it too. It sends which modifiers are held, and no
/// key goes down for them, so ⌃⌥⌘⌫ there ended the session.
#[test]
fn a_virtual_keyboards_command_is_no_emergency_exit() {
    isolated("input_handler::keyboard_layout_tests::a_virtual_keyboards_command_is_no_emergency_exit", || {
        const CTRL_ALT: u32 = 4 | 8;
        const LOGO: u32 = 64;
        let mut rig = Rig::start();
        let mut app = Window::framed(&mut rig, 0);
        let window = rig.state.all_windows().pop().unwrap();
        rig.state.focus_window(&window);
        let screens = app.virtual_keyboard(&mut rig, &xkb_keymap("us", "").get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1));
        rig.state.running.store(true, std::sync::atomic::Ordering::SeqCst);
        for (held, runs) in [(CTRL_ALT | LOGO, true), (CTRL_ALT, false)] {
            screens.modifiers(held, 0, 0, 0);
            screens.key(0, BACKSPACE, 1);
            screens.key(0, BACKSPACE, 0);
            app.take_keys(&mut rig);
            assert_eq!(rig.state.running.load(std::sync::atomic::Ordering::SeqCst), runs, "modifiers {held}");
        }
    });
}

/// Someone who changes between two layouts with a key stays on the one they
/// are on when a keyboard on the screen has typed, and when Num Lock is set.
/// With Num Lock on, their next key was on the first of the two.
#[test]
fn the_person_stays_on_the_layout_they_changed_to() {
    isolated("input_handler::keyboard_layout_tests::the_person_stays_on_the_layout_they_changed_to", || {
        let mut rig = Rig::start();
        let mut app = Window::framed(&mut rig, 0);
        let window = rig.state.all_windows().pop().unwrap();
        rig.state.focus_window(&window);
        let settings = sent(&rig.state.told_settings(), &[("layout", "us,de".into()), ("options", "grp:caps_toggle".into()), ("num_lock", true.into())]);
        rig.state.set_settings(settings);
        let is_on = |rig: &mut Rig| {
            let keyboard = rig.state.seat.get_keyboard().unwrap();
            let on = keyboard.with_xkb_state(&mut rig.state, |context| context.xkb().lock().unwrap().active_layout().0);
            (on, keyboard.modifier_state().num_lock)
        };
        let mut profile = rig.state.told_settings();
        profile.keyboard.profile.caps_lock_control = false;
        rig.state.set_settings(profile);
        rig.state.press_physical(&[CAPS_LOCK]);
        assert_eq!(is_on(&mut rig), (1, true));

        let screens = app.virtual_keyboard(&mut rig, &xkb_keymap("fr", "").get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1));
        screens.key(0, Y, 1);
        screens.key(0, Y, 0);
        app.take_keys(&mut rig);
        rig.state.press_physical(&[Y]);
        assert_eq!(is_on(&mut rig), (1, true), "after the screen's keyboard");
        for num_lock in [false, true] {
            let settings = sent(&rig.state.told_settings(), &[("num_lock", num_lock.into())]);
            rig.state.set_settings(settings);
            assert_eq!(is_on(&mut rig), (1, num_lock));
        }
    });
}

/// The Palette does a program's shortcut by pressing its keys. Where no key
/// types one of them it is told so, and the program gets none: ⌘[ came to it
/// as the key that is [ on a US keyboard.
#[test]
fn keys_that_no_key_types_are_refused() {
    isolated("input_handler::keyboard_layout_tests::keys_that_no_key_types_are_refused", || {
        let mut rig = Rig::start();
        let mut app = Window::framed(&mut rig, 0);
        let window = rig.state.all_windows().pop().unwrap();
        rig.state.focus_window(&window);
        let settings = sent(&rig.state.told_settings(), &[("layout", "fr".into()), ("variant", "bepo".into())]);
        rig.state.set_settings(settings);
        app.take_keys(&mut rig);
        let mut press = |key: u32| {
            let (conn, peer) = crate::ipc::Conn::test_pair();
            conn.test_peer(None, true);
            let reply = rig.state.handle_ipc(Request::PressKeys { keys: vec![COMMAND, key] }, &conn).unwrap_or_else(|| read_reply(&mut rig, &peer));
            let mut keys = app.take_keys(&mut rig);
            keys.retain(|k| !olo_protocol::shortcuts::MODIFIER_KEYS.contains(k));
            (reply, keys)
        };
        let (refused, keys) = press(BRACKET_LEFT);
        assert!(matches!(refused, Reply::Error { .. }) && keys.is_empty(), "{refused:?} {keys:?}");
        assert_eq!(press(C), (Reply::Ok, vec![H, H]), "C is on US H");
    });
}

/// What `conn`'s other end is answered.
fn read_reply(rig: &mut Rig, mut ours: &UnixStream) -> Reply {
    ours.set_nonblocking(true).unwrap();
    let mut said = String::new();
    rig.until("no answer", |_| {
        let _ = ours.read_to_string(&mut said);
        said.ends_with('\n')
    });
    serde_json::from_str(&said).unwrap()
}

/// A made-up computer whose system-wide layout is `layouts`.
fn computer(root: &Path, layouts: &str, variants: &str) {
    std::fs::create_dir_all(root.join("etc")).unwrap();
    std::fs::write(root.join("etc/vconsole.conf"), format!("KEYMAP=us\nXKBLAYOUT={layouts}\nXKBVARIANT={variants}\n")).unwrap();
}

fn layout(settings: &Settings) -> (&str, &str, bool) {
    let k = &settings.keyboard;
    (&k.layout, &k.variant, k.layout_from_computer())
}

/// `settings` as a client sends them, with these changed.
fn sent(settings: &Settings, changes: &[(&str, serde_json::Value)]) -> Settings {
    let mut wire = serde_json::to_value(settings).unwrap();
    let keyboard = wire["keyboard"].as_object_mut().unwrap();
    for (key, value) in changes {
        if value.is_null() {
            keyboard.remove(*key);
        } else {
            keyboard.insert((*key).into(), value.clone());
        }
    }
    serde_json::from_value(wire).unwrap()
}

#[test]
fn a_first_start_types_as_the_computer_does_until_a_layout_is_chosen() {
    let dir = test_dir::new("layout.");
    let env = [("OLO_KEYBOARD_ROOT", dir.path())];
    isolated_with_env("input_handler::keyboard_layout_tests::a_first_start_types_as_the_computer_does_until_a_layout_is_chosen", &env, || {
        let root = PathBuf::from(std::env::var_os("OLO_KEYBOARD_ROOT").unwrap());
        let gone = serde_json::Value::Null;
        // (Russian alone couldn't type a password in Latin letters.)
        computer(&root, "ru,us", ",dvorak");
        let mut rig = Rig::start();
        assert_eq!(layout(&rig.state.told_settings()), ("us", "dvorak", true));
        // An older Preferences saves something else, without the field.
        let settings = sent(&rig.state.told_settings(), &[("layout_from_computer", gone.clone()), ("repeat_rate_hz", 50.into())]);
        rig.state.set_settings(settings);
        drop(rig);

        // The computer's layout changed since: followed at the next start.
        computer(&root, "de", "");
        let mut rig = Rig::start();
        assert_eq!(layout(&rig.state.told_settings()), ("de", "", true));
        assert_eq!(rig.state.told_settings().keyboard.repeat_rate_hz, 50);
        // A layout sent by a client is a choice, whether it knows the field
        // or not, and stays.
        for (name, field) in [("fr", gone), ("dk", true.into())] {
            let settings = sent(&rig.state.told_settings(), &[("layout", name.into()), ("layout_from_computer", field)]);
            rig.state.set_settings(settings);
            becomes(&mut rig, (name, "", false));
            drop(rig);
            rig = Rig::start();
            assert_eq!(layout(&rig.state.told_settings()), (name, "", false), "chosen, after a restart");
            // Asked for again: the computer's.
            let settings = sent(&rig.state.told_settings(), &[("layout_from_computer", true.into())]);
            rig.state.set_settings(settings);
            becomes(&mut rig, ("de", "", true));
        }
        // Turned off on the layout it was: a choice too.
        let settings = sent(&rig.state.told_settings(), &[("layout_from_computer", false.into())]);
        rig.state.set_settings(settings);
        assert_eq!(layout(&rig.state.told_settings()), ("de", "", false));
        drop(rig);

        // Russian alone, or a layout xkb hasn't: a US keyboard, not the last
        // one the computer had.
        std::fs::remove_file(config_path()).unwrap();
        for unusable in ["ru", "nowhere"] {
            computer(&root, unusable, "");
            assert_eq!(layout(&Rig::start().state.told_settings()), ("us", "", true), "{unusable}");
        }
    });
}

/// Until a thread has read the computer's files and `rig` has this layout.
fn becomes(rig: &mut Rig, expected: (&str, &str, bool)) {
    rig.until(&format!("the layout never became {expected:?}"), |rig| layout(&rig.state.told_settings()) == expected);
}

/// Until `n` more answers have been taken in than `before`.
fn taken_in(rig: &mut Rig, before: u64, n: u64) {
    rig.until("the computer's files were not read again", |_| TAKEN_IN.load(Ordering::Relaxed) >= before + n);
}

/// The computer's files are read by a thread, for whoever asks for its
/// layout: a home folder that is slow to answer holds up nobody's typing.
/// What was read is used where they haven't chosen again meanwhile, and
/// another setting doesn't change the layout they type with.
#[test]
fn the_computers_layout_is_read_by_a_thread_for_whoever_asked() {
    let dir = test_dir::new("choice.");
    let env = [("OLO_KEYBOARD_ROOT", dir.path())];
    isolated_with_env("input_handler::keyboard_layout_tests::the_computers_layout_is_read_by_a_thread_for_whoever_asked", &env, || {
        let root = PathBuf::from(std::env::var_os("OLO_KEYBOARD_ROOT").unwrap());
        computer(&root, "us", "");
        let mut rig = Rig::start();
        let choose = |rig: &mut Rig, layout: Option<&str>, from_computer: bool| {
            let mut settings = rig.state.told_settings();
            settings.keyboard.layout = layout.map_or(settings.keyboard.layout, str::to_owned);
            settings.keyboard.layout_from_computer = Some(from_computer);
            rig.state.set_settings(settings);
        };
        let in_use = |rig: &Rig| rig.state.layout_in_use[0].clone();

        // Changed outside Olo, and then a setting of the keyboard's in it.
        computer(&root, "de", "");
        let settings = sent(&rig.state.told_settings(), &[("repeat_rate_hz", 50.into())]);
        rig.state.set_settings(settings);
        assert_eq!((layout(&rig.state.told_settings()), in_use(&rig).as_str()), (("us", "", true), "us"));

        // Preferences offers the new one. It is in use at once, and is still
        // the computer's when the thread has looked.
        choose(&mut rig, Some("de"), true);
        assert_eq!(in_use(&rig), "de");
        taken_in(&mut rig, 0, 1);
        assert_eq!(layout(&rig.state.told_settings()), ("de", "", true));
        // Another one by now: the person has German by its name.
        computer(&root, "gb", "");
        choose(&mut rig, None, false);
        choose(&mut rig, Some("us"), true);
        becomes(&mut rig, ("gb", "", true));
        computer(&root, "de", "");
        choose(&mut rig, Some("fr"), true);
        becomes(&mut rig, ("fr", "", false));

        // Asked for the computer's: French until it has been read, and
        // nothing of what was read once Danish has been chosen.
        let before = TAKEN_IN.load(Ordering::Relaxed);
        choose(&mut rig, None, true);
        assert_eq!(in_use(&rig), "fr", "the loop read the computer's files");
        choose(&mut rig, Some("dk"), false);
        taken_in(&mut rig, before, 1);
        assert_eq!((layout(&rig.state.told_settings()), in_use(&rig).as_str()), (("dk", "", false), "dk"));
        choose(&mut rig, None, true);
        becomes(&mut rig, ("de", "", true));
        assert_eq!(in_use(&rig), "de");
        // The computer's chosen again, and it has another by now.
        computer(&root, "gb", "");
        rig.state.load_layout();
        becomes(&mut rig, ("gb", "", true));
        computer(&root, "de", "");
        rig.state.load_layout();
        becomes(&mut rig, ("de", "", true));

        // French as the computer's, by its name, and then the computer's
        // again, all before the first is answered: the last is what counts.
        // (A setting that isn't the layout changes nothing of that.)
        let before = TAKEN_IN.load(Ordering::Relaxed);
        for (layout, from_computer) in [(Some("fr"), true), (None, false), (None, true)] {
            choose(&mut rig, layout, from_computer);
        }
        let settings = sent(&rig.state.told_settings(), &[("repeat_rate_hz", 40.into())]);
        rig.state.set_settings(settings);
        taken_in(&mut rig, before, 2);
        assert_eq!(layout(&rig.state.told_settings()), ("de", "", true));
    });
}

/// The login screen gives up on an answer after five seconds and asks again.
/// Where one of the computer's layouts is a file on a disk that hangs, one
/// thread waits for it and answers everyone still there: there was one more
/// for each time it was asked.
#[test]
fn a_disk_that_hangs_keeps_one_thread_waiting() {
    let dir = test_dir::new("hangs.");
    let env = [("OLO_KEYBOARD_ROOT", dir.path())];
    isolated_with_env("input_handler::keyboard_layout_tests::a_disk_that_hangs_keeps_one_thread_waiting", &env, || {
        use smithay::reexports::rustix::fs::{CWD, FileType, mknodat};
        let root = PathBuf::from(std::env::var_os("OLO_KEYBOARD_ROOT").unwrap());
        let symbols = symbols_folder();
        computer(&root, "us", "");
        let mut rig = Rig::start();
        // (Whoever opens one to read it waits until it is open for writing.)
        let [first, hangs] = ["first", "hangs"].map(|layout| symbols.join(layout));
        for layout in [&first, &hangs] {
            mknodat(CWD, layout, FileType::Fifo, 0o600.into(), 0).unwrap();
        }
        computer(&root, "first,hangs", ",");
        let ask = |rig: &mut Rig| {
            let (conn, ours) = crate::ipc::Conn::test_pair();
            rig.state.tell_keyboard_layouts(conn);
            ours.set_nonblocking(true).unwrap();
            ours
        };
        drop(ask(&mut rig));
        // (This way the first opens only when a thread waits for it. That one
        // goes on to the other then, and no further.)
        let mut open = None;
        rig.until("no thread reads the first layout", |_| {
            match std::fs::File::options().write(true).custom_flags(libc::O_NONBLOCK).open(&first) {
                Ok(file) => open = Some(file),
                Err(e) => assert_eq!(e.raw_os_error(), Some(libc::ENXIO), "{e}"),
            }
            open.is_some()
        });
        let threads = || std::fs::read_dir("/proc/self/task").unwrap().count();
        let before = threads();
        let asked = [ask(&mut rig), ask(&mut rig)];
        assert!(threads() <= before, "one more thread waits for the disk");
        rig.step();
        for mut ours in &asked {
            assert_eq!(ours.read(&mut [0]).unwrap_err().kind(), std::io::ErrorKind::WouldBlock, "answered already");
        }

        // It answers.
        let gone = root.join("gone");
        std::fs::rename(&hangs, &gone).unwrap();
        std::fs::File::options().read(true).write(true).open(&gone).unwrap();
        for ours in asked {
            let Reply::KeyboardLayouts(said) = read_reply(&mut rig, &ours) else { panic!("no layouts") };
            assert_eq!(said.computer.iter().take(2).map(|l| l.layout.as_str()).collect::<Vec<_>>(), ["first", "hangs"]);
        }
        computer(&root, "fr", "");
        assert_eq!(layouts(&mut rig).computer[0].layout, "fr", "read again for who asks later");
    });
}

fn layouts(rig: &mut Rig) -> KeyboardLayouts {
    let (conn, ours) = crate::ipc::Conn::test_pair();
    rig.state.tell_keyboard_layouts(conn);
    match read_reply(rig, &ours) {
        Reply::KeyboardLayouts(layouts) => layouts,
        other => panic!("{other:?}"),
    }
}

/// Preferences and the login screen say which of the computer's layouts
/// Olo goes by, and what the keyboard has when one doesn't load. A layout
/// that doesn't load must leave a keyboard that types.
#[test]
fn a_layout_that_does_not_load_leaves_the_keyboard_it_was() {
    let dir = test_dir::new("layouts.");
    let env = [("OLO_KEYBOARD_ROOT", dir.path())];
    isolated_with_env("input_handler::keyboard_layout_tests::a_layout_that_does_not_load_leaves_the_keyboard_it_was", &env, || {
        let root = PathBuf::from(std::env::var_os("OLO_KEYBOARD_ROOT").unwrap());
        computer(&root, "nowhere,ru,de,fr", "");
        let mut rig = Rig::start();
        let mut said = layouts(&mut rig);
        let told = |said: &KeyboardLayouts| said.computer.iter().map(|l| (l.layout.clone(), l.loads, l.latin)).collect::<Vec<_>>();
        assert_eq!(told(&said), [("nowhere".into(), false, false), ("ru".into(), true, false), ("de".into(), true, true), ("fr".into(), true, true)]);
        assert_eq!((said.in_use.0.as_str(), ComputerLayout::followed(&said.computer).unwrap().layout.as_str()), ("de", "de"));
        assert_eq!(said.login, said.computer);

        // One xkb hasn't, and one with a zero in its name, which ended
        // app_server.
        for bad in ["nowhere", "u\0s"] {
            let settings = sent(&rig.state.told_settings(), &[("layout", bad.into())]);
            rig.state.set_settings(settings);
            said = layouts(&mut rig);
            assert_eq!((rig.state.told_settings().keyboard.layout.as_str(), said.in_use.0.as_str()), (bad, "de"));
        }
        drop(rig);
        let mut rig = Rig::start();
        assert_eq!(layouts(&mut rig).in_use.0, "us", "after a restart");
        assert_eq!(typed(&mut rig), [Letters::default()], "a US keyboard");
    });
}

#[test]
fn a_layout_added_in_a_new_xkb_folder_loads_without_restarting() {
    isolated("input_handler::keyboard_layout_tests::a_layout_added_in_a_new_xkb_folder_loads_without_restarting", || {
        let mut rig = Rig::start();
        let mut settings = rig.state.told_settings();
        settings.keyboard.layout = "mine".into();
        settings.keyboard.layout_from_computer = Some(false);
        rig.state.set_settings(settings);
        assert_eq!(typed(&mut rig), [Letters::default()]);

        // The user creates the whole xkb folder after login. The
        // original context only knew directories that existed then.
        std::fs::write(symbols_folder().join("mine"), "xkb_symbols \"basic\" { include \"de(basic)\" };\n").unwrap();
        rig.state.load_layout();
        assert_eq!(typed(&mut rig), crate::letters::layouts(&xkb_keymap("de", "")));
    });
}

/// The keys someone recorded on a German keyboard before shortcuts went by
/// the layout keep doing what they did, once: read again at the next start
/// they would move to other keys.
#[test]
fn shortcuts_recorded_before_stay_on_their_keys() {
    isolated("input_handler::keyboard_layout_tests::shortcuts_recorded_before_stay_on_their_keys", || {
        std::fs::create_dir_all(config_path().parent().unwrap()).unwrap();
        // Olo's own apps had the character typed, or its key's US place: Ü
        // is [ there. app_server had the place: the key that types Z is Y.
        let old = r#"{"keyboard":{"layout":"de","profile":{"name":"Mine","shortcuts":{
            "app.back":["Cmd+BracketLeft"],"app.bigger":["Shift+Cmd+Z"],
            "overview":["Cmd+Y"],"chrome.back":["Cmd+Slash"],"app-overview":["Cmd+Semicolon K"]}}}}"#;
        std::fs::write(config_path(), old).unwrap();
        // (The icon is from a newer Olo, tried once.)
        std::fs::write(commands_path(), r#"[{"name":"Read","command":"/bin/true","keys":["Cmd+Minus"],"icon":"book"}]"#).unwrap();
        for start in ["first", "second"] {
            let rig = Rig::start();
            let keyboard = rig.state.told_settings().keyboard;
            let keys = |id: &str| keyboard.profile.shortcuts[id].join(", ");
            let kept = ["app.back", "app.bigger", "overview", "chrome.back", "app-overview"].map(keys);
            assert_eq!(kept, ["Cmd+Key4122", "Shift+Cmd+Z", "Cmd+Z", "Cmd+Minus", "Cmd+BracketLeft K"], "{start} start");
            assert_eq!(rig.state.commands[0].keys, ["Cmd+Key4108"], "{start} start");
            assert_eq!(written(commands_path())[0]["icon"], "book", "{start} start");
            assert_eq!(keyboard.layout_from_computer, Some(false));
        }
    });
}

fn written(path: PathBuf) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

/// Where the person's own layouts go, beside a folder for the settings.
fn symbols_folder() -> PathBuf {
    let symbols = PathBuf::from(std::env::var_os("XDG_CONFIG_HOME").unwrap()).join("xkb/symbols");
    std::fs::create_dir_all(&symbols).unwrap();
    std::fs::create_dir_all(config_path().parent().unwrap()).unwrap();
    symbols
}

fn command_keys(rig: &Rig) -> Vec<String> {
    rig.state.commands.iter().map(|c| c.keys.join(", ")).collect()
}

/// Builds before PR #70 merged could write commands here. Hand-edited
/// settings can contain them too. This key is ß on a German keyboard.
const OLD_COMMANDS: &str = r#"{"keyboard":{"layout":"de","commands":[{"name":"Read","command":"/bin/true","keys":["Cmd+Minus"]}]}}"#;

/// Inline commands keep their keys across a layout change even if
/// app_server cannot create the separate file. Changing a setting must
/// not write the file on every step of a slider.
#[test]
fn commands_in_an_old_releases_settings_survive_the_upgrade() {
    isolated("input_handler::keyboard_layout_tests::commands_in_an_old_releases_settings_survive_the_upgrade", || {
        for writable in [true, false] {
            std::fs::create_dir_all(config_path().parent().unwrap()).unwrap();
            std::fs::write(config_path(), OLD_COMMANDS).unwrap();
            if !writable {
                // (A folder can't be written over.)
                std::fs::create_dir(commands_path()).unwrap();
            }
            for layout in ["us", "fr"] {
                let mut rig = Rig::start();
                assert_eq!(command_keys(&rig), ["Cmd+Key4108"], "before {layout}, writable: {writable}");
                let settings = sent(&rig.state.told_settings(), &[("layout", layout.into())]);
                rig.state.set_settings(settings);
                settled();
                let kept = &written(config_path())["keyboard"];
                assert_eq!((kept["layout"].as_str(), kept["commands"][0]["keys"][0].as_str()), (Some(layout), (!writable).then_some("Cmd+Minus")));
            }
            if !writable {
                let mut rig = Rig::start();
                std::fs::remove_dir(commands_path()).unwrap();
                let settings = sent(&rig.state.told_settings(), &[("repeat_rate_hz", 40.into())]);
                rig.state.set_settings(settings);
                settled();
                assert!(!commands_path().exists() && written(config_path())["keyboard"]["commands"].is_array(), "the slider wrote the commands");
                let mut rig = Rig::start();
                assert_eq!(command_keys(&rig), ["Cmd+Key4108"]);
                let settings = sent(&rig.state.told_settings(), &[("repeat_rate_hz", 50.into())]);
                rig.state.set_settings(settings);
                settled();
                assert!(written(config_path())["keyboard"].get("commands").is_none());
            }
            assert_eq!(written(commands_path())[0]["keys"][0], "Cmd+Key4108");
            std::fs::remove_file(commands_path()).unwrap();
        }
        // Something else in those settings can't be read, so there are none:
        // the keyboard is a US one, and the commands were a German one's.
        std::fs::write(config_path(), OLD_COMMANDS.replacen('{', r#"{"workspace_count":"bad","#, 1)).unwrap();
        let mut rig = Rig::start();
        assert_eq!((typed(&mut rig), command_keys(&rig)), (vec![Letters::default()], vec!["Cmd+Key4108".to_owned()]));
    });
}

/// A `commands.json` that can't be read, or that a newer Olo wrote in
/// another way, stays as it is, and so does the copy of the commands an old
/// release left in the settings: it may be the only one. A command added
/// meanwhile, in the empty list Preferences shows, was saved over both, and
/// so was one that came while Olo was up. Once there is something to read
/// again, that comes back.
#[test]
fn commands_that_cannot_be_read_are_not_lost() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    isolated("input_handler::keyboard_layout_tests::commands_that_cannot_be_read_are_not_lost", || {
        const NEWER: &str = r#"{"version":2,"commands":[]}"#;
        const NEWER_ROWS: &str = r#"[{"name":"Read","program":"/bin/true","keys":["Cmd+Minus"]}]"#;
        std::fs::create_dir_all(config_path().parent().unwrap()).unwrap();
        let elsewhere = config_path().with_file_name("a disk that is not there");
        let write = || CommandShortcut { name: "Write".into(), command: "/bin/true".into(), keys: vec!["Cmd+Apostrophe".into()], ..Default::default() };
        for unread in ["newer", "newer rows", "closed", "a loop", "elsewhere"] {
            std::fs::write(config_path(), OLD_COMMANDS).unwrap();
            let path = commands_path();
            let text = if unread == "newer rows" { NEWER_ROWS } else { NEWER };
            match unread {
                "a loop" => symlink(&path, &path).unwrap(),
                "elsewhere" => symlink(&elsewhere, &path).unwrap(),
                _ => std::fs::write(&path, text).unwrap(),
            }
            if unread == "closed" {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
            }
            let mut last = None;
            for layout in ["us", "fr"] {
                drop(last.take());
                let mut rig = Rig::start();
                assert_eq!(command_keys(&rig), [""; 0], "{unread}");
                let reply = rig.replace_commands(vec![write()]);
                assert!(matches!(reply, Reply::Error { message } if message.contains(path.to_str().unwrap())), "{unread}: the refusal must name the unreadable file");
                let settings = sent(&rig.state.told_settings(), &[("layout", layout.into())]);
                rig.state.set_settings(settings);
                settled();
                assert_eq!(written(config_path())["keyboard"]["commands"][0]["keys"][0], "Cmd+Minus", "{unread}: the settings' copy");
                last = Some(rig);
            }
            if path.is_symlink() {
                assert!(!elsewhere.exists());
            } else {
                assert!(!["a loop", "elsewhere"].contains(&unread), "{unread}: written over");
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
                assert_eq!(std::fs::read_to_string(&path).unwrap(), text, "{unread}: written over");
            }
            std::fs::remove_file(&path).unwrap();
            // Another try, now that it is gone: theirs are back, and the new
            // one goes beside them.
            let mut rig = last.unwrap();
            assert!(matches!(rig.replace_commands(vec![write()]), Reply::Error { .. }));
            assert_eq!(command_keys(&rig), ["Cmd+Key4108"], "{unread}: once it is gone");
            assert_eq!(rig.replace_commands([rig.state.commands.clone(), vec![write()]].concat()), Reply::Ok);
            drop(rig);
            assert_eq!(command_keys(&Rig::start()), ["Cmd+Key4108", "Cmd+Apostrophe"]);
            std::fs::remove_file(&path).unwrap();
        }
        // There were none, whatever was in the way, and there are none.
        let mut rig = None;
        for then in [Some("[]"), None] {
            drop(rig.take());
            std::fs::write(commands_path(), NEWER).unwrap();
            let rig = rig.insert(Rig::start());
            match then {
                Some(text) => std::fs::write(commands_path(), text).unwrap(),
                None => std::fs::remove_file(commands_path()).unwrap(),
            }
            assert_eq!((rig.replace_commands(vec![write()]), command_keys(rig)), (Reply::Ok, vec!["Cmd+Apostrophe".to_owned()]), "{then:?}");
        }
        let mut rig = rig.unwrap();
        // Put back from a newer Olo's backup while this one is up, and moved
        // to a disk that goes away.
        for text in [NEWER, NEWER_ROWS] {
            std::fs::write(commands_path(), text).unwrap();
            assert!(matches!(rig.replace_commands(vec![write()]), Reply::Error { .. }));
            assert_eq!(std::fs::read_to_string(commands_path()).unwrap(), text, "written over");
        }
        std::fs::remove_file(commands_path()).unwrap();
        symlink(&elsewhere, commands_path()).unwrap();
        assert!(matches!(rig.replace_commands(vec![write()]), Reply::Error { .. }));
        assert!(commands_path().is_symlink() && !elsewhere.exists(), "the link was written over");
    });
}

/// Settings that nobody wrote again.
const AS_IT_WAS: &str = r#"{"as":"it was"}"#;

#[test]
fn restoring_commands_keeps_the_last_working_shortcuts_on_a_read_error() {
    isolated("input_handler::keyboard_layout_tests::restoring_commands_keeps_the_last_working_shortcuts_on_a_read_error", || {
        let mut rig = Rig::start();
        let reload = |rig: &mut Rig| {
            let (conn, peer) = crate::ipc::Conn::test_pair();
            rig.state.handle_ipc(Request::ReloadCommands, &conn).unwrap_or_else(|| read_reply(rig, &peer))
        };
        let restored = r#"[{"name":"Read","command":"/bin/true","keys":["Cmd+F7"],"recorded_on":[],"category":"book"}]"#;
        std::fs::create_dir_all(commands_path().parent().unwrap()).unwrap();
        std::fs::write(commands_path(), restored).unwrap();
        assert_eq!(reload(&mut rig), Reply::Ok);
        assert_eq!(std::fs::read_to_string(commands_path()).unwrap(), restored);
        assert_eq!(rig.state.told_settings().keyboard.command_keys, ["Cmd+F7"]);
        std::fs::write(commands_path(), "[").unwrap();
        assert!(matches!(reload(&mut rig), Reply::Error { .. }));
        assert_eq!(std::fs::read_to_string(commands_path()).unwrap(), "[");
        assert_eq!(rig.state.told_settings().keyboard.command_keys, ["Cmd+F7"]);
        std::fs::remove_file(commands_path()).unwrap();
        assert!(matches!(reload(&mut rig), Reply::Error { .. }));
        assert_eq!(rig.state.told_settings().keyboard.command_keys, ["Cmd+F7"]);
        std::fs::write(commands_path(), "[]").unwrap();
        assert_eq!(reload(&mut rig), Reply::Ok);
        assert!(rig.state.told_settings().keyboard.command_keys.is_empty());
    });
}

/// Another program puts other commands in their file while Olo is up, as a
/// restored backup does, or takes the file away. A change that a client makes
/// of those there were is refused, and from then on the others are the ones
/// there are: they were lost, and so was what a newer Olo had beside one of
/// them. So is one of another client that read them before that. The same ones
/// put back are no others. The settings aren't written for it: the loop waited
/// for the disk.
#[test]
fn commands_put_back_while_olo_runs_are_not_lost() {
    isolated("input_handler::keyboard_layout_tests::commands_put_back_while_olo_runs_are_not_lost", || {
        let row = |name: &str, keys: &str| CommandShortcut { name: name.into(), command: "/bin/true".into(), keys: vec![keys.into()], ..Default::default() };
        let names = |rig: &Rig| rig.state.commands.iter().map(|c| c.name.clone()).collect::<Vec<_>>();
        let mut rig = Rig::start();
        assert_eq!(rig.replace_commands(vec![row("Read", "Cmd+F7")]), Reply::Ok);
        for (theirs, then) in [
            (r#"[{"name":"Write","command":"/bin/true","keys":["Cmd+F8"]}]"#, ["Write", "New"].as_slice()),
            (r#"[{"name":"Write","command":"/bin/true","keys":["Cmd+F8"],"category":"book"},{"name":"New","command":"/bin/true","keys":["Cmd+F9"]}]"#, &["Write", "New", "New"]),
            ("[]", &["New"]),
        ] {
            let with_one = |rig: &Rig, keys: &str| [rig.state.commands.clone(), vec![row("New", keys)]].concat();
            std::fs::write(commands_path(), theirs).unwrap();
            std::fs::write(config_path(), AS_IT_WAS).unwrap();
            let (before, mine) = (rig.state.commands.clone(), with_one(&rig, "Cmd+F10"));
            assert!(matches!(rig.replace_commands(mine.clone()), Reply::Error { .. }), "{theirs}: written over");
            assert_eq!(std::fs::read_to_string(config_path()).unwrap(), AS_IT_WAS, "{theirs}");
            let there: serde_json::Value = serde_json::from_str(theirs).unwrap();
            assert_eq!(names(&rig), then[..then.len() - 1], "{theirs}");
            assert!(matches!(rig.change_commands(Some(before), mine), Reply::Error { .. }), "{theirs}: written over by who read the ones before");
            assert_eq!(names(&rig), then[..then.len() - 1], "{theirs}");
            assert!(then.len() > 1 || rig.state.told_settings().keyboard.command_keys.is_empty(), "{theirs}: keys of commands that are gone");
            assert_eq!((written(commands_path())[0]["name"].clone(), written(commands_path())[0]["category"].clone()), (there[0]["name"].clone(), there[0]["category"].clone()));
            // The same, as another program writes them.
            std::fs::write(commands_path(), serde_json::to_string(&written(commands_path())).unwrap()).unwrap();
            let (there_are, mine) = (rig.state.commands.clone(), with_one(&rig, "Cmd+F11"));
            assert_eq!((rig.change_commands(Some(there_are), mine), names(&rig)), (Reply::Ok, then.iter().map(|name| name.to_string()).collect()), "{theirs}");
            assert_eq!(written(commands_path())[0]["category"], there[0]["category"]);
        }
        std::fs::remove_file(commands_path()).unwrap();
        assert!(matches!(rig.replace_commands([rig.state.commands.clone(), vec![row("Newer", "Cmd+F12")]].concat()), Reply::Error { .. }), "there again");
        assert_eq!((names(&rig), commands_path().exists()), (vec![], false));
        assert_eq!((rig.replace_commands(vec![row("Newer", "Cmd+F12")]), names(&rig)), (Reply::Ok, vec!["Newer".to_owned()]));
        // There were none, and there are none.
        assert_eq!(rig.replace_commands(Vec::new()), Reply::Ok);
        std::fs::remove_file(commands_path()).unwrap();
        assert_eq!((rig.replace_commands(vec![row("Newest", "Cmd+F7")]), names(&rig)), (Reply::Ok, vec!["Newest".to_owned()]));
    });
}

/// The folder of the commands' file can't be locked, and not because the
/// disk has no locks (the kernel may have no room for one more): whoever
/// else puts a file there isn't known, so nothing is saved, neither a
/// client's change nor an earlier version's commands that were put back
/// since Olo started. app_server went on without the lock. The settings
/// aren't written again for those either, as what is left to do of them is
/// what it was. A disk that can't lock a folder takes a save without. Where
/// a newer list was read and couldn't be saved, the settings say from then
/// on which layout that was recorded on, and no longer that of the commands
/// they had.
#[test]
fn nothing_is_saved_when_the_lock_fails() {
    use crate::desktop::LOCK_ERROR;
    isolated("input_handler::keyboard_layout_tests::nothing_is_saved_when_the_lock_fails", || {
        const THEIRS: &str = r#"[{"name":"Read","command":"/bin/true","keys":["Cmd+Minus"]}]"#;
        std::fs::create_dir_all(config_path().parent().unwrap()).unwrap();
        std::fs::write(config_path(), r#"{"keyboard":{"layout":"de"}}"#).unwrap();
        std::fs::write(commands_path(), "{").unwrap();
        let mut rig = Rig::start();
        std::fs::write(commands_path(), THEIRS).unwrap();
        std::fs::write(config_path(), AS_IT_WAS).unwrap();
        for (error, change) in [(libc::EIO, "who read none"), (libc::EIO, "who read theirs"), (libc::ENOLCK, "no room for a lock")] {
            LOCK_ERROR.store(error, Ordering::SeqCst);
            assert!(matches!(rig.replace_commands(Vec::new()), Reply::Error { .. }), "{change}");
            assert_eq!((command_keys(&rig), std::fs::read_to_string(commands_path()).unwrap().as_str()), (vec!["Cmd+Key4108".to_owned()], THEIRS), "{change}");
            assert_eq!(std::fs::read_to_string(config_path()).unwrap(), AS_IT_WAS, "{change}");
        }
        for (error, name) in [(libc::EOPNOTSUPP, "A"), (libc::ENOSYS, "B")] {
            LOCK_ERROR.store(error, Ordering::SeqCst);
            let row = CommandShortcut { name: name.into(), command: "/bin/true".into(), ..Default::default() };
            assert_eq!(rig.replace_commands(vec![row]), Reply::Ok, "{}", std::io::Error::from_raw_os_error(error));
            assert_eq!(written(commands_path())[0]["name"], name);
        }

        drop(rig);
        std::fs::remove_file(commands_path()).unwrap();
        std::fs::create_dir(commands_path()).unwrap();
        std::fs::write(config_path(), OLD_COMMANDS).unwrap();
        let mut rig = Rig::start();
        let settings = sent(&rig.state.told_settings(), &[("layout", "us".into())]);
        rig.state.set_settings(settings);
        std::fs::remove_dir(commands_path()).unwrap();
        std::fs::write(commands_path(), THEIRS).unwrap();
        LOCK_ERROR.store(libc::EIO, Ordering::SeqCst);
        assert!(matches!(rig.replace_commands(Vec::new()), Reply::Error { .. }));
        LOCK_ERROR.store(0, Ordering::SeqCst);
        // (Nothing is saved, and the settings are tidied up all the same.)
        let missing = CommandShortcut { command: "/nowhere".into(), ..new_command().remove(0) };
        assert!(matches!(rig.replace_commands(vec![missing]), Reply::Error { .. }));
        assert!(!in_settings());
        drop(rig);
        assert_eq!(command_keys(&Rig::start()), ["Cmd+Minus"], "recorded on a US keyboard");
    });
}

/// A backup is restored while the disk takes the file that app_server is
/// about to put in place: as it starts, for a client's change, and as it names
/// commands. The restored one stays, and is the one app_server goes by. It
/// doesn't start any later for a backup that is being restored. Where the file
/// is taken away then, there are none: an earlier version's came back, which
/// the settings had still. So they did where the file couldn't be read at the
/// start, then had no commands, and was taken away during the save that had
/// read it, or after that had failed.
#[test]
fn a_backup_restored_during_a_save_is_not_written_over() {
    use crate::desktop::LOCK_ERROR;
    isolated("input_handler::keyboard_layout_tests::a_backup_restored_during_a_save_is_not_written_over", || {
        const OURS: &str = r#"[{"name":"Read","command":"/bin/true","keys":["Cmd+Minus"]}]"#;
        const THEIRS: &str = r#"[{"name":"Restored","command":"/bin/true","keys":["Cmd+F8"],"recorded_on":[]}]"#;
        let mine = symbols_folder().join("mine");
        let folder = commands_path().parent().unwrap().to_owned();
        let there = || std::fs::read_to_string(commands_path()).unwrap();
        let restore = || std::fs::write(commands_path(), THEIRS).unwrap();
        // Preferences has the folder while it does that.
        let hold = || {
            let folder = std::fs::File::open(&folder).unwrap();
            folder.lock().unwrap();
            folder
        };
        let settings = r#"{"keyboard":{"layout":"mine"}}"#;
        let start = || {
            std::fs::write(config_path(), settings).unwrap();
            std::fs::write(commands_path(), OURS).unwrap();
        };

        // It is restored once app_server has read those before it, and looks
        // for their layout.
        start();
        let found = load_commands(&KeyboardSettings::default(), r#"{"layout":"mine"}"#, |_| {
            restore();
            None
        });
        assert_eq!((found[0].name.as_str(), there().as_str()), ("Restored", THEIRS), "as it starts");
        start();
        let earlier = serde_json::json!({ "layout": "mine", "commands": [{ "name": "Earlier", "command": "/bin/true", "keys": ["Cmd+F7"] }] }).to_string();
        let found = load_commands(&KeyboardSettings::default(), &earlier, |_| {
            let _ = std::fs::remove_file(commands_path());
            None
        });
        assert_eq!((found, commands_path().exists()), (vec![], false), "taken away as it starts");

        start();
        let held = hold();
        assert_eq!((command_keys(&Rig::start_at_once()), there().as_str()), (vec!["Cmd+Minus".to_owned()], OURS), "it doesn't wait");
        drop(held);
        settled();

        for change in ["a client's", "the names"] {
            start();
            let mut rig = Rig::start();
            let ours = there();
            let held = hold();
            let (conn, peer) = crate::ipc::Conn::test_pair();
            if change == "a client's" {
                let was = Some(rig.state.commands.clone());
                assert_eq!(rig.state.handle_ipc(Request::SetCommands { commands: Vec::new(), was, recorded: Vec::new() }, &conn), None);
            } else {
                std::fs::write(&mine, "xkb_symbols \"basic\" { include \"de(basic)\" };\n").unwrap();
                rig.state.load_layout();
                assert_eq!(command_keys(&rig), ["Cmd+Key4108"]);
            }
            rig.until(&format!("{change}: nothing is ready to be put in place"), |_| {
                assert_eq!(there(), ours, "{change}: the folder is Preferences'");
                drafts() > 0
            });
            restore();
            drop(held);
            if change == "a client's" {
                assert!(matches!(read_reply(&mut rig, &peer), Reply::Error { .. }));
                assert_eq!(command_keys(&rig), ["Cmd+F8"]);
            }
            rig.until(&format!("{change}: what was ready is there still"), |_| drafts() == 0);
            assert_eq!(there(), THEIRS, "{change}: written over");
        }

        for failed in [false, true] {
            std::fs::write(config_path(), OLD_COMMANDS).unwrap();
            std::fs::write(commands_path(), "{").unwrap();
            let mut rig = Rig::start();
            std::fs::write(commands_path(), "[]").unwrap();
            let new = vec![CommandShortcut { name: "New".into(), command: "/bin/true".into(), keys: vec!["Cmd+F9".into()], ..Default::default() }];
            let said = if failed {
                LOCK_ERROR.store(libc::EIO, Ordering::SeqCst);
                assert!(matches!(rig.replace_commands(new.clone()), Reply::Error { .. }));
                LOCK_ERROR.store(0, Ordering::SeqCst);
                std::fs::remove_file(commands_path()).unwrap();
                rig.replace_commands(new)
            } else {
                let held = hold();
                let (conn, peer) = crate::ipc::Conn::test_pair();
                assert_eq!(rig.state.handle_ipc(Request::SetCommands { commands: new, was: Some(Vec::new()), recorded: Vec::new() }, &conn), None);
                rig.until("the first list is not ready to be put in place", |_| drafts() > 0);
                std::fs::remove_file(commands_path()).unwrap();
                drop(held);
                read_reply(&mut rig, &peer)
            };
            assert_eq!((said, command_keys(&rig)), (Reply::Ok, vec!["Cmd+F9".to_owned()]), "after a failed save: {failed}");
            assert!(!in_settings(), "for the next start, after a failed save: {failed}");
        }
    });
}

/// Whether the settings have an earlier version's commands, once they are
/// brought up to date.
fn in_settings() -> bool {
    settled();
    written(config_path())["keyboard"].get("commands").is_some()
}

fn new_command() -> Vec<CommandShortcut> {
    vec![CommandShortcut { name: "New".into(), command: "/bin/true".into(), keys: vec!["Cmd+F9".into()], ..Default::default() }]
}

/// A damaged `commands.json` keeps app_server from the commands an old release
/// left in the settings. Then a backup is restored: its settings, which have
/// the same ones, and its own `commands.json`. The next save reads that, and
/// those in the settings go, whether it is refused or not. All else in there
/// stays as the backup has it, also what this release doesn't know:
/// app_server wrote its own settings over them. Commands in there that it has
/// never read stay as well.
#[test]
fn a_backups_settings_stay_when_the_commands_in_them_go() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    isolated("input_handler::keyboard_layout_tests::a_backups_settings_stay_when_the_commands_in_them_go", || {
        std::fs::create_dir_all(config_path().parent().unwrap()).unwrap();
        const RESTORED: &str = r#"[{"name":"Restored","command":"/bin/true","keys":["Cmd+F8"],"recorded_on":[]}]"#;
        const LATER: &str = r#""later":{"b":1.10,"a":[12345678901234567890123]}"#;
        for (theirs, saved) in [("[]", true), (RESTORED, false)] {
            for name in ["Read", "Another"] {
                std::fs::write(config_path(), OLD_COMMANDS).unwrap();
                std::fs::write(commands_path(), "{").unwrap();
                let mut rig = Rig::start();
                let settings = OLD_COMMANDS.replace("Read", name).replace(r#""layout":"de","#, r#""layout":"de","commands_on":["de",""],"#);
                let settings = settings.replacen('{', &format!(r#"{{"workspace_count":7,{LATER},"#), 1);
                std::fs::write(config_path(), &settings).unwrap();
                std::fs::set_permissions(config_path(), std::fs::Permissions::from_mode(0o640)).unwrap();
                std::fs::write(commands_path(), theirs).unwrap();
                assert_eq!(rig.replace_commands(new_command()) == Reply::Ok, saved, "{theirs}");
                settled();
                let there = std::fs::read_to_string(config_path()).unwrap();
                if name == "Read" {
                    let mut without: serde_json::Value = serde_json::from_str(&settings).unwrap();
                    without["keyboard"] = serde_json::json!({ "layout": "de" });
                    assert_eq!(written(config_path()), without, "saved: {saved}");
                    assert!(there.contains(&LATER["\"later\":".len()..]), "{there}");
                } else {
                    assert_eq!(there, settings, "saved: {saved}");
                }
                assert_eq!(std::fs::metadata(config_path()).unwrap().mode() & 0o777, 0o640);
            }
        }
    });
}

/// The commands an old release left in the settings are of no use once there
/// is a `commands.json` that can be read. They go out of there as Olo starts,
/// too: whether it finds that file, or makes it then or once their layout has
/// come. When it was removed later, by hand or by another program, they were
/// back at the next start.
#[test]
fn commands_that_left_the_settings_never_come_back() {
    use crate::desktop::NAMES_DONE;
    isolated("input_handler::keyboard_layout_tests::commands_that_left_the_settings_never_come_back", || {
        let mine = symbols_folder().join("mine");
        for made in ["another program", "as Olo starts", "once the layout has come"] {
            let layout = match made {
                "another program" => "de",
                "as Olo starts" => "us",
                _ => "mine",
            };
            std::fs::write(config_path(), OLD_COMMANDS.replace("de", layout)).unwrap();
            if made != "as Olo starts" {
                // (Neither read nor written: it's a folder.)
                std::fs::create_dir(commands_path()).unwrap();
            }
            let mut rig = Rig::start();
            match made {
                "another program" => {
                    drop(rig);
                    std::fs::remove_dir(commands_path()).unwrap();
                    std::fs::write(commands_path(), "[]").unwrap();
                    rig = Rig::start();
                }
                "as Olo starts" => {}
                _ => {
                    assert!(in_settings());
                    std::fs::remove_dir(commands_path()).unwrap();
                    std::fs::write(&mine, "xkb_symbols \"basic\" { include \"de(basic)\" };\n").unwrap();
                    let before = NAMES_DONE.load(Ordering::SeqCst);
                    rig.state.load_layout();
                    rig.until("no thread wrote the names", |_| NAMES_DONE.load(Ordering::SeqCst) > before);
                }
            }
            assert!(!in_settings(), "{made}: still in the settings");
            drop(rig);
            std::fs::remove_file(commands_path()).unwrap();
            assert_eq!(command_keys(&Rig::start()), [""; 0], "{made}");
        }
    });
}

/// The settings are a link into a folder that is closed for now, or a folder
/// has their name, so nothing can be taken out of them. Commands are saved
/// all the same, and those an old release left in the settings aren't used
/// again. The next save takes them out once the settings are back: nothing
/// tried that again, and they were back at a later start. The link stays one.
#[test]
fn commands_stay_in_the_settings_no_longer_than_they_must() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    isolated("input_handler::keyboard_layout_tests::commands_stay_in_the_settings_no_longer_than_they_must", || {
        let path = config_path();
        let elsewhere = path.with_file_name("elsewhere");
        let there = elsewhere.join("settings");
        std::fs::create_dir_all(&elsewhere).unwrap();
        for closed in [true, false] {
            let _ = std::fs::remove_file(&path);
            std::fs::write(&path, OLD_COMMANDS).unwrap();
            std::fs::write(commands_path(), "{").unwrap();
            let mut rig = Rig::start();
            std::fs::rename(&path, &there).unwrap();
            // (Where app_server's loop writes the settings first is taken, too.)
            let draft = path.with_extension("json.tmp");
            std::fs::create_dir(&draft).unwrap();
            if closed {
                symlink(&there, &path).unwrap();
                std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o500)).unwrap();
            } else {
                std::fs::create_dir(&path).unwrap();
            }
            std::fs::write(commands_path(), "[]").unwrap();
            assert_eq!(rig.replace_commands(new_command()), Reply::Ok);
            settled();
            std::fs::remove_file(commands_path()).unwrap();
            assert!(matches!(rig.replace_commands(Vec::new()), Reply::Error { .. }));
            settled();
            assert_eq!(command_keys(&rig), [""; 0], "used again");
            assert!(written(there.clone())["keyboard"]["commands"].is_array());

            std::fs::remove_dir(&draft).unwrap();
            if closed {
                std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o700)).unwrap();
            } else {
                std::fs::remove_dir(&path).unwrap();
                std::fs::rename(&there, &path).unwrap();
            }
            assert_eq!((rig.replace_commands(new_command()), in_settings()), (Reply::Ok, false), "closed: {closed}");
            assert_eq!(path.is_symlink(), closed);
        }
    });
}

#[test]
fn future_keyboard_choices_leave_the_lock_settings_and_file_intact() {
    isolated("input_handler::keyboard_layout_tests::future_keyboard_choices_leave_the_lock_settings_and_file_intact", || {
        let path = config_path();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text = r#"{
            "workspace_count": 7,
            "security": {"never_lock_by_itself": true, "passwords": {"lock_minutes": 3}},
            "keyboard": {
                "profile": {"name": "Personal", "platform": "future", "hyper": {"key": "future"}},
                "profiles": [{"name": "Office", "command_key": "future", "hyper": {"tap": "future"}}]
            }
        }"#;
        std::fs::write(&path, text).unwrap();
        let mut rig = Rig::start();
        let mut settings = rig.state.told_settings();
        assert_eq!(settings.workspace_count, 7);
        assert_eq!(settings.security.never_lock_by_itself, Some(true));
        assert_eq!(settings.security.passwords.lock_minutes, 3);
        assert_eq!(settings.keyboard.profile.name, "Personal");
        assert_eq!(settings.keyboard.profiles[0].name, "Office");
        settings.workspace_count = 6;
        rig.state.set_settings(settings);
        drop(rig);
        assert_eq!(std::fs::read_to_string(path).unwrap(), text);
    });
}

/// A damaged settings file must survive an ordinary change and an explicit
/// save. In particular the defaults used to start Olo can't replace it.
#[test]
fn settings_that_could_not_be_loaded_survive_a_change() {
    use std::os::unix::fs::PermissionsExt;
    isolated("input_handler::keyboard_layout_tests::settings_that_could_not_be_loaded_survive_a_change", || {
        let path = config_path();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let older = OLD_COMMANDS.replacen('{', r#"{"workspace_count":"unknown","#, 1);
        for (text, mode) in [("{", 0o600), (older.as_str(), 0o600), (r#"{"workspace_count":8}"#, 0o000)] {
            if mode == 0 && rustix::process::geteuid().is_root() {
                continue;
            }
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            let mut rig = Rig::start();
            let mut settings = rig.state.told_settings();
            settings.workspace_count = 7;
            rig.state.set_settings(settings);
            let (conn, peer) = crate::ipc::Conn::test_pair();
            let reply = rig.state.handle_ipc(Request::SetChromeChoice { use_installed: true }, &conn).unwrap_or_else(|| read_reply(&mut rig, &peer));
            drop(rig);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
            assert!(matches!(reply, Reply::Error { .. }));
        }
    });
}

/// An explicit save waits for the file. Other settings can change meanwhile,
/// and the last change must reach the linked file before a reload.
#[test]
fn a_slow_settings_save_leaves_room_for_the_next_change() {
    isolated("input_handler::keyboard_layout_tests::a_slow_settings_save_leaves_room_for_the_next_change", || {
        let path = config_path();
        let target = path.with_file_name("linked.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&target, "{}").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        let mut rig = Rig::start();
        let first = hold_settings_read();
        let (conn, peer) = crate::ipc::Conn::test_pair();
        assert_eq!(rig.state.handle_ipc(Request::SetChromeChoice { use_installed: true }, &conn), None);
        let release = first();
        for workspace_count in [7, 8] {
            let mut settings = rig.state.told_settings();
            settings.workspace_count = workspace_count;
            rig.state.set_settings(settings);
        }
        assert_eq!(rig.state.told_settings().workspace_count, 8);
        release.send(()).unwrap();
        assert_eq!(read_reply(&mut rig, &peer), Reply::Ok);
        drop(rig);
        assert!(path.is_symlink());
        let disk = written(target);
        assert_eq!(disk["workspace_count"], 8);
        assert_eq!(disk["chrome"]["use_installed"], true);
    });
}

/// The disk with the settings takes its time as the commands go out of them.
/// Nobody waits for it: a client that saved commands had no answer before that,
/// and other changes were refused meanwhile. No window got a frame or a key
/// while the loop waited to save a setting. Settings that are put there before
/// the disk answers stay, whether app_server saves them or a backup is
/// restored, also where app_server has the others ready and looks for the last
/// time.
#[test]
fn a_slow_disk_with_the_settings_holds_nobody_up() {
    isolated("input_handler::keyboard_layout_tests::a_slow_disk_with_the_settings_holds_nobody_up", || {
        let path = config_path();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let save = |rig: &mut Rig, name: &str| {
            let (conn, peer) = crate::ipc::Conn::test_pair();
            let was = Some(rig.state.commands.clone());
            let commands = vec![CommandShortcut { name: name.into(), ..new_command().remove(0) }];
            assert_eq!(rig.state.handle_ipc(Request::SetCommands { commands, was, recorded: Vec::new() }, &conn), None);
            read_reply(rig, &peer)
        };
        let set = |rig: &mut Rig| {
            let mut settings = rig.state.told_settings();
            settings.workspace_count = 7;
            rig.state.set_settings(settings);
        };
        for then in ["a setting", "a backup", "a setting at the last moment"] {
            std::fs::write(&path, OLD_COMMANDS).unwrap();
            std::fs::write(commands_path(), "{").unwrap();
            let mut rig = Rig::start();
            std::fs::write(commands_path(), "[]").unwrap();
            let asked = hold_settings_read();
            assert_eq!(save(&mut rig, "One"), Reply::Ok, "{then}");
            let says = asked();
            assert_eq!(save(&mut rig, "Two"), Reply::Ok, "{then}");
            match then {
                "a setting" => set(&mut rig),
                "a backup" => {
                    let there = path.with_file_name("restored");
                    std::fs::write(&there, OLD_COMMANDS.replacen('{', r#"{"workspace_count":7,"#, 1)).unwrap();
                    std::fs::rename(there, &path).unwrap();
                }
                _ => {}
            }
            let last = (then == "a setting at the last moment").then(hold_settings_read);
            says.send(()).unwrap();
            if let Some(asked) = last {
                wait_for_a_draft();
                let says = asked();
                assert_eq!(save(&mut rig, "Three"), Reply::Ok);
                let (went_on, goes_on) = mpsc::channel();
                let says = std::thread::spawn(move || {
                    let waits = goes_on.recv_timeout(HANG_GUARD).is_err();
                    says.send(()).unwrap();
                    waits
                });
                set(&mut rig);
                let _ = went_on.send(());
                assert!(!says.join().unwrap(), "the loop waits for the disk");
            }
            assert_eq!((in_settings(), written(path.clone())["workspace_count"].as_u64()), (false, Some(7)), "{then}");
        }
    });
}

/// How many files are ready to be put in place of the settings or the
/// commands.
fn drafts() -> usize {
    drafts_in(commands_path().parent().unwrap())
}

fn drafts_in(folder: &Path) -> usize {
    let is_one = |name: &str| name.starts_with('.') && name.ends_with(".tmp");
    std::fs::read_dir(folder).unwrap().filter(|f| is_one(&f.as_ref().unwrap().file_name().to_string_lossy())).count()
}

fn wait_for_a_draft() {
    let since = std::time::Instant::now();
    while drafts() == 0 {
        assert!(since.elapsed() < HANG_GUARD, "nothing is ready");
        std::thread::yield_now();
    }
}

/// A backup's settings are put in place while a thread has app_server's ready,
/// as Olo starts with an earlier version's. What the backup has stays, with
/// what this Olo doesn't know, its permissions, and the file that a link leads
/// to by then. Only what an earlier version left there is brought up to date.
/// Commands in it that were recorded on another layout, or say something else,
/// aren't the ones app_server has read, and stay. So they do when commands are
/// saved later, or that is refused: having left them there, app_server took
/// them out the next time as if it had read them. Another backup that says
/// which layout its commands were recorded on goes on saying it, also where
/// app_server had read that one of the settings before.
#[test]
fn settings_restored_as_olo_starts_are_not_written_over() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    isolated("input_handler::keyboard_layout_tests::settings_restored_as_olo_starts_are_not_written_over", || {
        let path = config_path();
        let [one, two] = ["one", "two"].map(|name| path.with_file_name(name));
        let shortcuts = |count: u32, keys: &str, chosen: &str| {
            format!(
                r#"{{"later":{{"b":1.10}},"workspace_count":{count},"keyboard":{{"later":[1.10],"layout":"de"{chosen},"profile":{{"later":12345678901234567890123,"name":"Mine","shortcuts":{{"app.back":["{keys}"]}}}}}}}}"#
            )
        };
        let commands = |layout: &str, since: &str| {
            format!(r#"{{"keyboard":{{"layout":"{layout}","layout_from_computer":false,"commands":[{{"name":"Read","command":"/bin/true","keys":["Cmd+Minus"],"since":{since}}}]}}}}"#)
        };
        let without = |layout: &str| format!(r#"{{"keyboard":{{"layout":"{layout}","layout_from_computer":false}}}}"#);
        let same = |a: &str, b: &str| serde_json::from_str::<serde_json::Value>(a).unwrap() == serde_json::from_str::<serde_json::Value>(b).unwrap();
        let ours = commands("de", "184467440737095516160");
        for (case, starts, restored, then) in [
            ("shortcuts", shortcuts(4, "Cmd+BracketLeft", ""), shortcuts(7, "Cmd+BracketLeft", ""), shortcuts(7, "Cmd+Key4122", r#","layout_from_computer":false"#)),
            ("permissions", ours.clone(), ours.clone(), without("de")),
            ("a link", ours.clone(), ours.clone(), without("de")),
            ("another layout", ours.clone(), commands("fr", "184467440737095516160"), commands("fr", "184467440737095516160")),
            ("another number", ours.clone(), commands("de", "184467440737095516161"), commands("de", "184467440737095516161")),
            ("the layout beside them", ours.replace("\"de\",", r#""fr","commands_on":["de",""],"#), ours.clone(), without("de")),
            ("from before letters", OLD_COMMANDS.into(), commands("fr", "3").replace(r#""layout_from_computer":false,"#, ""), commands("fr", "3")),
        ] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(commands_path(), "[]").unwrap();
            if case == "a link" {
                symlink(&one, &path).unwrap();
            }
            // (The two that the link leads to are alike.)
            for file in [&one, &two, &path] {
                std::fs::write(file, &starts).unwrap();
                std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o640)).unwrap();
            }
            // Preferences has the folder while it does that.
            let folder = std::fs::File::open(path.parent().unwrap()).unwrap();
            folder.lock().unwrap();
            let mut rig = Rig::start_at_once();
            wait_for_a_draft();
            if case == "a link" {
                std::fs::remove_file(&path).unwrap();
                symlink(&two, &path).unwrap();
            } else {
                std::fs::write(&path, &restored).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            }
            drop(folder);
            settled();
            let there = std::fs::read_to_string(&path).unwrap();
            assert!(same(&there, &then), "{case}: {there}");
            if case == "shortcuts" {
                assert!(["{\"b\":1.10}", "[1.10]", "12345678901234567890123"].iter().all(|kept| there.contains(kept)), "{there}");
            } else if case == "a link" {
                assert_eq!((std::fs::read_link(&path).unwrap(), std::fs::read_to_string(&one).unwrap()), (two.clone(), starts), "{case}");
            } else if then == restored {
                assert_eq!(there, restored, "{case}");
            }
            assert!(case == "a link" || std::fs::metadata(&path).unwrap().mode() & 0o777 == 0o600, "{case}");
            for (was, said) in [(Some(new_command()), "refused"), (None, "saved")] {
                assert_eq!(rig.change_commands(was, new_command()) == Reply::Ok, said == "saved", "{case}");
                settled();
                assert_eq!(std::fs::read_to_string(&path).unwrap(), there, "{case}: {said}");
            }
            const ANOTHER: &str = r#"{"keyboard":{"layout":"fr","commands_on":["de",""]}}"#;
            std::fs::write(&path, ANOTHER).unwrap();
            assert_eq!(rig.replace_commands(new_command()), Reply::Ok, "{case}");
            settled();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), ANOTHER, "{case}");
            drop(rig);
            std::fs::remove_file(&path).unwrap();
        }
    });
}

/// Commands from another program are in their own file as a thread has
/// app_server's settings ready, and don't say which layout they were recorded
/// on. The settings say it, since then or from before, and go on saying it, also
/// where they come before the commands do: it was taken out. The commands are on
/// the keys of that layout with the next save, or the next start. Once they say
/// it themselves it goes.
#[test]
fn the_layout_of_commands_put_there_as_olo_starts_stays_in_the_settings() {
    isolated("input_handler::keyboard_layout_tests::the_layout_of_commands_put_there_as_olo_starts_stays_in_the_settings", || {
        const THEIRS: &str = r#"[{"name":"Read","command":"/bin/true","keys":["Cmd+Minus"]}]"#;
        const WITHOUT: &str = r#"{"keyboard":{"layout":"us","layout_from_computer":false,"commands":[]}}"#;
        let with = WITHOUT.replace("\"us\",", r#""us","commands_on":["de",""],"#);
        let path = config_path();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for (starts, first) in [(WITHOUT, false), (WITHOUT, true), (&with, false)] {
            for next in ["a save", "a start"] {
                std::fs::write(&path, starts).unwrap();
                std::fs::write(commands_path(), "[]").unwrap();
                let folder = std::fs::File::open(path.parent().unwrap()).unwrap();
                folder.lock().unwrap();
                let mut rig = Rig::start_at_once();
                wait_for_a_draft();
                std::fs::write(&path, &with).unwrap();
                if !first {
                    std::fs::write(commands_path(), THEIRS).unwrap();
                }
                drop(folder);
                settled();
                std::fs::write(commands_path(), THEIRS).unwrap();
                let says = || written(path.clone())["keyboard"]["commands_on"].clone();
                assert_eq!(says(), serde_json::json!(["de", ""]), "{next}: {starts}, {first}");
                if next == "a save" {
                    assert!(matches!(rig.replace_commands(Vec::new()), Reply::Error { .. }), "{starts}");
                    assert_eq!(command_keys(&rig), ["Cmd+Key4108"], "{starts}");
                }
                drop(rig);
                let rig = Rig::start();
                settled();
                assert_eq!((command_keys(&rig), written(commands_path())[0]["keys"][0].clone()), (vec!["Cmd+Key4108".to_owned()], "Cmd+Key4108".into()), "{next}: {starts}, {first}");
                drop(rig);
                drop(Rig::start());
                settled();
                assert_eq!(says(), serde_json::Value::Null, "{next}: {starts}, {first}");
            }
        }
    });
}

/// Another program puts commands in their file that don't say which layout they
/// were recorded on, and settings that do. The commands are on the keys that a
/// start would have them on. Where the settings can't be read at that moment,
/// the commands wait, also as Olo starts: they were written with the layout Olo
/// had, and nothing said the right one any more. So it went where the list
/// before them couldn't be read as Olo started. If there are other settings by
/// the time the list is about to be written, with another list or the same one,
/// it goes by those. If the settings can't be read by then, or the list can't,
/// no client's next save writes over it, whether they can be read again or not:
/// app_server had taken it for one that it goes by.
#[test]
fn commands_put_there_are_on_the_layout_the_settings_say_by_then() {
    use std::os::unix::fs::PermissionsExt;
    isolated("input_handler::keyboard_layout_tests::commands_put_there_are_on_the_layout_the_settings_say_by_then", || {
        const THEIRS: &str = r#"[{"name":"Read","command":"/bin/true","keys":["Cmd+Minus"]}]"#;
        const OLOS: &str = r#"{"keyboard":{"layout":"us","layout_from_computer":false}}"#;
        let on = |layout: &str| OLOS.replace("\"us\",", &format!(r#""us","commands_on":["{layout}",""],"#));
        let german = OLOS.replace("us", "de");
        std::fs::create_dir_all(config_path().parent().unwrap()).unwrap();
        let put = |commands: &str, settings: &str| {
            std::fs::write(commands_path(), commands).unwrap();
            let _ = std::fs::remove_file(config_path());
            std::fs::write(config_path(), settings).unwrap();
        };
        let may = |mode| std::fs::set_permissions(config_path(), std::fs::Permissions::from_mode(mode)).unwrap();
        let file = || std::fs::read_to_string(commands_path()).unwrap();
        let refused = |rig: &mut Rig, case: &str| assert!(matches!(rig.replace_commands(Vec::new()), Reply::Error { .. }), "{case}");
        for (at_first, starts, had) in [("an empty list", "[]", OLOS), ("one that can't be read", "{", OLOS), ("one that can't be read, on theirs", "{", &on("de")), ("theirs", THEIRS, OLOS)] {
            for (how, says) in [("closed", on("de")), ("closed", german.clone()), ("damaged", on("de")[..60].to_owned()), ("open", on("de")), ("open", german.clone())] {
                let case = format!("{at_first}, {starts}, {how}, {says}");
                put(starts, had);
                let mut rig = (starts != THEIRS).then(Rig::start);
                put(THEIRS, &says);
                if how != "open" {
                    may(if how == "closed" { 0o000 } else { 0o600 });
                    let rig = rig.get_or_insert_with(Rig::start);
                    refused(rig, &case);
                    assert_eq!((command_keys(rig), file()), (vec![], THEIRS.to_owned()), "{case}");
                    put(THEIRS, if how == "closed" { &says } else { &german });
                }
                let rig = rig.get_or_insert_with(Rig::start);
                if (starts, how) != (THEIRS, "open") {
                    refused(rig, &case);
                }
                assert_eq!((command_keys(rig), &written(commands_path())[0]["keys"][0]), (vec!["Cmd+Key4108".to_owned()], &"Cmd+Key4108".into()), "{case}");
                settled();
            }
        }
        let others = THEIRS.replace("Read", "Other");
        for (case, commands, settings, name) in [
            ("both are others", others.as_str(), Some(on("us")), Some("Other")),
            ("the settings are others", THEIRS, Some(on("us")), Some("Read")),
            ("there are no settings", &others, None, Some("Other")),
            ("they can't be read", THEIRS, Some(on("de")), None),
            ("they can't be read for a moment", THEIRS, Some(on("de")), None),
            ("the commands are damaged for a moment", "{", Some(on("de")), None),
        ] {
            put("[]", OLOS);
            let mut rig = Rig::start();
            put(THEIRS, &on("de"));
            let folder = std::fs::File::open(config_path().parent().unwrap()).unwrap();
            folder.lock().unwrap();
            let (conn, peer) = crate::ipc::Conn::test_pair();
            assert_eq!(rig.state.handle_ipc(Request::SetCommands { commands: Vec::new(), was: Some(Vec::new()), recorded: Vec::new() }, &conn), None);
            rig.until("the commands don't wait for the folder", |_| waits_for_a_lock());
            put(commands, settings.as_deref().unwrap_or_default());
            match (&settings, name) {
                (None, _) => std::fs::remove_file(config_path()).unwrap(),
                (_, None) if commands == THEIRS => may(0o000),
                _ => {}
            }
            drop(folder);
            assert!(matches!(read_reply(&mut rig, &peer), Reply::Error { .. }), "{case}");
            let has: Vec<_> = rig.state.commands.iter().map(|c| (c.name.as_str(), c.keys[0].as_str())).collect();
            assert_eq!(has, name.map(|name| (name, "Cmd+Minus")).into_iter().collect::<Vec<_>>(), "{case}");
            assert_eq!(file() == commands, name.is_none(), "{case}");
            settled();
            if name.is_some() {
                continue;
            }
            let mut refused = |was| assert!(matches!(rig.change_commands(was, Vec::new()), Reply::Error { .. }), "{case}: written over");
            if !case.ends_with("for a moment") {
                for was in [Some(Vec::new()), None] {
                    refused(was);
                    assert_eq!(file(), commands, "{case}");
                }
            }
            put(THEIRS, &on("de"));
            refused(Some(Vec::new()));
            assert_eq!((command_keys(&rig), &written(commands_path())[0]["keys"][0]), (vec!["Cmd+Key4108".to_owned()], &"Cmd+Key4108".into()), "{case}");
            settled();
        }
    });
}

/// The settings, or the file they are a link to, are on a disk that takes its
/// time. A setting is saved while a thread looks whether their folder is still
/// there, with everything else done: the loop waited for the disk. The setting
/// stays, though the thread has the settings from before that ready.
#[test]
fn the_desktop_goes_on_while_the_folder_of_its_settings_is_looked_for() {
    use crate::desktop::SLOW_FOLDER;
    isolated("input_handler::keyboard_layout_tests::the_desktop_goes_on_while_the_folder_of_its_settings_is_looked_for", || {
        let folder = config_path().parent().unwrap().to_owned();
        let elsewhere = folder.with_file_name("elsewhere");
        for folder in [&elsewhere, &folder] {
            std::fs::create_dir_all(folder).unwrap();
        }
        let linked = elsewhere.canonicalize().unwrap().join("linked.json");
        for slow in [linked.parent().unwrap(), &folder] {
            std::fs::write(commands_path(), "[]").unwrap();
            if slow != folder {
                std::fs::write(&linked, OLD_COMMANDS).unwrap();
                std::os::unix::fs::symlink(&linked, config_path()).unwrap();
            } else {
                std::fs::write(config_path(), OLD_COMMANDS).unwrap();
            }
            *SLOW_FOLDER.0.lock().unwrap() = (Some(slow.to_owned()), false);
            let mut rig = Rig::start_at_once();
            rig.until("nobody looks for the folder", |_| SLOW_FOLDER.0.lock().unwrap().1);
            let (went_on, goes_on) = mpsc::channel();
            let answers = std::thread::spawn(move || {
                let waits = goes_on.recv_timeout(HANG_GUARD).is_err();
                SLOW_FOLDER.0.lock().unwrap().0 = None;
                SLOW_FOLDER.1.notify_all();
                waits
            });
            let settings = sent(&rig.state.told_settings(), &[("layout", "us".into())]);
            rig.state.set_settings(Settings { workspace_count: 7, ..settings });
            let _ = went_on.send(());
            assert!(!answers.join().unwrap(), "the loop waits for the disk");
            assert_eq!((in_settings(), written(config_path())["workspace_count"].as_u64()), (false, Some(7)), "{}", slow.display());
            drop(rig);
            std::fs::remove_file(config_path()).unwrap();
        }
    });
}

/// What a newer Olo has in a profile, or beside keys that wait for their
/// layout, stays when an earlier version's settings are brought up to date.
/// That makes the lists longer, as the profile in use is saved in one, or
/// shorter, as some keys wait no more: the whole list was written again then.
#[test]
fn what_a_newer_olo_has_in_a_list_stays_as_the_list_changes() {
    isolated("input_handler::keyboard_layout_tests::what_a_newer_olo_has_in_a_list_stays_as_the_list_changes", || {
        const LONG: &str = "184467440737095516161";
        std::fs::create_dir_all(config_path().parent().unwrap()).unwrap();
        let tidied = |settings: String| {
            std::fs::write(config_path(), settings).unwrap();
            drop(Rig::start());
            (std::fs::read_to_string(config_path()).unwrap(), written(config_path())["keyboard"].take())
        };
        let profile = |name: &str, keys: &str| format!(r#"{{"name":"{name}","later":{LONG},"shortcuts":{{"app.back":["{keys}"]}}}}"#);
        let both = [profile("One", "Cmd+F8"), profile("Two", "Cmd+BracketLeft")].join(",");
        let (text, keyboard) = tidied(format!(r#"{{"shortcuts":{{"overview":["Cmd+F7"]}},"keyboard":{{"layout":"de","profiles":[{both}]}}}}"#));
        let profiles: Vec<_> = keyboard["profiles"].as_array().unwrap().iter().map(|p| (p["name"].as_str().unwrap(), p["shortcuts"].clone())).collect();
        let keys = |id: &str, keys: &str| serde_json::json!({ id: [keys] });
        assert_eq!(profiles, [("One", keys("app.back", "Cmd+F8")), ("Two", keys("app.back", "Cmd+Key4122")), ("Mac (Customized)", keys("overview", "Cmd+F7"))]);
        assert_eq!(text.matches(LONG).count(), 2, "{text}");

        let waits = |layout: &str, id: &str, keys: &str, since: &str| format!(r#"{{"layout":"{layout}","variant":"","profile":"One","shortcut":"{id}","keys":"{keys}","since":{since}}}"#);
        let (german, mine) = (waits("de", "app.back", "Cmd+BracketLeft", "3"), waits("mine", "overview", "Cmd+Minus", LONG));
        let (text, keyboard) = tidied(format!(
            r#"{{"keyboard":{{"layout":"us","layout_from_computer":false,"profile":{{"name":"One","shortcuts":{{"app.back":["Cmd+BracketLeft"],"overview":["Cmd+Minus"]}}}},"recorded_on":[{german},{mine}]}}}}"#
        ));
        assert_eq!(keyboard["profile"]["shortcuts"], serde_json::json!({ "app.back": ["Cmd+Key4122"], "overview": ["Cmd+Minus"] }));
        assert_eq!(keyboard["recorded_on"], serde_json::from_str::<serde_json::Value>(&format!("[{mine}]")).unwrap());
        assert!(text.contains(LONG), "{text}");
    });
}

/// A newer Olo has a number beside a command that is longer than this one can
/// hold. It stays as it is written, beside the command and beside its keys
/// that wait for their layout, whoever writes the list: app_server as it
/// starts, or once the layout has come, or for a client. It was rounded, and
/// the settings no longer had it.
#[test]
fn a_number_too_long_for_this_olo_stays_with_its_command() {
    isolated("input_handler::keyboard_layout_tests::a_number_too_long_for_this_olo_stays_with_its_command", || {
        const SINCE: &str = "184467440737095516161";
        const WAITS: &str = "184467440737095516163";
        let mine = symbols_folder().join("mine");
        let waits = |layout: &str, keys: &str, since: &str| format!(r#"{{"layout":"{layout}","variant":"","keys":"{keys}","since":{since}}}"#);
        let settings = format!(
            r#"{{"keyboard":{{"layout":"us","commands":[{{"name":"Read","command":"/bin/true","keys":["Cmd+BracketLeft","Cmd+Minus"],"since":{SINCE},"recorded_on":[{},{}]}}]}}}}"#,
            waits("de", "Cmd+BracketLeft", "3"),
            waits("mine", "Cmd+Minus", WAITS)
        );
        let has = || {
            let text = std::fs::read_to_string(commands_path()).unwrap();
            [SINCE, WAITS].map(|number| text.matches(number).count())
        };
        let with_one = |rig: &Rig, keys: &str| [vec![CommandShortcut { keys: vec![keys.into()], ..new_command().remove(0) }], rig.state.commands.clone()].concat();
        for writes in ["as Olo starts", "once the layout has come", "for a client"] {
            std::fs::write(config_path(), &settings).unwrap();
            if writes != "as Olo starts" {
                // (Neither read nor written: it's a folder.)
                std::fs::create_dir(commands_path()).unwrap();
            }
            let mut rig = Rig::start();
            assert_eq!(command_keys(&rig), ["Cmd+Key4122, Cmd+Minus"], "{writes}");
            let _ = std::fs::remove_dir(commands_path());
            let come = |rig: &mut Rig| {
                std::fs::write(&mine, "xkb_symbols \"basic\" { include \"de(basic)\" };\n").unwrap();
                let settings = sent(&rig.state.told_settings(), &[("layout", "mine".into())]);
                rig.state.set_settings(settings);
                rig.until("the names were not written", |rig| commands_path().exists() && written(commands_path()) == serde_json::to_value(&rig.state.commands).unwrap());
            };
            match writes {
                "as Olo starts" => {
                    assert_eq!(has(), [1, 1], "{writes}");
                    come(&mut rig);
                }
                "for a client" => {
                    assert_eq!((rig.replace_commands(with_one(&rig, "Cmd+F9")), has()), (Reply::Ok, [1, 1]), "{writes}");
                    come(&mut rig);
                }
                _ => come(&mut rig),
            }
            assert_eq!((command_keys(&rig).last().unwrap().as_str(), has()), ("Cmd+Key4122, Cmd+Key4108", [1, 0]), "{writes}");
            assert_eq!((rig.replace_commands(with_one(&rig, "Cmd+F10")), has()), (Reply::Ok, [1, 0]), "{writes}, and then for a client");
            settled();
            drop(rig);
            for file in [&mine, &commands_path()] {
                std::fs::remove_file(file).unwrap();
            }
        }
    });
}

/// Such a number stays with its command also where a client gives that another
/// name and another program in one go, by its keys or because no other command
/// has the number. It was rounded. Two may have numbers that are one to this
/// Olo: each keeps its own as they change their keys with one another, and as
/// one gets whatever else the other has. Where
/// nothing says which of the two a command was, the change is refused and the
/// file stays as it is.
#[test]
fn a_command_changed_all_over_keeps_its_number_or_is_refused() {
    isolated("input_handler::keyboard_layout_tests::a_command_changed_all_over_keeps_its_number_or_is_refused", || {
        let row = |n: u32, keys: &str, more: &str| format!(r#"{{"name":"Read {n}","command":"/bin/true {n}","keys":["{keys}"],{more}}}"#);
        let theirs = [
            row(1, "Cmd+F7", r#""since":184467440737095516161,"kind":"book","recorded_on":[]"#),
            row(2, "Cmd+F8", r#""since":184467440737095516162,"kind":"page","recorded_on":[]"#),
            row(3, "Cmd+Minus", r#""recorded_on":[{"layout":"mine","variant":"","keys":"Cmd+Minus","since":184467440737095516163}]"#),
        ];
        std::fs::create_dir_all(config_path().parent().unwrap()).unwrap();
        std::fs::write(commands_path(), format!("[{}]", theirs.join(","))).unwrap();
        // The last digits of the numbers, by the names of the commands.
        let numbers = || {
            let text = std::fs::read_to_string(commands_path()).unwrap();
            let rows: Vec<Box<serde_json::value::RawValue>> = serde_json::from_str(&text).unwrap();
            let number = |row: &str| row.split("18446744073709551616").nth(1).and_then(|rest| rest.chars().next());
            let name = |row: &str| serde_json::from_str::<serde_json::Value>(row).unwrap()["name"].as_str().unwrap().to_owned();
            rows.iter().map(|row| (name(row.get()), number(row.get()))).collect::<Vec<_>>()
        };
        let are = |rows: &[(&str, char)]| rows.iter().map(|(name, number)| (name.to_string(), Some(*number))).collect::<Vec<_>>();
        let mut rig = Rig::start();
        let mut change = |change: &dyn Fn(&mut Vec<CommandShortcut>)| {
            let mut commands = rig.state.commands.clone();
            change(&mut commands);
            rig.replace_commands(commands) == Reply::Ok
        };
        let renamed = |c: &mut CommandShortcut, n: u32| (c.name, c.command) = (format!("Other {n}"), format!("/bin/true {}", n + 5));

        assert!(change(&|commands| {
            let [one, two, _] = &mut commands[..] else { panic!() };
            std::mem::swap(&mut one.keys, &mut two.keys);
        }));
        assert_eq!(numbers(), are(&[("Read 1", '1'), ("Read 2", '2'), ("Read 3", '3')]));
        // The first has all this Olo doesn't know as the second has it.
        assert!(change(&|commands| commands[0].others = commands[1].others.clone()));
        assert_eq!(numbers(), are(&[("Read 1", '1'), ("Read 2", '2'), ("Read 3", '3')]));
        // A client edits one field on a key still waiting for its layout.
        assert!(change(&|commands| {
            let key = &mut commands[2].recorded_on.as_mut().unwrap()[0];
            key.others.insert("kind".into(), "chapter".into());
        }));
        assert_eq!(numbers(), are(&[("Read 1", '1'), ("Read 2", '2'), ("Read 3", '3')]));
        assert_eq!(written(commands_path())[2]["recorded_on"][0]["kind"], "chapter");
        assert!(change(&|commands| (1..).zip(&mut commands[1..]).for_each(|(n, c)| renamed(c, n))));
        assert_eq!(numbers(), are(&[("Read 1", '1'), ("Other 1", '2'), ("Other 2", '3')]));

        let all_over = |c: &mut CommandShortcut| {
            renamed(c, 3);
            c.keys = vec!["Cmd+F9".into()];
        };
        let before = std::fs::read_to_string(commands_path()).unwrap();
        assert!(!change(&|commands| all_over(&mut commands[1])));
        assert_eq!(std::fs::read_to_string(commands_path()).unwrap(), before);
        assert!(change(&|commands| drop(commands.remove(0))));
        assert!(change(&|commands| all_over(&mut commands[0])));
        assert_eq!(numbers(), are(&[("Other 3", '2'), ("Other 2", '3')]));
        // Another that has no number goes, and the first gets its name.
        assert!(change(&|commands| commands.push(CommandShortcut { keys: vec!["Cmd+F10".into()], ..new_command().remove(0) })));
        assert!(change(&|commands| {
            let c = CommandShortcut { command: "/bin/true 9".into(), keys: vec!["Cmd+F11".into()], ..commands[0].clone() };
            commands[0] = CommandShortcut { name: commands.pop().unwrap().name, ..c };
        }));
        assert_eq!(numbers(), are(&[("New", '2'), ("Other 2", '3')]));
    });
}

/// Two commands have numbers that are one to this Olo, and a client changes
/// several commands in one go. Each number stays with the command that had it.
/// Where the command may have been either, the change is refused and the file
/// stays as it is: it got the number of another, or its own was rounded. Such
/// commands may be twins but for their keys, and one may have the same keys
/// waiting twice. Nothing is refused where the rows say the same, only with
/// other spaces.
#[test]
fn no_command_gets_the_number_of_another() {
    isolated("input_handler::keyboard_layout_tests::no_command_gets_the_number_of_another", || {
        let row = |(name, keys, more): (&str, &str, &str)| format!(r#"{{"name":"{name}","command":"/bin/true {name}","keys":["{keys}"],"recorded_on":[]{more}}}"#);
        let since = |n: u32, more: &str| format!(r#","since":18446744073709551616{n}{more}"#);
        let be = |c: &mut CommandShortcut, name: &str, program: &str, keys: &str| (c.name, c.command, c.keys) = (name.into(), format!("/bin/true {program}"), vec![keys.into()]);
        // The first goes, and the second is this by then. Or both are others.
        let becomes = |name, program, keys| {
            move |c: &mut Vec<CommandShortcut>| {
                c.remove(0);
                be(&mut c[0], name, program, keys);
            }
        };
        let both = |are: [(&'static str, &'static str); 2]| move |c: &mut Vec<CommandShortcut>| c.iter_mut().zip(are).for_each(|(c, (name, keys))| be(c, name, name, keys));
        let (one, two) = (since(1, ""), since(2, ""));
        let two_numbers = [("A", "Cmd+F7", one.as_str()), ("B", "Cmd+F8", two.as_str())];
        let of_a_kind = [since(1, r#","kind":"book""#), since(2, r#","kind":"book""#)];
        let of_a_kind = [("A", "Cmd+F7", of_a_kind[0].as_str()), ("B", "Cmd+F8", of_a_kind[1].as_str())];
        let twins = [("A", "Cmd+F7", one.as_str()), ("A", "Cmd+F8", two.as_str())];
        let parts = [since(1, "").replace("\"since\":", r#""later":{"b":1,"n":"#) + "}", since(2, "").replace("\"since\":", r#""later":{"b":1,"n":"#) + "}"];
        let parts = [("A", "Cmd+F7", parts[0].as_str()), ("B", "Cmd+F8", parts[1].as_str())];
        let copied = [("A", "Cmd+F7", r#","later":{"copied":1,"own":184467440737095516161}"#), ("B", "Cmd+F8", r#","later":{"copied":184467440737095516162,"own":184467440737095516162}"#)];
        let copy_one_field = |commands: &mut Vec<CommandShortcut>| {
            let value = commands[1].others["later"]["copied"].clone();
            commands[0].others.get_mut("later").unwrap()["copied"] = value;
        };
        // What changes, the commands before, the change, and the numbers' last
        // digits after it (None: it is refused).
        type Case<'a> = (&'a str, [(&'a str, &'a str, &'a str); 2], &'a dyn Fn(&mut Vec<CommandShortcut>), Option<&'a str>);
        let table: [Case<'_>; 14] = [
            ("the name and the program of one that has no number", [("A", "Cmd+F7", ""), two_numbers[1]], &becomes("A", "A", "Cmd+F8"), Some("2")),
            ("of one that has a number", two_numbers, &becomes("A", "A", "Cmd+F8"), None),
            ("the name of one of its kind", of_a_kind, &becomes("A", "C", "Cmd+F9"), None),
            ("the program of one of its kind", of_a_kind, &becomes("C", "A", "Cmd+F9"), None),
            ("its own key, and the name of another", two_numbers, &becomes("A", "C", "Cmd+F8"), None),
            ("the key that another had", two_numbers, &both([("A", "Cmd+F9"), ("C", "Cmd+F7")]), None),
            ("two have the key of one", two_numbers, &both([("C", "Cmd+F7"), ("D", "Cmd+F6")]), None),
            ("the keys of a twin", twins, &|c| c[1].keys = vec!["Cmd+F9".into()], Some("12")),
            ("the keys of both", twins, &|c| (0..2).for_each(|n| c[n].keys = vec![["Cmd+F9", "Cmd+F10"][n].into()]), None),
            ("one of two that look the same goes", [twins[0], ("A", "Cmd+F7", two.as_str())], &|c| drop(c.remove(0)), None),
            ("a part of what this Olo doesn't know", parts, &|c| c[1].others.get_mut("later").unwrap()["b"] = 2.into(), Some("12")),
            ("copy one field and keep the other", copied, &copy_one_field, Some("2122")),
            (
                "copy a field and rename the command",
                copied,
                &|rows| {
                    copy_one_field(rows);
                    rows[0].name = "Renamed".into();
                },
                Some("2122"),
            ),
            ("everything, and only spaces differ", [("A", "Cmd+F7", r#","later":{"a":1}"#), ("B", "Cmd+F8", r#","later":{ "a": 1 }"#)], &|c| be(&mut c[1], "C", "C", "Cmd+F9"), Some("--")),
        ];
        std::fs::create_dir_all(config_path().parent().unwrap()).unwrap();
        std::fs::write(config_path(), r#"{"keyboard":{"layout":"de","layout_from_computer":false}}"#).unwrap();
        let file = || std::fs::read_to_string(commands_path()).unwrap();
        let digits = |text: &str| -> String {
            let rows: Vec<Box<serde_json::value::RawValue>> = serde_json::from_str(text).unwrap();
            let digits = |row: &str| row.split("18446744073709551616").skip(1).map(|rest| rest.chars().next().unwrap()).collect::<String>();
            rows.iter().map(|row| digits(row.get())).map(|digits| if digits.is_empty() { "-".to_owned() } else { digits }).collect()
        };
        let mut rig = Rig::start();
        for (case, before, change, expected) in table {
            assert_eq!(rig.replace_commands(Vec::new()), Reply::Ok, "{case}: there are none");
            std::fs::write(commands_path(), format!("[{}]", before.map(row).join(","))).unwrap();
            assert!(matches!(rig.replace_commands(Vec::new()), Reply::Error { .. }), "{case}: those that are there are read");
            if case == "two have the key of one" {
                let mut both = rig.state.commands.clone();
                both[0].keys.push("Cmd+F6".into());
                assert_eq!(rig.replace_commands(both), Reply::Ok, "{case}");
            }
            let (had, mut commands) = (file(), rig.state.commands.clone());
            change(&mut commands);
            assert_eq!(rig.replace_commands(commands) == Reply::Ok, expected.is_some(), "{case}");
            match expected {
                Some(expected) => assert_eq!(digits(&file()), expected, "{case}"),
                None => assert_eq!(file(), had, "{case}"),
            }
            if case == "a part of what this Olo doesn't know" {
                // Reverting the edit makes the two rounded values equal.
                // The original digits still belong to different commands.
                let mut back = rig.state.commands.clone();
                back[1].others.get_mut("later").unwrap()["b"] = 1.into();
                back.reverse();
                assert_eq!(rig.replace_commands(back), Reply::Ok);
                assert_eq!(digits(&file()), "21");
                assert_eq!(written(commands_path())[0]["later"]["b"], 1);
            }
        }
        // Their keys get other names as they are brought up to date.
        drop(rig);
        let older = twins.map(row).join(",").replace(r#""recorded_on":[],"#, "").replace("Cmd+F7", "Cmd+Minus").replace("Cmd+F8", "Cmd+BracketLeft");
        let waits = |since: &str| format!(r#"{{"layout":"nowhere","variant":"","keys":"Cmd+F9"{since}}}"#);
        let twice = row(("C", "Cmd+F9", "")).replace("[]", &format!("[{},{}]", waits(&one), waits(&two)));
        std::fs::write(commands_path(), format!("[{older},{twice}]")).unwrap();
        assert_eq!((command_keys(&Rig::start()).join(" "), digits(&file()).as_str()), ("Cmd+Key4108 Cmd+Key4122 Cmd+F9".to_owned(), "1212"));
        assert_eq!(written(commands_path())[0]["keys"][0], "Cmd+Key4108");
    });
}

/// The folder of the settings is put aside, and a restored one has its name,
/// while a thread has it locked and waits for the disk the settings are on.
/// Preferences has the new one locked. A client's commands wait for that, and
/// for what Preferences puts there: they were written over it, by the lock on
/// the old folder. The thread leaves nothing in the old folder, and brings the
/// settings in the new one up to date. It waits for Preferences too where the
/// settings are a link in both, to a file in a folder that stays. If that one
/// is another by then, the settings in it are the ones brought up to date.
#[test]
fn a_folder_in_the_place_of_the_locked_one_is_not_locked_yet() {
    isolated("input_handler::keyboard_layout_tests::a_folder_in_the_place_of_the_locked_one_is_not_locked_yet", || {
        const RESTORED: &str = r#"[{"name":"Restored","command":"/bin/true","keys":["Cmd+F8"],"recorded_on":[]}]"#;
        let path = config_path();
        let folder = path.parent().unwrap();
        let aside = folder.with_file_name("aside");
        std::fs::create_dir_all(folder).unwrap();
        std::fs::write(&path, OLD_COMMANDS).unwrap();
        std::fs::write(commands_path(), "{").unwrap();
        let mut rig = Rig::start();
        std::fs::write(commands_path(), "[]").unwrap();
        let first = hold_settings_read();
        assert_eq!(rig.replace_commands(new_command()), Reply::Ok);
        let ours = std::fs::read_to_string(commands_path()).unwrap();
        // (It reads them once to know what they say, and again with the folder
        // locked.)
        let release = first();
        let second = hold_settings_read();
        release.send(()).unwrap();
        wait_for_a_draft();
        let release = second();

        std::fs::rename(folder, &aside).unwrap();
        std::fs::create_dir(folder).unwrap();
        std::fs::write(&path, OLD_COMMANDS).unwrap();
        std::fs::write(commands_path(), &ours).unwrap();
        let held = std::fs::File::open(folder).unwrap();
        held.lock().unwrap();
        let (conn, peer) = crate::ipc::Conn::test_pair();
        let was = Some(rig.state.commands.clone());
        assert_eq!(rig.state.handle_ipc(Request::SetCommands { commands: Vec::new(), was, recorded: Vec::new() }, &conn), None);
        rig.until("the commands don't wait for Preferences", |_| {
            assert_eq!(std::fs::read_to_string(commands_path()).unwrap(), ours, "the folder is Preferences'");
            waits_for_a_lock()
        });
        std::fs::write(commands_path(), RESTORED).unwrap();
        drop(held);
        assert!(matches!(read_reply(&mut rig, &peer), Reply::Error { .. }));
        assert_eq!((command_keys(&rig), std::fs::read_to_string(commands_path()).unwrap().as_str()), (vec!["Cmd+F8".to_owned()], RESTORED));

        release.send(()).unwrap();
        assert!(!in_settings(), "the settings that are there now");
        assert_eq!((drafts(), drafts_in(&aside)), (0, 0));
        drop(rig);

        let elsewhere = folder.with_file_name("elsewhere");
        let linked = elsewhere.join("linked.json");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::write(&linked, OLD_COMMANDS).unwrap();
        let put = || {
            std::fs::create_dir(folder).unwrap();
            std::os::unix::fs::symlink(&linked, &path).unwrap();
            std::fs::write(commands_path(), "[]").unwrap();
            let held = std::fs::File::open(folder).unwrap();
            held.lock().unwrap();
            held
        };
        std::fs::remove_dir_all(&aside).unwrap();
        std::fs::remove_dir_all(folder).unwrap();
        let old = put();
        let mut rig = Rig::start_at_once();
        rig.until("the settings don't wait for Preferences", |_| waits_for_a_lock());
        std::fs::rename(folder, &aside).unwrap();
        let new = put();
        drop(old);
        rig.until("they don't wait for it in the new folder", |_| {
            assert_eq!(std::fs::read_to_string(&linked).unwrap(), OLD_COMMANDS, "the folder is Preferences'");
            waits_for_a_lock()
        });
        let before = elsewhere.with_file_name("before");
        std::fs::rename(&elsewhere, &before).unwrap();
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::write(&linked, OLD_COMMANDS).unwrap();
        drop(new);
        assert!(!in_settings(), "the settings that the link leads to");
        assert_eq!(std::fs::read_to_string(before.join("linked.json")).unwrap(), OLD_COMMANDS);
        assert_eq!((drafts_in(&elsewhere), drafts_in(&before)), (0, 0));
    });
}

/// Whether a thread of this process waits for a lock on a file or folder.
fn waits_for_a_lock() -> bool {
    let me = std::process::id().to_string();
    let locks = std::fs::read_to_string("/proc/locks").unwrap();
    locks.lines().map(|lock| lock.split_whitespace().collect::<Vec<_>>()).any(|lock| lock.get(1) == Some(&"->") && lock.get(5) == Some(&me.as_str()))
}

/// The programs of the commands are looked for on a disk that takes its time,
/// and others are put in their file before it answers, or a client saves
/// others. What it says of the first ones' programs isn't taken for the
/// others': a command that can be run had no keys until the next start.
#[test]
fn a_slow_disk_says_nothing_of_the_commands_that_came_since() {
    use crate::desktop::{COMMANDS_CHECKED, SLOW_PROGRAMS};
    isolated("input_handler::keyboard_layout_tests::a_slow_disk_says_nothing_of_the_commands_that_came_since", || {
        let row = |command: &str, keys: &str| vec![CommandShortcut { name: "Read".into(), command: command.into(), keys: vec![keys.into()], recorded_on: Some(Vec::new()), ..Default::default() }];
        let (first, second) = (row("/gone", "Cmd+F7"), row("/bin/true", "Cmd+F8"));
        let answers = |rig: &mut Rig, of: &[CommandShortcut]| {
            let before = COMMANDS_CHECKED.load(Ordering::SeqCst);
            SLOW_PROGRAMS.0.lock().unwrap().retain(|slow| *slow != of[0].command);
            SLOW_PROGRAMS.1.notify_all();
            rig.until("the disk's answer was not taken in", |_| COMMANDS_CHECKED.load(Ordering::SeqCst) > before);
            rig.step();
        };
        let put = |commands: &[CommandShortcut]| std::fs::write(commands_path(), serde_json::to_string(commands).unwrap()).unwrap();
        std::fs::create_dir_all(commands_path().parent().unwrap()).unwrap();
        for saved in [false, true] {
            put(&first);
            *SLOW_PROGRAMS.0.lock().unwrap() = [&first, &second].into_iter().take(if saved { 1 } else { 2 }).map(|c| c[0].command.clone()).collect();
            let mut rig = Rig::start();
            rig.step();
            if saved {
                assert_eq!(rig.replace_commands(second.clone()), Reply::Ok);
                answers(&mut rig, &first);
            } else {
                put(&second);
                assert!(matches!(rig.replace_commands(Vec::new()), Reply::Error { .. }));
                answers(&mut rig, &first);
                answers(&mut rig, &second);
            }
            assert_eq!(rig.state.told_settings().keyboard.command_keys, ["Cmd+F8"], "saved by a client: {saved}");
        }
    });
}

/// Preferences from an earlier release leaves out what it doesn't know a
/// command has: what a newer Olo keeps with it or with keys that wait for
/// their layout, and which those are. They stay with the command, whichever
/// others have its name, and don't go to one that is given its keys.
#[test]
fn an_earlier_preferences_leaves_a_command_what_it_does_not_know() {
    isolated("input_handler::keyboard_layout_tests::an_earlier_preferences_leaves_a_command_what_it_does_not_know", || {
        std::fs::create_dir_all(config_path().parent().unwrap()).unwrap();
        std::fs::write(config_path(), r#"{"keyboard":{"layout":"mine"}}"#).unwrap();
        let theirs = r#"[{"name":"Read","command":"/bin/true 1","keys":["Cmd+Minus"],"category":"book","recorded_on":[{"layout":"mine","variant":"","keys":"Cmd+Minus","since":3}]},{"name":"Read","command":"/bin/true 2","keys":["Cmd+F9"],"category":"page"}]"#;
        std::fs::write(commands_path(), theirs).unwrap();
        let row = |n: usize, keys: &str| CommandShortcut { name: "Read".into(), command: format!("/bin/true {n}"), keys: vec![keys.into()], ..Default::default() };
        let mut rig = Rig::start();
        // A third.
        assert_eq!(rig.replace_commands(vec![row(3, "Cmd+F10"), row(1, "Cmd+Minus"), row(2, "Cmd+F9")]), Reply::Ok);
        let has = || written(commands_path()).as_array().unwrap().iter().map(|c| (c["category"].clone(), c["recorded_on"].clone())).collect::<Vec<_>>();
        let waits = |keys: &str| serde_json::json!([{ "layout": "mine", "variant": "", "keys": keys }]);
        let none = serde_json::json!([]);
        let since = serde_json::json!([{ "layout": "mine", "variant": "", "keys": "Cmd+Minus", "since": 3 }]);
        assert_eq!(has(), [(serde_json::Value::Null, none.clone()), ("book".into(), since), ("page".into(), waits("Cmd+F9"))]);
        // The first two go, and the last has the second's keys.
        assert_eq!(rig.replace_commands(vec![row(2, "Cmd+Minus")]), Reply::Ok);
        assert_eq!(has(), [("page".into(), none.clone())]);

        // Of some with one name and one program, those that nobody changed
        // keep their own: a new one is first in the list, and two have the
        // same key.
        let alike = |keys: &[&str]| CommandShortcut { keys: keys.iter().map(|k| k.to_string()).collect(), ..row(1, "") };
        let theirs = [(["Cmd+F7", "Cmd+F8"].as_slice(), "book"), (&["Cmd+F8"], "page"), (&[], "card")];
        let theirs: Vec<_> = theirs.iter().map(|(keys, category)| serde_json::json!({ "name": "Read", "command": "/bin/true 1", "keys": keys, "category": category, "recorded_on": [] })).collect();
        drop(rig);
        std::fs::write(commands_path(), serde_json::to_string(&theirs).unwrap()).unwrap();
        let mut rig = Rig::start();
        assert_eq!(rig.replace_commands(vec![alike(&["Cmd+F9"]), alike(&[]), alike(&["Cmd+F8"]), alike(&["Cmd+F7", "Cmd+F8"])]), Reply::Ok);
        assert_eq!(has(), [(serde_json::Value::Null, none.clone()), ("card".into(), none.clone()), ("page".into(), none.clone()), ("book".into(), none)]);
    });
}

/// The settings and the command shortcuts that an older release left in them
/// come of one reading as Olo starts. The settings were written over once they
/// had been read, and a second reading that failed lost the commands. (A
/// thread that takes them out later reads for itself.)
#[test]
fn commands_come_with_the_settings_that_were_read() {
    isolated("input_handler::keyboard_layout_tests::commands_come_with_the_settings_that_were_read", || {
        let path = config_path();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, OLD_COMMANDS).unwrap();
        // Whoever opens it first reads the settings, and the next nothing.
        let first = hold_settings_read();
        let change = std::thread::spawn(move || {
            let release = first();
            std::fs::write(path, "").unwrap();
            release.send(()).unwrap();
        });
        let rig = Rig::start_at_once();
        change.join().unwrap();
        assert_eq!(command_keys(&rig), ["Cmd+Key4108"]);
        assert_eq!(written(commands_path())[0]["keys"][0], "Cmd+Key4108");
    });
}

/// The layout someone recorded their shortcuts on can't be loaded just after
/// the upgrade: a file of their own that is on a disk not there yet. They
/// have a US keyboard then, and their shortcuts stay on its keys. Chosen
/// again once it is there, the layout loads, and the shortcuts are on the
/// keys they were recorded on. Keys given meanwhile stay as they were given:
/// beside others of the same shortcut, in another profile, to another
/// command.
#[test]
fn shortcuts_wait_for_the_layout_they_were_recorded_on() {
    isolated("input_handler::keyboard_layout_tests::shortcuts_wait_for_the_layout_they_were_recorded_on", || {
        let symbols = symbols_folder();
        let mine = r#"{"name":"Mine","shortcuts":{"app.back":["Cmd+BracketLeft"],"overview":["Cmd+Slash","Cmd+Minus"]}}"#;
        std::fs::write(config_path(), format!(r#"{{"keyboard":{{"layout":"mine","profile":{mine},"profiles":[{mine},{{"name":"Other"}}]}}}}"#)).unwrap();
        std::fs::write(commands_path(), r#"[{"name":"Read","command":"/bin/true","keys":["Cmd+Minus","Cmd+Semicolon"]}]"#).unwrap();
        // What each profile has.
        let has = |rig: &Rig| {
            let k = &rig.state.settings.keyboard;
            let profiles = std::iter::once(&k.profile).chain(&k.profiles);
            profiles.map(|p| format!("{}: {:?}", p.name, p.shortcuts)).collect::<Vec<_>>().join("\n").replace('"', "")
        };

        let mut rig = Rig::start();
        let before = "Mine: {app.back: [Cmd+BracketLeft], overview: [Cmd+Slash, Cmd+Minus]}";
        assert_eq!((has(&rig), command_keys(&rig)), (format!("{before}\n{before}\nOther: {{}}"), vec!["Cmd+Minus, Cmd+Semicolon".to_owned()]));
        // A backup comes back that has a profile with the same keys, recorded
        // on this keyboard: it isn't among those it says wait.
        let mut settings = rig.state.told_settings();
        let later = [("app.back".to_owned(), vec!["Cmd+BracketLeft".to_owned()])].into();
        settings.keyboard.profiles.push(olo_protocol::KeyboardProfile { name: "Later".into(), shortcuts: later, ..Default::default() });
        rig.state.set_settings(settings);
        // An older Preferences leaves out what waits. It gives one shortcut
        // other keys, saves the profile under another name too, and records
        // in one that had nothing.
        let mut change = |change: &dyn Fn(&mut olo_protocol::KeyboardSettings)| {
            let mut settings = sent(&rig.state.told_settings(), &[("recorded_on", serde_json::Value::Null)]);
            change(&mut settings.keyboard);
            settings.keyboard.save_profile();
            rig.state.set_settings(settings);
        };
        let record = |k: &mut olo_protocol::KeyboardSettings, id: &str, keys: &[&str]| k.profile.shortcuts.insert(id.into(), keys.iter().map(|k| k.to_string()).collect());
        change(&|k| drop(record(k, "overview", &["Cmd+Semicolon", "Cmd+Minus"])));
        change(&|k| k.profile.name = "Copy".into());
        change(&|k| {
            k.pick_profile("Other");
            record(k, "app.back", &["Cmd+BracketLeft"]);
        });
        // Taken away and given again: that is another shortcut.
        change(&|k| {
            k.pick_profile("Copy");
            record(k, "app.back", &[]);
        });
        change(&|k| drop(record(k, "app.back", &["Cmd+BracketLeft"])));
        // One command is called something else and has the second of its keys
        // yet, and the first is another's.
        let command = |name: &str, command: &str, keys: &str| CommandShortcut { name: name.into(), command: command.into(), keys: vec![keys.into()], ..Default::default() };
        assert_eq!(rig.replace_commands(vec![command("Write", "/bin/false", "Cmd+Minus"), command("Read Aloud", "/bin/true", "Cmd+Semicolon")]), Reply::Ok);
        drop(rig);

        let mut rig = Rig::start();
        assert_eq!(rig.state.layout_in_use[0], "us");
        std::fs::write(symbols.join("mine"), "xkb_symbols \"basic\" { include \"de(basic)\" };\n").unwrap();
        rig.state.load_layout();
        assert!(rig.state.layout_in_use[0] == "mine" && typed(&mut rig) == crate::letters::layouts(&xkb_keymap("de", "")), "chosen again, it wasn't loaded");
        let (copy, other) = ("Copy: {app.back: [Cmd+BracketLeft], overview: [Cmd+Semicolon, Cmd+Key4108]}", "Other: {app.back: [Cmd+BracketLeft]}\nLater: {app.back: [Cmd+BracketLeft]}");
        for start in ["the same", "another", "a third"] {
            assert_eq!(has(&rig), format!("{copy}\nMine: {{app.back: [Cmd+Key4122], overview: [Cmd+Semicolon, Cmd+Key4108]}}\n{other}\n{copy}"), "{start} start");
            assert_eq!(command_keys(&rig), ["Cmd+Minus", "Cmd+BracketLeft"], "{start} start");
            drop(rig);
            rig = Rig::start();
        }
        assert_eq!(rig.state.settings.keyboard.recorded_on, None);
    });
}

/// Keys that the person gives something while an older shortcut waits for its
/// layout stay theirs. The older one would come to them: it keeps the name it
/// had, for good, and so does a third that would come to that one's. The
/// others are on their keys from then on, also when the layout is gone at the
/// next start, and when a client saves what it was told before. Two commands
/// had the same keys, one did nothing, and no change could be saved.
#[test]
fn a_newer_shortcut_keeps_its_keys_from_those_that_waited() {
    isolated("input_handler::keyboard_layout_tests::a_newer_shortcut_keeps_its_keys_from_those_that_waited", || {
        let symbols = symbols_folder();
        let ids = ["tile-left", "tile-right", "tile-top", "tile-bottom", "zoom"];
        for (like, waiting, newer, then) in [
            ("de(basic)", ["Cmd+Semicolon", "Cmd+Minus", "Cmd+Y", "Cmd+Z"], "Cmd+BracketLeft", ["Cmd+Semicolon", "Cmd+Key4108", "Cmd+Z", "Cmd+Y"]),
            // (The first keeps ; from the second.)
            ("us(dvorak)", ["Cmd+Semicolon", "Cmd+Z", "Cmd+J", "Cmd+H"], "Cmd+S", ["Cmd+Semicolon", "Cmd+Z", "Cmd+H", "Cmd+D"]),
        ] {
            let shortcuts: serde_json::Map<_, _> = ids.iter().zip(waiting).map(|(id, keys)| (id.to_string(), serde_json::json!([keys]))).collect();
            std::fs::write(config_path(), serde_json::json!({ "keyboard": { "layout": "mine", "profile": { "name": "Mine", "shortcuts": shortcuts } } }).to_string()).unwrap();
            // (Two have the same name.)
            let row = |name: &str, n: usize, keys: &str| CommandShortcut { name: name.into(), command: format!("/bin/true {n}"), keys: vec![keys.into()], ..Default::default() };
            let rows: Vec<_> = waiting.iter().enumerate().map(|(n, keys)| serde_json::json!({ "name": "Read", "command": format!("/bin/true {n}"), "keys": [keys] })).collect();
            std::fs::write(commands_path(), serde_json::to_string(&rows).unwrap()).unwrap();
            let in_profile = |rig: &Rig| ids.map(|id| rig.state.settings.keyboard.profile.shortcuts[id].join(", "));

            // One gets another name, from a Preferences that knows nothing of
            // what waits.
            let mut rig = Rig::start();
            let mut commands: Vec<_> = waiting.iter().enumerate().map(|(n, keys)| row(if n == 1 { "Read Aloud" } else { "Read" }, n, keys)).collect();
            commands.push(row("Newer", 4, newer));
            assert_eq!(rig.replace_commands(commands), Reply::Ok);
            let mut settings = rig.state.told_settings();
            settings.keyboard.record("zoom", newer.parse().ok());
            rig.state.set_settings(settings);

            let mut told = rig.state.commands.clone();
            std::fs::write(symbols.join("mine"), format!("xkb_symbols \"basic\" {{ include \"{like}\" }};\n")).unwrap();
            rig.state.load_layout();
            let keys: Vec<_> = then.into_iter().chain([newer]).map(str::to_owned).collect();
            assert_eq!((command_keys(&rig), in_profile(&rig).to_vec()), (keys.clone(), keys.clone()), "{like}");
            // A thread writes them.
            rig.until(&format!("{like}: the names were not written"), |_| [1, 3].iter().all(|&n| written(commands_path())[n]["keys"][0] == then[n]));
            std::fs::remove_file(symbols.join("mine")).unwrap();
            drop(rig);
            let mut rig = Rig::start();
            assert_eq!((command_keys(&rig), in_profile(&rig).to_vec()), (keys.clone(), keys.clone()), "{like}: gone at the next start");

            // It is there again, and Preferences saves what it was told
            // before, with one more.
            std::fs::write(symbols.join("mine"), format!("xkb_symbols \"basic\" {{ include \"{like}\" }};\n")).unwrap();
            rig.state.load_layout();
            told[1].name = "Read Slowly".into();
            told.push(row("One More", 5, "Cmd+F9"));
            assert_eq!(rig.replace_commands(told), Reply::Ok);
            let all = [keys.clone(), vec!["Cmd+F9".into()]].concat();
            assert_eq!(command_keys(&rig), all, "{like}: saved again");
            drop(rig);
            // The newer one goes. Nothing comes to its keys by itself.
            let mut rig = Rig::start();
            assert_eq!(command_keys(&rig), all);
            let mut commands = rig.state.commands.clone();
            commands.remove(4);
            assert_eq!(rig.replace_commands(commands), Reply::Ok);
            drop(rig);
            assert_eq!(command_keys(&Rig::start()), [then.map(str::to_owned).to_vec(), vec!["Cmd+F9".into()]].concat(), "{like}: without the newer one");
            std::fs::remove_file(symbols.join("mine")).unwrap();
        }
    });
}

/// The layout that a command waits for is chosen, and then another, while a
/// save is under way that was made of the commands as they were, or before
/// it. The command has its new name whatever becomes of the save: it had its
/// old one again, and waited for good.
#[test]
fn a_save_from_before_a_layout_came_and_went_keeps_the_names_it_gave() {
    isolated("input_handler::keyboard_layout_tests::a_save_from_before_a_layout_came_and_went_keeps_the_names_it_gave", || {
        let mine = symbols_folder().join("mine");
        for (under_way, program) in [(false, "/bin/true"), (true, "/bin/true"), (true, "/nowhere")] {
            std::fs::write(config_path(), r#"{"keyboard":{"layout":"mine"}}"#).unwrap();
            std::fs::write(commands_path(), r#"[{"name":"Read","command":"/bin/true","keys":["Cmd+Minus"]}]"#).unwrap();
            let mut rig = Rig::start();
            let write = CommandShortcut { name: "Write".into(), command: program.into(), keys: vec!["Cmd+F9".into()], ..Default::default() };
            let was = Some(rig.state.commands.clone());
            let commands = [rig.state.commands.clone(), vec![write]].concat();
            std::fs::write(&mine, "xkb_symbols \"basic\" { include \"de(basic)\" };\n").unwrap();
            let come_and_go = |rig: &mut Rig| {
                rig.state.load_layout();
                assert_eq!(rig.state.layout_in_use[0], "mine");
                let settings = sent(&rig.state.told_settings(), &[("layout", "us".into())]);
                rig.state.set_settings(settings);
                assert_eq!(rig.state.layout_in_use[0], "us");
            };
            let said = if under_way {
                let (conn, peer) = crate::ipc::Conn::test_pair();
                assert_eq!(rig.state.handle_ipc(Request::SetCommands { commands, was, recorded: Vec::new() }, &conn), None);
                come_and_go(&mut rig);
                read_reply(&mut rig, &peer)
            } else {
                come_and_go(&mut rig);
                rig.change_commands(was, commands)
            };
            let saves = program == "/bin/true";
            let keys = ["Cmd+Key4108", "Cmd+F9"];
            let keys = if saves { &keys[..] } else { &keys[..1] };
            assert_eq!((said == Reply::Ok, command_keys(&rig)), (saves, keys.iter().map(|k| k.to_string()).collect()), "{program}, under way: {under_way}");
            rig.until("the names were not written", |rig| written(commands_path()) == serde_json::to_value(&rig.state.commands).unwrap());
            std::fs::remove_file(&mine).unwrap();
            drop(rig);
            assert_eq!(command_keys(&Rig::start()), keys, "{program}, under way: {under_way}, after a restart");
        }
    });
}

/// Two clients read a command that waits for its layout. The layout comes,
/// and the first client's person records the keys again that the command
/// has by then: that is a change, though the command is called the same.
/// The second client's was made of the command as it waited, and is
/// refused: it was saved over the first's. So it is where the command had
/// other keys in between, also where another command had its own meanwhile,
/// and the first client had never seen it wait. Where the keys had their name
/// already, that client says that they were recorded. The loop doesn't compare
/// the lists for that. Long ones held up every key and frame.
#[test]
fn keys_recorded_again_are_a_change_to_who_read_them_before() {
    isolated("input_handler::keyboard_layout_tests::keys_recorded_again_are_a_change_to_who_read_them_before", || {
        let mine = symbols_folder().join("mine");
        std::fs::write(config_path(), r#"{"keyboard":{"layout":"mine"}}"#).unwrap();
        std::fs::write(commands_path(), r#"[{"name":"Read","command":"/bin/true","keys":["Cmd+Minus"]}]"#).unwrap();
        let mut rig = Rig::start();
        let read = rig.state.commands.clone();
        std::fs::write(&mine, "xkb_symbols \"basic\" { include \"de(basic)\" };\n").unwrap();
        rig.state.load_layout();
        let called = |name: &str| vec![CommandShortcut { name: name.into(), ..read[0].clone() }];
        assert_eq!(rig.change_commands(Some(read.clone()), called("Read Aloud")), Reply::Ok, "a name its layout gave it is no change");
        let again = CommandShortcut { keys: vec!["Cmd+Key4108".into()], recorded_on: Some(Vec::new()), ..called("Read Aloud")[0].clone() };
        assert_eq!(rig.change_commands(Some(called("Read Aloud")), vec![again.clone()]), Reply::Ok);
        let (conn, peer) = crate::ipc::Conn::test_pair();
        let request = Request::SetCommands { commands: called("Speak"), was: Some(called("Read Aloud")), recorded: Vec::new() };
        assert_eq!(rig.state.handle_ipc(request, &conn), None, "compared on the loop");
        assert!(matches!(read_reply(&mut rig, &peer), Reply::Error { .. }));
        assert_eq!(rig.state.commands, [again]);

        std::fs::remove_file(&mine).unwrap();
        std::fs::write(commands_path(), serde_json::to_string(&read).unwrap()).unwrap();
        drop(rig);
        let mut rig = Rig::start();
        assert_eq!(rig.state.commands, read);
        std::fs::write(&mine, "xkb_symbols \"basic\" { include \"de(basic)\" };\n").unwrap();
        rig.state.load_layout();
        let named = rig.state.commands.clone();
        for keys in ["Cmd+F7", "Cmd+Key4108"] {
            let next = vec![CommandShortcut { keys: vec![keys.into()], ..named[0].clone() }];
            assert_eq!(rig.change_commands(Some(rig.state.commands.clone()), next), Reply::Ok, "{keys}");
        }
        assert!(matches!(rig.change_commands(Some(read.clone()), Vec::new()), Reply::Error { .. }), "by way of other keys");
        assert_eq!(rig.state.commands, named);

        std::fs::remove_file(&mine).unwrap();
        let read = vec![read[0].clone(), CommandShortcut { recorded_on: Some(Vec::new()), ..new_command().remove(0) }];
        std::fs::write(commands_path(), serde_json::to_string(&read).unwrap()).unwrap();
        drop(rig);
        let mut rig = Rig::start();
        std::fs::write(&mine, "xkb_symbols \"basic\" { include \"de(basic)\" };\n").unwrap();
        rig.state.load_layout();
        let named = rig.state.commands.clone();
        let mut swapped = named.clone();
        (swapped[0].keys, swapped[1].keys) = (named[1].keys.clone(), named[0].keys.clone());
        for next in [swapped, named.clone()] {
            assert_eq!(rig.change_commands(Some(rig.state.commands.clone()), next), Reply::Ok);
        }
        assert!(matches!(rig.change_commands(Some(read.clone()), read[1..].to_vec()), Reply::Error { .. }), "by way of another command");
        assert_eq!(rig.state.commands, named);

        // Nothing says that these were recorded again but the client.
        std::fs::remove_file(&mine).unwrap();
        std::fs::write(commands_path(), serde_json::to_string(&read).unwrap()).unwrap();
        drop(rig);
        let mut rig = Rig::start();
        std::fs::write(&mine, "xkb_symbols \"basic\" { include \"de(basic)\" };\n").unwrap();
        rig.state.load_layout();
        let (conn, peer) = crate::ipc::Conn::test_pair();
        let request = Request::SetCommands { commands: named.clone(), was: Some(named.clone()), recorded: vec!["Cmd+Key4108".into()] };
        assert_eq!((rig.state.handle_ipc(request, &conn), read_reply(&mut rig, &peer)), (None, Reply::Ok));
        assert!(matches!(rig.change_commands(Some(read.clone()), read[1..].to_vec()), Reply::Error { .. }), "by the same name");
        assert_eq!(rig.state.commands, named);
    });
}

/// Two commands wait for a layout each and would come to the same keys. The
/// one whose layout came first has them, also when both came while commands
/// were being saved: the first by the alphabet had them then. Once they are
/// named clients are told, though no key that starts a program is another by
/// then: Preferences showed the old names, and refused the next change.
/// Meanwhile a change of the repeat rate has no key read again.
#[test]
fn layouts_that_come_during_a_save_name_commands_in_the_order_they_came() {
    use std::os::fd::AsRawFd;
    isolated("input_handler::keyboard_layout_tests::layouts_that_come_during_a_save_name_commands_in_the_order_they_came", || {
        let symbols = symbols_folder();
        // (Z and another letter have changed places.)
        let types_z = |key: &str, z: &str| format!("xkb_symbols \"basic\" {{ include \"us(basic)\" key <{key}> {{ [ z, Z ] }}; key <AB01> {{ [ {z}, {} ] }}; }};\n", z.to_uppercase());
        for save in [None, Some("done"), Some("refused")] {
            std::fs::write(config_path(), "{}").unwrap();
            let waits = |on: &str, keys: &str| serde_json::json!({ "name": on, "command": "/gone", "keys": [keys], "recorded_on": [{ "layout": on, "variant": "", "keys": keys }] });
            std::fs::write(commands_path(), serde_json::json!([waits("after", "Cmd+Y"), waits("before", "Cmd+J")]).to_string()).unwrap();
            let mut rig = Rig::start();
            rig.wait_for_commands();
            for (layout, key, z) in [("after", "AD06", "y"), ("before", "AC07", "j")] {
                std::fs::write(symbols.join(layout), types_z(key, z)).unwrap();
            }
            let (listens, hears) = crate::ipc::Conn::test_pair();
            assert_eq!(rig.state.handle_ipc(Request::SubscribeTo { events: vec![olo_protocol::EventKind::Settings] }, &listens), Some(Reply::Ok));
            let (conn, peer) = crate::ipc::Conn::test_pair();
            if let Some(save) = save {
                let new = CommandShortcut { name: "New".into(), command: "/nowhere".into(), keys: vec!["Cmd+F9".into()], ..Default::default() };
                let commands = rig.state.commands.iter().cloned().chain((save == "refused").then_some(new)).collect();
                assert_eq!(rig.state.handle_ipc(Request::SetCommands { commands, was: None, recorded: Vec::new() }, &conn), None);
            }
            let set = |rig: &mut Rig, key: &str, value: serde_json::Value| {
                let settings = sent(&rig.state.told_settings(), &[(key, value)]);
                rig.state.set_settings(settings);
            };
            for layout in ["before", "after"] {
                set(&mut rig, "layout", layout.into());
                assert_eq!(rig.state.layout_in_use[0], layout);
            }
            if let Some(save) = save {
                let read = || crate::letters::READ.with(std::cell::Cell::get);
                let before = read();
                for rate in 30..33 {
                    set(&mut rig, "repeat_rate_hz", rate.into());
                }
                assert_eq!((read(), rig.state.layouts_to_name.len()), (before, 2), "read again for the repeat rate");
                assert_eq!(command_keys(&rig), ["Cmd+Y", "Cmd+J"], "{save}: named before the save is over");
                let mut said = [0; 4096];
                while crate::test_panels::ready(hears.as_raw_fd(), 0) {
                    assert!((&hears).read(&mut said).unwrap() > 0);
                }
                assert_eq!(read_reply(&mut rig, &peer) == Reply::Ok, save == "done");
                assert!(crate::test_panels::ready(hears.as_raw_fd(), 0), "{save}: nobody is told");
            }
            assert_eq!(command_keys(&rig), ["Cmd+Y", "Cmd+Z"], "{save:?}");
            // (The next round's file is this one's again: a thread that had
            // yet to write these names would write them there.)
            rig.until("the names were not written", |rig| written(commands_path()) == serde_json::to_value(&rig.state.commands).unwrap());
            for layout in ["after", "before"] {
                std::fs::remove_file(symbols.join(layout)).unwrap();
            }
        }
    });
}

/// Two commands wait for a layout each, and both are there when the person
/// chooses one. The file has what the commands are called now and no more:
/// the other's was named in it alone, so a restart moved that to other keys.
/// Once another program has taken the file away, names don't bring it back,
/// nor do those that the thread gets to only when app_server has read that it
/// is gone: they did, with every command that was in it.
#[test]
fn commands_are_named_in_their_file_as_they_are_named_here() {
    use crate::desktop::{NAMES_DONE, NAMES_HELD};
    isolated("input_handler::keyboard_layout_tests::commands_are_named_in_their_file_as_they_are_named_here", || {
        let symbols = symbols_folder();
        let waits = |on: &str, keys: &str| serde_json::json!({ "name": on, "command": "/bin/true", "keys": [keys], "recorded_on": [{ "layout": on, "variant": "", "keys": keys }] });
        for read_first in [false, true] {
            std::fs::write(config_path(), r#"{"keyboard":{"layout":"one"}}"#).unwrap();
            std::fs::write(commands_path(), serde_json::json!([waits("one", "Cmd+Minus"), waits("two", "Cmd+Semicolon")]).to_string()).unwrap();
            let mut rig = Rig::start();
            for layout in ["one", "two"] {
                std::fs::write(symbols.join(layout), "xkb_symbols \"basic\" { include \"de(basic)\" };\n").unwrap();
            }
            // Until the thread that writes the names of each has been there.
            let done = NAMES_DONE.load(Ordering::SeqCst);
            let named = |rig: &mut Rig, layouts: usize| {
                rig.until(&format!("no thread wrote the names of {layouts}"), |_| NAMES_DONE.load(Ordering::SeqCst) >= done + layouts);
            };
            rig.state.load_layout();
            assert_eq!((rig.state.layout_in_use[0].as_str(), command_keys(&rig)), ("one", vec!["Cmd+Key4108".to_owned(), "Cmd+Semicolon".to_owned()]));
            named(&mut rig, 1);
            assert_eq!(written(commands_path()), serde_json::to_value(&rig.state.commands).unwrap());
            std::fs::remove_file(commands_path()).unwrap();
            *NAMES_HELD.0.lock().unwrap() = read_first;
            let settings = sent(&rig.state.told_settings(), &[("layout", "two".into())]);
            rig.state.set_settings(settings);
            assert_eq!(command_keys(&rig), ["Cmd+Key4108", "Cmd+BracketLeft"]);
            if read_first {
                assert!(matches!(rig.replace_commands(rig.state.commands.clone()), Reply::Error { .. }));
                assert_eq!(command_keys(&rig), [""; 0]);
                *NAMES_HELD.0.lock().unwrap() = false;
                NAMES_HELD.1.notify_all();
            }
            named(&mut rig, 2);
            assert!(!commands_path().exists(), "there again, read first: {read_first}");
            for layout in ["one", "two"] {
                std::fs::remove_file(symbols.join(layout)).unwrap();
            }
        }
    });
}

/// A change to one command is saved whatever became of the others: one whose
/// program was uninstalled, and one on ⇧⌘7, where Lock's / is on a German
/// keyboard. Every change was refused until those were mended. They have
/// their keys still, so nothing else gets them, and start nothing.
#[test]
fn a_command_is_refused_only_for_what_it_changes() {
    use std::os::unix::fs::PermissionsExt;
    isolated("input_handler::keyboard_layout_tests::a_command_is_refused_only_for_what_it_changes", || {
        let mut rig = Rig::start();
        let program = config_path().with_file_name("program");
        std::fs::create_dir_all(program.parent().unwrap()).unwrap();
        std::fs::write(&program, "#!/bin/sh\n").unwrap();
        let mut settings = rig.state.told_settings();
        settings.keyboard.record("lock", "Cmd+Slash".parse().ok());
        rig.state.set_settings(settings);
        let row = |name: &str, command: &str, keys: &str| CommandShortcut { name: name.into(), command: command.into(), keys: vec![keys.into()], ..Default::default() };
        let gone = |name: &str| row(name, program.to_str().unwrap(), "Cmd+F7");
        let seven = |name: &str| row(name, "/bin/true", "Shift+Cmd+7");
        let write = |keys: &str| row("Write", "/bin/true", keys);
        if !rustix::process::geteuid().is_root() {
            // Others may run the command, but its owner can't.
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o601)).unwrap();
            assert!(matches!(rig.replace_commands(vec![gone("Gone")]), Reply::Error { .. }));
        }
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(rig.replace_commands(vec![gone("Gone"), seven("Seven"), write("Cmd+F8")]), Reply::Ok);
        assert_eq!(rig.state.told_settings().keyboard.command_keys, ["Cmd+F7", "Shift+Cmd+7", "Cmd+F8"]);

        std::fs::remove_file(&program).unwrap();
        let settings = sent(&rig.state.told_settings(), &[("layout", "de".into())]);
        rig.state.set_settings(settings);
        assert_eq!(rig.replace_commands(vec![gone("Gone"), seven("Seven"), write("Cmd+F9")]), Reply::Ok);
        assert_eq!(rig.state.told_settings().keyboard.command_keys, ["Cmd+F9"]);
        for refused in [
            [gone("Gone, Too"), seven("Seven"), write("Cmd+F9")],
            [gone("Gone"), seven("Seven, Too"), write("Cmd+F9")],
            [gone("Gone"), seven("Seven"), write("Cmd+F7")],
            [gone("Gone"), seven("Seven"), write("Shift+Cmd+7")],
        ] {
            assert!(matches!(rig.replace_commands(refused.to_vec()), Reply::Error { .. }), "{refused:?}");
        }
        drop(rig);
        assert_eq!(command_keys(&Rig::start()), ["Cmd+F7", "Shift+Cmd+7", "Cmd+F9"]);
    });
}

/// A command is being saved as the layout it was recorded on loads, and a
/// keyboard on the screen types before the save is done. The command is on
/// the key it was recorded on, by the person's own keyboard. By the
/// screen's, it kept a US name.
#[test]
fn a_command_saved_as_its_layout_loads_goes_by_the_persons_keyboard() {
    isolated("input_handler::keyboard_layout_tests::a_command_saved_as_its_layout_loads_goes_by_the_persons_keyboard", || {
        let symbols = symbols_folder();
        std::fs::write(config_path(), r#"{"keyboard":{"layout":"mine"}}"#).unwrap();
        std::fs::write(commands_path(), r#"[{"name":"Read","command":"/bin/true","keys":["Cmd+Minus"]}]"#).unwrap();
        let mut rig = Rig::start();
        let mut app = Window::framed(&mut rig, 0);
        let window = rig.state.all_windows().pop().unwrap();
        rig.state.focus_window(&window);
        let us = xkb_keymap("us", "intl");
        let screens = app.virtual_keyboard(&mut rig, &us.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1));
        app.take_keys(&mut rig);
        std::fs::write(symbols.join("mine"), "xkb_symbols \"basic\" { include \"de(basic)\" };\n").unwrap();

        // (The loop has the screen's key before it has word of the save.)
        screens.key(0, Y, 1);
        screens.key(0, Y, 0);
        app.flush();
        let (conn, peer) = crate::ipc::Conn::test_pair();
        assert_eq!(rig.state.handle_ipc(Request::SetCommands { commands: rig.state.commands.clone(), was: None, recorded: Vec::new() }, &conn), None);
        rig.state.load_layout();
        assert_eq!(rig.state.layout_in_use[0], "mine");
        assert_eq!(read_reply(&mut rig, &peer), Reply::Ok);
        assert_eq!(app.take_keys(&mut rig), [Y, Y]);
        assert_eq!(command_keys(&rig), ["Cmd+Key4108"]);
    });
}

/// A menu shows no keys that start a program of the person's own: app_server
/// tells every program which those are, and nothing else of the commands. It
/// alone says so: neither the settings file nor a client does.
#[test]
fn programs_are_told_which_keys_the_persons_commands_have() {
    use olo_protocol::shortcuts::{set_command_keys, working_keys};
    isolated("input_handler::keyboard_layout_tests::programs_are_told_which_keys_the_persons_commands_have", || {
        let mut rig = Rig::start();
        let read = |keys: &str| CommandShortcut { name: "Secret".into(), command: "/bin/true --secret".into(), keys: vec![keys.into()], ..Default::default() };
        let find_next = |settings: &Settings| {
            set_command_keys(&settings.keyboard.command_keys);
            working_keys("chrome.find-next", &settings.keyboard.profile).len()
        };
        assert_eq!(find_next(&rig.state.told_settings()), 1);
        assert_eq!(rig.replace_commands(vec![read("Cmd+G")]), Reply::Ok);
        let told = rig.state.told_settings();
        assert_eq!((told.keyboard.command_keys.as_slice(), find_next(&told)), (&["Cmd+G".to_owned()][..], 0));
        assert!(!serde_json::to_string(&told).unwrap().to_lowercase().contains("secret"));

        // Sent back by a program from before it, or with others in it.
        for field in [serde_json::Value::Null, serde_json::json!(["Cmd+L"])] {
            let settings = sent(&told, &[("command_keys", field)]);
            rig.state.set_settings(settings);
            assert!(rig.state.told_settings() == told, "a client changed them");
        }
        settled();
        assert!(!std::fs::read_to_string(config_path()).unwrap().contains("command_keys"));
        // Begun by the same keys, and ended by one that no key types on a
        // BÉPO keyboard: nothing there starts it, so ⌘G is free.
        assert_eq!(rig.replace_commands(vec![read("Cmd+G BracketLeft")]), Reply::Ok);
        for (layout, variant, works) in [("us", "", 0), ("fr", "bepo", 1), ("us", "", 0)] {
            let settings = sent(&rig.state.told_settings(), &[("layout", layout.into()), ("variant", variant.into())]);
            rig.state.set_settings(settings);
            assert_eq!(find_next(&rig.state.told_settings()), works, "{layout} {variant}");
        }
        assert_eq!(rig.replace_commands(Vec::new()), Reply::Ok);
        assert_eq!(find_next(&rig.state.told_settings()), 1);
    });
}

/// A stand-in for Notifications, with its hand on the buttons. It tells
/// each notice's title, its actions, and what a click on it in the history
/// starts its program with; and which it is asked to put away.
struct Notices {
    shown: mpsc::Sender<(String, Vec<String>, Vec<String>)>,
    closed: mpsc::Sender<u32>,
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Notices {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        _app: &str,
        _replaces: u32,
        _icon: &str,
        summary: String,
        _body: &str,
        actions: Vec<String>,
        mut hints: std::collections::HashMap<String, zbus::zvariant::OwnedValue>,
        _timeout: i32,
    ) -> u32 {
        let shows = hints.remove("x-olo-show").and_then(|v| v.try_into().ok()).unwrap_or_default();
        let _ = self.shown.send((summary, actions, shows));
        1
    }

    fn close_notification(&self, id: u32) {
        let _ = self.closed.send(id);
    }

    #[zbus(signal)]
    async fn action_invoked(emitter: &zbus::object_server::SignalEmitter<'_>, id: u32, key: &str) -> zbus::Result<()>;
}

/// Someone who has had Olo's US keyboard on a computer with another is
/// offered that one, once, however late Notifications starts, and nothing
/// changes until they take it. Taken, it is the layout that was offered,
/// whatever the computer has by then. One whose computer's layout types the
/// same is asked nothing, nor is one who has chosen a layout meanwhile.
#[test]
fn the_computers_layout_is_offered_once_to_someone_on_olos() {
    let dir = test_dir::new("offer.");
    // (The bus is in the folder this works in: that one's whole name may be
    // too long for a socket's, or hold what an address can't.)
    let env = [("OLO_KEYBOARD_ROOT", dir.path().as_os_str()), ("DBUS_SESSION_BUS_ADDRESS", OsStr::new("unix:path=bus"))];
    isolated_with_env("input_handler::keyboard_layout_tests::the_computers_layout_is_offered_once_to_someone_on_olos", &env, || {
        let root = PathBuf::from(std::env::var_os("OLO_KEYBOARD_ROOT").unwrap());
        std::env::set_current_dir(&root).unwrap();
        // Use the names in this account's registry. An installed keymap
        // can have a different description or no registry entry at all.
        let rules = PathBuf::from(std::env::var_os("XDG_CONFIG_HOME").unwrap()).join("xkb/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(
            rules.join("evdev.xml"),
            r#"<xkbConfigRegistry><layoutList>
                <layout><configItem><name>de</name><description>German (office)</description></configItem></layout>
                <layout><configItem><name>fr</name><description>French (home)</description></configItem></layout>
            </layoutList></xkbConfigRegistry>"#,
        )
        .unwrap();
        let mut bus = smol::block_on(olo_bus::bus::Bus::for_address(Some("unix:path=bus"))).unwrap();
        std::thread::spawn(move || smol::block_on(bus.run()));
        let from_before = || {
            std::fs::create_dir_all(config_path().parent().unwrap()).unwrap();
            std::fs::write(config_path(), r#"{"keyboard":{"layout":"us"}}"#).unwrap();
            Rig::start()
        };
        // (Until it is settled, what the file says is unsaid.)
        let settle = |rig: &mut Rig| {
            rig.until("whose layout it is was not settled", |rig| rig.state.settings.keyboard.layout_from_computer.is_some());
        };
        let choose = |rig: &mut Rig, layout: &str| {
            let settings = sent(&rig.state.told_settings(), &[("layout", layout.into()), ("layout_from_computer", false.into())]);
            rig.state.set_settings(settings);
        };
        let seen = || TAKEN_IN.load(Ordering::Relaxed);

        // An Australian keyboard types what a US one does.
        computer(&root, "au", "");
        let mut rig = from_before();
        settle(&mut rig);
        assert_eq!(layout(&rig.state.told_settings()), ("us", "", false));
        drop(rig);

        // Danish chosen before there was anything to show the notice.
        computer(&root, "de", "");
        let mut rig = from_before();
        choose(&mut rig, "dk");
        let before = seen();
        let (shown, notices) = mpsc::channel();
        let (closed, put_away) = mpsc::channel();
        let serve = || {
            let service = Notices { shown: shown.clone(), closed: closed.clone() };
            zbus::blocking::connection::Builder::session().unwrap().serve_at("/org/freedesktop/Notifications", service).unwrap().name("org.freedesktop.Notifications").unwrap().build().unwrap()
        };
        let service = serve();
        taken_in(&mut rig, before, 1);
        drop(rig);
        // Dropping the connection alone leaves the bus to notice later.
        assert!(service.release_name("org.freedesktop.Notifications").unwrap());
        drop(service);

        let mut rig = from_before();
        let service = serve();
        settle(&mut rig);
        let (summary, actions, shows) = notices.try_recv().unwrap();
        assert_eq!(summary, "This computer’s keyboard is German (office)");
        assert_eq!(actions, ["default", "Show", "keep", "Keep English (US)", "use", "Use German (office)"]);
        assert_eq!(shows, ["keyboard"]);
        assert_eq!(layout(&rig.state.told_settings()), ("us", "", false), "before an answer");
        let answer = |key: &str| {
            let emitter = zbus::object_server::SignalEmitter::new(service.inner(), "/org/freedesktop/Notifications").unwrap();
            smol::block_on(Notices::action_invoked(&emitter, 1, key)).unwrap();
        };
        answer("use");
        becomes(&mut rig, ("de", "", true));
        drop(rig);

        // French by the time German is taken.
        let mut rig = from_before();
        settle(&mut rig);
        computer(&root, "fr", "");
        answer("use");
        becomes(&mut rig, ("de", "", false));
        drop(rig);

        // Olo's own chosen again as the computer's files are being read for
        // the answer: that is the last word.
        let mut rig = from_before();
        settle(&mut rig);
        let before = seen();
        answer("use");
        rig.until("the notice is still up", |rig| rig.state.computer_offer.is_none());
        rig.state.load_layout();
        taken_in(&mut rig, before, 2);
        assert_eq!(layout(&rig.state.told_settings()), ("us", "", false));
        drop(rig);

        // Danish chosen with the notice up: it goes, and a click on it that
        // was on its way does nothing. (Sent first: once the notice is put
        // away nobody listens for one.)
        let mut rig = from_before();
        settle(&mut rig);
        assert_eq!(put_away.try_iter().count(), 0);
        let before = seen();
        answer("use");
        choose(&mut rig, "dk");
        taken_in(&mut rig, before, 1);
        put_away.recv_timeout(crate::test_panels::HANG_GUARD).unwrap();
        assert_eq!(layout(&rig.state.told_settings()), ("dk", "", false));
        drop(rig);

        // Kept as it was, it isn't asked about again.
        let mut rig = from_before();
        settle(&mut rig);
        drop(rig);
        assert_eq!(
            notices.try_iter().map(|n| n.0).collect::<Vec<_>>(),
            ["German (office)", "French (home)", "French (home)", "French (home)"].map(|l| format!("This computer’s keyboard is {l}")),
            "one for each who came from before"
        );
        let rig = Rig::start();
        assert_eq!(rig.state.settings.keyboard.layout_from_computer, Some(false), "settled in the file");
        assert_eq!(layout(&rig.state.told_settings()), ("us", "", false));
    });
}

/// The password is typed on the computer's layout, whoever's settings the
/// login screen has kept, and nobody's own choice is read before they
/// sign in.
#[test]
fn the_login_screen_types_as_the_computer_does() {
    let dir = test_dir::new("login-layout.");
    let env = [("OLO_KEYBOARD_ROOT", dir.path().as_os_str()), ("OLO_GREETER", OsStr::new("1"))];
    isolated_with_env("input_handler::keyboard_layout_tests::the_login_screen_types_as_the_computer_does", &env, || {
        let root = PathBuf::from(std::env::var_os("OLO_KEYBOARD_ROOT").unwrap());
        computer(&root, "gb", "dvorak");
        std::fs::create_dir_all(root.join("config")).unwrap();
        std::fs::write(root.join("config/kxkbrc"), "[Layout]\nUse=true\nLayoutList=fr\n").unwrap();
        std::fs::create_dir_all(config_path().parent().unwrap()).unwrap();
        std::fs::write(config_path(), r#"{"keyboard":{"layout":"us"}}"#).unwrap();
        let settings = Rig::start().state.told_settings();
        assert_eq!((settings.keyboard.layout.as_str(), settings.keyboard.variant.as_str()), ("gb", "dvorak"));
    });
}

/// A program controlling the computer (`remote`): the keymaps it is given.
struct Controlling {
    context: ei::Context,
    keymaps: Vec<String>,
    hold: Option<u32>,
    mask: u64,
    interfaces: std::collections::HashMap<ei::Device, smithay::reexports::reis::Object>,
}

impl Controlling {
    fn start(rig: &mut Rig) -> Controlling {
        Self::connect(rig, "test", None)
    }

    /// With a key to press, hold it and the primary pointer button until
    /// the connection closes.
    fn connect(rig: &mut Rig, session: &str, hold: Option<u32>) -> Controlling {
        use olo_protocol::remote::{KEYBOARD, POINTER};
        rig.state.remote_grant(std::process::id() as i32, session.into(), if hold.is_some() { KEYBOARD | POINTER } else { KEYBOARD });
        let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
        let display = rig.state.socket_name.clone().unwrap_or_else(olo_xdg::display_name);
        let context = ei::Context::new(UnixStream::connect(olo_protocol::eis_socket(&runtime, &display)).unwrap()).unwrap();
        Controlling { context, keymaps: Vec::new(), hold, mask: 0, interfaces: Default::default() }
    }

    /// Wait for `n` keymaps in all.
    fn wait_for(&mut self, rig: &mut Rig, n: usize) {
        rig.until(&format!("there are not {n} keymaps"), |rig| {
            let there = self.keymaps.len() >= n;
            if !there {
                self.step(rig);
            }
            there
        });
    }

    fn step(&mut self, rig: &mut Rig) {
        let _ = self.context.flush();
        rig.step();
        let _ = self.context.read();
        while let Some(result) = self.context.pending_event() {
            let PendingRequestResult::Request(event) = result else { continue };
            match event {
                ei::Event::Handshake(handshake, ei::handshake::Event::HandshakeVersion { .. }) => {
                    handshake.handshake_version(1);
                    handshake.context_type(ei::handshake::ContextType::Sender);
                    for interface in ["ei_callback", "ei_connection", "ei_seat", "ei_device", "ei_pingpong", "ei_keyboard", "ei_pointer", "ei_button"] {
                        handshake.interface_version(interface, 1);
                    }
                    handshake.finish();
                }
                ei::Event::Connection(_, ei::connection::Event::Ping { ping }) => ping.done(0),
                ei::Event::Seat(_, ei::seat::Event::Capability { mask, interface })
                    if interface == "ei_keyboard" || self.hold.is_some() && matches!(interface.as_str(), "ei_pointer" | "ei_button") =>
                {
                    self.mask |= mask;
                }
                ei::Event::Seat(seat, ei::seat::Event::Done) => seat.bind(self.mask),
                ei::Event::Device(device, ei::device::Event::Interface { object }) if self.hold.is_some() && matches!(object.interface(), "ei_keyboard" | "ei_button") => {
                    self.interfaces.insert(device, object);
                }
                ei::Event::Device(device, ei::device::Event::Resumed { serial }) => {
                    let Some(interface) = self.interfaces.remove(&device) else { continue };
                    device.start_emulating(serial, serial);
                    if let Some(keyboard) = interface.clone().downcast::<ei::Keyboard>() {
                        keyboard.key(self.hold.unwrap(), ei::keyboard::KeyState::Press);
                    } else {
                        interface.downcast::<ei::Button>().unwrap().button(0x110, ei::button::ButtonState::Press);
                    }
                    device.frame(serial, 1);
                }
                ei::Event::Keyboard(_, ei::keyboard::Event::Keymap { size, keymap, .. }) => self.keymaps.push(text(keymap, size)),
                _ => {}
            }
        }
    }
}

/// Ending one remote control session must end its drag and release its
/// keys without lifting keys on the desk or in another session.
#[test]
fn a_remote_controllers_keys_and_buttons_go_with_its_connection() {
    use olo_protocol::SyntheticEvent as S;
    isolated("input_handler::keyboard_layout_tests::a_remote_controllers_keys_and_buttons_go_with_its_connection", || {
        let mut rig = Rig::start();
        let mut app = Window::framed(&mut rig, 0);
        let window = rig.state.all_windows().pop().unwrap();
        rig.state.focus_window(&window);
        assert!(rig.state.synthetic_input(S::MoveOn { window: window.id(), x: 40.0, y: 40.0 }));
        rig.state.synthetic_input(S::Key { key: F, pressed: true });
        assert_eq!(app.take_strokes(&mut rig), [(F, true)]);
        for stop in [true, false] {
            let mut control = Controlling::connect(&mut rig, "drag", Some(Y));
            rig.until("no remote drag or key", |rig| {
                control.step(rig);
                rig.state.pointer.is_grabbed() && rig.state.keymap.is_held(&[Y])
            });
            assert_eq!(app.take_strokes(&mut rig), [(Y, true)]);
            assert_eq!(app.take_buttons(&mut rig).len(), 1);
            if stop {
                rig.state.remote_end("drag");
            }
            drop(control);
            rig.until("no key release after the controller left", |rig| !rig.state.keymap.is_held(&[Y]));
            assert_eq!((app.take_strokes(&mut rig), app.take_buttons(&mut rig).len(), rig.state.pointer.is_grabbed()), (vec![(Y, false)], 1, false));
        }
        let mut control = Controlling::connect(&mut rig, "same", Some(F));
        rig.until("no second controller", |rig| {
            control.step(rig);
            rig.state.pointer.is_grabbed() && !control.keymaps.is_empty()
        });
        rig.state.remote_end("same");
        assert!(app.take_strokes(&mut rig).is_empty(), "the person still holds F");
        rig.state.synthetic_input(S::Key { key: F, pressed: false });
        assert_eq!(app.take_strokes(&mut rig), [(F, false)]);
    });
}

fn text(keymap: OwnedFd, size: u32) -> String {
    let mut bytes = vec![0; size as usize];
    std::fs::File::from(keymap).read_exact_at(&mut bytes, 0).unwrap();
    String::from_utf8(bytes).unwrap()
}

/// A program controlling the computer sends keys by the keymap it was
/// given, so it needs the new one when the layout changes, and none for
/// each step of the repeat rate's slider: its keyboard is taken away and
/// made again each time, with the keys it holds. A layout that doesn't load
/// changes nothing for it, with the options that came with it.
#[test]
fn remote_control_follows_the_layout_and_nothing_else() {
    isolated("input_handler::keyboard_layout_tests::remote_control_follows_the_layout_and_nothing_else", || {
        let mut rig = Rig::start();
        let mut remote = Controlling::start(&mut rig);
        remote.wait_for(&mut rig, 1);
        for rate in [20, 30, 40] {
            let settings = sent(&rig.state.told_settings(), &[("repeat_rate_hz", rate.into())]);
            rig.state.set_settings(settings);
        }
        let settings = sent(&rig.state.told_settings(), &[("layout", "de".into())]);
        rig.state.set_settings(settings);
        remote.wait_for(&mut rig, 2);
        assert!(remote.keymaps[0].contains("English (US)") && remote.keymaps[1].contains("German"), "the slider sent it a keymap, or the layout's came wrong");
        let settings = sent(&rig.state.told_settings(), &[("layout", "nowhere".into()), ("options", "ctrl:swapcaps".into())]);
        rig.state.set_settings(settings);
        let mut next = Controlling::start(&mut rig);
        next.wait_for(&mut rig, 1);
        assert!(next.keymaps[0] == remote.keymaps[1], "told another keymap than the keyboard has");
    });
}
