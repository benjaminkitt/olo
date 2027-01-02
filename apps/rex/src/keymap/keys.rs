//! Rex bindings distinguish a character in the current layout from a
//! bracketed physical position. The latter uses Wayland's evdev code.

use std::borrow::Cow;

use olo_kit::{KeyDownEvent, Keystroke, WindowCx, keys};
use olo_rex_client::KeyEvent as RexKeyEvent;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct KeyChord {
    ctrl: bool,
    alt: bool,
    shift: bool,
    meta: bool,
    key: String,
    physical: Option<u32>,
}

impl KeyChord {
    pub(super) fn parse(raw: &str) -> Option<Self> {
        Self::parse_binding(raw, false)
    }

    pub(super) fn parse_binding(raw: &str, block: bool) -> Option<Self> {
        let mut chord = Self { ctrl: false, alt: false, shift: false, meta: false, key: String::new(), physical: None };
        let mut parts = raw.trim().split('+').map(str::trim);
        let token = parts.next_back()?;
        let last = token.to_ascii_lowercase();
        for part in parts {
            let flag = match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => &mut chord.ctrl,
                "alt" | "opt" | "option" => &mut chord.alt,
                "shift" => &mut chord.shift,
                "meta" | "cmd" | "super" | "command" | "win" => &mut chord.meta,
                _ => return None,
            };
            if std::mem::replace(flag, true) {
                return None;
            }
        }
        if let Some(code) = last.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            let physical = physical_code(code)?;
            chord.physical = Some(physical);
            chord.key = position_name(physical)?.to_owned();
        } else {
            let (base, shifted) = keys::unshifted(&last);
            // Block plugins can publish ctrl+d and ctrl+D separately.
            // Rex normalizes application keys to ctrl+d and ctrl+shift+d.
            chord.shift |= shifted || last == "plus" || block && token.len() == 1 && token.as_bytes()[0].is_ascii_uppercase();
            chord.key = logical_name(base).to_owned();
            if chord.key.chars().count() != 1 && position_code(&chord.key).is_none() {
                return None;
            }
        }
        Some(chord)
    }

    pub(super) fn from_keystroke(ks: &Keystroke, cmd: bool, physical: Option<u32>) -> Self {
        let (key, shift) = keys::named(ks);
        Self { ctrl: ks.modifiers.control && !cmd, alt: ks.modifiers.alt, shift: shift && keep_shift(cmd), meta: cmd || ks.modifiers.platform, key: logical_name(&key).to_owned(), physical }
    }

    // Express a local binding on the same physical keys as the desktop.
    // A user can reserve a prefix by a different name on another layout.
    pub(super) fn position(&self, command: olo_protocol::CommandKey, letters: &olo_protocol::letters::Letters) -> Option<olo_protocol::Chord> {
        use olo_protocol::{Chord, CommandKey};
        let (alt, cmd) = match command {
            CommandKey::Command => (self.alt, self.meta),
            CommandKey::Alt => (self.meta, self.alt),
            CommandKey::Control if self.meta => return None,
            CommandKey::Control => (self.alt, false),
        };
        let key = self.physical.or_else(|| position_code(&self.key))?;
        let chord = Chord { key, ctrl: self.ctrl, shift: self.shift, alt, cmd };
        if self.physical.is_some() { Some(chord) } else { letters.press(chord) }
    }

    pub(super) fn matches(&self, input: &Self) -> bool {
        self.ctrl == input.ctrl
            && self.alt == input.alt
            && self.shift == input.shift
            && self.meta == input.meta
            && self.physical.map_or_else(|| self.key == input.key, |code| input.physical == Some(code))
    }

    pub(super) fn escape(&self) -> bool {
        self.key == "escape" && !self.ctrl && !self.alt && !self.shift && !self.meta
    }

    pub(super) fn format_human(&self) -> String {
        self.hint(crate::alternate::profile().is_some())
    }

    pub(super) fn hint(&self, lowercase: bool) -> String {
        let mut label = String::new();
        for (held, symbol) in [(self.ctrl, '⌃'), (self.alt, '⌥'), (self.shift, '⇧'), (self.meta, '⌘')] {
            if held {
                label.push(symbol);
            }
        }
        let key = match self.key.as_str() {
            "enter" => "↩",
            "escape" => "Esc",
            "backspace" => "⌫",
            "tab" => "⇥",
            "space" => "Space",
            "up" => "↑",
            "down" => "↓",
            "left" => "←",
            "right" => "→",
            key => key,
        };
        if !lowercase && key.len() == 1 {
            label.push_str(&key.to_ascii_uppercase());
        } else {
            label.push_str(key);
        }
        label
    }
}

