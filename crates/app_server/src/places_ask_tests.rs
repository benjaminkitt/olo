//! The guide of places asked for by name (issue #127): the Palette, a
//! menu and an agent each send `Request::RunShortcut` with the window it
//! is for. The guide takes the letters typed, so it comes up only on the
//! window that has the keyboard, which a window named is given first
//! when what has it gives it up. Whoever asked hears why when no guide
//! came up, and a request refused for what is held or keeps the keys
//! leaves the desktop as it was.
use olo_protocol::{Reply, Request, SyntheticEvent as Input, Tile, TouchPhase};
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
const U: u32 = 22;
const Y: u32 = 21;
const TAB: u32 = 15;
const RETURN: u32 = 28;
const CTRL: u32 = 29;
const ALT: u32 = 56;
const COMMAND: u32 = 125;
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

/// A request for Blue's guide while `hold` has something held down is
/// refused, and leaves Amber in front with the keyboard and no guide up.
/// Once `let_go` has ended it, the same request brings the guide.
fn held_refuses(mut desk: Desk, hold: impl FnOnce(&mut Desk), let_go: impl FnOnce(&mut Desk)) {
    let (amber, blue) = (desk.amber.clone(), desk.blue.clone());
    hold(&mut desk);
    let reply = desk.ask(&blue);
    assert!(refused(&reply, NoGuide::Held, &blue), "{reply:?}");
    assert!(desk.guide().is_none() && desk.rig.state.has_keyboard(&amber) && desk.in_front() == amber.id(), "the refused request changed the desktop");
    let_go(&mut desk);
    assert_eq!(desk.ask(&blue), Reply::Ok);
    assert_eq!((desk.guide(), desk.in_front()), (Some(blue.id()), blue.id()));
}

fn pen(down: bool) -> Ev<Tablet> {
    let at = Abs { x: 0.5, y: 0.5, fx: 0.5, fy: 0.5 };
    let tool = TabletToolDescriptor { tool_type: TabletToolType::Pen, hardware_serial: 1, hardware_id_wacom: 0, capabilities: TabletToolCapabilities::empty() };
    let tip = Tablet { tool, at, dx: 0.0, dy: 0.0, axes: [(0.0, false); 6], wheel: (0.0, 0, false), near: true, down, button: (0, 0, false) };
    Ev { time: 1000, device: test_touch_device(3, "pen", "DSI-1"), data: tip }
}

/// The Palette's layer takes every key while it shows, so a window
/// brought forward under it has the keyboard only until the next key.
/// The request is refused while the layer is up, and the Palette sends
/// it once its layer has gone. Before, the guide came up at once, and
/// letting go of the Return that chose the command gave the keyboard
/// back to the layer: the guide went, and the A typed next went into the
/// window.
#[test]
fn the_palettes_layer_keeps_the_keyboard_until_it_has_gone() {
    isolated("input_handler::places_ask_tests::the_palettes_layer_keeps_the_keyboard_until_it_has_gone", || {
        let mut desk = Desk::new();
        let amber = desk.amber.clone();
        let palette = KeyboardLayer::open(&mut desk.rig, PALETTE_LAYER);
        tap(&mut desk.rig, R);
        assert!(!desk.rig.state.has_keyboard(&amber), "the Palette has the keyboard");

        // Asked for with the layer still showing.
        let reply = desk.ask(&amber);
        assert!(refused(&reply, NoGuide::Overlay, &amber), "{reply:?}");
        assert!(desk.guide().is_none() && !desk.rig.state.has_keyboard(&amber), "the keyboard was taken from the Palette");

        // As the Palette asks: Return goes down in its field, its layer
        // goes, the request comes, and Return is let go last.
        assert!(desk.rig.state.synthetic_input(Input::Key { key: RETURN, pressed: true }));
        gone(&mut desk.rig, palette, PALETTE_LAYER);
        assert_eq!(desk.ask(&amber), Reply::Ok);
        assert!(desk.rig.state.synthetic_input(Input::Key { key: RETURN, pressed: false }));
        assert!(desk.guide() == Some(amber.id()) && desk.rig.state.has_keyboard(&amber), "letting go of Return put the guide away");
        desk.amber_app.take_keys(&mut desk.rig);
        tap(&mut desk.rig, A);
        assert!(desk.in_left_half(&amber) && desk.guide().is_none(), "A places Amber");
        assert!(!desk.amber_app.take_keys(&mut desk.rig).contains(&A), "A reached the window");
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
        let press = |desk: &mut Desk| {
            assert!(desk.rig.state.synthetic_input(Input::Move { x: f64::from(WIDTH / 2), y: f64::from(HEIGHT / 2) }));
            assert!(desk.rig.state.synthetic_input(Input::Button { button: BTN_LEFT, pressed: true }));
        };
        held_refuses(Desk::new(), press, |desk| assert!(desk.rig.state.synthetic_input(Input::Button { button: BTN_LEFT, pressed: false })));
    });
}

