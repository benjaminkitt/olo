//! The guide's shortcut (issue #127) pressed as a keyboard presses it:
//! the guide comes up with nothing moved, takes the keys that type, and
//! only a letter on it places the window.
use super::touch_input_tests::Window;
use crate::{
    shell::WindowElement,
    test_panels::{Rig, isolated},
};
use olo_protocol::{SyntheticEvent as Input, Tile, WindowInfo};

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
