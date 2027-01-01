//! Passwords approves SSH agent forwarding for a specific OTalk installation
//! and a saved Rex host. Only the native host sees the ticket and agent traffic.

use std::{fmt, net::IpAddr};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Deserializer, Serialize};
use zeroize::Zeroizing;

use crate::{agent, rex::Proof};

/// Passwords replaces this private, empty file after applying a change to
/// the SSH agent or password manager setting. Rex then checks with Passwords
/// again before offering the agent.
pub fn policy_path() -> std::path::PathBuf {
    super::socket_path().with_added_extension("app-ssh")
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    pub installation: [u8; 16],
    pub epoch: u64,
    pub app_id: String,
    pub app: String,
    pub host_id: String,
    pub hostname: String,
    pub port: u16,
    pub user: String,
    pub host_key: [u8; 32],
}

impl Scope {
    pub fn valid(&self) -> bool {
        valid_app(self.installation, self.epoch, &self.app_id, &self.app) && self.host_key != [0; 32] && valid_endpoint(&self.user, &self.hostname, self.port, &self.host_id)
    }

    /// Show the same verified endpoint that Passwords binds into the receipt.
    pub fn account(&self) -> String {
        if self.hostname.contains(':') { format!("{}@[{}]:{}", self.user, self.hostname, self.port) } else { format!("{}@{}:{}", self.user, self.hostname, self.port) }
    }
}

/// Return the account in a saved forwarding label for display only.
/// Passwords checks the live connection and receipt separately.
pub fn labeled_account(label: &str) -> Option<&str> {
    let (account, id) = label.strip_suffix(')')?.split_once(" (")?;
    let (user, address) = account.split_once('@')?;
    let (host, port) = address.rsplit_once(':')?;
    if port.starts_with(['+', '0']) {
        return None;
    }
    let host = if host.contains(':') { host.strip_prefix('[')?.strip_suffix(']')? } else { host };
    valid_endpoint(user, host, port.parse().ok()?, id).then_some(account)
}

pub(super) fn valid_app(installation: [u8; 16], epoch: u64, app_id: &str, app: &str) -> bool {
    installation != [0; 16]
        && epoch != u64::MAX
        && (1..=48).contains(&app_id.len())
        && app_id.as_bytes()[0].is_ascii_lowercase()
        && app_id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !matches!(app_id, "backups" | "records" | "registry")
        && (1..=256).contains(&app.len())
        && app.trim() == app
        && !app.contains(hidden)
}

pub(super) fn valid_endpoint(user: &str, host: &str, port: u16, id: &str) -> bool {
    (1..=256).contains(&id.len())
        && !matches!(id, "." | ".." | "local")
        && !id.bytes().all(|b| b == b'0')
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b":._~-".contains(&b))
        && port != 0
        && hostname(host)
        && (1..=128).contains(&user.len())
        && !user.starts_with('-')
        && !matches!(user, "." | "..")
        && user.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-+$".contains(&b))
}

// A published title must fit on one line without hiding or reordering the
// following app ID or remote account in the question.
pub(super) fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00ad}'
                | '\u{034f}'
                | '\u{0600}'..='\u{0605}'
                | '\u{061c}'
                | '\u{06dd}'
                | '\u{070f}'
                | '\u{0890}'..='\u{0891}'
                | '\u{08e2}'
                | '\u{115f}'..='\u{1160}'
                | '\u{17b4}'..='\u{17b5}'
                | '\u{180b}'..='\u{180f}'
                | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{2800}'
                | '\u{3164}'
                | '\u{fe00}'..='\u{fe0f}'
                | '\u{feff}'
                | '\u{ffa0}'
                | '\u{fff0}'..='\u{fffb}'
                | '\u{110bd}'
                | '\u{110cd}'
                | '\u{13430}'..='\u{1343f}'
                | '\u{1bca0}'..='\u{1bca3}'
                | '\u{1d173}'..='\u{1d17a}'
                | '\u{e0000}'..='\u{e0fff}'
        )
}

pub(super) fn hostname(name: &str) -> bool {
    if let Ok(ip) = name.parse::<IpAddr>() {
        let ip = ip.to_canonical();
        return !ip.is_unspecified() && !ip.is_multicast() && !matches!(ip, IpAddr::V4(v4) if v4.is_broadcast());
    }
    let name = name.strip_suffix('.').unwrap_or(name);
    name.len() <= 253
        && !name.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && name.split('.').all(|label| (1..=63).contains(&label.len()) && !label.starts_with('-') && !label.ends_with('-') && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ticket {
    pub scope: Scope,
    pub connection: [u8; 16],
    pub remember: bool,
    pub proof: Proof,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Query {
    Authorize { scope: Scope, connection: [u8; 16] },
    Check { ticket: Ticket },
    Keys { ticket: Ticket },
    Sign { ticket: Ticket, key: String, data: String, flags: u32 },
}

impl fmt::Debug for Query {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Authorize { .. } => "Authorize",
            Self::Check { .. } => "Check",
            Self::Keys { .. } => "Keys",
            Self::Sign { .. } => "Sign",
        })
    }
}

impl Query {
    pub fn scope(&self) -> &Scope {
        match self {
            Self::Authorize { scope, .. } => scope,
            Self::Check { ticket } | Self::Keys { ticket } | Self::Sign { ticket, .. } => &ticket.scope,
        }
    }

    /// Check the wire format. Passwords separately verifies the receipt for
    /// this scope and connection before it uses the SSH agent.
    pub fn valid(&self) -> bool {
        if !self.scope().valid() {
            return false;
        }
        let ticket = match self {
            Self::Authorize { connection, .. } => return *connection != [0; 16],
            Self::Check { ticket } | Self::Keys { ticket } | Self::Sign { ticket, .. } => ticket,
        };
        if ticket.connection == [0; 16] || !valid_proof(&ticket.proof) {
            return false;
        }
        if let Self::Sign { key, data, flags, .. } = self {
            if !matches!(*flags, 0 | agent::RSA_SHA2_256 | agent::RSA_SHA2_512) {
                return false;
            }
            // One message tag, two length-prefixed strings and the flags.
            let (Some(key), Some(data)) = (decoded_len(key), decoded_len(data)) else { return false };
            return 1 + 4 + key + 4 + data + 4 <= agent::MAX_MESSAGE;
        }
        true
    }
}

fn decoded_len(value: &str) -> Option<usize> {
    if value.is_empty() || value.len() > agent::MAX_MESSAGE.div_ceil(3) * 4 {
        return None;
    }
    Some(Zeroizing::new(STANDARD.decode(value).ok()?).len())
}

fn valid_proof(proof: &Proof) -> bool {
    (1..=128).contains(&proof.0.len()) && proof.0.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Reply {
    Granted { proof: Proof, remember: bool },
    Valid,
    Cancelled,
}

// Reject extra fields on these two envelopes without changing how older
// keychain clients and servers read each other's messages.
pub(super) fn request<'de, D: Deserializer<'de>>(de: D) -> Result<Query, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Fields {
        query: Query,
    }
    Ok(Fields::deserialize(de)?.query)
}

pub(super) fn response<'de, D: Deserializer<'de>>(de: D) -> Result<Reply, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Fields {
        reply: Reply,
    }
    let reply = Fields::deserialize(de)?.reply;
    if let Reply::Granted { proof, .. } = &reply
        && !valid_proof(proof)
    {
        return Err(serde::de::Error::custom("invalid app SSH receipt"));
    }
    Ok(reply)
}