fn logical_name(key: &str) -> &str {
    match key {
        "return" => "enter",
        "esc" => "escape",
        " " => "space",
        "arrowup" | "arrow_up" => "up",
        "arrowdown" | "arrow_down" => "down",
        "arrowleft" | "arrow_left" => "left",
        "arrowright" | "arrow_right" => "right",
        "pgup" | "page_up" => "pageup",
        "pgdown" | "page_down" => "pagedown",
        "comma" => ",",
        "period" => ".",
        "slash" => "/",
        "backslash" => "\\",
        "minus" => "-",
        "equal" | "plus" => "=",
        "bracketleft" | "bracket_left" => "[",
        "bracketright" | "bracket_right" => "]",
        "backquote" | "grave" => "`",
        "quote" | "apostrophe" => "'",
        "semicolon" => ";",
        key => key,
    }
}

/// Physical codes absent from the kit's shortcut table or distinct from a
/// key it names the same way, such as Return on the numeric keypad.
const EXTRA: &[(u32, &str)] = &[
    (29, "control_left"),
    (42, "shift_left"),
    (54, "shift_right"),
    (55, "numpad_multiply"),
    (56, "alt_left"),
    (58, "caps_lock"),
    (69, "num_lock"),
    (70, "scroll_lock"),
    (71, "numpad_7"),
    (72, "numpad_8"),
    (73, "numpad_9"),
    (74, "numpad_subtract"),
    (75, "numpad_4"),
    (76, "numpad_5"),
    (77, "numpad_6"),
    (78, "numpad_add"),
    (79, "numpad_1"),
    (80, "numpad_2"),
    (81, "numpad_3"),
    (82, "numpad_0"),
    (83, "numpad_decimal"),
    (86, "intl_backslash"),
    (89, "intl_ro"),
    (92, "convert"),
    (94, "non_convert"),
    (96, "numpad_enter"),
    (97, "control_right"),
    (98, "numpad_divide"),
    (99, "print_screen"),
    (100, "alt_right"),
    (110, "insert"),
    (113, "audio_volume_mute"),
    (114, "audio_volume_down"),
    (115, "audio_volume_up"),
    (116, "power"),
    (117, "numpad_equal"),
    (119, "pause"),
    (121, "numpad_comma"),
    (124, "intl_yen"),
    (125, "meta_left"),
    (126, "meta_right"),
    (127, "context_menu"),
    (133, "copy"),
    (135, "paste"),
    (137, "cut"),
    (138, "help"),
    (142, "sleep"),
    (143, "wake_up"),
    (158, "browser_back"),
    (159, "browser_forward"),
    (163, "media_track_next"),
    (164, "media_play_pause"),
    (165, "media_track_previous"),
    (166, "media_stop"),
    (173, "browser_refresh"),
    (183, "f13"),
    (184, "f14"),
    (185, "f15"),
    (186, "f16"),
    (187, "f17"),
    (188, "f18"),
    (189, "f19"),
    (190, "f20"),
    (191, "f21"),
    (192, "f22"),
    (193, "f23"),
    (194, "f24"),
];

fn position_name(code: u32) -> Option<&'static str> {
    if code == 96 {
        return Some("numpad_enter");
    }
    keys::key_name(code).or_else(|| EXTRA.iter().find(|(n, _)| *n == code).map(|(_, s)| *s))
}

fn position_code(key: &str) -> Option<u32> {
    match keys::evdev(key) {
        0 => EXTRA.iter().find(|(_, s)| *s == key).map(|(n, _)| *n),
        code => Some(code),
    }
}

fn physical_code(code: &str) -> Option<u32> {
    let compact = code.replace('_', "");
    if let Some(letter) = compact.strip_prefix("key").filter(|s| s.len() == 1 && s.as_bytes()[0].is_ascii_alphabetic()) {
        return position_code(letter);
    }
    if let Some(digit) = compact.strip_prefix("digit").filter(|s| s.len() == 1 && s.as_bytes()[0].is_ascii_digit()) {
        return position_code(digit);
    }
    EXTRA.iter().find(|(_, s)| s.replace('_', "") == compact).map(|(n, _)| *n).or_else(|| position_code(logical_name(&compact)))
}

fn wire_name(key: &str) -> String {
    if key.len() == 1 {
        match key.as_bytes()[0] {
            b'a'..=b'z' => return format!("key_{key}"),
            b'0'..=b'9' => return format!("digit_{key}"),
            _ => {}
        }
    }
    match key {
        "up" => "arrow_up",
        "down" => "arrow_down",
        "left" => "arrow_left",
        "right" => "arrow_right",
        "pageup" => "page_up",
        "pagedown" => "page_down",
        "," => "comma",
        "." => "period",
        "/" => "slash",
        "\\" => "backslash",
        "-" => "minus",
        "=" => "equal",
        "[" => "bracket_left",
        "]" => "bracket_right",
        "`" => "backquote",
        "'" => "quote",
        ";" => "semicolon",
        _ if position_code(key).is_some() => key,
        _ => "unidentified",
    }
    .to_owned()
}

