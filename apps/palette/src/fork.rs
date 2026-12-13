//! The fork's "All" scope: Olo's own, other apps and files found at once,
//! and where the palette starts (the owner, 2026-12-12: "Keep scopes, but
//! add an additional "All" scope that is the default, and Ctrl then cycles
//! through the existing 3 plus All. All should search Olo, other apps and
//! files."). See FORK.md.

use crate::Scope;
use crate::sources::{Item, Kind, other_app};

/// All's placeholder in the query field.
pub const HINT: &str = "Search Olo, apps and files";

/// All's name in the key hint ("Ctrl All").
pub const NAME: &str = "All";

/// Whether files are looked for as it's typed: in Files, and in All.
pub fn searches_files(scope: Scope) -> bool {
    matches!(scope, Scope::Files | Scope::All)
}

/// What All ranks for a query: every app, command, window and setting
/// (Olo's and other programs'), then the found menus, passwords, events
/// and files, then the path in the clipboard.
pub fn everything<'a>(fixed: &'a [Item], context: &'a [Item], found: [&'a Vec<Item>; 4], copied: &'a Option<Item>) -> impl Iterator<Item = &'a Item> {
    fixed.iter().chain(context).chain(found.into_iter().flatten()).chain(copied)
}

/// How far up All puts what a thing is (the owner, 2026-12-12: "tweak
/// the All scope in the palette to prioritize Olo apps/preferences >
/// Other apps > Files. Right now, apps are often way down the list below
/// files/folders."): Olo's apps, panels and settings first, then other
/// programs' apps and the rest, files last. A tier is worth more than
/// the model's whole difference between two good matches, so the order
/// holds; the model still orders things within one.
fn standing(item: &Item) -> i32 {
    match item.kind {
        Kind::File => 0,
        Kind::Application if other_app(item) => 150,
        Kind::Application | Kind::Preference | Kind::Setting => 300,
        _ => 150,
    }
}

/// All's `scores` (the model's, for `found` as matched against `words`
/// typed) with each one's [`standing`] added: only for a match on a word
/// (the start of the title or of a word in it, the title, its keywords),
/// so letters merely in order ("nts") don't lift an app over a file whose
/// name was typed.
pub fn with_standing(found: &[(&Item, i32)], words: usize, scores: Vec<i32>) -> Vec<i32> {
    let worded = 30 * words.max(1) as i32;
    found.iter().zip(scores).map(|((item, matched), s)| if *matched >= worded { s + standing(item) } else { s }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::{Action, Kind};

    /// The palette opens on All, and a tap of Ctrl goes round all four,
    /// coming back to it.
    #[test]
    fn all_comes_first_and_ctrl_goes_round_the_four() {
        let round: Vec<Scope> = std::iter::successors(Some(Scope::All), |s| Some(s.next())).take(5).collect();
        assert_eq!(round, [Scope::All, Scope::Olo, Scope::Files, Scope::Apps, Scope::All]);
        assert_eq!(Scope::All.hint(), HINT);
        assert_eq!(Scope::Apps.next().name(), "All");
    }

    /// All finds what each of the three finds, files included.
    #[test]
    fn all_finds_olos_other_apps_and_files() {
        let terminal = Item::new(Kind::Application, "Terminal", Action::Spawn(vec!["olo-terminal".into()]));
        let gimp = Item::new(Kind::Application, "GNU Image Manipulation Program", Action::Launch("gimp-3.0 %U".into(), Default::default()));
        let file = Item::new(Kind::File, "notes.txt", Action::Spawn(vec!["olo-open".into()]));
        for item in [&terminal, &gimp, &file] {
            assert!(Scope::All.has(item), "{} is All's", item.title);
        }
        assert!(searches_files(Scope::All) && searches_files(Scope::Files) && !searches_files(Scope::Olo) && !searches_files(Scope::Apps));
        let (fixed, files, none) = (vec![terminal, gimp], vec![file], Vec::new());
        let titles: Vec<&str> = everything(&fixed, &[], [&none, &none, &none, &files], &None).map(|i| i.title.as_str()).collect();
        assert_eq!(titles, ["Terminal", "GNU Image Manipulation Program", "notes.txt"]);
    }

    /// Scored by how well they match, All puts an Olo app or panel first,
    /// another program's app next, a file last, even one whose whole name
    /// was typed; a file still beats an app found only by letters in
    /// order.
    #[test]
    fn all_puts_olo_then_other_apps_then_files() {
        let words = crate::rank::words("notes");
        let file = Item::new(Kind::File, "notes", Action::Spawn(vec!["olo-open".into()]));
        let other = Item::new(Kind::Application, "Notes Plus", Action::Launch("notes-plus".into(), Default::default()));
        let ours = Item::new(Kind::Application, "Olo Notes", Action::Spawn(vec!["olo-notes".into()]));
        let panel = Item::new(Kind::Preference, "Notes Sync", Action::Spawn(vec!["olo-preferences".into(), "notes".into()])).subtitle("Preferences");
        let fuzzy = Item::new(Kind::Application, "New Other Thing Editor Suite", Action::Spawn(vec!["olo-nothing".into()]));
        let items = [file, other, ours, panel, fuzzy];
        let found = crate::sources::ranked_with(&words, items.iter(), |found| with_standing(found, words.len(), found.iter().map(|(_, m)| *m).collect()));
        let titles: Vec<&str> = found.iter().map(|(_, i, _)| i.title.as_str()).collect();
        assert_eq!(titles, ["Notes Sync", "Olo Notes", "Notes Plus", "notes", "New Other Thing Editor Suite"]);
    }
}
