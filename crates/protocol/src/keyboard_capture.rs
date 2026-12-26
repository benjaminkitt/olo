//! Keyboard capture: a program (a virtual machine, a remote desktop's
//! viewer, a game) given every key while its window is in front, which
//! Olo's shortcuts would otherwise take. It asks with Wayland's
//! `zwp_keyboard_shortcuts_inhibit_manager_v1`, one of Olo's own with
//! `set_keyboard_capture`. app_server then asks the person, once for each
//! run of the program (app_server's `keyboard_capture`).
//!
//! Every program of the person's can read who asked and can end capture
//! ([`crate::Request::ReleaseKeyboardCapture`]). None can allow it: the
//! answer comes from the dialog on a connection app_server made for it,
//! or from Keyboard Capture in a window's tab menu.

use serde::{Deserialize, Serialize};

/// A program that asked for the keyboard since it started.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct App {
    /// What Olo calls it. Empty when Olo has no name for it.
    pub name: String,
    pub app_id: String,
    pub pid: Option<i32>,
    /// The title of the window that asked, or of the one that has the
    /// keyboard now.
    pub window_title: String,
    pub state: State,
    /// Whether a window of it has a tab of Olo's, whose menu has Keyboard
    /// Capture. An app that draws its own title bar has none.
    #[serde(default)]
    pub has_tab: bool,
}

/// Where a program is with the keyboard.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// The person hasn't answered yet.
    Asking,
    /// Its window is in front and gets every key.
    Captured,
    /// Allowed, and none of its windows has the keyboard now.
    Paused,
    /// Allowed, and its window is in front, but the person pressed Release
    /// keyboard capture. It captures again when they come back to it.
    Released,
    /// Not allowed, or ended by the person, until the program is quit.
    Refused,
}

impl State {
    /// Whether the person allows it: what Olo Rescue offers to end.
    pub fn allowed(self) -> bool {
        matches!(self, State::Captured | State::Paused | State::Released)
    }
}

/// Keyboard Capture in the tab menu of a window whose program asked.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct Menu {
    pub allowed: bool,
}

/// What app_server tells the dialog, a line of JSON each: the question
/// first, then again whenever its keys change. The dialog answers with an
/// [`Answer`] on the same socket. The end of the socket without one means
/// no.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Question {
    /// As [`shown`] gives them. Empty when there is none.
    pub app: String,
    pub window: String,
    /// The window to open over (xdg-foreign).
    pub over: String,
    /// The keys that release the keyboard and those that open Rescue, as
    /// the profile writes them.
    pub release: String,
    pub rescue: String,
}

/// The dialog's answer.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    Allow,
    Refuse,
}

/// The most characters of a name or title that are shown.
const MOST: usize = 40;

/// A program's name or a window's title as the dialog and Olo Rescue show
/// it. Both are the program's to choose, so characters that would break
/// the line or turn the text around are taken out, and a long one is cut.
pub fn shown(text: &str) -> String {
    // (Marks, embeddings, overrides and isolates of direction, and the
    // line and paragraph separators.)
    let turns = |c: char| matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    let kept: String = text.chars().filter(|c| !c.is_control() && !turns(*c)).collect();
    let kept = kept.trim();
    // (Nothing but characters that show nothing is no name.)
    if kept.chars().all(|c| c.is_whitespace() || matches!(c, '\u{200b}'..='\u{200d}' | '\u{2060}' | '\u{feff}' | '\u{3164}' | '\u{ad}')) {
        return String::new();
    }
    match kept.char_indices().nth(MOST) {
        Some((at, _)) => {
            // (Nothing that led on to what was cut: "Machine…", not
            // "Machine …" or "Machine,…". As the kit cuts its labels.)
            let cut = kept[..at].trim_end();
            let bare = cut.trim_end_matches(['—', '–', '-', ':', ';', ',', '·', '/', '|', '…']).trim_end();
            format!("{}…", if bare.is_empty() { cut } else { bare })
        }
        None => kept.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A program names itself, so a name can't turn the question's words
    /// around, break its line or push its end out of the dialog.
    #[test]
    fn a_name_cant_change_the_question_around_it() {
        assert_eq!(shown("Virtual\u{202e} Mach\nines\u{2069}"), "Virtual Machines");
        assert_eq!(shown(" \u{200b}\u{200f} "), "");
        assert_eq!(shown(&"é".repeat(40)), "é".repeat(40));
        assert_eq!(shown(&"é".repeat(41)), format!("{}…", "é".repeat(40)));
        let forty = |end: &str| "n".repeat(40 - end.chars().count()) + end;
        for end in [" ", ",", " - ", "… "] {
            assert_eq!(shown(&(forty(end) + "more")), format!("{}…", forty(end).trim_end_matches(end)), "{end:?} before the cut");
        }
        assert_eq!(shown(&(forty(")") + ", more")), forty(")") + "…");
        assert_eq!(shown("ノート 👩‍💻"), "ノート 👩‍💻", "a joined emoji stays whole");
    }
}
