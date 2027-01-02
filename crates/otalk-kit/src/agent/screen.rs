//! What Claude Code’s screen says about the request it works on.
//! `olo_agent_screen` knows its dialogs and its errors for all of Olo. What
//! only a request has to tell apart is read here.

use std::path::{Path, PathBuf};

use olo_agent_screen::{self as screens, Agent};

use super::progress::{Limit, Reason};

const CLAUDE: Agent = Agent::Claude;
/// A short drop isn’t worth a person’s attention. Claude Code tries 10 times.
const PATIENCE: u32 = 3;
/// Enough of a request to know it by.
const KNOWN: usize = 24;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum Screen {
    /// Nothing that helps here, such as a page that is being drawn.
    #[default]
    Unknown,
    Working,
    Asking {
        listed: bool,
    },
    Stopped {
        reason: Reason,
        resets: Option<String>,
    },
    /// Claude Code is at its prompt. The person may have begun to type there.
    Ready,
}

impl Screen {
    pub fn read(text: &str) -> Self {
        if let Some(words) = screens::claude_limit_menu(text) {
            return Self::limited(Limit::Menu, &words);
        }
        let lines = screens::foreground_rows(CLAUDE, text);
        let field = screens::field_span(CLAUDE, text);
        let state = screens::classify(CLAUDE, text);
        let asks = match state {
            screens::State::Blocked => true,
            screens::State::Working => false,
            screens::State::Idle => screens::parse_question(CLAUDE, text).is_some() || screens::parse_full_permissions_warning(text).is_some() || (field.is_none() && waits(&lines)),
        };
        if asks {
            return Self::Asking { listed: listed(&lines) };
        }
        let said = field.map_or(&lines[..], |(top, _)| last_turn(&lines[..top]));
        // The foot says “esc to interrupt” during a retry too.
        if let Some(reason) = retrying(said) {
            return Self::Stopped { reason, resets: None };
        }
        if state == screens::State::Working {
            return Self::Working;
        }
        if field.is_none() {
            return Self::Unknown;
        }
        if let Some(words) = screens::claude_limit_line(text) {
            return Self::limited(if screens::claude_goes_on_by_itself(text) { Limit::Continues } else { Limit::Reached }, &words);
        }
        match refused(said).or_else(|| screens::parse_api_error(CLAUDE, text).and_then(|words| fault(&words))) {
            Some(reason) => Self::Stopped { reason, resets: None },
            None => Self::Ready,
        }
    }

    /// “You've hit your limit · resets 8:06pm (America/Los_Angeles)”.
    fn limited(limit: Limit, words: &str) -> Self {
        let resets = words.split_once("resets ").map(|(_, when)| when.trim().to_owned()).filter(|when| !when.is_empty());
        Self::Stopped { reason: Reason::Limit(limit), resets }
    }
}

/// The rows since the person’s last message. Claude Code sets that message at
/// the edge, after a mark.
fn last_turn<'a, 'b>(rows: &'a [&'b str]) -> &'a [&'b str] {
    let from = rows.iter().rposition(|row| row.strip_prefix('❯').is_some_and(|words| !words.trim().is_empty()));
    &rows[from.map_or(0, |row| row + 1)..]
}

/// A narrow terminal wraps a line. The rest stands under it, up to an empty row.
fn joined(rows: &[&str]) -> String {
    rows.iter().map(|row| row.trim()).take_while(|row| !row.is_empty()).collect::<Vec<_>>().join(" ")
}

/// “✻ Connection refused … (ECONNREFUSED) · retrying in 14s · attempt 6/10”.
fn retrying(said: &[&str]) -> Option<Reason> {
    let at = said.iter().rposition(|row| row.starts_with(['✻', '✽', '✶', '✳', '✢', '·', '*']))?;
    let line = joined(&said[at..]);
    let (what, count) = line.split_once("· retrying in ")?;
    let attempt: u32 = count.split_once("attempt ")?.1.split('/').next()?.trim().parse().ok()?;
    if attempt < PATIENCE { None } else { fault(what) }
}

/// What the last thing Claude Code said leaves to the person, apart from its
/// service’s errors.
fn refused(said: &[&str]) -> Option<Reason> {
    let at = said.iter().rposition(|row| row.trim_start().starts_with(['⎿', '∷', '●']) && row.len() - row.trim_start().len() < 8)?;
    let line = joined(&said[at..]);
    // (Claude Code puts a non-breaking space after some of its marks.)
    let words = line.trim_start_matches(|c: char| matches!(c, '⎿' | '∷' | '●') || c.is_whitespace());
    if words.starts_with("Not logged in") || words.contains("Please run /login") {
        Some(Reason::SignedOut)
    } else if words.starts_with("There's an issue with the selected model") {
        Some(Reason::Model)
    } else {
        None
    }
}

