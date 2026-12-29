//! Keep the app ID and keyboard profile in a process of their own.
#![cfg(feature = "lint")]

use std::{sync::mpsc, time::Duration};

use olo_kit::{
    Cx, Element, FocusHandle, InteractiveElement as _, KeyDownEvent, KeyUpEvent, Keystroke, Menu, MenuBar, ParentElement as _, Styled as _, View, WindowHandle, WindowOptions, div, lint::Lint,
};
use olo_kit_base::keys;

/// In a personal app Duplicate can act on a file or a drawing. Its keys
/// follow focus in the window that received the press.
#[test]
fn duplicate_follows_the_focused_menu_owner_in_each_window() {
    use olo_kit::{app_menu, lint, menu};

    if lint::own_program("duplicate_follows_the_focused_menu_owner_in_each_window").is_some() {
        return;
    }
    const FILES: &str = "olo.tracker";
    const DRAW: &str = "olo.draw";
    struct Desk {
        owner: &'static str,
        seen: Vec<(&'static str, String)>,
    }
    fn menus(owner: &'static str) -> Vec<Menu> {
        let mut file = Menu::new("File").app_items(None);
        if owner == FILES {
            file = file.item("Get Info", "info").key("i");
        }
        let edit = Menu::new("Edit").item("Duplicate", "duplicate").key("d");
        menu::with_command_profile(vec![file.close_quit(), edit], owner)
    }
    impl View for Desk {
        type Message = ();

        fn body(&mut self, cx: &mut Cx<Self>) -> Element {
            div().size_full().child(MenuBar::of(self, cx, |v, _| menus(v.owner)))
        }

        fn command(&mut self, command: &str, _: &mut Cx<Self>) -> bool {
            self.seen.push((self.owner, command.to_owned()));
            true
        }
    }

    let _lint = Lint::new();
    keys::set_app_id("personal.desk");
    keys::use_command_profile("olo.otalk");
    let mut profile = olo_protocol::KeyboardProfile::default();
    profile.shortcuts.insert("tracker.info".into(), vec!["Shift+Cmd+I".into()]);
    profile.shortcuts.insert("tracker.duplicate".into(), vec!["Cmd+D F".into()]);
    profile.shortcuts.insert("draw.duplicate".into(), vec!["Cmd+D D".into()]);
    keys::set(&profile);
    let mut bar = menus(FILES);
    menu::resolve(&mut bar, false);
    assert_eq!(app_menu::review(&bar), Vec::new());
    assert_eq!(bar[0].find_action("info").unwrap().shortcut, Some(keys::Shortcut::command(olo_kit::keys::evdev("i")).shifted()));

    let open = || olo_kit::open_window(WindowOptions::new("Desk", 420., 240.), |_| Desk { owner: FILES, seen: Vec::new() });
    let first = open();
    let second = open();
    let press = |window: &WindowHandle<Desk>, key: &'static str| {
        lint::drawn(window, move |cx| cx.headless_key(key)).recv_timeout(Duration::from_secs(10)).unwrap();
    };
    press(&first, "ctrl-d");
    first.update(|v, _| v.owner = DRAW);
    press(&first, "f");
    press(&first, "ctrl-d");
    press(&first, "d");
    press(&second, "ctrl-d");
    press(&second, "f");
    let seen = |window: &WindowHandle<Desk>| lint::drawn(window, |cx| cx.update_main_view(|v: &mut Desk, _| v.seen.clone()).unwrap());
    assert_eq!(seen(&first), [(DRAW, "duplicate".to_owned())]);
    assert_eq!(seen(&second), [(FILES, "duplicate".to_owned())]);
    first.close();
    second.close();
}

struct Target {
    focus: FocusHandle,
    enabled: bool,
    seen: Vec<String>,
}

