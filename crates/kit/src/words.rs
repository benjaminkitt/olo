//! An app's words in the person's language: `olo_kit_base::words`, and
//! what the kit does with it. The words an app hands a widget as a
//! literal (`Button::new("Save")`, `Menu::item("Open…", "open")`, a
//! window's title, a field's hint, a tip) are in the language chosen
//! with nothing said ([`of`]); what's made as the app goes (a file's
//! name, a sentence with a number in it) is never looked up, and is
//! asked for with `tr!` where it's the app's own words. What an app
//! paints itself (`style::label`) is its own to ask for.

pub use olo_kit_base::words::*;

use crate::SharedString;

/// A command's words as the kit's buttons and menus show them: ending in
/// the one ellipsis character (…) where they were written with three full
/// stops ("Open..."), as every other Olo label and text cut short ends
/// ("The buttons use three wider-spaced ASCII periods (`...`), whereas the
/// truncated note right beside `Edit Account...` ends with a noticeably
/// tighter single-glyph ellipsis": Gemini 4 Neon's look, 2026-11-26).
/// Only at the end, as a command's ellipsis is: a name with dots inside
/// it, and an ellipsis of four or more stops, is as it was written.
pub fn ellipsis(text: SharedString) -> SharedString {
    match before_three_dots(&text) {
        Some(rest) => SharedString::from(format!("{rest}…")),
        None => text,
    }
}

fn before_three_dots(text: &str) -> Option<&str> {
    text.strip_suffix("...").filter(|rest| !rest.is_empty() && !rest.ends_with('.'))
}

/// A command's name for a shortcut, tooltip or confirmation. Drop the
/// ellipsis and its space together, as in German “Bearbeiten …”.
pub fn command_name(label: &str) -> &str {
    let name = label.trim_end_matches('…');
    if name.len() != label.len() { name.trim_end() } else { before_three_dots(label).map_or(label, str::trim_end) }
}

/// A field's label as agents call the field: without the colon it ends
/// in, as each language writes one (“Accent colour:”, French's
/// “Couleur d’accent :” with a narrow space before it, Chinese's
/// full-width “强调色：”), or the space before that colon.
pub fn label_name(label: &str) -> &str {
    let label = label.trim_end();
    label.strip_suffix([':', '：']).map_or(label, str::trim_end)
}

/// A control in the Preferences search index. It was recorded with the
/// Mac profile and without the colon a translated field label may have.
pub fn setting_label(name: &str, platform: olo_protocol::Platform) -> &str {
    let name = olo_kit_base::keys::setting_name(name, platform);
    label_name(lookup(&format!("{name}:")).or_else(|| lookup(name)).unwrap_or(name))
}

/// `text` as a widget shows it: a literal in the language chosen (the
/// same string, in English and where the language has no word for it:
/// nothing is made); anything else as it is.
pub fn of(text: impl Into<SharedString>) -> SharedString {
    let text = text.into();
    match text.as_static() {
        Some(written) => {
            let said = tr(written);
            // (A translation is no literal: it's never looked up again,
            // as a word of another language that is also an English one
            // would be.)
            if std::ptr::eq(said, written) { text } else { SharedString::new(said) }
        }
        None => {
            // (Not a literal: shown as it is. Written down if words made
            // at run time are being found, unless the layer made it.)
            unasked(&text);
            text
        }
    }
}

/// What agents call a control (`agent_value`, a field's `name`): as
/// `of`, but a name made from its label (already in the language: "Command
/// key" from "Command key:") isn't a word never asked for.
pub fn of_name(name: impl Into<SharedString>) -> SharedString {
    let name = name.into();
    match name.as_static() {
        Some(_) => of(name),
        None => name,
    }
}

/// Each of `texts` as a widget shows it (a tab view's tabs, a menu
/// field's choices): the same list in English.
pub fn of_all(texts: std::rc::Rc<[SharedString]>) -> std::rc::Rc<[SharedString]> {
    if current().code != "en" {
        return texts.iter().cloned().map(of).collect();
    }
    // (In English as they are; written down if Olo's words are being.)
    if recording() || finding_unasked() {
        for t in texts.iter() {
            match t.as_static() {
                Some(t) => note(t),
                None => unasked(t),
            }
        }
    }
    texts
}

/// The language chosen again from Olo's setting, for a program without
/// windows whose words reach the person (a service's notifications):
/// an app's is chosen as it starts and follows the setting, a service
/// calls this before it makes what's shown (one question to the window
/// server). `$OLO_LANGUAGE` for a test.
pub fn choose() {
    crate::theme::choose_language();
}

/// Words that reach a widget as plain text but are the app's own, by
/// what they say (an alert's title, message and buttons, given as
/// `&str`): in the language chosen where it has them.
pub fn of_text(text: &str) -> SharedString {
    match lookup(text) {
        Some(said) => SharedString::new(said),
        None => SharedString::new(text.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Three full stops at a command's end are the one ellipsis; dots
    /// anywhere else, an ellipsis already, or more than three are as
    /// written.
    #[test]
    fn a_commands_three_stops_are_one_ellipsis() {
        let shown = |t: &'static str| ellipsis(SharedString::from(t)).to_string();
        assert_eq!(shown("Open..."), "Open…");
        assert_eq!(shown("Edit Account..."), "Edit Account…");
        assert_eq!(shown("Open…"), "Open…");
        assert_eq!(shown("notes...txt"), "notes...txt");
        assert_eq!(shown("Wait...."), "Wait....");
        assert_eq!(shown("..."), "...");
        assert_eq!(shown("Save"), "Save");
    }
}
