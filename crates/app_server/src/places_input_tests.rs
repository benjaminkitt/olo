//! The guide's shortcut (issue #127) pressed as a keyboard presses it:
//! the guide comes up with nothing moved, takes the keys that type, and
//! only a letter on it places the window.
use super::touch_input_tests::Window;
use crate::{
    shell::WindowElement,
    test_panels::{Rig, isolated},
};
use olo_protocol::{Reply, Request, SyntheticEvent as Input, Tile, WindowInfo};

const CTRL: u32 = 29;
const ALT: u32 = 56;
const COMMAND: u32 = 125;
const G: u32 = 34;
const A: u32 = 30;
const R: u32 = 19;
const ESC: u32 = 1;
const BTN_LEFT: u32 = 0x110;

fn tap(rig: &mut Rig, key: u32) {
    assert!(rig.state.synthetic_input(Input::Key { key, pressed: true }));
    assert!(rig.state.synthetic_input(Input::Key { key, pressed: false }));
}

/// ⌃⌥⌘G, the Mac profile's keys for it.
fn show_places(rig: &mut Rig) {
    rig.state.press_physical(&[CTRL, ALT, COMMAND, G]);
}

fn info(rig: &Rig, window: &WindowElement) -> WindowInfo {
    rig.state.window_infos().into_iter().find(|i| i.id == window.id()).unwrap()
}

#[test]
fn the_guides_shortcut_changes_nothing_until_a_letter_places_the_window() {
    isolated("input_handler::places_input_tests::the_guides_shortcut_changes_nothing_until_a_letter_places_the_window", || {
        let mut rig = Rig::start();
        // Off for moves in Preferences: the shortcut asks for the guide by name.
        rig.state.settings.tiling.snap = false;
        let mut amber_app = Window::framed(&mut rig, 0);
        let _blue_app = Window::framed(&mut rig, 2);
        let windows = rig.state.all_windows();
        let find = |app: &str| windows.iter().find(|w| w.app_id() == app).unwrap().clone();
        let (amber, blue) = (find("olo.test.touch-0"), find("olo.test.touch-2"));
        rig.state.focus_window(&amber);
        let frame = rig.state.space.element_geometry(&amber);
        amber_app.take_keys(&mut rig);

        show_places(&mut rig);
        let shown = rig.state.snap_info();
        assert!(shown.keyboard, "the shortcut put it up, not a move");
        assert_eq!((shown.window, shown.output.as_deref()), (Some(amber.id()), Some("DSI-1")));
        assert!(shown.pads.iter().any(|p| p.letter == "J" && p.place == format!("Window {}", blue.id())), "Blue to swap with: {:?}", shown.pads);
        assert_eq!(rig.state.space.element_geometry(&amber), frame, "the window stays where it is");

        // A key that types and isn't on the guide does nothing.
        tap(&mut rig, R);
        assert_eq!(rig.state.snap_info().window, Some(amber.id()), "R left the guide up");
        tap(&mut rig, ESC);
        assert_eq!(rig.state.snap_info().window, None, "Escape put it away");
        let typed = amber_app.take_keys(&mut rig);
        assert!(!typed.contains(&R) && !typed.contains(&ESC), "the guide's keys reached the window: {typed:?}");
        tap(&mut rig, R);
        assert!(amber_app.take_keys(&mut rig).contains(&R), "with the guide down, R reaches Amber");

        // Its shortcut again, a click, and the keyboard going to another
        // window each put it away and change nothing.
        show_places(&mut rig);
        assert!(rig.state.snap_info().keyboard);
        show_places(&mut rig);
        assert_eq!(rig.state.snap_info().window, None, "its shortcut again");
        show_places(&mut rig);
        assert!(rig.state.synthetic_input(Input::Button { button: BTN_LEFT, pressed: true }));
        assert!(rig.state.synthetic_input(Input::Button { button: BTN_LEFT, pressed: false }));
        assert_eq!(rig.state.snap_info().window, None, "a click");
        rig.state.focus_window(&amber);
        show_places(&mut rig);
        rig.state.focus_window(&blue);
        assert_eq!(rig.state.snap_info().window, None, "the keyboard went to Blue");
        let still = info(&rig, &amber);
        assert!(!still.tiled && !still.zoomed && rig.state.space.element_geometry(&amber) == frame, "nothing moved Amber: {still:?}");

        // A letter on it places the window as during a move, and types nothing.
        rig.state.focus_window(&amber);
        amber_app.take_keys(&mut rig);
        show_places(&mut rig);
        tap(&mut rig, A);
        assert_eq!(rig.state.snap_info().window, None, "the letter put the guide away");
        let placed = info(&rig, &amber);
        let left = Tile::Left.fraction();
        assert!(placed.tiled && placed.part.is_some_and(|p| (p[0] - left.0).abs() < 0.02 && (p[2] - left.2).abs() < 0.02), "A tiles Amber into the left half: {placed:?}");
        assert!(!amber_app.take_keys(&mut rig).contains(&A), "A reached the window");
    });
}

