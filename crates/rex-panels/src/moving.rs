//! An account moved from one host to another: the plan, what the person
//! chose, and where the move stands ([`Move`], [`Stage`]). Olo Rex
//! Client keeps these and does the work (`apps/rex/src/moving.rs`); they
//! are said over its manage socket (the `move` page) and drawn by
//! [`crate::move_panel`] in Preferences.

use olo_rex_client::migrate;
use serde::{Deserialize, Serialize};

/// What the move is, as looked at (and kept in its journal).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Plan {
    pub from: migrate::Facts,
    pub to: migrate::Facts,
    pub captured: Vec<migrate::CapturedSession>,
    pub panes: Vec<migrate::Pane>,
    /// The source had a Token Manager of its own, running (its accounts
    /// moved to the destination's).
    pub had_pool: bool,
}

/// What the person chose in Confirm.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Choices {
    /// The account's folders in `/var/tmp` brought too (on by default).
    pub var_tmp: bool,
    /// `~/.cache` brought too (off: another system's caches don't fit).
    pub cache: bool,
}

impl Default for Choices {
    fn default() -> Choices {
        Choices { var_tmp: true, cache: false }
    }
}

/// Where a move stands.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// Which host it goes to (the person's other hosts reached over SSH).
    Choosing { choices: Vec<(String, String)>, chosen: usize },
    /// Both hosts looked at, the source's sessions read: nothing changed.
    Looking { what: String, step: u8 },
    /// It can't be made: why, each a sentence; whether another host could
    /// be chosen.
    Refused { why: Vec<String>, more: bool },
    /// The plan, for the person to agree to.
    Confirm { plan: Box<Plan>, choices: Choices },
    /// The first pass, the source still working: the copy's own status.
    Copying { status: serde_json::Value },
    /// The source stopped and everything after: step `at` of [`SWITCHING`].
    Switching { at: usize, status: serde_json::Value },
    /// Moved: what came of it, and what is the person's to do.
    Done { said: Vec<String> },
    /// It didn't go: in a few words, and why; `stopped`: the source was
    /// stopped (Go Back starts it again).
    Failed {
        what: String,
        why: String,
        stopped: bool,
        /// Try Again continues an interrupted Undo Move.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        undoing: bool,
    },
    /// Going back: the source started again.
    GoingBack,
    /// Gone back: the source as it was.
    WentBack { said: Vec<String> },
}

/// The steps after the first pass, as the window lists them.
pub const SWITCHING: usize = 7;

/// Step `at` of the switch, in words, its hosts named.
pub fn switching_step(at: usize, from: &str, to: &str) -> String {
    match at {
        0 => olo_kit::tr!("Stopping everything on {}", from).to_string(),
        1 => olo_kit::words::tr("Copying what changed since the first copy").to_string(),
        2 => olo_kit::tr!("Setting up your home on {}", to).to_string(),
        3 => olo_kit::tr!("Making your sessions again on {}", to).to_string(),
        4 => olo_kit::tr!("Starting the agents on {}", to).to_string(),
        5 => olo_kit::words::tr("Moving Rex over").to_string(),
        _ => olo_kit::words::tr("Tidying up").to_string(),
    }
}

/// A move under way, as the window shows it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Move {
    pub source: String,
    pub source_label: String,
    pub dest: Option<String>,
    pub dest_label: String,
    /// Undo is returning the destination's files during the first
    /// copy. The source is still running.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub canceling_copy: bool,
    pub stage: Stage,
}