/// An error of Claude Code’s service, by what the person can do about it.
fn fault(words: &str) -> Option<Reason> {
    let low = words.to_lowercase();
    let any = |signs: &[&str]| signs.iter().any(|sign| low.contains(sign));
    let status = low.split(|c: char| !c.is_ascii_digit()).filter_map(|number| number.parse::<u16>().ok()).find(|number| (400..600).contains(number));
    if any(&["connection", "econn", "enotfound", "eai_again", "etimedout", "timed out", "certificate", "network"]) {
        Some(Reason::Offline)
    } else if status == Some(401) || any(&["authentication", "/login"]) {
        Some(Reason::SignedOut)
    } else if status.is_some_and(|number| number == 429 || number >= 500) || any(&["overloaded", "at capacity", "rate limit"]) {
        Some(Reason::Busy)
    } else {
        None
    }
}

/// Whether one answer of a list is marked. The person’s own messages have the
/// same mark at the edge.
fn listed(lines: &[&str]) -> bool {
    lines.iter().rev().filter(|row| !row.trim().is_empty()).take(18).any(|row| {
        let Some(answer) = row.trim_start().strip_prefix('❯') else { return false };
        let numbered = answer.trim_start().split_once('.').is_some_and(|(n, _)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
        !answer.trim().is_empty() && (row.starts_with(' ') || numbered)
    })
}

/// A page without a prompt that waits for a key, such as those of a first start.
fn waits(lines: &[&str]) -> bool {
    let foot = lines.iter().rev().filter(|row| !row.trim().is_empty()).take(3).any(|row| {
        let low = row.to_lowercase();
        ["esc to cancel", "esc to go back", "enter to continue", "enter to confirm", "enter to select"].iter().any(|keys| low.contains(keys))
    });
    foot || listed(lines)
}

/// Whether the screen shows words that OTalk sent. The start of long ones
/// scrolls away, so their end will do.
pub(super) fn shows(text: &str, words: &str) -> bool {
    let close = |text: &str| text.chars().filter(|c| !c.is_whitespace()).collect::<Vec<char>>();
    let (screen, words) = (close(&screens::foreground_rows(CLAUDE, text).concat()), close(words));
    let known = words.len().min(KNOWN);
    let holds = |part: &[char]| known > 0 && screen.windows(known).any(|seen| seen == part);
    holds(&words[..known]) || holds(&words[words.len() - known..])
}

/// How many answers below the mark “Yes, I trust this folder” is, when Claude
/// Code asks about `folder` and about nothing more than that.
pub(super) fn trusts(text: &str, folder: &Path) -> Option<isize> {
    let asked = screens::parse_folder_trust_for(CLAUDE, text)?;
    let named = asked.folder.as_deref()?;
    let named = match (named.strip_prefix("~/"), olo_xdg::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(named),
    };
    // A wrapped path can lose a space at the end of a row.
    let close = |path: &Path| path.to_string_lossy().split_whitespace().collect::<String>();
    let ours = close(&named) == close(folder);
    (ours && asked.marked && !asked.is_add_dir && asked.repository.is_none()).then_some(asked.trust_index as isize - asked.selected_index as isize)
}

/// The last thing a program said before it ended, on one line.
pub(super) fn last_words(text: &str) -> String {
    let rows: Vec<&str> = screens::foreground_rows(CLAUDE, text).into_iter().map(str::trim).collect();
    let end = rows.iter().rposition(|row| !row.is_empty()).map_or(0, |at| at + 1);
    let start = rows[..end].iter().rposition(|row| row.is_empty()).map_or(0, |at| at + 1);
    let said = rows[start..end].join(" ");
    match said.char_indices().nth(200) {
        Some((cut, _)) => format!("{}…", said[..cut].trim_end()),
        None => said,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A screen of Claude Code 2.1.358, as its terminal showed it.
    fn screen(name: &str) -> String {
        let all = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/claude-2.1.358.txt")).unwrap();
        let (_, from) = all.split_once(&format!("=== {name}\n")).unwrap_or_else(|| panic!("no screen {name}"));
        from.split("\n=== ").next().unwrap().to_owned()
    }

    fn stopped(reason: Reason, resets: Option<&str>) -> Screen {
        Screen::Stopped { reason, resets: resets.map(str::to_owned) }
    }

    #[test]
    fn each_stop_is_told_from_the_others() {
        let resets = Some("8:06pm (America/Los_Angeles)");
        for (name, expected) in [
            ("working", Screen::Working),
            ("done", Screen::Ready),
            ("signed-out", stopped(Reason::SignedOut, None)),
            ("refused-key", stopped(Reason::SignedOut, None)),
            ("model", stopped(Reason::Model, None)),
            ("dropped", stopped(Reason::Offline, None)),
            ("refused", stopped(Reason::Offline, None)),
            ("refused-last", stopped(Reason::Offline, None)),
            ("overloaded", stopped(Reason::Busy, None)),
            ("rate-limit", stopped(Reason::Busy, None)),
            ("limit", stopped(Reason::Limit(Limit::Continues), resets)),
            ("limit-menu", stopped(Reason::Limit(Limit::Menu), resets)),
            ("limit-cancelled", stopped(Reason::Limit(Limit::Reached), resets)),
        ] {
            assert_eq!(Screen::read(&screen(name)), expected, "{name}");
        }
        // A short drop is no reason to call anybody.
        assert_eq!(Screen::read(&screen("dropped").replace("attempt 5/10", "attempt 2/10")), Screen::Working);
        // Claude Code went on after the error. The person’s own words can name one too.
        assert_eq!(Screen::read(&screen("rate-limit-over")), Screen::Ready);
        assert_eq!(Screen::read(&screen("done").replace("First words.", "Show “Not logged in · Please run /login”.")), Screen::Ready);
    }

    /// In a pane of 110 columns or more, Claude Code opens its diff panel at
    /// the right by itself. A diff can quote any of the words above.
    #[test]
    fn a_diff_beside_claude_codes_words_says_nothing_about_the_request() {
        let recorded = |name: &str| std::fs::read_to_string(format!("{}/../agent-screen/tests/fixtures/claude-2.1.358-diff-panel-{name}.txt", env!("CARGO_MANIFEST_DIR"))).unwrap();
        assert_eq!(Screen::read(&recorded("command")), Screen::Asking { listed: true });
        assert_eq!(Screen::read(&recorded("work-under-a-draft")), Screen::Working);
        let idle = recorded("idle");
        let row = idle.lines().find(|row| row.contains("Diff panel shown")).unwrap();
        let (said, quoted) = row.split_once('│').unwrap();
        let beside = |said: &str, quoted: &str, width: usize| idle.replace(row, &format!("{said:<width$}│{quoted}"));
        let width = said.chars().count();
        for words in ["Not logged in · Please run /login", "There's an issue with the selected model (claude-opus-5-6)."] {
            assert_eq!(Screen::read(&beside(said, &format!(" 29 +{words}"), width)), Screen::Ready, "{words}");
            // Claude Code’s own words in the same row are a stop.
            assert!(matches!(Screen::read(&beside(&format!("  ⎿  {words}"), quoted, width)), Screen::Stopped { .. }), "{words}");
        }
    }

    #[test]
    fn every_page_of_a_first_start_waits_for_the_person() {
        for (name, listed) in [
            ("text-style", true),
            ("own-key", true),
            ("sign-in-method", true),
            ("sign-in-code", false),
            ("security-notes", false),
            ("trust", true),
            ("trust-home", true),
            ("login", true),
            ("permission", true),
        ] {
            assert_eq!(Screen::read(&screen(name)), Screen::Asking { listed }, "{name}");
        }
        // Nothing to answer while it starts.
        assert_eq!(Screen::read(""), Screen::Unknown);
    }

    #[test]
    fn only_the_folder_otalk_made_is_trusted_for_the_person() {
        let folder = Path::new("/home/rae/.local/share/olo/otalk/.agent");
        let text = screen("trust");
        assert_eq!(trusts(&text, folder), Some(1));
        assert_eq!(trusts(&text.replace("❯ No", "  No").replace("  Yes, I", "❯ Yes, I"), folder), Some(0));
        assert_eq!(trusts(&text, folder.parent().unwrap()), None);
        let long = Path::new("/home/rae/Projects/Somewhere with a long name/that the dialog has to wrap/onto a second row/otalk/.agent");
        assert_eq!(trusts(&screen("trust-wrapped"), long), Some(1));
        // A repository holds the person’s home, and a yes would trust all of it.
        for named in [folder, Path::new("/home/rae")] {
            assert_eq!(trusts(&screen("trust-home"), named), None, "{}", named.display());
        }
    }

    #[test]
    fn a_request_is_known_by_its_start_or_its_end() {
        let words = "Propose a change to Hours in otalk.\n\nAdd a week total under the table, and keep the days as they are.";
        assert!(shows("❯ Propose a change to Hours\n  in otalk.\n\n  Add a week…", words));
        assert!(shows("  under the table, and keep the days\n  as they are.\n\n● Reading the app", words));
        assert!(!shows("❯ Try “edit <filepath> to…”", words) && !shows("", words) && !shows("❯ ", ""));
    }
}