fn request(rig: &mut Rig, message: Request) -> Reply {
    use std::os::fd::AsRawFd;

    let mut client = olo_protocol::Client::connect_to(&rig.state.ipc.path).unwrap();
    let socket = client.closer().unwrap();
    client.send(&message).unwrap();
    while !crate::test_panels::ready(socket.as_raw_fd(), 0) {
        rig.step();
    }
    client.read().unwrap()
}

fn ask(window: Option<u64>) -> Request {
    Request::RunShortcut { id: "show-places".into(), window, output: None }
}

#[test]
fn an_agent_reads_the_guide_before_locking_a_slot() {
    isolated("input_handler::places_input_tests::an_agent_reads_the_guide_before_locking_a_slot", || {
        let mut rig = Rig::start();
        let _amber_app = Window::framed(&mut rig, 0);
        let _blue_app = Window::framed(&mut rig, 2);
        let amber = rig.state.all_windows().into_iter().find(|w| w.app_id() == "olo.test.touch-0").unwrap();
        for window in rig.state.all_windows() {
            window.meta().placed.set(true);
        }
        let id = amber.id();
        let auto = Request::SetAutoTiling { on: Some(true), workspace: None, output: Some("DSI-1".into()) };
        assert!(matches!(request(&mut rig, auto), Reply::AutoTiling { .. }));
        rig.state.auto_tick();
        rig.state.glide_finish(&amber);
        let listed = |rig: &mut Rig| {
            let Reply::Windows { windows } = request(rig, Request::ListWindows) else { panic!("no window list") };
            windows.into_iter().find(|w| w.id == id).unwrap()
        };
        let before = listed(&mut rig);
        assert!(before.tiled && before.frame.is_some(), "{before:?}");
        assert_eq!(request(&mut rig, ask(Some(id))), Reply::Ok);
        let Reply::Snap { snap } = request(&mut rig, Request::Snap) else { panic!("no guide reply") };
        assert!(snap.keyboard && snap.window == Some(id) && rig.state.has_keyboard(&amber));
        assert!(snap.pads.iter().any(|p| p.letter == "Q" && p.lock), "Q locks the top left slot: {:?}", snap.pads);
        assert_eq!(listed(&mut rig).frame, before.frame, "asking for the guide moved Amber");
        const Q: u32 = 16;
        let events = vec![Input::Key { key: Q, pressed: true }, Input::Key { key: Q, pressed: false }];
        assert_eq!(request(&mut rig, Request::Synthetic { events }), Reply::Ok);
        assert_eq!(listed(&mut rig).locked_slot, Some(Tile::TopLeft));
        assert!(matches!(request(&mut rig, Request::Snap), Reply::Snap { snap } if snap.window.is_none() && !snap.keyboard));
    });
}

