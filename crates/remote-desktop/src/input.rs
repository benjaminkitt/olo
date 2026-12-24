//! The device's keys and pointer, as app_server takes them: evdev keys
//! from RDP's scancodes (typed on the session's own layout, as a
//! keyboard plugged in here would be), characters by their keysyms (from
//! devices that send characters rather than keys), the pointer in
//! REMOTE-1's pixels, five buttons and the wheel.

use std::sync::Arc;

use ironrdp_server::{KeyboardEvent, MouseButton, MouseEvent, RdpServerInputHandler};
use olo_protocol::remote_desktop::Input;

use crate::session::Session;

/// One notch of a wheel, in RDP's units (Windows' WHEEL_DELTA).
const NOTCH: i32 = 120;

pub struct Handler {
    session: Arc<Session>,
    /// The first half of a character beyond the Basic Multilingual
    /// Plane, waiting for its second (RDP sends UTF-16's code units), for
    /// releases and presses apart: a device may send both halves' presses
    /// and then both releases.
    high: [Option<u16>; 2],
    /// Wheel turns smaller than a notch (trackpads), kept until they add
    /// up to one.
    wheel: (i32, i32),
}

impl Handler {
    pub fn new(session: Arc<Session>) -> Handler {
        Handler { session, high: [None, None], wheel: (0, 0) }
    }

    fn send(&self, events: Vec<Input>) {
        if events.is_empty() {
            return;
        }
        let full = self.session.input.lock().unwrap().as_ref().is_some_and(|tx| matches!(tx.try_send(events), Err(tokio::sync::mpsc::error::TrySendError::Full(_))));
        // (app_server has stopped taking the device's input: dropping some
        // would leave keys held, so the connection ends.)
        if full {
            self.session.send(ironrdp_server::ServerEvent::Quit("app_server stopped taking the device's input".into()));
        }
    }

    fn character(&mut self, unit: u16, pressed: bool) -> Option<Input> {
        let high = &mut self.high[usize::from(pressed)];
        let code = match unit {
            0xd800..=0xdbff => {
                *high = Some(unit);
                return None;
            }
            0xdc00..=0xdfff => {
                let high = high.take()?;
                0x10000 + ((u32::from(high) - 0xd800) << 10) + (u32::from(unit) - 0xdc00)
            }
            // (A first half with no second is dropped.)
            _ => {
                *high = None;
                u32::from(unit)
            }
        };
        Some(Input::Keysym { keysym: keysym(code), pressed })
    }
}

/// The keysym of Unicode character `code` (X11's rule: Latin-1 as it is,
/// everything else at 0x01000000 and up).
fn keysym(code: u32) -> u32 {
    match code {
        0x20..=0x7e | 0xa0..=0xff => code,
        // (Return, Tab, Backspace and Escape by their function keysyms.)
        0x0d => 0xff0d,
        0x09 => 0xff09,
        0x08 => 0xff08,
        0x1b => 0xff1b,
        _ => 0x0100_0000 | code,
    }
}

/// The evdev key for an RDP scancode (PC set 1; `extended`: an E0 key).
pub fn evdev_key(code: u8, extended: bool) -> Option<u32> {
    let key = if extended {
        match code {
            0x1c => 96,  // KEY_KPENTER
            0x1d => 97,  // KEY_RIGHTCTRL
            0x35 => 98,  // KEY_KPSLASH
            0x37 => 99,  // KEY_SYSRQ (Print Screen)
            0x38 => 100, // KEY_RIGHTALT
            0x46 => 119, // KEY_PAUSE (Ctrl+Break)
            0x47 => 102, // KEY_HOME
            0x48 => 103, // KEY_UP
            0x49 => 104, // KEY_PAGEUP
            0x4b => 105, // KEY_LEFT
            0x4d => 106, // KEY_RIGHT
            0x4f => 107, // KEY_END
            0x50 => 108, // KEY_DOWN
            0x51 => 109, // KEY_PAGEDOWN
            0x52 => 110, // KEY_INSERT
            0x53 => 111, // KEY_DELETE
            0x5b => 125, // KEY_LEFTMETA
            0x5c => 126, // KEY_RIGHTMETA
            0x5d => 127, // KEY_COMPOSE (Menu)
            0x5e => 116, // KEY_POWER
            0x5f => 142, // KEY_SLEEP
            0x63 => 143, // KEY_WAKEUP
            0x10 => 165, // KEY_PREVIOUSSONG
            0x19 => 163, // KEY_NEXTSONG
            0x20 => 113, // KEY_MUTE
            0x22 => 164, // KEY_PLAYPAUSE
            0x24 => 166, // KEY_STOPCD
            0x2e => 114, // KEY_VOLUMEDOWN
            0x30 => 115, // KEY_VOLUMEUP
            _ => return None,
        }
    } else {
        match code {
            // Set 1's first 88 codes are evdev's: Escape (1) to F12 (88).
            0x01..=0x58 => u32::from(code),
            0x64..=0x6e => 183 + u32::from(code - 0x64), // F13 to F23
            0x76 => 194,                                 // F24
            0x70 => 93,                                  // KEY_KATAKANAHIRAGANA
            0x73 => 89,                                  // KEY_RO
            0x79 => 92,                                  // KEY_HENKAN
            0x7b => 94,                                  // KEY_MUHENKAN
            0x7d => 124,                                 // KEY_YEN
            0xf1 => 122,                                 // KEY_HANGEUL
            0xf2 => 123,                                 // KEY_HANJA
            _ => return None,
        }
    };
    Some(key)
}

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const BTN_SIDE: u32 = 0x113;
const BTN_EXTRA: u32 = 0x114;

