use indexmap::IndexMap;

use super::*;
use policy::{Data, check_value};

// A host never receives Passwords references, approvals or other hosts'
// rules. During a lock it needs only the opaque ID and remaining scopes.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Fields {
    name: String,
    value: Zeroizing<String>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
enum Transfer {
    Custom(Fields),
    Linked(Fields),
    Retain,
}

impl Transfer {
    fn fields(&self) -> Option<&Fields> {
        match self {
            Self::Custom(fields) | Self::Linked(fields) => Some(fields),
            Self::Retain => None,
        }
    }
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Shared {
    transfer: Transfer,
    grants: Vec<Grant>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HostData {
    revision: u64,
    issued: u64,
    #[serde(default)]
    transaction: Publication,
    #[serde(default)]
    ancestors: Vec<Publication>,
    rows: IndexMap<String, Shared>,
}

pub struct Replica {
    owner: String,
    host: String,
    data: HostData,
}

impl Replica {
    pub(super) fn for_host(owner: &str, host: &str, now: u64, data: Data) -> Result<Self> {
        let target = data.hosts.iter().find(|h| h.host == host).ok_or(Error::Missing)?;
        let mut rows = IndexMap::new();
        if target.permitted {
            for (id, mut row) in data.rows {
                row.grants.retain(|g| g.active(now) && g.scope.host().is_none_or(|id| id == host));
                if row.grants.is_empty() {
                    continue;
                }
                let transfer = match row.source {
                    Source::Custom => Transfer::Custom(Fields { name: row.name, value: row.value }),
                    Source::Passwords { .. } if target.include_passwords => Transfer::Linked(Fields { name: row.name, value: row.value }),
                    Source::Passwords { .. } => Transfer::Retain,
                };
                rows.insert(id, Shared { transfer, grants: row.grants });
            }
        }
        let (&(revision, transaction), earlier) = target.sent.split_last().ok_or(Error::Missing)?;
        if revision != data.revision {
            return Err(Error::Conflict);
        }
        let ancestors = earlier.iter().rev().map(|(_, id)| *id).collect();
        let data = HostData { revision, issued: now, transaction, ancestors, rows };
        Ok(Self { owner: owner.into(), host: host.into(), data })
    }

    pub fn seal(&self, key: &Key) -> Result<Vec<u8>> {
        sealed::seal(&self.data, &self.owner, sealed::Purpose::Host(&self.host), key)
    }

    pub fn open(ciphertext: &[u8], owner: &str, host: &str, key: &Key) -> Result<Self> {
        let data: HostData = sealed::open(ciphertext, owner, sealed::Purpose::Host(host), key)?;
        if data.ancestors.len() > MAX_PUBLICATIONS {
            return Err(Error::Corrupt);
        }
        for (id, row) in &data.rows {
            text(id)?;
            if let Some(fields) = row.transfer.fields() {
                text(&fields.name)?;
                check_value(&fields.value)?;
            }
            if data.revision == 0 || row.grants.is_empty() {
                return Err(Error::Corrupt);
            }
            for grant in &row.grants {
                grant.scope.validate()?;
                if grant.scope.host().is_some_and(|h| h != host) || !grant.active(data.issued) {
                    return Err(Error::Corrupt);
                }
            }
        }
        Ok(Self { owner: owner.into(), host: host.into(), data })
    }

    /// The broker needs the previous copy only when a locked source asks
    /// it to retain an existing grant.
    pub fn needs_previous(&self) -> bool {
        self.data.rows.values().any(|row| matches!(row.transfer, Transfer::Retain))
    }

    /// Before accepting an update, a host can retain copies it already
    /// had when Passwords locked. Only the same scopes survive. A new scope
    /// or a longer lifetime needs a fresh delivery from unlocked Passwords.
    pub fn retain_authorized(&mut self, previous: &Self) -> Result<()> {
        if self.owner != previous.owner || self.host != previous.host {
            return Err(Error::Denied);
        }
        if self.revision() <= previous.revision() {
            return Err(Error::Conflict);
        }
        let issued = self.data.issued;
        self.data.rows.retain(|id, row| {
            if !matches!(row.transfer, Transfer::Retain) {
                return true;
            }
            let Some(old) = previous.data.rows.get(id) else { return false };
            let Transfer::Linked(fields) = &old.transfer else { return false };
            row.grants.retain_mut(|grant| {
                let Some(prior) = old.grants.iter().find(|g| g.scope == grant.scope) else { return false };
                if let Some(end) = prior.until {
                    grant.until = Some(grant.until.map_or(end, |new| end.min(new)));
                }
                grant.active(issued)
            });
            if row.grants.is_empty() {
                return false;
            }
            row.transfer = Transfer::Linked(Fields { name: fields.name.clone(), value: fields.value.clone() });
            true
        });
        Ok(())
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn revision(&self) -> u64 {
        self.data.revision
    }

    /// Opaque identity of this desktop edit. An older copy may lack one.
    pub fn transaction(&self) -> [u8; 16] {
        self.data.transaction.0
    }

    /// A repeat can have a fresh nonce, a later issue time and fewer
    /// active grants. It must identify the same edit. A restored desktop
    /// can also run past the host's revision before coming back online.
    pub fn replaces(&self, previous: &Self) -> Result<bool> {
        if self.owner != previous.owner || self.host != previous.host {
            return Err(Error::Denied);
        }
        let prior = previous.data.transaction;
        let legacy = prior == Publication::default();
        if self.revision() == previous.revision() {
            let same = if legacy { self.data.rows == previous.data.rows } else { self.data.transaction == prior };
            return if same { Ok(false) } else { Err(Error::Conflict) };
        }
        if self.revision() < previous.revision() || !legacy && !self.data.ancestors.contains(&prior) {
            return Err(Error::Conflict);
        }
        Ok(true)
    }

    pub(super) fn issued(&self) -> u64 {
        self.data.issued
    }

    fn caller(&self, session: &str, now: u64) -> Result<()> {
        if now < self.data.issued || text(session).is_err() {
            return Err(Error::Denied);
        }
        Ok(())
    }

    /// Host copies are independent of Passwords. A session sees only its
    /// own effective grants, even when the same item has several shares.
    pub fn items(&self, session: &str, now: u64) -> Result<Vec<Item>> {
        self.caller(session, now)?;
        let mut items = Vec::new();
        for (id, row) in &self.data.rows {
            let Some(fields) = row.transfer.fields() else { continue };
            let grants: Vec<_> = row.grants.iter().filter(|g| g.active(now) && g.scope.matches(&self.host, session)).cloned().collect();
            if !grants.is_empty() {
                items.push(Item { id: id.clone(), name: fields.name.clone(), source: Source::Custom, grants });
            }
        }
        Ok(items)
    }

    /// Take the session ID from the authenticated caller. Always check the
    /// clock again, even if a previous listing showed the entry.
    pub fn read(&self, session: &str, id: &str, now: u64) -> Result<Secret> {
        self.caller(session, now)?;
        let row = self.data.rows.get(id).ok_or(Error::Denied)?;
        if !row.grants.iter().any(|g| g.active(now) && g.scope.matches(&self.host, session)) {
            return Err(Error::Denied);
        }
        let fields = row.transfer.fields().ok_or(Error::Denied)?;
        Ok(Secret(fields.value.clone()))
    }
}