/// A finger put down on a window that takes no touch is the pointer, and
/// holds nothing until it moves or lifts. Before, the request brought
/// Blue forward under the finger, and the click made as the finger
/// lifted put the guide away and landed on Blue.
#[test]
fn a_finger_down_refuses_the_request_before_it_holds_anything() {
    isolated("input_handler::places_ask_tests::a_finger_down_refuses_the_request_before_it_holds_anything", || {
        let finger = |phase| Input::Touch { slot: 0, phase, x: f64::from(WIDTH / 2), y: f64::from(HEIGHT / 2), window: None };
        let down = |desk: &mut Desk| {
            assert!(desk.rig.state.synthetic_input(finger(TouchPhase::Down)));
            assert!(!desk.rig.state.pointer.is_grabbed() && !desk.rig.state.seat.get_touch().is_some_and(|t| t.is_grabbed()), "the finger holds a device already");
        };
        held_refuses(Desk::new(), down, |desk| assert!(desk.rig.state.synthetic_input(finger(TouchPhase::Up))));
    });
}

/// A press on a window's picture in the Overview is the Overview's own,
/// with no hold of the pointer. Before, the request sent the Overview
/// away under the press and brought Blue forward.
#[test]
fn a_window_pressed_in_the_overview_refuses_the_request() {
    isolated("input_handler::places_ask_tests::a_window_pressed_in_the_overview_refuses_the_request", || {
        let press = |desk: &mut Desk| {
            desk.rig.state.open_overview();
            let cell = desk.rig.state.overview.as_ref().unwrap().cells.iter().find(|c| c.window.id() == desk.amber.id()).unwrap().to;
            desk.rig.state.warp_pointer((cell.loc.x + cell.size.w / 3.0, cell.loc.y + cell.size.h / 3.0).into());
            desk.rig.state.overview_pointer();
            assert!(desk.rig.state.overview_button(BTN_LEFT, true) && !desk.rig.state.pointer.is_grabbed());
        };
        let let_go = |desk: &mut Desk| {
            desk.rig.state.overview_tick();
            assert!(desk.rig.state.overview_held() && desk.rig.state.overview.as_ref().is_some_and(|o| !o.leaving()), "the refused request sent the Overview away");
            assert!(desk.rig.state.overview_button(BTN_LEFT, false));
        };
        held_refuses(Desk::new(), press, let_go);
    });
}

/// Three fingers on the touchpad hold a swipe that is app_server's until
/// they lift: a workspace or the Overview follows them.
#[test]
fn fingers_swiping_on_the_touchpad_refuse_the_request() {
    isolated("input_handler::places_ask_tests::fingers_swiping_on_the_touchpad_refuse_the_request", || {
        let begin = |desk: &mut Desk| assert!(desk.rig.state.synthetic_input(Input::SwipeBegin { fingers: 3 }));
        held_refuses(Desk::new(), begin, |desk| assert!(desk.rig.state.synthetic_input(Input::SwipeEnd { cancelled: true, ms: None })));
    });
}

