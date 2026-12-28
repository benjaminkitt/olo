//! Messages and the replies linked to them: what `oa reply`, `oa thread` and the app's
//! Messages read and write.
//!
//! A message to an agent is kept in its inbox. A reply to an agent is one more message to
//! an agent. A reply to a person is kept by the daemon for that person's apps and is never
//! typed into a terminal. Messages linked by replies are a conversation, named by the id of
//! the message that began it. A message from before replies is a conversation of one.

use crate::KnownBy;
use crate::pin_board::ReceiptState;
use serde::{Deserialize, Serialize};

/// The least level of the wire that reads [`crate::activity::ActivityKind::Message`]. An app below it
/// is sent no item of that kind.
pub const REPLIES_WIRE: u32 = 7;

/// The longest reply, in bytes: more than a person reads beside a message bar.
pub const REPLY_MOST: usize = 256 * 1024;

/// How many conversations one [`crate::Request::AgentMessages`] answers with.
pub const CONVERSATIONS_PAGE: u32 = 50;

/// Who wrote a message, or who it is for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "is", rename_all = "snake_case")]
pub enum Party {
    Person {
        name: String,
        /// How the host knew them. Never told to an agent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        known_by: Option<KnownBy>,
    },
    Agent {
        tree: String,
        handle: String,
    },
    #[serde(other)]
    Unknown,
}

impl Party {
    /// The name a row shows: the person's, or the agent's handle.
    pub fn name(&self) -> &str {
        match self {
            Party::Person { name, .. } => name,
            Party::Agent { handle, .. } => handle,
            Party::Unknown => "?",
        }
    }

    /// As `oa` names it: `dana`, `site/b-api`.
    pub fn said(&self) -> String {
        match self {
            Party::Agent { tree, handle } => format!("{tree}/{handle}"),
            other => other.name().to_owned(),
        }
    }

    pub fn is_person(&self) -> bool {
        matches!(self, Party::Person { .. })
    }
}

/// One message of a conversation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadMessage {
    pub id: String,
    /// The id of the message that began its conversation (its own where it began one).
    pub thread: String,
    /// The message it answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    pub from: Party,
    pub to: Party,
    /// The person whose words an agent passed on (`oa tell --relayed-from`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relayed_from: Option<String>,
    pub text: String,
    /// The names of the files a person sent with it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    pub at: i64,
    /// Its row in Activity, by its event. None for last words, and for a message whose event
    /// has gone by the project's retention.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    /// The last words of the agent's turn, standing in for the reply that never came.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub last_words: bool,
    /// The asking person has not seen it. Only a reply to them is ever new.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub new: bool,
    /// Where a message to an agent stands, and since when. None for a reply to a person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<ReceiptState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_at: Option<i64>,
    /// The agent that wrote it has been removed, and the one it was written to: such an agent
    /// has no page, and one of its name now is another.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub from_gone: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub to_gone: bool,
}

impl ThreadMessage {
    /// Whether agent `handle` of `tree` is one end of it and has been removed.
    pub fn is_gone(&self, tree: &str, handle: &str) -> bool {
        let is = |party: &Party| matches!(party, Party::Agent { tree: t, handle: h } if t == tree && h == handle);
        (self.from_gone && is(&self.from)) || (self.to_gone && is(&self.to))
    }
}

/// What people wrote to one agent and what it replied ([`crate::Request::AgentMessages`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentMessages {
    /// Whole conversations in the order they began, each in the order written.
    pub messages: Vec<ThreadMessage>,
    /// There are older conversations: asked for with `before` the first one's id.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub more: bool,
}

/// The replies of one agent the asking person has not seen
/// ([`crate::activity::ActivityPage::replies_new`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepliesNew {
    pub handle: String,
    /// Their events, newest first: what marks them seen.
    pub seqs: Vec<u64>,
}
