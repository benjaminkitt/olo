//! Insert Prompt checks the agent's own editor. Ordinary typing stays separate.

use super::{Terminal, local::Harness};
use anyhow::{Result, ensure};
use olo_agent_screen as screen;
use olo_rex_client::{InputMode, ProgramPriority, ProgramStatusRecord};

pub(super) const MAX_PROMPT: usize = 24 * 1024;
pub(super) const CHANGED: &str = "The prompt changed. Check the tab before inserting your request.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Editor {
    Empty,
    Draft,
    Working,
    Question,
    Scrolled,
    Unknown,
    Manual,
}

impl Editor {
    pub fn message(self) -> &'static str {
        match self {
            Self::Empty => "Ready to insert the prompt.",
            Self::Draft => "The editor already contains text. Finish editing it first.",
            Self::Working => "The agent is working. Wait for it to finish.",
            Self::Question => "Answer the agent’s question first.",
            Self::Scrolled => "Scroll to the bottom to see the agent’s prompt.",
            Self::Unknown => "Couldn’t confirm an empty prompt. You can copy the request instead.",
            Self::Manual => "Copy the request and paste it in Droid.",
        }
    }
}

pub(super) fn validate(text: &str) -> Result<()> {
    ensure!(!text.is_empty() && text.chars().all(|c| c == '\n' || !c.is_control()), "The text contains a control character.");
    Ok(())
}

pub(super) fn bracketed(text: &str) -> Result<String> {
    validate(text)?;
    let encoded = String::from_utf8(olo_rex_vt::input::encode_paste(text, true)?)?;
    ensure!(encoded.strip_prefix("\x1b[200~").and_then(|s| s.strip_suffix("\x1b[201~")) == Some(text), "The terminal couldn’t preserve this text.");
    Ok(encoded)
}

pub(super) fn responsive(mode: &InputMode, reports: &[ProgramStatusRecord]) -> bool {
    !mode.canonical && !mode.echo && reports.iter().all(|r| matches!(r.priority(), ProgramPriority::Idle | ProgramPriority::Done))
}

pub(super) fn inspect(terminal: &Terminal, harness: Harness) -> Editor {
    if harness == Harness::Droid {
        return Editor::Manual;
    }
    let (text, unfaint) = {
        let term = terminal.lock().unwrap_or_else(|e| e.into_inner());
        if !term.is_viewport_at_bottom() {
            return Editor::Scrolled;
        }
        if !term.bracketed_paste_mode() || term.dec_mode(2026) {
            return Editor::Unknown;
        }
        term.active_bottom_text_unfaint(80)
    };
    classify(harness, &text, &unfaint)
}

fn classify(harness: Harness, text: &str, unfaint: &str) -> Editor {
    let Some(agent) = harness.screen() else {
        return if harness == Harness::Pi && pi_empty(text) { Editor::Empty } else { Editor::Unknown };
    };
    match screen::classify(agent, text) {
        screen::State::Working => return Editor::Working,
        screen::State::Blocked => return Editor::Question,
        screen::State::Idle => {}
    }
    if screen::parse_question(agent, text).is_some()
        || screen::parse_folder_trust_for(agent, text).is_some()
        || screen::parse_approval(agent, text).is_some()
        || screen::has_approval_fragment(agent, text)
        || screen::has_survey_fragment(agent, text)
        || screen::parse_survey(agent, text).is_some()
        || screen::parse_full_permissions_warning(text).is_some()
        || (agent == screen::Agent::Codex && screen::codex_faster_model_picker(text).is_some())
    {
        return Editor::Question;
    }
    if !screen::at_prompt(agent, text) {
        return Editor::Unknown;
    }
    // A person can type the words of the agent's hint. A real hint is
    // drawn faint. Claude's field reader already checks the plain rows.
    if screen::field_empty_drawn(agent, text, unfaint)
        && (agent == screen::Agent::Claude || screen::field_text(agent, text).is_some_and(|s| s.is_empty()) || screen::field_text(agent, unfaint).is_some_and(|s| s.is_empty()))
    {
        Editor::Empty
    } else {
        Editor::Draft
    }
}

// Match Pi's default editor as Olo Rex Client does. It has a single
// empty row between equal rules, followed by the folder and context.
fn pi_empty(screen: &str) -> bool {
    let tail: Vec<_> = screen.lines().rev().map(str::trim).skip_while(|line| line.is_empty()).take(8).collect();
    let [stats, folder, bottom, field, top, ..] = tail.as_slice() else { return false };
    field.is_empty()
        && top == bottom
        && top.chars().count() >= 12
        && top.chars().all(|c| c == '─')
        && folder.starts_with(['/', '~'])
        && stats.split_whitespace().any(|word| word.contains("%/") || word.starts_with("?/"))
        && !stats.split_whitespace().any(|word| word == "no-model")
        && !tail.iter().any(|line| {
            line.starts_with(['❯', '>', '›'])
                || line.contains("Working")
                || line.contains("Thinking")
                || line.contains("Esc to interrupt")
                || line.chars().any(|c| ('\u{2800}'..='\u{28ff}').contains(&c))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paste_never_submits_or_escapes_the_editor() {
        let prompt = "Make a weekly total.\n\nUse the otalk skill and reply with a checked draft.";
        assert_eq!(bracketed(prompt).unwrap(), format!("\x1b[200~{prompt}\x1b[201~"));
        for bad in ["", "a\r", "a\t", "\u{9b}201~", "a\x1b[201~", "\x03"] {
            assert!(bracketed(bad).is_err());
        }
    }

    #[test]
    fn a_draft_busy_turn_or_question_cannot_receive_a_prompt() {
        let codex = "• Done.\n\n› \n\n  GPT-6.2-Astra max · /tmp/x · Context 52% left\n";
        assert_eq!(classify(Harness::Codex, codex, codex), Editor::Empty);
        let hint = codex.replace("› ", "› Implement {feature}");
        assert_eq!(classify(Harness::Codex, &hint, &hint), Editor::Draft);
        assert_eq!(classify(Harness::Codex, &hint, codex), Editor::Empty);
        for text in [
            "• Working (5s • esc to interrupt)\n\n› \n\n  ? for shortcuts\n",
            "Would you like to run the following command?\n\n› 1. Yes, proceed (y)\n  2. No, tell Codex what to do differently (esc)\n",
            "Command Center\n› \n  ? help · ↑/↓ move · enter open",
            "› \n  draft\n\n  ? for shortcuts",
        ] {
            assert_ne!(classify(Harness::Codex, text, text), Editor::Empty);
        }
        assert_ne!(classify(Harness::Droid, codex, codex), Editor::Empty);
        let rule = "─".repeat(40);
        let pi = format!("{rule}\n\n{rule}\n/tmp/otalk\n37%/200k\n");
        assert!(pi_empty(&pi));
        assert!(!pi_empty(&format!("⠋ Thinking\n{pi}")));
        let claude = format!("● Done.\n\n  1 to review · 2 to send · 0 to dismiss\n{rule}\n❯ \n{rule}\n  ? for shortcuts\n");
        assert_ne!(classify(Harness::Claude, &claude, &claude), Editor::Empty);
    }
}
