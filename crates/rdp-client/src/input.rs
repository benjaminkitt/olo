//! Translate Olo's evdev keys and pointer events to RDP input.

use ironrdp_pdu::input::fast_path::{FastPathInputEvent as Event, KeyboardFlags};
use ironrdp_pdu::input::mouse::PointerFlags;
use ironrdp_pdu::input::mouse_x::PointerXFlags;
use ironrdp_pdu::input::{InputEvent, MousePdu, MouseXPdu, ScanCodePdu, SyncPdu, UnicodePdu, scan_code, sync, unicode};

use crate::Input;

/// A window can disappear before the kit delivers its final key and button
/// releases. Keep the outstanding releases on the connection that sent the presses.
#[derive(Default)]
pub(crate) struct Held {
    at: (u16, u16),
    buttons: Vec<u32>,
    keys: Vec<Input>,
}

impl Held {
    /// Record only events with a wire encoding. Repeats leave one release
    /// in the original press order. A character leaves the list on key up.
    pub(crate) fn record(&mut self, input: Input, width: u16, height: u16) -> bool {
        if let Input::Pointer { x, y } | Input::Button { x, y, .. } | Input::Wheel { x, y, .. } = input
            && x < width
            && y < height
        {
            self.at = (x, y);
        }
        match input {
            Input::Button { button, pressed, .. } => track(&mut self.buttons, button, pressed),
            Input::Key { key, pressed } => track(&mut self.keys, Input::Key { key, pressed: false }, pressed),
            Input::Character { ch, pressed } => track(&mut self.keys, Input::Character { ch, pressed: false }, pressed),
            Input::Pointer { .. } | Input::Wheel { .. } => true,
        }
    }

    pub(crate) fn releases(self, width: u16, height: u16) -> Vec<Event> {
        // A smaller desktop may have replaced the one where the drag began.
        let (x, y) = (self.at.0.min(width - 1), self.at.1.min(height - 1));
        let buttons = self.buttons.into_iter().map(|button| Input::Button { x, y, button, pressed: false });
        buttons.chain(self.keys.into_iter().rev()).flat_map(encode).collect()
    }
}

fn track<T: PartialEq>(held: &mut Vec<T>, release: T, pressed: bool) -> bool {
    if let Some(i) = held.iter().position(|v| *v == release) {
        if !pressed {
            held.remove(i);
        }
    } else if pressed {
        // The supported physical keys fit easily. Bound simultaneous
        // Unicode presses too, even if a caller never sends their releases.
        if held.len() == 256 {
            return false;
        }
        held.push(release);
    }
    true
}

pub(crate) fn encode(input: Input) -> Vec<Event> {
    match input {
        Input::Pointer { x, y } => vec![mouse(x, y, PointerFlags::MOVE, 0)],
        Input::Button { x, y, button, pressed } => {
            let mut flags = match button {
                0x110 => PointerFlags::LEFT_BUTTON,
                0x111 => PointerFlags::RIGHT_BUTTON,
                0x112 => PointerFlags::MIDDLE_BUTTON_OR_WHEEL,
                0x113 | 0x114 => {
                    let mut flags = if button == 0x113 { PointerXFlags::BUTTON1 } else { PointerXFlags::BUTTON2 };
                    flags.set(PointerXFlags::DOWN, pressed);
                    return vec![Event::MouseEventEx(MouseXPdu { flags, x_position: x, y_position: y })];
                }
                _ => return Vec::new(),
            };
            flags.set(PointerFlags::DOWN, pressed);
            vec![mouse(x, y, flags, 0)]
        }
        Input::Wheel { x, y, dx, dy } => {
            if dx == 0 && dy == 0 {
                return Vec::new();
            }
            // Servers can ignore wheel coordinates. Move to the scroll target first.
            let mut events = Vec::with_capacity(3);
            events.push(mouse(x, y, PointerFlags::MOVE, 0));
            for (flags, mut delta) in [(PointerFlags::HORIZONTAL_WHEEL, dx), (PointerFlags::VERTICAL_WHEEL, dy)] {
                while delta != 0 {
                    // Two whole notches fit in RDP's signed nine bits. Split before
                    // reversing the vertical axis so i16::MIN also works.
                    let step = delta.clamp(-240, 240);
                    let rotation = if flags == PointerFlags::VERTICAL_WHEEL { -step } else { step };
                    events.push(mouse(x, y, flags, rotation));
                    delta -= step;
                }
            }
            events
        }
        Input::Key { key, pressed } => key_events(key, pressed),
        Input::Character { ch, pressed } => {
            let flags = key_flags(pressed);
            ch.encode_utf16(&mut [0; 2]).iter().map(|&unit| Event::UnicodeKeyboardEvent(flags, unit)).collect()
        }
    }
}