impl View for Target {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let bar = MenuBar::of(self, cx, |v, _| vec![Menu::new("View").item("Switch", "mode.switch").enabled(v.enabled).item("Lock", "agent.toggle_lock").keyed_as("terminal.lock").enabled(v.enabled)]);
        let input = div()
            .size_full()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|v, e: &KeyDownEvent, _| v.seen.push(format!("down {}", e.keystroke.key))))
            .on_key_up(cx.listener(|v, e: &KeyUpEvent, _| v.seen.push(format!("up {}", e.keystroke.key))));
        div().size_full().flex().flex_col().child(bar).child(input)
    }

    fn command(&mut self, command: &str, _: &mut Cx<Self>) -> bool {
        self.seen.push(command.to_owned());
        true
    }
}

fn ask<R: Send + 'static>(window: &WindowHandle<Target>, read: impl FnOnce(&mut Target, &mut Cx<Target>) -> R + Send + 'static) -> R {
    let (tx, rx) = mpsc::channel();
    window.update(move |v, cx| {
        let answer = read(v, cx);
        cx.after_flush(move |_| {
            let _ = tx.send(answer);
        });
    });
    rx.recv_timeout(Duration::from_secs(10)).unwrap()
}

#[test]
fn a_menu_group_takes_both_presses_before_the_focused_view_and_checks_the_live_command() {
    let _lint = Lint::new();
    keys::set_app_id("olo.armada");
    let mut profile = olo_protocol::KeyboardProfile::default();
    profile.shortcuts.insert("armada.mode".into(), vec!["Cmd+D M".into()]);
    profile.shortcuts.insert("armada.lock".into(), vec!["Cmd+D L".into()]);
    keys::set(&profile);
    let w = olo_kit::open_window(WindowOptions::new("Keys", 360., 240.), |_| Target { focus: FocusHandle::new(), enabled: true, seen: Vec::new() });
    ask(&w, |v, cx| v.focus.focus(cx));
    let press = |key: &'static str| ask(&w, move |_, cx| cx.headless_key(key)).recv_timeout(Duration::from_secs(10)).unwrap();
    press("ctrl-d");
    press("ctrl-m");
    press("ctrl-d");
    press("super-m");
    press("ctrl-d");
    ask(&w, |v, _| v.enabled = false);
    press("l");
    press("ctrl-d");
    press("l");
    press("ctrl-d");
    press("escape");
    press("ctrl-d");
    press("x");
    ask(&w, |v, _| v.enabled = true);
    press("ctrl-d");
    for is_held in [false, true] {
        ask(&w, move |_, cx| cx.headless_key_event(KeyDownEvent { keystroke: Keystroke::parse("l").unwrap(), is_held })).recv_timeout(Duration::from_secs(10)).unwrap();
    }
    ask(&w, |_, cx| cx.headless_key_event(KeyUpEvent { keystroke: Keystroke::parse("l").unwrap() })).recv_timeout(Duration::from_secs(10)).unwrap();
    press("l");
    assert_eq!(ask(&w, |v, _| v.seen.clone()), ["mode.switch", "agent.toggle_lock", "down l", "up l"]);
    w.close();
}

/// ⌘/ and ⇧⌘7 are the same keys on a German keyboard, so two groups that
/// begin with them are one there: each did nothing for half of the seconds.
#[test]
fn groups_begun_by_the_same_keys_of_a_layout_are_one() {
    use olo_protocol::letters::{Letters, set_current};
    let _lint = Lint::new();
    let german = Letters::of(olo_kit::keyboard_layout("de", "").expect("this computer has no layout de"));
    set_current(german.clone());
    keys::set_app_id("olo.armada");
    let mut profile = olo_protocol::KeyboardProfile::default();
    profile.shortcuts.insert("armada.mode".into(), vec!["Cmd+Slash M".into()]);
    profile.shortcuts.insert("armada.lock".into(), vec!["Shift+Cmd+7 L".into()]);
    keys::set(&profile);
    let w = olo_kit::open_window(WindowOptions::new("Keys", 360., 240.), |_| Target { focus: FocusHandle::new(), enabled: true, seen: Vec::new() });
    ask(&w, |v, cx| v.focus.focus(cx));
    let first = Keystroke { names: Some(german.read("Shift+Cmd+7".parse().unwrap())), ..Keystroke::parse("ctrl-shift-7").unwrap() };
    for second in ["m", "l"] {
        for keystroke in [first.clone(), Keystroke::parse(second).unwrap()] {
            ask(&w, move |_, cx| cx.headless_key_event(KeyDownEvent { keystroke, is_held: false })).recv_timeout(Duration::from_secs(10)).unwrap();
        }
    }
    let seen = ask(&w, |v, _| v.seen.clone());
    set_current(Letters::default());
    w.close();
    assert_eq!(seen, ["mode.switch", "agent.toggle_lock"]);
}