fn wire_event(chord: &KeyChord, text: String, composing: bool, action: &str) -> RexKeyEvent {
    let mut mods = String::new();
    for (held, name) in [(chord.shift, "shift"), (chord.ctrl, "ctrl"), (chord.alt, "alt"), (chord.meta, "super")] {
        if held {
            if !mods.is_empty() {
                mods.push('+');
            }
            mods.push_str(name);
        }
    }
    let unshifted_codepoint = match chord.key.as_str() {
        "space" => u32::from(' '),
        key if key.chars().count() == 1 => u32::from(key.chars().next().unwrap()),
        _ => 0,
    };
    let key = match chord.physical {
        Some(code) => wire_name(position_name(code).unwrap_or("unidentified")),
        None => wire_name(&chord.key),
    };
    let consumed_mods = if chord.shift && !text.is_empty() { "shift".into() } else { String::new() };
    RexKeyEvent { key, mods, consumed_mods, text, unshifted_codepoint, composing, action: action.to_owned() }
}

// The standalone terminal receives a synthetic Shift with Command.
// The OTalk host gets one too if Keyboard lists it as a terminal.
pub(super) fn keep_shift(cmd: bool) -> bool {
    !cmd || crate::alternate::profile().is_some() && !crate::HostedRex::terminal_keys()
}

/// Olo sends a dedicated Command key to a terminal as right Control.
pub fn cmd_held(ks: &Keystroke) -> bool {
    ks.modifiers.control && olo_kit::right_control_held() && olo_kit_base::keys::command_key()
}

/// The Windows profile also uses ordinary Control for menu shortcuts.
pub fn command_held(ks: &Keystroke) -> bool {
    ks.modifiers.control && (olo_kit::right_control_held() || !olo_kit_base::keys::command_key())
}

/// The terminal fallback interprets Command as Control, as Olo Terminal does.
pub fn to_rex_key_event(e: &KeyDownEvent, cmd: bool) -> RexKeyEvent {
    let mut key = KeyChord::from_keystroke(&e.keystroke, cmd, None);
    if cmd {
        key.meta = false;
        key.ctrl = true;
    }
    let text = if cmd { String::new() } else { e.keystroke.key_char.clone().unwrap_or_default() };
    wire_event(&key, text, e.keystroke.composing, if e.is_held { "repeat" } else { "press" })
}

/// A Lua binding gets the actual final key, including its Command modifier.
pub fn to_forwarded_key(e: &KeyDownEvent, cmd: bool, physical: Option<u32>) -> RexKeyEvent {
    let key = KeyChord::from_keystroke(&e.keystroke, cmd, physical);
    wire_event(&key, e.keystroke.key_char.clone().unwrap_or_default(), e.keystroke.composing, if e.is_held { "repeat" } else { "press" })
}

pub fn released_key(k: &Keystroke, cmd: bool, physical: Option<u32>) -> RexKeyEvent {
    wire_event(&KeyChord::from_keystroke(k, cmd, physical), String::new(), k.composing, "release")
}

/// Decode one key for pane.send_key. A sequence or a second key is invalid.
pub fn parse_send_key(raw: &str) -> Result<RexKeyEvent, String> {
    let chord = KeyChord::parse(raw).ok_or("Expected a single Rex key chord.")?;
    let text = if chord.ctrl || chord.alt || chord.meta {
        String::new()
    } else if chord.key == "space" {
        " ".to_owned()
    } else if chord.key.chars().count() == 1 {
        let c = chord.key.chars().next().unwrap();
        if chord.shift { keys::shifted(c).unwrap_or_else(|| c.to_ascii_uppercase()).to_string() } else { c.to_string() }
    } else {
        String::new()
    };
    Ok(wire_event(&chord, text, false, "press"))
}

/// Update the window when a terminal takes the keyboard or the user
/// changes the Option key setting. Other views keep normal Alt shortcuts.
pub fn configure_terminal(cx: &mut WindowCx, active_terminal: bool) {
    use crate::settings::otalk::{OptionKey, current};
    if crate::alternate::profile().is_none() {
        return;
    }
    let choice = if active_terminal { current().option_key() } else { OptionKey::Automatic };
    let (left, right) = match choice {
        OptionKey::Automatic | OptionKey::SendsAlt => (false, false),
        OptionKey::ComposesCharacters => (true, true),
        OptionKey::LeftSendsAlt => (false, true),
        OptionKey::RightSendsAlt => (true, false),
    };
    cx.set_alt_composition(left, right);
}

/// Give explicit bindings first refusal. Only text reaching the terminal
/// consumes the selected Alt key. Named keys such as Alt+Left retain it.
/// The OTalk host turns ⌘←, ⌘→ and ⌘⌫ into a shell's own keys here. The
/// standalone client gets those from app_server.
pub fn terminal_key<'a>(event: &'a KeyDownEvent, cx: &mut WindowCx) -> Cow<'a, KeyDownEvent> {
    if let Some(key) = olo_kit::term_keys::mac_line_key(event, cx) {
        return Cow::Owned(key);
    }
    let k = &event.keystroke;
    let mut event = Cow::Borrowed(event);
    if k.modifiers.alt && !k.modifiers.control && !k.modifiers.platform && cx.alt_as_text() && k.key_char.as_ref().is_some_and(|s| !s.is_empty()) {
        event.to_mut().keystroke.modifiers.alt = false;
    }
    event
}
