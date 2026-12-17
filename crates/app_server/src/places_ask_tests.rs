//! The guide of places asked for by name (issue #127): the Palette, a
//! menu and an agent each send `Request::RunShortcut` with the window it
//! is for. The guide takes the letters typed, so it comes up only on the
//! window that has the keyboard, which a window named is given first, and
//! whoever asked hears why when no guide came up.
use olo_protocol::{Reply, Request, SyntheticEvent as Input, Tile};
use smithay::backend::input::{TabletToolCapabilities, TabletToolDescriptor, TabletToolType};

use super::{
    program_key_tests::gone,
    touch_input_tests::{KeyboardLayer, Window},
};
use crate::{
    focus::KeyboardFocusTarget,
    input_thread::{Abs, Ev, Tablet, Threaded, test_touch_device},
    power::PALETTE_LAYER,
    shell::{WindowElement, snap::NoGuide},
    test_panels::{HEIGHT, Rig, WIDTH, isolated},
};

const A: u32 = 30;
const R: u32 = 19;
const BTN_LEFT: u32 = 0x110;

fn tap(rig: &mut Rig, key: u32) {
    for pressed in [true, false] {
        assert!(rig.state.synthetic_input(Input::Key { key, pressed }));
    }
}

/// Two windows on one display: Amber in front with the keyboard, Blue
/// behind it.
struct Desk {
    rig: Rig,
    amber_app: Window,
    blue_app: Window,
    amber: WindowElement,
    blue: WindowElement,
}

impl Desk {
    fn new() -> Self {
        let mut rig = Rig::start();
        let mut amber_app = Window::framed(&mut rig, 0);
        let mut blue_app = Window::framed(&mut rig, 2);
        let windows = rig.state.all_windows();
        let find = |app: &str| windows.iter().find(|w| w.app_id() == app).unwrap().clone();
        let (amber, blue) = (find("olo.test.touch-0"), find("olo.test.touch-2"));
        rig.state.focus_window(&amber);
        amber_app.take_keys(&mut rig);
        blue_app.take_keys(&mut rig);
        Self { rig, amber_app, blue_app, amber, blue }
    }

    /// What the Palette, a menu or an agent sends for `window`'s guide.
    fn ask(&mut self, window: &WindowElement) -> Reply {
        let (connection, _peer) = crate::ipc::Conn::test_pair();
        self.rig.state.handle_ipc(Request::RunShortcut { id: "show-places".into(), window: Some(window.id()), output: None }, &connection).unwrap()
    }

    /// The window the guide is up for by its shortcut, if it is up.
    fn guide(&self) -> Option<u64> {
        let shown = self.rig.state.snap_info();
        shown.window.filter(|_| shown.keyboard)
    }

    /// Whether `window` fills the left half, where the guide's A puts it.
    fn in_left_half(&self, window: &WindowElement) -> bool {
        let info = self.rig.state.window_infos().into_iter().find(|i| i.id == window.id()).unwrap();
        let left = Tile::Left.fraction();
        info.tiled && info.part.is_some_and(|p| (p[0] - left.0).abs() < 0.02 && (p[2] - left.2).abs() < 0.02)
    }

    fn in_front(&self) -> u64 {
        self.rig.state.space.elements().last().unwrap().id()
    }
}

fn refused(reply: &Reply, why: NoGuide, window: &WindowElement) -> bool {
    matches!(reply, Reply::Error { message } if *message == why.reason(window.id()))
}

/// The Palette hides its layer and sends its request on two sockets, so
/// either reaches app_server first. Before, the guide came up for the
/// window named while the Palette's layer still had the keyboard, and
/// took letters typed into the Palette's field.
#[test]
fn the_palette_asks_before_its_layer_goes_or_after() {
    isolated("input_handler::places_ask_tests::the_palette_asks_before_its_layer_goes_or_after", || {
        let mut desk = Desk::new();
        // The Palette up over Amber, the keyboard its own once a key is
        // typed in its field.
        let palette = KeyboardLayer::open(&mut desk.rig, PALETTE_LAYER);
        tap(&mut desk.rig, R);
        assert!(!desk.rig.state.has_keyboard(&desk.amber), "the Palette has the keyboard");

        // Its request first, its layer still showing.
        let amber = desk.amber.clone();
        assert_eq!(desk.ask(&amber), Reply::Ok);
        assert_eq!(desk.guide(), Some(amber.id()));
        assert!(desk.rig.state.has_keyboard(&amber), "the guide is up and the Palette still has the keyboard");
        gone(&mut desk.rig, palette, PALETTE_LAYER);
        assert_eq!(desk.guide(), Some(amber.id()), "the Palette's layer going put the guide away");
        desk.amber_app.take_keys(&mut desk.rig);
        tap(&mut desk.rig, A);
        assert!(desk.in_left_half(&amber) && desk.guide().is_none(), "A places Amber");
        assert!(!desk.amber_app.take_keys(&mut desk.rig).contains(&A), "A reached the window");

        // Its layer gone first, the keyboard back with Amber.
        let palette = KeyboardLayer::open(&mut desk.rig, PALETTE_LAYER);
        tap(&mut desk.rig, R);
        gone(&mut desk.rig, palette, PALETTE_LAYER);
        assert_eq!(desk.ask(&amber), Reply::Ok);
        assert_eq!(desk.guide(), Some(amber.id()));
    });
}