#[test]
fn an_agent_knows_when_no_guide_can_take_a_letter() {
    use crate::shell::snap::{NO_WINDOW, NoGuide};
    use smithay::wayland::{
        compositor::with_states,
        shell::xdg::{SurfaceCachedState, XdgToplevelSurfaceData, dialog::ToplevelDialogHint},
    };

    isolated("input_handler::places_input_tests::an_agent_knows_when_no_guide_can_take_a_letter", || {
        let mut rig = Rig::start();
        assert_eq!(request(&mut rig, ask(None)), Reply::Error { message: NO_WINDOW.into() });
        let mut app = Window::framed(&mut rig, 0);
        let w = rig.state.all_windows().pop().unwrap();
        let id = w.id();
        let refused = |r: &mut Rig, why: NoGuide| {
            assert_eq!(request(r, ask(Some(id))), Reply::Error { message: why.reason(id) });
            assert!(r.state.snap_info().window.is_none());
        };
        w.meta().pip.set(true);
        refused(&mut rig, NoGuide::PictureInPicture);
        w.meta().pip.set(false);
        let toplevel = w.0.toplevel().unwrap();
        let fixed = |modal| {
            with_states(toplevel.wl_surface(), |st| {
                let mut cached = st.cached_state.get::<SurfaceCachedState>();
                let state = cached.current();
                state.min_size = (320, 200).into();
                state.max_size = state.min_size;
                st.data_map.get::<XdgToplevelSurfaceData>().unwrap().lock().unwrap().dialog_hint = modal;
            });
        };
        fixed(ToplevelDialogHint::Modal);
        refused(&mut rig, NoGuide::Child);
        fixed(ToplevelDialogHint::default());
        refused(&mut rig, NoGuide::FixedSize);
        app.go_fullscreen(&mut rig);
        refused(&mut rig, NoGuide::FullScreen);
        let _locker = rig.locker();
        assert_eq!(request(&mut rig, Request::Lock), Reply::Ok);
        refused(&mut rig, NoGuide::Locked);
    });
}

#[test]
fn a_missing_workspace_refuses_the_move_and_leaves_the_window_on_its_display() {
    isolated("input_handler::places_input_tests::a_missing_workspace_refuses_the_move_and_leaves_the_window_on_its_display", || {
        let mut rig = Rig::start();
        let _app = Window::framed(&mut rig, 0);
        let w = rig.state.all_windows().pop().unwrap();
        let id = w.id();
        let Reply::Workspaces { count, .. } = request(&mut rig, Request::Workspaces) else { panic!("expected the workspace inventory") };
        for message in [
            Request::MoveToWorkspace { id, index: count, output: None },
            Request::MoveToWorkspace { id, index: u32::MAX, output: Some("DSI-2".into()) },
            Request::MoveWorkspace { output: "DSI-1".into(), index: 0, to: "DSI-2".into(), to_index: Some(count) },
            Request::MoveWorkspace { output: "DSI-1".into(), index: count, to: "DSI-2".into(), to_index: Some(0) },
        ] {
            assert!(matches!(request(&mut rig, message), Reply::Error { .. }));
            assert_eq!(rig.state.window_output(&w), Some(rig.panels[0].clone()));
            assert_eq!(rig.state.workspace_of(&w), 0);
        }
        rig.request_ok(Request::MoveToWorkspace { id, index: count - 1, output: Some("DSI-2".into()) });
        assert_eq!(rig.state.workspace_of(&w), count - 1);
    });
}

#[test]
fn a_letter_after_a_display_move_reaches_the_app_before_the_next_frame() {
    isolated("input_handler::places_input_tests::a_letter_after_a_display_move_reaches_the_app_before_the_next_frame", || {
        let mut rig = Rig::start();
        let mut app = Window::framed(&mut rig, 0);
        let w = rig.state.all_windows().pop().unwrap();
        rig.state.focus_window(&w);
        show_places(&mut rig);
        assert_eq!(rig.state.snap_info().output.as_deref(), Some("DSI-1"));
        rig.request_ok(Request::MoveToWorkspace { id: w.id(), index: 0, output: Some("DSI-2".into()) });
        assert_eq!(rig.state.window_output(&w), Some(rig.panels[1].clone()));
        assert!(rig.state.has_keyboard(&w));
        app.take_keys(&mut rig);
        tap(&mut rig, A);
        assert_eq!(app.take_keys(&mut rig), [A, A], "the old guide took the letter");
        assert!(!info(&rig, &w).tiled && rig.state.snap_info().window.is_none());
    });
}