fn button(b: &MouseButton) -> u32 {
    match b {
        MouseButton::Left => BTN_LEFT,
        MouseButton::Right => BTN_RIGHT,
        MouseButton::Middle => BTN_MIDDLE,
        MouseButton::X1 => BTN_SIDE,
        MouseButton::X2 => BTN_EXTRA,
        _ => BTN_LEFT,
    }
}

impl RdpServerInputHandler for Handler {
    fn keyboard(&mut self, event: KeyboardEvent) {
        let input = match event {
            // Pause comes as an extended1 Ctrl and then Num Lock.
            KeyboardEvent::Pressed { code: 0x1d, extended1: true, .. } | KeyboardEvent::Released { code: 0x1d, extended1: true, .. } => None,
            KeyboardEvent::Pressed { code: 0x45, extended1: true, .. } => Some(Input::Key { key: 119, pressed: true }),
            KeyboardEvent::Released { code: 0x45, extended1: true, .. } => Some(Input::Key { key: 119, pressed: false }),
            KeyboardEvent::Pressed { code, extended, .. } => evdev_key(code, extended).map(|key| Input::Key { key, pressed: true }),
            KeyboardEvent::Released { code, extended, .. } => evdev_key(code, extended).map(|key| Input::Key { key, pressed: false }),
            KeyboardEvent::UnicodePressed(unit) => self.character(unit, true),
            KeyboardEvent::UnicodeReleased(unit) => self.character(unit, false),
            // (The lock keys' lights: app_server keeps its own.)
            KeyboardEvent::Synchronize(_) => None,
        };
        self.send(input.into_iter().collect());
    }

    fn mouse(&mut self, event: MouseEvent) {
        let events = match event {
            MouseEvent::Move { x, y } => vec![Input::Pointer { x: f64::from(x), y: f64::from(y) }],
            MouseEvent::Button { x, y, button: b, pressed } => {
                vec![Input::Pointer { x: f64::from(x), y: f64::from(y) }, Input::Button { button: button(&b), pressed }]
            }
            MouseEvent::ButtonRel { button: b, pressed, .. } => vec![Input::Button { button: button(&b), pressed }],
            // RDP's wheel: positive turns away from the person (up) and to
            // the right, as Windows' does; ours is positive down and right.
            MouseEvent::VerticalScroll { value } => {
                self.wheel.1 -= i32::from(value);
                let notches = self.wheel.1 / NOTCH;
                self.wheel.1 %= NOTCH;
                if notches == 0 { vec![] } else { vec![Input::Wheel { dx: 0, dy: notches }] }
            }
            MouseEvent::HorizontalScroll { value } => {
                self.wheel.0 += i32::from(value);
                let notches = self.wheel.0 / NOTCH;
                self.wheel.0 %= NOTCH;
                if notches == 0 { vec![] } else { vec![Input::Wheel { dx: notches, dy: 0 }] }
            }
            // (Relative movement is for pointers locked to a window, which
            // REMOTE-1 doesn't offer.)
            _ => vec![],
        };
        self.send(events);
    }
}
