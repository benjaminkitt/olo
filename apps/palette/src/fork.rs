//! The fork's "All" scope: Olo's own, other apps and files found at once,
//! and where the palette starts (the owner, 2026-12-12: "Keep scopes, but
//! add an additional "All" scope that is the default, and Ctrl then cycles
//! through the existing 3 plus All. All should search Olo, other apps and
//! files."). See FORK.md.

use crate::Scope;
use crate::sources::Item;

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
}