#[test]
fn the_guide_goes_with_its_display_or_the_last_focused_window() {
    isolated("input_handler::places_input_tests::the_guide_goes_with_its_display_or_the_last_focused_window", || {
        let mut rig = Rig::start();
        let mut app = Window::framed(&mut rig, 0);
        let w = rig.state.all_windows().pop().unwrap();
        rig.state.focus_window(&w);
        show_places(&mut rig);
        assert_eq!(rig.state.snap_info().output.as_deref(), Some("DSI-1"));
        rig.detach("DSI-1");
        assert!(rig.state.has_keyboard(&w));
        rig.state.snap_tick();
        assert!(rig.state.snap_info().window.is_none(), "the display went away");
        show_places(&mut rig);
        assert_eq!(rig.state.snap_info().output.as_deref(), Some("DSI-2"));
        rig.state.minimize(&w);
        assert!(!rig.state.has_keyboard(&w));
        rig.state.snap_tick();
        assert!(rig.state.snap_info().window.is_none(), "no window has the keyboard");
        rig.state.restore(&w);
        show_places(&mut rig);
        assert!(rig.state.snap_info().keyboard);
        app.accept_close(&mut rig);
        rig.state.snap_tick();
        assert!(rig.state.snap_info().window.is_none(), "the window closed");
    });
}

#[test]
fn a_guide_takes_typing_keys_on_japanese_and_korean_keyboards() {
    isolated("input_handler::places_input_tests::a_guide_takes_typing_keys_on_japanese_and_korean_keyboards", || {
        let mut rig = Rig::start();
        let mut app = Window::framed(&mut rig, 0);
        let w = rig.state.all_windows().pop().unwrap();
        rig.state.focus_window(&w);
        show_places(&mut rig);
        app.take_keys(&mut rig);
        for key in (89..=95).chain(122..=124) {
            tap(&mut rig, key);
        }
        assert!(rig.state.snap_info().keyboard);
        assert_eq!(app.take_keys(&mut rig), Vec::<u32>::new());
        tap(&mut rig, ESC);
        tap(&mut rig, 89);
        assert_eq!(app.take_keys(&mut rig), [89, 89]);
    });
}

#[test]
fn command_is_still_held_while_command_left_sends_home() {
    isolated("input_handler::places_input_tests::command_is_still_held_while_command_left_sends_home", || {
        let mut rig = Rig::start();
        let mut app = Window::framed(&mut rig, 0);
        app.app_id(&mut rig, "editor");
        let w = rig.state.all_windows().pop().unwrap();
        rig.state.focus_window(&w);
        for guide in [false, true] {
            if guide {
                show_places(&mut rig);
            }
            app.take_keys(&mut rig);
            const LEFT: u32 = 105;
            const HOME: u32 = 102;
            let press = |rig: &mut Rig, key| assert!(rig.state.synthetic_input(Input::Key { key, pressed: true }));
            press(&mut rig, COMMAND);
            assert_eq!(app.take_modifiers(&mut rig).last(), Some(&4));
            press(&mut rig, LEFT);
            assert!(app.take_keys(&mut rig).contains(&HOME));
            assert_eq!(app.take_modifiers(&mut rig).last(), Some(&0));
            press(&mut rig, A);
            let keys = app.take_keys(&mut rig);
            assert_eq!(app.take_modifiers(&mut rig), [4], "the editor saw a plain A instead of Select All");
            assert_eq!(keys, [crate::keymap::code::RIGHTCTRL, A]);
            for key in [A, LEFT, COMMAND] {
                assert!(rig.state.synthetic_input(Input::Key { key, pressed: false }));
            }
            assert_eq!(app.take_modifiers(&mut rig), [0]);
            assert_eq!(rig.state.snap_info().keyboard, guide);
            assert!(!info(&rig, &w).tiled);
        }
    });
}