#[test]
fn a_picture_without_a_bar_takes_the_terminal_command_key_on_first_offer_and_refresh() {
    use olo_kit::{WindowCx, menu};

    struct Picture;
    impl View for Picture {
        type Message = ();

        fn body(&mut self, cx: &mut Cx<Self>) -> Element {
            menu::offer(self, cx, |_, _| vec![Menu::new("View").item("Actual Size", "zoom-100")]);
            div().size_full()
        }
    }

    let _lint = Lint::new();
    keys::set_app_id("olo.armada");
    keys::set(&olo_protocol::KeyboardProfile::default());
    let w = olo_kit::open_window(WindowOptions::new("Picture", 320., 240.), |_| Picture);
    olo_kit::lint::drawn(&w, |_| ());
    let lookup = |cx: &mut WindowCx| menu::shortcut_command(cx, &Keystroke::parse("ctrl-shift-0").unwrap());
    // In the view, lookup reads the first offer. Outside it the kit asks
    // for fresh menus, as it does when the key arrives from app_server.
    let (tx, rx) = mpsc::channel();
    w.update(move |_, cx| {
        let _ = tx.send(lookup(cx));
    });
    assert_eq!(rx.recv_timeout(olo_kit::lint::DRAWN_GUARD).unwrap().as_deref(), Some("zoom-100"));
    assert_eq!(olo_kit::lint::drawn(&w, lookup).as_deref(), Some("zoom-100"));
    w.close();
}

// Run with a cold palette and the kit built as an application dependency.
// Kit unit tests already isolate the settings server.
#[test]
fn a_layout_lint_keeps_its_keyboard_profile_when_it_inherits_a_desktop_socket() {
    use olo_protocol::{KeyboardProfile, Reply, Request, Settings, shortcuts::Platform};
    use std::{
        io::{BufRead as _, BufReader, Write as _},
        os::unix::net::UnixListener,
    };

    const TEST: &str = "a_layout_lint_keeps_its_keyboard_profile_when_it_inherits_a_desktop_socket";
    let root = tempfile::tempdir().unwrap();
    if olo_kit::lint::own_program_with(TEST, |child| {
        child
            .current_dir(root.path())
            .env_clear()
            .env("HOME", root.path())
            .env("TMPDIR", root.path())
            .env("XDG_RUNTIME_DIR", root.path())
            .env("OLO_DATA", root.path())
            .env("OLO_LANGUAGE", "en")
            .env(olo_protocol::SOCKET_ENV, "desktop.sock");
    })
    .is_some()
    {
        return;
    }

    let listener = UnixListener::bind("desktop.sock").unwrap();
    let server = std::thread::spawn(move || {
        let mut socket = listener.accept().unwrap().0;
        socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut line = String::new();
        BufReader::new(&socket).read_line(&mut line).unwrap();
        assert!(matches!(serde_json::from_str::<Request>(&line).unwrap(), Request::GetSettings));
        let mut settings = Settings::default();
        settings.keyboard.profile = KeyboardProfile::builtin(Platform::Mac);
        serde_json::to_writer(&mut socket, &Reply::Settings { settings }).unwrap();
        socket.write_all(b"\n").unwrap();
    });

    keys::set_app_id("olo.armada");
    keys::set(&KeyboardProfile::builtin(Platform::Windows));
    let _lint = Lint::new();
    let _ = olo_kit::theme::palette();
    assert_eq!(keys::platform(), Platform::Windows);
    assert!(!keys::command_key());

    // The fixture can still use its private socket explicitly.
    assert_eq!(olo_kit_base::settings::current().unwrap().keyboard.profile.platform, Platform::Mac);
    server.join().unwrap();
}
