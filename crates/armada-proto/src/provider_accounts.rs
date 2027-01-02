//! The operator asks for this view separately. Agent notices and older
//! Providers clients never receive a host's account directory.
use crate::{AccountReason, CliKind};
use serde::{Deserialize, Serialize};

pub const REVISION: u32 = 1;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    List { revision: u32 },
    Mode { revision: u32, cli: CliKind, target: Mode },
    Change { revision: u32, cli: CliKind, account: String },
    StopNow { revision: u32, cli: CliKind },
    ClearPin { revision: u32, cli: CliKind, operation: String, tree: String, handle: String },
    Confirm { revision: u32, cli: CliKind, operation: String, consent: bool },
    Retry { revision: u32, cli: CliKind, operation: String },
}

impl Command {
    pub fn revision(&self) -> u32 {
        match self {
            Self::List { revision }
            | Self::Mode { revision, .. }
            | Self::Change { revision, .. }
            | Self::StopNow { revision, .. }
            | Self::ClearPin { revision, .. }
            | Self::Confirm { revision, .. }
            | Self::Retry { revision, .. } => *revision,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Preview {
    pub revision: u32,
    pub cli: CliKind,
    pub operation: String,
    pub action: Action,
    pub generation: u64,
    pub target: Option<Mode>,
    pub next_account: Option<String>,
    pub affected: Vec<Affected>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting: Vec<Waiting>,
    pub missing: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Affected {
    pub tree: String,
    pub handle: String,
    pub running: bool,
    pub jobs: Vec<String>,
    pub conflicts: Vec<Conflict>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Conflict {
    Pin,
    OptOut,
    Override,
    Unconfirmed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub revision: u32,
    /// The highest private sign-in version the host understands. Older hosts omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_version: Option<u8>,
    pub programs: Vec<Program>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Program {
    pub cli: CliKind,
    pub mode: Option<Mode>,
    pub phase: Phase,
    pub generation: Option<u64>,
    pub change_id: Option<String>,
    pub counts: Counts,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting: Vec<Waiting>,
    /// Delay from the host read to the next time-dependent change.
    /// A client asks again once, even if its clock differs from the host's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_after_ms: Option<u64>,
    pub next_account: Option<String>,
    pub wake: Option<i64>,
    pub expected_reset: Option<i64>,
    pub reason: Option<Reason>,
    pub fault: bool,
    /// A confirmed mode change that didn't change the mode. Where it had
    /// begun, `reason` is [`Reason::ModeChange`] and Retry goes on with
    /// it. A reader from before this field ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode_failure: Option<ModeFailure>,
    /// Why a change of account waits for somebody's Retry, in the daemon's
    /// words. A reader from before this field ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stuck: Option<String>,
    pub actions: Vec<Action>,
    /// The host returns accounts in saved order, including disabled entries.
    pub accounts: Vec<Account>,
}

/// A mode change the operator confirmed that didn't change the mode: when
/// it ended (Unix milliseconds), the mode asked for and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModeFailure {
    pub at: i64,
    pub target: Mode,
    pub cause: ModeCause,
}

/// Why a mode change did not begin, or can't go on. A cause a later
/// daemon adds reads as `Other`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum ModeCause {
    /// The program did not report a version the daemon could read.
    Version,
    Older {
        needs: [u32; 3],
        has: [u32; 3],
    },
    /// The program is not on the host.
    Missing,
    TokenManager,
    /// Another change held the program.
    Busy,
    /// It has begun. Activity or the daemon's log names what is in its way.
    Unfinished,
    #[serde(other)]
    Other,
}

/// The refusal code of a mode preview stopped by `cause`: the cause
/// itself after this prefix, as JSON. A client from before it shows
/// its general refusal.
pub const MODE_REFUSED: &str = "mode_refused ";

impl ModeCause {
    pub fn refusal_code(&self) -> String {
        format!("{MODE_REFUSED}{}", serde_json::to_string(self).unwrap_or_default())
    }

    pub fn from_refusal_code(code: &str) -> Option<Self> {
        serde_json::from_str(code.strip_prefix(MODE_REFUSED)?).ok()
    }

    /// The daemon's own words for it, for Activity and `oa`. The app
    /// says the same in the person's language.
    pub fn said(&self, cli: CliKind) -> String {
        let name = cli.display_name();
        let number = |[a, b, c]: [u32; 3]| format!("{a}.{b}.{c}");
        let cause = match self {
            Self::Version => format!("Armada couldn’t read the {name} version on this host."),
            Self::Older { needs, has } => format!("Account Pool needs {name} {} or later. This host has {}.", number(*needs), number(*has)),
            Self::Missing => format!("Armada couldn’t find {name} on this host."),
            Self::TokenManager => "Token Manager isn’t ready on this host.".into(),
            Self::Busy => "Another change was in progress.".into(),
            Self::Unfinished => "See Activity and the daemon’s log on the host, then choose Retry.".into(),
            Self::Other => "Preview the change again.".into(),
        };
        format!("The sign-in mode didn’t change. {cause}")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Waiting {
    pub tree: String,
    pub handle: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Counts {
    pub projects: usize,
    pub runs: usize,
    pub jobs: usize,
    pub pending: usize,
    pub paused: usize,
    pub missing: usize,
    pub stopped: usize,
    pub saved: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Direct,
    TokenPool,
    AccountPool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Ready,
    SigningIn,
    Pausing,
    Stopping,
    Syncing,
    Switching,
    Starting,
    Blocked,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    Ownership(AccountReason),
    NoAccount,
    WaitingForQuota,
    ModeChange,
    SaveFailed,
    Unverified,
    Repair,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Mode,
    Add,
    Change,
    StopNow,
    Retry,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Account {
    pub id: String,
    pub label: Option<String>,
    pub active: bool,
    pub disabled: bool,
    pub sign_in: u64,
    pub revision: u64,
    pub eligibility: Eligibility,
    pub reading: Reading,
    pub windows: Vec<Window>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Eligibility {
    Active,
    Disabled,
    Rejected,
    Limited,
    Check,
    Ready,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reading {
    Unavailable,
    LastSession,
    Current,
    Conflict,
}

/// Times are Unix milliseconds. Remaining is an unrounded percentage.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Window {
    pub bucket: String,
    pub period: Period,
    pub remaining: f64,
    pub source: Source,
    pub observed: i64,
    pub reset: Option<i64>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Rollout,
    Footer,
    Status,
    Transcript,
    StopFailure,
    Screen,
    Native,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Period {
    FiveHours,
    Week,
    Model,
    Account,
}