fn mouse(x: u16, y: u16, flags: PointerFlags, rotation: i16) -> Event {
    Event::MouseEvent(MousePdu { flags, x_position: x, y_position: y, number_of_wheel_rotation_units: rotation })
}

fn key_flags(pressed: bool) -> KeyboardFlags {
    if pressed { KeyboardFlags::empty() } else { KeyboardFlags::RELEASE }
}

fn key_events(key: u32, pressed: bool) -> Vec<Event> {
    let mut flags = key_flags(pressed);
    // PC set 1 agrees with evdev through F12. See remote-desktop's evdev_key.
    let code = match key {
        1..=88 => key as u8,
        89 => 0x73, // Ro
        92 => 0x79, // Henkan
        93 => 0x70, // Katakana/Hiragana
        94 => 0x7b, // Muhenkan
        119 => {
            // Pause sends Ctrl and Num Lock together with the E1 prefix.
            flags.insert(KeyboardFlags::EXTENDED1);
            return vec![Event::KeyboardEvent(flags, 0x1d), Event::KeyboardEvent(flags, 0x45)];
        }
        122 => 0xf1,                           // Hangul
        123 => 0xf2,                           // Hanja
        124 => 0x7d,                           // Yen
        183..=193 => 0x64 + (key - 183) as u8, // F13 to F23
        194 => 0x76,                           // F24
        _ => {
            flags.insert(KeyboardFlags::EXTENDED);
            match key {
                96 => 0x1c,  // Keypad Enter
                97 => 0x1d,  // Right Ctrl
                98 => 0x35,  // Keypad Divide
                99 => 0x37,  // Print Screen
                100 => 0x38, // Right Alt
                102 => 0x47, // Home
                103 => 0x48, // Up
                104 => 0x49, // Page Up
                105 => 0x4b, // Left
                106 => 0x4d, // Right
                107 => 0x4f, // End
                108 => 0x50, // Down
                109 => 0x51, // Page Down
                110 => 0x52, // Insert
                111 => 0x53, // Delete
                113 => 0x20, // Mute
                114 => 0x2e, // Volume Down
                115 => 0x30, // Volume Up
                116 => 0x5e, // Power
                125 => 0x5b, // Left Meta
                126 => 0x5c, // Right Meta
                127 => 0x5d, // Menu
                142 => 0x5f, // Sleep
                143 => 0x63, // Wake
                163 => 0x19, // Next track
                164 => 0x22, // Play/Pause
                165 => 0x10, // Previous track
                166 => 0x24, // Stop
                _ => return Vec::new(),
            }
        }
    };
    vec![Event::KeyboardEvent(flags, code)]
}

/// Slow-path input uses different bits for the same keyboard flags.
pub(crate) fn slow(event: Event) -> Option<InputEvent> {
    Some(match event {
        Event::KeyboardEvent(fast, code) => {
            use scan_code::KeyboardFlags as ScanFlags;
            let mut flags = ScanFlags::empty();
            flags.set(ScanFlags::EXTENDED, fast.contains(KeyboardFlags::EXTENDED));
            flags.set(ScanFlags::EXTENDED_1, fast.contains(KeyboardFlags::EXTENDED1));
            // DOWN means the key was already down before this event.
            flags.set(ScanFlags::DOWN | ScanFlags::RELEASE, fast.contains(KeyboardFlags::RELEASE));
            InputEvent::ScanCode(ScanCodePdu { flags, key_code: u16::from(code) })
        }
        Event::UnicodeKeyboardEvent(fast, unicode_code) => {
            let mut flags = unicode::KeyboardFlags::empty();
            flags.set(unicode::KeyboardFlags::RELEASE, fast.contains(KeyboardFlags::RELEASE));
            InputEvent::Unicode(UnicodePdu { flags, unicode_code })
        }
        Event::MouseEvent(mouse) => InputEvent::Mouse(mouse),
        Event::MouseEventEx(mouse) => InputEvent::MouseX(mouse),
        Event::MouseEventRel(mouse) => InputEvent::MouseRel(mouse),
        Event::SyncEvent(fast) => InputEvent::Sync(SyncPdu { flags: sync::SyncToggleFlags::from_bits_retain(u32::from(fast.bits())) }),
        Event::QoeEvent(_) => return None,
    })
}
