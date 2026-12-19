//! A project: what a person calls a tree (Ben, 2026-12-08: "change this so that it is
//! projects list instead, and require a project being created/selected before i can start
//! lead or open terminal so everything should be in a project"). Its name is the person's,
//! in any script; its id, which `oa` and the wire call the tree's (`tree_id`, `TREE`), is the
//! daemon's, made from the name ([`project_id`]).
//!
//! Where an id goes beyond the daemon's own tables: each agent's and terminal's environment
//! (`OLO_ARMADA_TREE`), and words (a refusal's `oa …` line). No path, socket or URL is named
//! by it: agents' folders are by their agent's id, sockets by their run's. At most
//! [`MAX_ID_LETTERS`] letters, each at most four bytes in UTF-8: 160 bytes.

use unicode_normalization::UnicodeNormalization as _;

/// The most letters a project's id made from its name has (its `-2`, where the name's is
/// taken, within them).
pub const MAX_ID_LETTERS: usize = 40;

/// The most letters in a project's name.
pub const MAX_NAME_LETTERS: usize = 80;

/// The tree the app made for terminals opened with no project, before every terminal was in
/// a project of its own (ARMADA-HOST-12): taken away where it holds nothing, named
/// "Terminals" where it holds terminals.
pub const OLD_TERMINALS: &str = "terminals";

/// What the old terminals tree is called once it is a project like any other.
pub const OLD_TERMINALS_NAME: &str = "Terminals";

/// The accent colours a project can have, by the names the host keeps, `oa` takes and
/// prints, and an agent reads. One list, read by the daemon, `oa` and the app.
pub const ACCENTS: &[&str] = &["teal", "purple", "pink"];

/// The word that clears a project's accent colour where a colour is asked for. Never kept.
pub const NO_ACCENT: &str = "none";

/// A project's accent colour as it is after `asked` ([`ACCENTS`] or [`NO_ACCENT`], without
/// regard to ASCII case) is applied to `kept`: `kept` where nothing is asked, none for
/// [`NO_ACCENT`], the colour's name in lower case for one of [`ACCENTS`]. Anything else is
/// refused in words, and nothing is applied.
pub fn accent_after(kept: Option<String>, asked: Option<&str>) -> Result<Option<String>, String> {
    let Some(asked) = asked else { return Ok(kept) };
    if asked.eq_ignore_ascii_case(NO_ACCENT) {
        return Ok(None);
    }
    ACCENTS.iter().find(|name| name.eq_ignore_ascii_case(asked)).map(|name| Some((*name).to_owned())).ok_or_else(|| format!("There’s no accent colour “{asked}”. Choose teal, purple, pink or none."))
}

/// `name` as it is kept: in Unicode's composed form (NFC: "é" one letter, however typed),
/// trimmed, each run of spaces (tabs, line breaks) one space. Refused in words where it is empty, too long, or holds
/// a control character.
pub fn checked_name(name: &str) -> Result<String, String> {
    let name: String = name.nfc().collect();
    if name.chars().any(|c| c.is_control() && !c.is_whitespace()) {
        return Err("A project’s name can’t hold a control character.".into());
    }
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    if name.is_empty() {
        return Err("A project needs a name.".into());
    }
    if name.chars().count() > MAX_NAME_LETTERS {
        return Err(format!("A project’s name is at most {MAX_NAME_LETTERS} letters."));
    }
    Ok(name)
}

/// What two names are compared by: kept as [`checked_name`] keeps them, without case. Two
/// projects of a host never have the same.
pub fn name_key(name: &str) -> String {
    let name: String = name.nfc().collect();
    name.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// The id of a project named `name`, none of those `taken` says are: its letters and digits
/// (and the marks written on them, a vowel sign's), in lower case and composed form, each run
/// of anything else one `-`, at most [`MAX_ID_LETTERS`] letters; `project` where none is
/// left; then `-2`, `-3`… where taken. "Été 2026" is `été-2026`, "ウェブサイト" itself.
/// Never [`OLD_TERMINALS`]: a project a person makes is never taken for the tree an older
/// app made, which is taken away when it holds nothing ("Terminals" is `terminals-2`).
pub fn project_id(name: &str, taken: impl Fn(&str) -> bool) -> String {
    let taken = |id: &str| id == OLD_TERMINALS || taken(id);
    let mut base = String::new();
    let mut gap = false;
    for c in name.nfc().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() || unicode_normalization::char::is_combining_mark(c) {
            if gap && !base.is_empty() {
                base.push('-');
            }
            gap = false;
            base.push(c);
        } else {
            gap = true;
        }
    }
    let base = if base.is_empty() { "project".to_owned() } else { base };
    let within = |s: &str, letters: usize| -> String { s.chars().take(letters).collect::<String>().trim_end_matches('-').to_owned() };
    let first = within(&base, MAX_ID_LETTERS);
    if !taken(&first) {
        return first;
    }
    (2u32..)
        .map(|n| {
            let suffix = format!("-{n}");
            format!("{}{suffix}", within(&base, MAX_ID_LETTERS - suffix.len()))
        })
        .find(|id| !taken(id))
        .expect("an id not taken")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An id fits everywhere one goes, whatever the name's script: at most 40 letters of at
    /// most four bytes, never a `/`, `@`, `:` or space (which a handle can't hold, and which
    /// a `TREE/HANDLE` would be read wrong by), and never one another project has.
    #[test]
    fn a_name_in_any_script_makes_an_id_that_fits() {
        assert_eq!(project_id("Été 2026", |_| false), "été-2026");
        assert_eq!(project_id("E\u{301}te\u{301} 2026", |_| false), "été-2026", "a name typed decomposed makes the same id");
        assert_eq!(project_id("  ~/src: web@site!  ", |_| false), "src-web-site");
        assert_eq!(project_id("…", |_| false), "project");
        assert_eq!(project_id("नमस्ते दुनिया", |_| false), "नमस्ते-दुनिया", "a vowel sign and a virama stay with their letters");
        let long = "ウ".repeat(60);
        let id = project_id(&long, |_| false);
        assert_eq!((id.chars().count(), id.len()), (40, 120), "40 letters of a three-byte script");
        let taken = id.clone();
        let next = project_id(&long, |s| s == taken);
        assert_eq!((next.chars().count(), next.ends_with("-2")), (40, true), "{next}");
        assert!(project_id("olo", |s| s == "olo" || s == "olo-2") == "olo-3");
        assert_eq!(project_id("Terminals", |_| false), "terminals-2", "a project made is never the old tree of terminals, swept when empty");
        for id in [&id, &next] {
            assert!(!id.contains(['/', '@', ':', ' ']) && id.len() <= 160, "{id}");
        }
        assert_eq!(name_key("  Mon   Site "), name_key("mon site"));
        assert_eq!(checked_name(" Mon \t Site ").as_deref(), Ok("Mon Site"));
        assert!(checked_name("a\u{7}b").is_err() && checked_name("   ").is_err() && checked_name(&"x".repeat(81)).is_err());
    }
}