/// A tab's menu names its own window, which need not be in front, and
/// Deskbar's Arrange menu names the front one. The kit sends the choice
/// and destroys the menu on two sockets. Before, a menu still up held the
/// pointer and no guide came up, with nothing said.
#[test]
fn a_menu_names_a_window_and_goes_before_or_after() {
    isolated("input_handler::places_ask_tests::a_menu_names_a_window_and_goes_before_or_after", || {
        let mut desk = Desk::new();
        let blue = desk.blue.clone();
        // Amber's menu stands for a menu of another surface than the
        // window named. Its request first: Blue comes forward, the menu
        // is put away, and its popup going afterwards changes nothing.
        let menu = desk.amber_app.open_menu(&mut desk.rig);
        assert_eq!(desk.ask(&blue), Reply::Ok);
        assert_eq!(desk.guide(), Some(blue.id()));
        assert!(desk.rig.state.has_keyboard(&blue) && !desk.rig.state.pointer.is_grabbed(), "the menu still has the keyboard or the pointer");
        desk.amber_app.close_menu(&mut desk.rig, menu);
        assert_eq!(desk.guide(), Some(blue.id()), "the menu's popup going put the guide away");
        desk.blue_app.take_keys(&mut desk.rig);
        tap(&mut desk.rig, A);
        assert!(desk.in_left_half(&blue) && desk.guide().is_none(), "A places Blue");
        assert!(!desk.blue_app.take_keys(&mut desk.rig).contains(&A), "A reached the window");

        // The menu gone first, as its program destroys it, and then its
        // request for the window in front.
        let menu = desk.amber_app.open_menu(&mut desk.rig);
        desk.amber_app.close_menu(&mut desk.rig, menu);
        assert!(desk.rig.state.has_keyboard(&blue), "the keyboard is back with Blue");
        assert_eq!(desk.ask(&blue), Reply::Ok);
        assert_eq!(desk.guide(), Some(blue.id()));
    });
}

/// A window's own menu keeps the keyboard when the window is brought
/// forward, so the guide could take no letter. The request is refused
/// with that, and nothing waits for the menu to go: an agent told Ok
/// would have typed the guide's letter into the menu.
#[test]
fn a_windows_own_menu_keeps_the_keyboard_and_the_request_is_refused() {
    isolated("input_handler::places_ask_tests::a_windows_own_menu_keeps_the_keyboard_and_the_request_is_refused", || {
        let mut desk = Desk::new();
        let amber = desk.amber.clone();
        let menu = desk.amber_app.open_menu(&mut desk.rig);
        let reply = desk.ask(&amber);
        assert!(refused(&reply, NoGuide::OwnMenu, &amber), "{reply:?}");
        let keyboard = desk.rig.state.seat.get_keyboard().unwrap().current_focus();
        assert!(desk.guide().is_none() && matches!(keyboard, Some(KeyboardFocusTarget::Popup(_))), "the menu keeps the keyboard, with no guide: {keyboard:?}");
        desk.amber_app.close_menu(&mut desk.rig, menu);
        assert!(desk.guide().is_none(), "a guide came up as the menu went");
        assert_eq!(desk.ask(&amber), Reply::Ok);
        assert_eq!(desk.guide(), Some(amber.id()));
    });
}

/// An agent asks for the guide of a window behind the one typed into.
/// What was typed before reaches the front window, the window named gets
/// the keyboard with its guide, and nothing typed while the guide is up
/// reaches either. Before, the guide came up for Blue while Amber kept
/// the keyboard, and took the letters typed into Amber.
#[test]
fn an_agent_asks_for_a_window_behind_the_one_typed_into() {
    isolated("input_handler::places_ask_tests::an_agent_asks_for_a_window_behind_the_one_typed_into", || {
        let mut desk = Desk::new();
        let (amber, blue) = (desk.amber.clone(), desk.blue.clone());
        tap(&mut desk.rig, R);
        assert_eq!(desk.amber_app.take_keys(&mut desk.rig), [R, R], "typed before the request, into the front window");

        assert_eq!(desk.ask(&blue), Reply::Ok);
        assert_eq!((desk.guide(), desk.in_front()), (Some(blue.id()), blue.id()));
        tap(&mut desk.rig, R);
        let typed = (desk.amber_app.take_keys(&mut desk.rig), desk.blue_app.take_keys(&mut desk.rig));
        assert!(!typed.0.contains(&R) && !typed.1.contains(&R), "a key typed with the guide up reached a window: {typed:?}");
        tap(&mut desk.rig, A);
        assert!(desk.in_left_half(&blue) && !desk.in_left_half(&amber), "A places the window named");
        tap(&mut desk.rig, R);
        let typed = (desk.amber_app.take_keys(&mut desk.rig), desk.blue_app.take_keys(&mut desk.rig));
        assert!(typed.0.is_empty() && typed.1 == [R, R], "with the guide gone, typing is Blue's: {typed:?}");
    });
}

