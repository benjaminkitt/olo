//! One encrypted store per app and profile. The trusted desktop supplies the
//! owner and a key from protected storage. Run every Vault call on a worker.
//! Only the native Passwords adapter needs links and their approvals.
//!
//! Each replica replaces everything the host received for this owner. A host
//! must authenticate its caller and session, reject older revisions and
//! record each use before handing a value to the intended recipient.
//! Times are whole seconds since the Unix epoch.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, Zeroizing};

mod host;
mod journal;
mod policy;
mod replica;
mod sealed;
mod store;

pub use host::{HostState, HostStorage};
pub use replica::Replica;
pub use store::Vault;

pub const MAX_SEALED_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_SECRET_BYTES: usize = 64 * 1024;
pub const MAX_NAME_BYTES: usize = 256;

#[derive(Debug, Copy, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("Check the vault entry, selection and sharing time.")]
    Invalid,
    #[error("A selected vault entry no longer exists.")]
    Missing,
    #[error("The selection contains a duplicate entry.")]
    Duplicate,
    #[error("Edit this entry in Passwords.")]
    Linked,
    #[error("The vault changed. Review the selection again.")]
    Conflict,
    #[error("The vault operation was cancelled.")]
    Cancelled,
    #[error("The vault refused access.")]
    Denied,
    #[error("The vault could not open or save its private storage.")]
    Unavailable,
    #[error("The vault could not verify the encrypted data.")]
    Corrupt,
    #[error("The vault cannot store that much data.")]
    Limit,
}

pub type Result<T> = std::result::Result<T, Error>;

/// Neither the vault nor its host copies store their own keys.
pub struct Key(Zeroizing<[u8; 32]>);

impl Key {
    pub fn new(bytes: Zeroizing<[u8; 32]>) -> Self {
        Self(bytes)
    }

    pub fn generate() -> Result<Self> {
        let mut key = Zeroizing::new([0; 32]);
        getrandom::fill(&mut *key).map_err(|_| Error::Unavailable)?;
        Ok(Self(key))
    }

    /// A broker can lock the allocation before provisioning the key.
    pub fn load(&mut self, reader: &mut impl std::io::Read) -> Result<()> {
        if reader.read_exact(&mut *self.0).is_err() {
            self.0.zeroize();
            return Err(Error::Unavailable);
        }
        self.check()
    }

    fn check(&self) -> Result<()> {
        if *self.0 == [0; 32] { Err(Error::Unavailable) } else { Ok(()) }
    }

    pub fn bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// Values and Passwords approvals stay out of Debug and serializable UI state.
pub struct Secret(Zeroizing<String>);

impl Secret {
    pub fn new(value: Zeroizing<String>) -> Self {
        Self(value)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

/// A new server instance can reuse a previous instance's session number.
pub fn session_key(instance_id: &str, session_id: &str) -> Result<String> {
    text(instance_id)?;
    text(session_id)?;
    let mut hash = Sha256::new();
    hash.update(b"olo-rex-session-v1\0");
    hash.update(instance_id);
    hash.update([0]);
    hash.update(session_id);
    Ok(format!("{:x}", hash.finalize()))
}

fn text(value: &str) -> Result<()> {
    if value.is_empty() || value.len() > MAX_NAME_BYTES || value.trim() != value || value.chars().any(|c| c.is_control() || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')) {
        return Err(Error::Invalid);
    }
    Ok(())
}

/// A caller can flag a bad name before submitting a batch. The vault
/// repeats the check for every new or edited entry before it writes.
pub fn check_entry_name(name: &str) -> Result<()> {
    text(name)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Scope {
    Session { host: String, session: String },
    Host { host: String },
    Everywhere,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    pub scope: Scope,
    /// Access ends at this instant. None keeps the grant until revocation.
    pub until: Option<u64>,
}

impl Grant {
    pub fn active(&self, now: u64) -> bool {
        self.until.is_none_or(|end| now < end)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Source {
    Custom,
    Passwords { vault: String, item: String, field: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    pub name: String,
    pub source: Source,
    pub grants: Vec<Grant>,
}

// A backup can reuse a revision number for a different edit. Identify the
// actual publication independently of the number and the upload's nonce.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
struct Publication(#[serde(with = "serde_bytes")] [u8; 16]);

impl Publication {
    fn fresh() -> Result<Self> {
        let mut id = Self::default();
        getrandom::fill(&mut id.0).map_err(|_| Error::Unavailable)?;
        if id == Self::default() { Err(Error::Unavailable) } else { Ok(id) }
    }
}

// Keep the last receipt and the most recent attempts whose replies may
// have been lost. A longer gap requires confirmation before sharing again.
const MAX_PUBLICATIONS: usize = 17;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct HostLabel(String);

impl std::fmt::Debug for HostLabel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HostLabel")
    }
}

/// The desktop sends the latest revision to every host that has an older
/// copy, including hosts left with no entries after a revocation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostSync {
    pub host: String,
    pub acknowledged: Option<u64>,
    pub include_passwords: bool,
    pub permitted: bool,
    /// The last change to this host's permission. Later item edits leave
    /// an acknowledged pause in effect.
    #[serde(default)]
    pub policy_revision: u64,
    /// Opaque identifiers for other saved addresses of this same host.
    #[serde(default)]
    pub aliases: Vec<String>,
    /// This host held a different history. Withhold access until the
    /// empty copy is confirmed and the user explicitly resumes sharing.
    #[serde(default)]
    pub recovering: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sent: Vec<(u64, Publication)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_label: Option<HostLabel>,
}

impl HostSync {
    /// The last saved display name, for recognizing an address that was
    /// removed. Only the verified host identity can authorize delivery.
    pub fn last_label(&self) -> Option<&str> {
        self.last_label.as_ref().map(|label| label.0.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Action {
    Add,
    Update,
    Refresh,
    Delete,
    Share,
    Revoke,
    Filter { include_passwords: bool, permitted: bool },
    SetHost { permitted: bool },
}

/// Keep IDs so changes remain attributable after a rename. Never record
/// item names, values, source references or Passwords approvals here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Audit {
    pub revision: u64,
    pub at: u64,
    pub action: Action,
    pub ids: Vec<String>,
    pub scope: Option<Scope>,
    pub until: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub revision: u64,
    pub items: Vec<Item>,
    pub hosts: Vec<HostSync>,
    pub audit: Vec<Audit>,
}

pub struct Link {
    pub id: String,
    pub source: Source,
    pub capability: Option<Secret>,
}

pub struct NewItem {
    pub name: String,
    pub source: Source,
    pub value: Secret,
    pub capability: Option<Secret>,
}

pub struct Update {
    pub id: String,
    pub name: Option<String>,
    pub value: Option<Secret>,
}

/// Each batch commits in full at the revision the person reviewed.
/// Refresh is reserved for the native Passwords adapter.
pub enum Change {
    Add(Vec<NewItem>),
    Update(Vec<Update>),
    Refresh {
        updates: Vec<Update>,
        deleted: Vec<String>,
    },
    Share {
        ids: Vec<String>,
        grant: Grant,
    },
    /// None removes every grant for the selection. Some removes only that scope.
    Revoke {
        ids: Vec<String>,
        scope: Option<Scope>,
    },
    RevokeGrants(Vec<(String, Scope)>),
    /// The trusted adapter can pause a newly verified host. Only a host
    /// already paused can resume, after another explicit choice.
    SetHosts {
        ids: Vec<String>,
        permitted: bool,
    },
    Delete(Vec<String>),
}

#[cfg(test)]
mod tests;
