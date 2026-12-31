//! OTalk's native vault controls can link specific Passwords fields. Passwords
//! confirms each batch. A subsequent read requires the approval for that field.

use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

pub const MAX_BATCH: usize = 256;
pub const MAX_VALUE: usize = 64 * 1024;
pub const MAX_TOTAL: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Field {
    pub vault: String,
    pub item: String,
    pub field: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub id: Field,
    pub name: String,
    pub username: String,
    pub vault: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkScope {
    pub installation: [u8; 16],
    pub epoch: u64,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proof(pub String);

impl std::fmt::Debug for Proof {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Proof")
    }
}

impl Drop for Proof {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Approval {
    pub id: Field,
    pub token: String,
}

impl std::fmt::Debug for Approval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Approval")
    }
}

impl Drop for Approval {
    fn drop(&mut self) {
        self.token.zeroize();
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Query {
    List,
    Approved {
        owner: String,
        app: String,
        scope: LinkScope,
        receipt: Proof,
        selected: Vec<Candidate>,
    },
    Link {
        owner: String,
        app: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<LinkScope>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        proof: Option<Proof>,
        selected: Vec<Candidate>,
    },
    Refresh {
        owner: String,
        approved: Vec<Approval>,
    },
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Record {
    pub approved: Approval,
    pub name: String,
    pub value: String,
}

impl std::fmt::Debug for Record {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Record")
    }
}

impl Drop for Record {
    fn drop(&mut self) {
        self.value.zeroize();
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Reply {
    Cancelled,
    Choices(Vec<Candidate>),
    Expired,
    Selected(Proof),
    Entries {
        records: Vec<Record>,
        removed: Vec<Field>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        receipt: Option<Proof>,
    },
}

/// Passwords touches this marker on locking. No item, key or approval is
/// written to it. Unlock has its own marker.
pub fn lock_path() -> std::path::PathBuf {
    super::socket_path().with_extension("locked")
}

/// A live executable from this installation. Never accept a replaced binary
/// or a peer whose PID the kernel couldn't pin at connect time.
pub fn sibling(exe: Option<&std::path::Path>, names: &[&str]) -> bool {
    let (Some(exe), Ok(this)) = (exe, std::env::current_exe()) else { return false };
    exe.parent() == this.parent() && exe.file_name().and_then(|name| name.to_str()).is_some_and(|name| names.contains(&name))
}