/// A button held down in the front window: the request is refused, and
/// the window it names stays behind without the keyboard, so the press
/// ends where it began.
#[test]
fn a_press_holding_the_pointer_refuses_the_request_and_brings_nothing_forward() {
    isolated("input_handler::places_ask_tests::a_press_holding_the_pointer_refuses_the_request_and_brings_nothing_forward", || {
        let mut desk = Desk::new();
        let (amber, blue) = (desk.amber.clone(), desk.blue.clone());
        assert!(desk.rig.state.synthetic_input(Input::Move { x: f64::from(WIDTH / 2), y: f64::from(HEIGHT / 2) }));
        assert!(desk.rig.state.synthetic_input(Input::Button { button: BTN_LEFT, pressed: true }));
        let reply = desk.ask(&blue);
        assert!(refused(&reply, NoGuide::Held, &blue), "{reply:?}");
        assert!(desk.guide().is_none() && desk.rig.state.has_keyboard(&amber) && desk.in_front() == amber.id(), "the refused request changed the desktop");
        assert!(desk.rig.state.synthetic_input(Input::Button { button: BTN_LEFT, pressed: false }));
        assert_eq!(desk.ask(&blue), Reply::Ok);
        assert_eq!(desk.guide(), Some(blue.id()));
    });
}

/// Keyboard hints and the Overview each take letters too. Hints asked for
/// go before the guide comes up, and the Overview steps aside. Before,
/// hints stayed and their letters arrived over the guide.
#[test]
fn hints_and_the_overview_give_way_to_the_guide() {
    isolated("input_handler::places_ask_tests::hints_and_the_overview_give_way_to_the_guide", || {
        let mut desk = Desk::new();
        let amber = desk.amber.clone();
        desk.rig.state.settings.keyboard.hints = true;
        desk.rig.state.toggle_hints();
        assert!(desk.rig.state.hints.active(), "hints were asked for");
        assert_eq!(desk.ask(&amber), Reply::Ok);
        assert!(desk.guide() == Some(amber.id()) && !desk.rig.state.hints.active(), "the guide is up with hints still asked for");

        assert_eq!(desk.ask(&amber), Reply::Ok);
        assert!(desk.guide().is_none(), "asked again, the guide goes");
        desk.rig.state.open_overview();
        assert_eq!(desk.ask(&amber), Reply::Ok);
        desk.rig.state.overview_tick();
        assert!(desk.guide() == Some(amber.id()) && desk.rig.state.overview.as_ref().is_none_or(|o| o.leaving()), "the guide is up under the Overview");
    });
}

/// A pen's tip put down puts the guide away, as a click and a finger do.
/// Before, the guide stayed up under the pen and took the next letter.
#[test]
fn a_pens_tip_puts_the_guide_away() {
    isolated("input_handler::places_ask_tests::a_pens_tip_puts_the_guide_away", || {
        let mut desk = Desk::new();
        let amber = desk.amber.clone();
        assert_eq!(desk.ask(&amber), Reply::Ok);
        assert_eq!(desk.guide(), Some(amber.id()));
        let at = Abs { x: 0.5, y: 0.5, fx: 0.5, fy: 0.5 };
        let tool = TabletToolDescriptor { tool_type: TabletToolType::Pen, hardware_serial: 1, hardware_id_wacom: 0, capabilities: TabletToolCapabilities::empty() };
        let tip = Tablet { tool, at, dx: 0.0, dy: 0.0, axes: [(0.0, false); 6], wheel: (0.0, 0, false), near: true, down: true, button: (0, 0, false) };
        desk.rig.state.on_tablet_tool_tip::<Threaded>(Ev { time: 1000, device: test_touch_device(3, "pen", "DSI-1"), data: tip });
        assert!(desk.guide().is_none(), "the guide stayed up under the pen");
        tap(&mut desk.rig, A);
        assert!(!desk.in_left_half(&amber) && desk.amber_app.take_keys(&mut desk.rig).contains(&A), "A is typed into Amber again");
    });
}