#[test]
fn the_guide_leaves_the_release_of_a_key_the_app_already_holds_alone() {
    isolated("input_handler::places_input_tests::the_guide_leaves_the_release_of_a_key_the_app_already_holds_alone", || {
        let mut rig = Rig::start();
        let mut app = Window::framed(&mut rig, 0);
        let w = rig.state.all_windows().pop().unwrap();
        rig.state.focus_window(&w);
        let key = |r: &mut Rig, pressed| assert!(r.state.synthetic_input(Input::Key { key: R, pressed }));
        for both in [false, true] {
            key(&mut rig, true);
            show_places(&mut rig);
            assert!(app.take_keys(&mut rig).contains(&R));
            // A second keyboard presses the same key. The first one lets go.
            key(&mut rig, true);
            key(&mut rig, false);
            assert_eq!(app.take_keys(&mut rig), [R], "the app still sees R held down");
            tap(&mut rig, ESC);
            if both {
                key(&mut rig, false);
            }
            assert!(app.take_keys(&mut rig).is_empty());
            tap(&mut rig, R);
            assert_eq!(app.take_keys(&mut rig), [R, R]);
        }
        // A lost release must not cost the next press or release.
        show_places(&mut rig);
        app.take_keys(&mut rig);
        key(&mut rig, true);
        tap(&mut rig, ESC);
        tap(&mut rig, R);
        assert_eq!(app.take_keys(&mut rig), [R, R]);
    });
}

#[test]
fn asking_again_before_a_frame_shows_places_on_the_new_display() {
    isolated("input_handler::places_input_tests::asking_again_before_a_frame_shows_places_on_the_new_display", || {
        let mut rig = Rig::start();
        let _app = Window::framed(&mut rig, 0);
        let w = rig.state.all_windows().pop().unwrap();
        rig.state.focus_window(&w);
        show_places(&mut rig);
        assert!(rig.state.snap_info().keyboard);
        rig.request_ok(Request::MoveToWorkspace { id: w.id(), index: 0, output: Some("DSI-2".into()) });
        assert_eq!(request(&mut rig, ask(Some(w.id()))), Reply::Ok);
        let Reply::Snap { snap } = request(&mut rig, Request::Snap) else { panic!("no guide reply") };
        assert_eq!(snap.output.as_deref(), Some("DSI-2"), "the old display's guide was toggled off");
        rig.request_ok(Request::MoveToWorkspace { id: w.id(), index: 0, output: Some("DSI-1".into()) });
        let Reply::Snap { snap } = request(&mut rig, Request::Snap) else { panic!("no guide reply") };
        assert!(!snap.keyboard && snap.window.is_none() && snap.pads.is_empty(), "still offered places on {:?}", snap.output);
    });
}

#[test]
fn right_alt_types_on_a_german_keyboard_and_makes_shortcuts_on_a_us_one() {
    isolated("input_handler::places_input_tests::right_alt_types_on_a_german_keyboard_and_makes_shortcuts_on_a_us_one", || {
        const RIGHT_ALT: u32 = 100;
        const SEVEN: u32 = 8;
        let mut rig = Rig::start();
        let mut app = Window::framed(&mut rig, 0);
        let w = rig.state.all_windows().pop().unwrap();
        rig.state.focus_window(&w);
        for layout in ["us", "de"] {
            rig.state.settings.keyboard.layout = layout.into();
            rig.state.apply_input_settings();
            show_places(&mut rig);
            assert!(rig.state.snap_info().keyboard);
            let mut chord = |keys: &[u32], sent: bool| {
                app.take_keys(&mut rig);
                rig.state.press_physical(keys);
                let seen = app.take_keys(&mut rig);
                let key = keys.last().unwrap();
                assert_eq!(seen.iter().filter(|k| *k == key).count(), if sent { 2 } else { 0 }, "{layout} {keys:?}: {seen:?}");
                assert!(rig.state.snap_info().keyboard && !info(&rig, &w).tiled);
            };
            chord(&[RIGHT_ALT, SEVEN], layout == "us");
            if layout == "de" {
                chord(&[RIGHT_ALT, crate::keymap::code::Q], false);
                chord(&[ALT, A], true);
                chord(&[CTRL, RIGHT_ALT, SEVEN], true);
            } else {
                chord(&[RIGHT_ALT, A], true);
            }
            tap(&mut rig, ESC);
        }
    });
}