/// The app switcher takes the keys while Command is held, and what it
/// chose takes the keyboard as Command is let go. Before, the guide came
/// up under the switcher and took the letters that pick an app.
#[test]
fn the_app_switcher_and_a_shortcut_being_recorded_refuse_the_request() {
    isolated("input_handler::places_ask_tests::the_app_switcher_and_a_shortcut_being_recorded_refuse_the_request", || {
        let mut desk = Desk::new();
        let (amber, blue) = (desk.amber.clone(), desk.blue.clone());
        assert!(desk.rig.state.synthetic_input(Input::Key { key: COMMAND, pressed: true }));
        tap(&mut desk.rig, TAB);
        assert!(desk.rig.state.twitch.is_some(), "Command and Tab bring the switcher");
        let reply = desk.ask(&amber);
        assert!(refused(&reply, NoGuide::Switching, &amber), "{reply:?}");
        assert!(desk.guide().is_none() && desk.rig.state.twitch.is_some(), "the refused request ended the switching");
        assert!(desk.rig.state.synthetic_input(Input::Key { key: COMMAND, pressed: false }));
        assert!(desk.rig.state.has_keyboard(&blue), "the switcher chose the other app");

        // Preferences recording a shortcut: the next keys are its.
        desk.rig.state.record_shortcut(true);
        let reply = desk.ask(&blue);
        assert!(refused(&reply, NoGuide::Recording, &blue), "{reply:?}");
        assert!(desk.guide().is_none() && desk.rig.state.keymap.recording(), "the refused request ended the recording");
        desk.rig.state.record_shortcut(false);
        assert_eq!(desk.ask(&blue), Reply::Ok);
        assert_eq!(desk.guide(), Some(blue.id()));
    });
}

/// Olo Rescue shows its own workspace on every display, with the
/// person's windows put away. Before, the request brought the window
/// named into Rescue with its guide.
#[test]
fn a_window_put_away_by_rescue_stays_there() {
    isolated("input_handler::places_ask_tests::a_window_put_away_by_rescue_stays_there", || {
        let mut desk = Desk::new();
        let amber = desk.amber.clone();
        desk.rig.state.enter_rescue();
        let reply = desk.ask(&amber);
        assert!(refused(&reply, NoGuide::NoDisplay, &amber), "{reply:?}");
        assert!(desk.guide().is_none() && desk.rig.state.space.element_location(&amber).is_none(), "the refused request brought the window into Rescue");
        desk.rig.state.leave_rescue();
        assert_eq!(desk.ask(&amber), Reply::Ok);
        assert_eq!(desk.guide(), Some(amber.id()));
    });
}

/// Keyboard hints and the Overview each take letters too, and a shortcut
/// of two parts waits for its second key. Hints asked for go before the
/// guide comes up, the Overview steps aside, and the shortcut is let go.
/// Before, hints stayed and their letters arrived over the guide.
#[test]
fn hints_the_overview_and_a_waiting_shortcut_give_way_to_the_guide() {
    isolated("input_handler::places_ask_tests::hints_the_overview_and_a_waiting_shortcut_give_way_to_the_guide", || {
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

        // The first part of a shortcut of two, then the guide and its A:
        // the U typed after is the window's, not the shortcut's second key.
        assert_eq!(desk.ask(&amber), Reply::Ok);
        let two_keys = olo_protocol::shortcuts::CommandShortcut { name: "Two keys".into(), command: "/bin/sh".into(), keys: vec!["Ctrl+Alt+Y U".into()] };
        assert_eq!(desk.rig.replace_commands(vec![two_keys]), Reply::Ok);
        desk.rig.state.press_physical(&[CTRL, ALT, Y]);
        assert!(desk.rig.state.keymap.chord_waiting().is_some());
        assert_eq!(desk.ask(&amber), Reply::Ok);
        tap(&mut desk.rig, A);
        assert!(desk.guide().is_none());
        desk.amber_app.take_keys(&mut desk.rig);
        tap(&mut desk.rig, U);
        assert_eq!(desk.amber_app.take_keys(&mut desk.rig), [U, U], "the shortcut still waited for its second key");
    });
}

/// A pen's tip put down puts the guide away, as a click and a finger do,
/// and no guide comes up under a tip that is down: a pen holds no device.
/// Before, the guide stayed up under the pen and took the next letter.
#[test]
fn a_pens_tip_puts_the_guide_away_and_holds_it_off_while_down() {
    isolated("input_handler::places_ask_tests::a_pens_tip_puts_the_guide_away_and_holds_it_off_while_down", || {
        let mut desk = Desk::new();
        let amber = desk.amber.clone();
        assert_eq!(desk.ask(&amber), Reply::Ok);
        assert_eq!(desk.guide(), Some(amber.id()));
        desk.rig.state.on_tablet_tool_tip::<Threaded>(pen(true));
        assert!(desk.guide().is_none(), "the guide stayed up under the pen");
        tap(&mut desk.rig, A);
        assert!(!desk.in_left_half(&amber) && desk.amber_app.take_keys(&mut desk.rig).contains(&A), "A is typed into Amber again");

        held_refuses(desk, |_| {}, |desk| desk.rig.state.on_tablet_tool_tip::<Threaded>(pen(false)));
    });
}
