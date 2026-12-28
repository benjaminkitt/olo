//! The guide of places asked for by name (issue #127): the Palette, a
//! menu and an agent each send `Request::RunShortcut` with the window it
//! is for. The guide takes the letters typed, so it comes up only on the
//! window that has the keyboard, which a window named is given first
//! when what has it gives it up. Whoever asked hears why when no guide
//! came up, and a request refused for what is held or keeps the keys
//! leaves the desktop as it was. The guide never stands beside anything
//! else that waits for the next key: what begins to wait with the guide
//! up puts the guide away.
use olo_protocol::{Reply, Request, SyntheticEvent as Input, Tile, TouchPhase};
use smithay::backend::input::{DeviceCapability, TabletToolCapabilities, TabletToolDescriptor, TabletToolType};

use super::{
    program_key_tests::gone,
    touch_input_tests::{KeyboardLayer, Window, lock_cycle, lock_cycle_last},
};
use crate::{
    focus::KeyboardFocusTarget,
    input_thread::{Abs, Button, Dev, Ev, Tablet, Threaded, test_device},
    power::PALETTE_LAYER,
    shell::{WindowElement, snap::NoGuide},
    test_panels::{HEIGHT, Rig, WIDTH, isolated},
};

const ESC: u32 = 1;
const A: u32 = 30;
const H: u32 = 35;
const R: u32 = 19;
const U: u32 = 22;
const Y: u32 = 21;
const Z: u32 = 44;
const TAB: u32 = 15;
const RETURN: u32 = 28;
const CTRL: u32 = 29;
const ALT: u32 = 56;
const SHIFT: u32 = 42;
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
        ask(&mut self.rig, window)
    }

    fn guide(&self) -> Option<u64> {
        guide(&self.rig)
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

/// The request for `window`'s guide, as the Palette, a menu and an agent
/// send it.
fn ask(rig: &mut Rig, window: &WindowElement) -> Reply {
    let (connection, _peer) = crate::ipc::Conn::test_pair();
    rig.state.handle_ipc(Request::RunShortcut { id: "show-places".into(), window: Some(window.id()), output: None }, &connection).unwrap()
}

/// The window the guide is up for by its shortcut, if it is up.
fn guide(rig: &Rig) -> Option<u64> {
    let shown = rig.state.snap_info();
    shown.window.filter(|_| shown.keyboard)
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

/// Two tablets of one model. Their pens have no serial number, so the
/// two pens read alike and only the tablet tells them apart.
fn tablets() -> [Dev; 2] {
    [test_device(3, "tablet-a", DeviceCapability::TabletTool), test_device(4, "tablet-b", DeviceCapability::TabletTool)]
}

/// The pen of `tablet`, its tip down or lifted.
pub(super) fn pen(tablet: &Dev, down: bool) -> Ev<Tablet> {
    let at = Abs { x: 0.5, y: 0.5, fx: 0.5, fy: 0.5 };
    let tool = TabletToolDescriptor { tool_type: TabletToolType::Pen, hardware_serial: 0, hardware_id_wacom: 0, capabilities: TabletToolCapabilities::empty() };
    let tip = Tablet { tool, at, dx: 0.0, dy: 0.0, axes: [(0.0, false); 6], wheel: (0.0, 0, false), near: true, down, button: (0, 0, false) };
    Ev { time: 1000, device: tablet.clone(), data: tip }
}

/// `mouse`'s left button pressed or let go.
fn click(mouse: &Dev, pressed: bool) -> Ev<Button> {
    Ev { time: 1000, device: mouse.clone(), data: Button { code: BTN_LEFT, pressed } }
}

/// A shortcut of two keys that belongs to the desktop: Control, Option
/// and Y, then U.
fn desktop_group(rig: &mut Rig) {
    let two_keys = olo_protocol::shortcuts::CommandShortcut { name: "Two keys".into(), command: "/bin/sh".into(), keys: vec!["Ctrl+Alt+Y U".into()], ..Default::default() };
    assert_eq!(rig.replace_commands(vec![two_keys]), Reply::Ok);
}

/// A shortcut of two keys that the window with the keyboard keeps for
/// itself, as Armada keeps Command+D then H. Here it is Control, Shift
/// and Y, then H. app_server passes the first key on and the window waits
/// for the second. (Told to the keymap once a key has gone to this window,
/// which is when app_server reads the window's own groups.)
fn window_group(rig: &mut Rig) {
    tap(rig, SHIFT);
    rig.state.keymap.window_chords(&[("Ctrl+Shift+Y H".parse().unwrap(), None, "host")], "olo.test", true);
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

/// A menu's hold of the pointer is no press, but a button held down on
/// the menu is one. Before, the request put Amber's menu away under the
/// press and brought Blue forward.
///
/// A button is held by the device that pressed it, so a second pointer
/// pressing and letting go of the same button leaves the first device's
/// press held. Before, its release let the mouse's press go too.
#[test]
fn a_button_held_on_a_menu_refuses_the_request() {
    isolated("input_handler::places_ask_tests::a_button_held_on_a_menu_refuses_the_request", || {
        let mut desk = Desk::new();
        let (amber, blue) = (desk.amber.clone(), desk.blue.clone());
        let mouse = test_device(5, "mouse", DeviceCapability::Pointer);
        let menu = desk.amber_app.open_menu(&mut desk.rig);
        assert!(desk.rig.state.synthetic_input(Input::Move { x: f64::from(WIDTH / 2), y: f64::from(HEIGHT / 2) }));
        desk.rig.state.on_pointer_button::<Threaded>(click(&mouse, true));
        assert!(desk.rig.state.menu_holds_pointer(), "the press ended the menu's hold of the pointer");
        let reply = desk.ask(&blue);
        assert!(refused(&reply, NoGuide::Held, &blue), "{reply:?}");
        let keyboard = desk.rig.state.seat.get_keyboard().unwrap().current_focus();
        assert!(desk.guide().is_none() && matches!(keyboard, Some(KeyboardFocusTarget::Popup(_))) && desk.in_front() == amber.id(), "the refused request put the menu away: {keyboard:?}");

        // A second pointer presses the same button and lets it go.
        assert!(desk.rig.state.synthetic_input(Input::Button { button: BTN_LEFT, pressed: true }));
        assert!(desk.rig.state.synthetic_input(Input::Button { button: BTN_LEFT, pressed: false }));
        let reply = desk.ask(&blue);
        assert!(refused(&reply, NoGuide::Held, &blue), "the other pointer's release let the mouse's press go: {reply:?}");
        let keyboard = desk.rig.state.seat.get_keyboard().unwrap().current_focus();
        assert!(desk.guide().is_none() && matches!(keyboard, Some(KeyboardFocusTarget::Popup(_))) && desk.in_front() == amber.id(), "the menu went under the mouse's press: {keyboard:?}");

        desk.rig.state.on_pointer_button::<Threaded>(click(&mouse, false));
        assert_eq!(desk.ask(&blue), Reply::Ok);
        assert_eq!((desk.guide(), desk.in_front()), (Some(blue.id()), blue.id()));
        desk.amber_app.close_menu(&mut desk.rig, menu);
        assert_eq!(desk.guide(), Some(blue.id()), "the menu's going put the guide away");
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
            assert!(desk.rig.state.overview_button(super::SYNTHETIC_DEVICE, BTN_LEFT, true) && !desk.rig.state.pointer.is_grabbed());
        };
        let let_go = |desk: &mut Desk| {
            desk.rig.state.overview_tick();
            assert!(desk.rig.state.overview_held() && desk.rig.state.overview.as_ref().is_some_and(|o| !o.leaving()), "the refused request sent the Overview away");
            assert!(desk.rig.state.overview_button(super::SYNTHETIC_DEVICE, BTN_LEFT, false));
        };
        held_refuses(Desk::new(), press, let_go);
    });
}

/// Three fingers on the touchpad hold a swipe that is app_server's until
/// they lift: a workspace or the Overview follows them.
///
/// In the other order, fingers beginning a swipe on the touchpad with
/// the guide up dismiss it at once, as a press does, before the swipe is
/// decided. A typed letter then reaches the window, and a request even
/// for the guide's own window is refused while the swipe goes on.
/// Before, the guide stayed while the swipe was being decided, and A
/// placed Amber under the fingers.
#[test]
fn fingers_swiping_on_the_touchpad_refuse_the_request() {
    isolated("input_handler::places_ask_tests::fingers_swiping_on_the_touchpad_refuse_the_request", || {
        let begin = |desk: &mut Desk| assert!(desk.rig.state.synthetic_input(Input::SwipeBegin { fingers: 3 }));
        let end = |desk: &mut Desk| assert!(desk.rig.state.synthetic_input(Input::SwipeEnd { cancelled: true, ms: None }));
        let mut desk = Desk::new();
        let amber = desk.amber.clone();
        assert_eq!(desk.ask(&amber), Reply::Ok);
        begin(&mut desk);
        assert!(desk.guide().is_none(), "the guide stayed as the swipe began");
        desk.amber_app.take_keys(&mut desk.rig);
        tap(&mut desk.rig, A);
        assert!(!desk.in_left_half(&amber) && desk.amber_app.take_keys(&mut desk.rig).contains(&A), "A is typed into Amber again");
        let reply = desk.ask(&amber);
        assert!(refused(&reply, NoGuide::Held, &amber) && desk.guide().is_none(), "asked for its own window during the swipe: {reply:?}");
        end(&mut desk);
        assert!(desk.guide().is_none(), "the swipe called off brought the guide back");

        held_refuses(desk, begin, end);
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

/// Keyboard hints and the Overview each take letters too, and give way
/// to a request as they do to a window brought forward: hints asked for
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

/// A shortcut of two keys owns the next key once it has its first, so a
/// request that comes while it waits is refused and the shortcut goes on
/// waiting. Before, the request let the shortcut go and its second key
/// landed on the guide, where a letter can place the window.
#[test]
fn a_shortcut_waiting_for_its_second_key_refuses_the_request() {
    isolated("input_handler::places_ask_tests::a_shortcut_waiting_for_its_second_key_refuses_the_request", || {
        let mut desk = Desk::new();
        let amber = desk.amber.clone();

        // One the window keeps for itself: its first key went on to the
        // window, and so does the second.
        window_group(&mut desk.rig);
        desk.amber_app.take_keys(&mut desk.rig);
        desk.rig.state.press_physical(&[CTRL, SHIFT, Y]);
        assert!(desk.amber_app.take_keys(&mut desk.rig).contains(&Y), "the window's own first key reached it");
        let reply = desk.ask(&amber);
        assert!(refused(&reply, NoGuide::Waiting, &amber), "{reply:?}");
        assert!(desk.guide().is_none());
        tap(&mut desk.rig, H);
        assert_eq!(desk.amber_app.take_keys(&mut desk.rig), [H, H], "the window's second key reached it");
        assert_eq!(desk.ask(&amber), Reply::Ok);
        assert_eq!(desk.ask(&amber), Reply::Ok);
        assert!(desk.guide().is_none(), "asked again, the guide goes");

        // One of the desktop's: Escape after the refusal is still the
        // shortcut's key, and lets it go.
        desktop_group(&mut desk.rig);
        desk.rig.state.press_physical(&[CTRL, ALT, Y]);
        assert!(desk.rig.state.keymap.chord_waiting().is_some());
        let reply = desk.ask(&amber);
        assert!(refused(&reply, NoGuide::Waiting, &amber), "{reply:?}");
        assert!(desk.guide().is_none() && desk.rig.state.keymap.chord_waiting().is_some(), "the refused request let the shortcut go");
        desk.amber_app.take_keys(&mut desk.rig);
        tap(&mut desk.rig, ESC);
        assert!(desk.rig.state.keymap.chord_waiting().is_none() && desk.amber_app.take_keys(&mut desk.rig).is_empty(), "Escape was not the shortcut's");
        assert_eq!(desk.ask(&amber), Reply::Ok);
    });
}

/// A shortcut of two keys that begins with the guide up puts the guide
/// away first, as a shortcut of one key does, and has the next key.
/// Before, the guide stayed and read that key: Escape put away only the
/// guide, and the U typed next ran the command the person had cancelled.
#[test]
fn a_shortcut_of_two_keys_begun_puts_the_guide_away() {
    isolated("input_handler::places_ask_tests::a_shortcut_of_two_keys_begun_puts_the_guide_away", || {
        let mut desk = Desk::new();
        let amber = desk.amber.clone();
        desktop_group(&mut desk.rig);
        assert_eq!(desk.ask(&amber), Reply::Ok);
        assert_eq!(desk.guide(), Some(amber.id()));
        desk.rig.state.press_physical(&[CTRL, ALT, Y]);
        assert!(desk.guide().is_none() && desk.rig.state.keymap.chord_waiting().is_some(), "the guide stayed as the shortcut began");
        tap(&mut desk.rig, ESC);
        assert!(desk.rig.state.keymap.chord_waiting().is_none(), "Escape left the shortcut waiting");
        desk.amber_app.take_keys(&mut desk.rig);
        tap(&mut desk.rig, U);
        assert_eq!(desk.amber_app.take_keys(&mut desk.rig), [U, U], "U is typed into Amber");
    });
}

/// The same for a shortcut the window keeps for itself: app_server
/// passes its first key on, and the window waits for the second. Before,
/// the guide stayed and took that second key.
#[test]
fn a_windows_own_shortcut_begun_puts_the_guide_away() {
    isolated("input_handler::places_ask_tests::a_windows_own_shortcut_begun_puts_the_guide_away", || {
        let mut desk = Desk::new();
        let amber = desk.amber.clone();
        window_group(&mut desk.rig);
        assert_eq!(desk.ask(&amber), Reply::Ok);
        assert_eq!(desk.guide(), Some(amber.id()));
        desk.amber_app.take_keys(&mut desk.rig);
        desk.rig.state.press_physical(&[CTRL, SHIFT, Y]);
        assert!(desk.guide().is_none(), "the guide stayed as the window's own shortcut began");
        assert!(desk.amber_app.take_keys(&mut desk.rig).contains(&Y), "the first key reached the window");
        tap(&mut desk.rig, H);
        assert_eq!(desk.amber_app.take_keys(&mut desk.rig), [H, H], "the second key is the window's");
    });
}

/// Preferences begins to record a shortcut with the guide up: the next
/// keys are the recording's, so the guide goes. Before, the guide stayed
/// and took the Escape meant to end the recording.
#[test]
fn a_recording_begun_puts_the_guide_away() {
    isolated("input_handler::places_ask_tests::a_recording_begun_puts_the_guide_away", || {
        let mut desk = Desk::new();
        let amber = desk.amber.clone();
        assert_eq!(desk.ask(&amber), Reply::Ok);
        assert_eq!(desk.guide(), Some(amber.id()));
        desk.rig.state.record_shortcut(true);
        assert!(desk.guide().is_none(), "the guide stayed as the recording began");
        tap(&mut desk.rig, ESC);
        assert!(!desk.rig.state.keymap.recording(), "Escape left the recording on");
    });
}

/// The lock screen takes every key, the password's letters among them,
/// and the guide reads keys before anything else does. The guide goes as
/// the screen locks, and a request is refused while it is locked: a
/// guide under the lock would take the S of a password as a place.
/// (`lock_cycle` types S, Right and Return while locked, and checks that
/// the lock screen got each.)
#[test]
fn the_lock_holds_the_guide_off() {
    isolated("input_handler::places_ask_tests::the_lock_holds_the_guide_off", || {
        let mut desk = Desk::new();
        let amber = desk.amber.clone();
        lock_cycle(
            &mut desk.rig,
            |rig| {
                assert_eq!(ask(rig, &amber), Reply::Ok);
                assert_eq!(guide(rig), Some(amber.id()));
            },
            |rig| {
                assert!(guide(rig).is_none(), "the guide stayed under the lock");
                let reply = ask(rig, &amber);
                assert!(refused(&reply, NoGuide::Locked, &amber) && guide(rig).is_none(), "{reply:?}");
            },
        );
        assert_eq!(desk.ask(&amber), Reply::Ok);
        assert_eq!(desk.guide(), Some(amber.id()));
    });
}

/// No shortcut of two keys begins under the lock, where app_server runs
/// none of its shortcuts and nothing would end the group: its first key
/// is taken there and begins nothing. One begun before the lock ends as
/// the lock comes up.
///
/// Before, the first key of the built-in Control+Option+Command+Z group,
/// typed last at the lock screen, waited through the unlock with no
/// timer. A key within five seconds of it finished the group: Z here was
/// taken as the group's second key (Zoom) and never reached Amber, and
/// any other key was swallowed. A request was refused as Waiting until a
/// key came.
#[test]
fn a_shortcut_of_two_keys_begins_nothing_under_the_lock() {
    isolated("input_handler::places_ask_tests::a_shortcut_of_two_keys_begins_nothing_under_the_lock", || {
        let mut desk = Desk::new();
        let amber = desk.amber.clone();
        let first = [CTRL, ALT, COMMAND, Z];
        let typed_last = |rig: &mut Rig| rig.state.press_physical(&first);

        // The group's first key typed last at the lock screen, then the
        // next key typed into Amber.
        lock_cycle_last(&mut desk.rig, |_| {}, |_| {}, typed_last);
        assert!(!desk.rig.state.keymap.group_waits(std::time::Instant::now()), "the group begun at the lock screen outlived it");
        desk.amber_app.take_keys(&mut desk.rig);
        tap(&mut desk.rig, Z);
        assert_eq!(desk.amber_app.take_keys(&mut desk.rig), [Z, Z], "Z finished a group begun at the lock screen");

        // Then a request for the guide.
        lock_cycle_last(&mut desk.rig, |_| {}, |_| {}, typed_last);
        assert_eq!(desk.ask(&amber), Reply::Ok);
        assert_eq!(desk.guide(), Some(amber.id()));
        assert_eq!(desk.ask(&amber), Reply::Ok);

        // The group begun before the lock.
        desk.rig.state.press_physical(&first);
        assert!(desk.rig.state.keymap.chord_waiting().is_some());
        lock_cycle(&mut desk.rig, |_| {}, |rig| assert!(!rig.state.keymap.group_waits(std::time::Instant::now()), "the group waited under the lock"));
        desk.amber_app.take_keys(&mut desk.rig);
        tap(&mut desk.rig, Z);
        assert_eq!(desk.amber_app.take_keys(&mut desk.rig), [Z, Z], "Z finished a group begun before the lock");
        assert_eq!(desk.ask(&amber), Reply::Ok);
    });
}

/// The key that ends the screen saver goes on to whatever takes keys, so
/// no guide stands under the saver: one that is up goes as the saver
/// starts, and a request is refused while it runs. Before, a guide under
/// the saver took the key that ended it and could place a window.
#[test]
fn the_screen_saver_holds_the_guide_off() {
    isolated("input_handler::places_ask_tests::the_screen_saver_holds_the_guide_off", || {
        let mut desk = Desk::new();
        let (amber, blue) = (desk.amber.clone(), desk.blue.clone());
        desk.rig.state.saver.use_test_launches();
        assert_eq!(desk.ask(&amber), Reply::Ok);
        desk.rig.state.start_screen_saver(crate::saver::Start::Test);
        assert!(desk.rig.state.saver.running() && desk.guide().is_none(), "the guide stayed under the screen saver");
        let reply = desk.ask(&blue);
        assert!(refused(&reply, NoGuide::Asleep, &blue), "{reply:?}");
        assert!(desk.guide().is_none() && desk.in_front() == amber.id(), "the refused request brought a window forward");
        desk.rig.state.stop_screen_saver();
        assert_eq!(desk.ask(&blue), Reply::Ok);
        assert_eq!(desk.guide(), Some(blue.id()));
    });
}

/// The same for displays that fall asleep: the key that wakes them goes
/// on to whatever takes keys.
#[test]
fn sleeping_displays_hold_the_guide_off() {
    isolated("input_handler::places_ask_tests::sleeping_displays_hold_the_guide_off", || {
        let mut desk = Desk::new();
        let (amber, blue) = (desk.amber.clone(), desk.blue.clone());
        let power = &mut desk.rig.state.settings.power;
        (power.display_off_minutes, power.battery_display_off_minutes, power.lock_on_display_off) = (5, None, false);
        desk.rig.state.settings.screen_saver.enabled = false;
        assert_eq!(desk.ask(&amber), Reply::Ok);
        // Five minutes with nothing touched.
        desk.rig.state.power.test_idle_for(std::time::Duration::from_secs(300));
        desk.rig.state.power_tick();
        assert!(desk.rig.state.power.display_asleep() && desk.guide().is_none(), "the guide stayed as the displays fell asleep");
        let reply = desk.ask(&blue);
        assert!(refused(&reply, NoGuide::Asleep, &blue), "{reply:?}");
        assert!(desk.guide().is_none() && desk.in_front() == amber.id(), "the refused request brought a window forward");
        desk.rig.state.power_activity();
        assert_eq!(desk.ask(&blue), Reply::Ok);
        assert_eq!(desk.guide(), Some(blue.id()));
    });
}

/// A pen's tip put down puts the guide away, as a click and a finger do,
/// and no guide comes up under a tip that is down: a pen holds no device.
/// Before, the guide stayed up under the pen and took the next letter.
///
/// Two pens with no serial number read alike, so each is known by its
/// tablet: one lifting leaves the other down, and a tablet unplugged
/// takes only its own pen with it. Before, the second pen's lift let the
/// guide come up under the first pen's stroke.
#[test]
fn a_pens_tip_puts_the_guide_away_and_holds_it_off_while_down() {
    isolated("input_handler::places_ask_tests::a_pens_tip_puts_the_guide_away_and_holds_it_off_while_down", || {
        let mut desk = Desk::new();
        let (amber, blue) = (desk.amber.clone(), desk.blue.clone());
        let [first, second] = tablets();
        for tablet in [&first, &second] {
            desk.rig.state.on_device_added::<Threaded>(tablet.clone());
        }
        assert_eq!(desk.ask(&amber), Reply::Ok);
        assert_eq!(desk.guide(), Some(amber.id()));
        desk.rig.state.on_tablet_tool_tip::<Threaded>(pen(&first, true));
        assert!(desk.guide().is_none(), "the guide stayed up under the pen");
        tap(&mut desk.rig, A);
        assert!(!desk.in_left_half(&amber) && desk.amber_app.take_keys(&mut desk.rig).contains(&A), "A is typed into Amber again");

        // The second tablet's pen comes down and lifts: the first is
        // still down.
        desk.rig.state.on_tablet_tool_tip::<Threaded>(pen(&second, true));
        desk.rig.state.on_tablet_tool_tip::<Threaded>(pen(&second, false));
        let reply = desk.ask(&blue);
        assert!(refused(&reply, NoGuide::Held, &blue), "the other tablet's pen lifted this one: {reply:?}");

        // The first tablet is unplugged with its pen down, and the
        // second stays: that pen lifts no more, so nothing is held but
        // the second pen while it is down.
        desk.rig.state.on_device_removed::<Threaded>(first);
        held_refuses(desk, |desk| desk.rig.state.on_tablet_tool_tip::<Threaded>(pen(&second, true)), |desk| desk.rig.state.on_tablet_tool_tip::<Threaded>(pen(&second, false)));
    });
}
