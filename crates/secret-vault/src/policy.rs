use std::{
    collections::{HashSet, VecDeque},
    sync::atomic::{AtomicBool, Ordering},
};

use indexmap::IndexMap;

use super::*;

const MAX_ITEMS: usize = 4096;
const MAX_GRANTS: usize = 128;
const MAX_HOSTS: usize = 256;
const MAX_ALIASES: usize = 16;
const MAX_AUDIT: usize = 256;

pub(super) fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Acquire) { Err(Error::Cancelled) } else { Ok(()) }
}

impl Scope {
    pub(super) fn validate(&self) -> Result<()> {
        match self {
            Self::Session { host, session } => {
                text(host)?;
                text(session)
            }
            Self::Host { host } => text(host),
            Self::Everywhere => Ok(()),
        }
    }

    pub(super) fn host(&self) -> Option<&str> {
        match self {
            Self::Session { host, .. } | Self::Host { host } => Some(host),
            Self::Everywhere => None,
        }
    }

    pub(super) fn matches(&self, host_id: &str, session_id: &str) -> bool {
        match self {
            Self::Session { host, session } => host == host_id && session == session_id,
            Self::Host { host } => host == host_id,
            Self::Everywhere => true,
        }
    }
}

pub(super) fn check_value(value: &str) -> Result<()> {
    if value.is_empty() {
        Err(Error::Invalid)
    } else if value.len() > MAX_SECRET_BYTES {
        Err(Error::Limit)
    } else {
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Row {
    pub name: String,
    pub source: Source,
    pub grants: Vec<Grant>,
    pub value: Zeroizing<String>,
    capability: Option<Zeroizing<String>>,
}

impl Row {
    fn from_new(item: NewItem) -> Result<Self> {
        check_entry_name(&item.name)?;
        check_value(item.value.expose())?;
        match (&item.source, &item.capability) {
            (Source::Custom, None) => {}
            (Source::Passwords { vault, item, field }, Some(token)) => {
                text(vault)?;
                text(item)?;
                text(field)?;
                check_value(token.expose())?;
            }
            _ => return Err(Error::Invalid),
        }
        Ok(Self { name: item.name, source: item.source, value: item.value.0, capability: item.capability.map(|c| c.0), grants: Vec::new() })
    }

    fn update(&mut self, update: Update, linked: bool) -> Result<bool> {
        if linked != matches!(self.source, Source::Passwords { .. }) {
            return Err(Error::Linked);
        }
        if update.name.is_none() && update.value.is_none() {
            return Err(Error::Invalid);
        }
        let mut changed = false;
        if let Some(name) = update.name {
            check_entry_name(&name)?;
            changed |= self.name != name;
            self.name = name;
        }
        if let Some(value) = update.value {
            check_value(value.expose())?;
            changed |= self.value != value.0;
            self.value = value.0;
        }
        Ok(changed)
    }

    fn share(&mut self, grant: &Grant) -> Result<bool> {
        if let Some(old) = self.grants.iter_mut().find(|old| old.scope == grant.scope) {
            if old.until == grant.until {
                return Ok(false);
            }
            old.until = grant.until;
        } else {
            if self.grants.len() == MAX_GRANTS {
                return Err(Error::Limit);
            }
            self.grants.push(grant.clone());
        }
        Ok(true)
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Data {
    pub revision: u64,
    pub rows: IndexMap<String, Row>,
    pub hosts: Vec<HostSync>,
    audit: VecDeque<Audit>,
}

// The desktop prefixes a verified endpoint fingerprint with the hash of
// its saved address. Keep both unique so a changed address cannot revive
// a paused host and a replacement endpoint cannot inherit its grants.
fn digest(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn identity(host: &str) -> Option<(&str, &str)> {
    let (slot, fingerprint) = host.split_once('.')?;
    (digest(slot) && digest(fingerprint)).then(|| (&host[..65], fingerprint))
}

impl HostSync {
    fn has_slot(&self, slot: &str) -> bool {
        identity(&self.host).is_some_and(|(primary, _)| primary == slot) || self.aliases.iter().any(|alias| alias == slot)
    }
}

impl Data {
    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            revision: self.revision,
            items: self.rows.iter().map(|(id, row)| Item { id: id.clone(), name: row.name.clone(), source: row.source.clone(), grants: row.grants.clone() }).collect(),
            hosts: self.hosts.clone(),
            audit: self.audit.iter().cloned().collect(),
        }
    }

    pub fn links(self) -> (u64, Vec<Link>) {
        let links = self
            .rows
            .into_iter()
            .filter_map(|(id, row)| {
                if row.source == Source::Custom {
                    return None;
                }
                Some(Link { id, source: row.source, capability: row.capability.map(Secret) })
            })
            .collect();
        (self.revision, links)
    }

    fn next_revision(&mut self) -> Result<()> {
        self.revision = self.revision.checked_add(1).ok_or(Error::Limit)?;
        Ok(())
    }

    fn record(&mut self, at: u64, action: Action, ids: Vec<String>, scope: Option<Scope>, until: Option<u64>) {
        self.audit.push_back(Audit { revision: self.revision, at, action, ids, scope, until });
        let mut count = self.audit.iter().map(|event| event.ids.len()).sum::<usize>();
        while self.audit.len() > MAX_AUDIT || count > 2 * MAX_ITEMS {
            if let Some(old) = self.audit.pop_front() {
                count -= old.ids.len();
            }
        }
    }

    fn track(&mut self, host: &str, include_passwords: bool, permitted: bool) -> Result<()> {
        if let Some((slot, fingerprint)) = identity(host)
            && self.hosts.iter().any(|h| h.has_slot(slot) || identity(&h.host).is_some_and(|(_, old)| old == fingerprint))
        {
            return Err(Error::Denied);
        }
        if self.hosts.len() >= MAX_HOSTS {
            return Err(Error::Limit);
        }
        self.hosts.push(HostSync {
            host: host.to_owned(),
            acknowledged: None,
            include_passwords,
            permitted,
            policy_revision: self.revision,
            aliases: Vec::new(),
            recovering: false,
            sent: Vec::new(),
            last_label: None,
        });
        Ok(())
    }

    pub fn add_alias(&mut self, host: &str, alias: &str) -> Result<bool> {
        if !alias.strip_suffix('.').is_some_and(digest) {
            return Err(Error::Invalid);
        }
        if self.hosts.iter().any(|h| h.host != host && h.has_slot(alias)) {
            return Err(Error::Denied);
        }
        let target = self.hosts.iter_mut().find(|h| h.host == host).ok_or(Error::Missing)?;
        if target.has_slot(alias) {
            return Ok(false);
        }
        if target.aliases.len() >= MAX_ALIASES {
            return Err(Error::Limit);
        }
        target.aliases.push(alias.to_owned());
        Ok(true)
    }

    fn set_hosts(&mut self, ids: Vec<String>, permitted: bool, now: u64, cancel: &AtomicBool) -> Result<bool> {
        if ids.is_empty() {
            return Err(Error::Invalid);
        }
        if ids.len() > MAX_HOSTS {
            return Err(Error::Limit);
        }
        let mut seen = HashSet::new();
        let mut changed = Vec::new();
        for host in &ids {
            check_cancel(cancel)?;
            text(host)?;
            if !seen.insert(host) {
                return Err(Error::Duplicate);
            }
            let index = match self.hosts.iter().position(|h| &h.host == host) {
                Some(i) if permitted && self.hosts[i].recovering && self.hosts[i].acknowledged.is_none_or(|ack| ack < self.hosts[i].policy_revision) => {
                    return Err(Error::Conflict);
                }
                Some(i) if self.hosts[i].permitted != permitted => i,
                Some(_) if permitted => return Err(Error::Conflict),
                Some(_) => continue,
                None if permitted => return Err(Error::Missing),
                None => {
                    self.track(host, false, false)?;
                    self.hosts.len() - 1
                }
            };
            changed.push(index);
        }
        if changed.is_empty() {
            return Ok(false);
        }
        self.next_revision()?;
        for index in changed {
            let target = &mut self.hosts[index];
            target.permitted = permitted;
            target.recovering = false;
            target.policy_revision = self.revision;
            let action = Action::SetHost { permitted };
            let scope = Scope::Host { host: target.host.clone() };
            self.record(now, action, Vec::new(), Some(scope), None);
        }
        Ok(true)
    }

    /// Remember even an unacknowledged first delivery. If its reply is lost,
    /// the next revoke must still reach this host. Delivery can suspend a
    /// host but only SetHosts can restore its access.
    pub fn prepare(&mut self, host: &str, now: u64, include_passwords: bool, permitted: bool) -> Result<bool> {
        let Some(target) = self.hosts.iter_mut().find(|target| target.host == host) else {
            self.track(host, include_passwords, permitted)?;
            return Ok(true);
        };
        if !target.permitted || (permitted && target.include_passwords == include_passwords) {
            return Ok(false);
        }
        target.include_passwords = include_passwords;
        target.permitted = permitted;
        if !permitted {
            target.policy_revision = self.revision.checked_add(1).ok_or(Error::Limit)?;
        }
        self.next_revision()?;
        self.record(now, Action::Filter { include_passwords, permitted }, Vec::new(), Some(Scope::Host { host: host.into() }), None);
        Ok(true)
    }

    /// Save before sending so the next edit can follow an upload that
    /// reached the host even if the desktop never received its reply.
    pub fn sending(&mut self, host: &str) -> Result<bool> {
        let target = self.hosts.iter_mut().find(|h| h.host == host).ok_or(Error::Missing)?;
        if target.sent.last().is_some_and(|&(revision, _)| revision == self.revision) {
            return Ok(false);
        }
        if target.sent.len() >= MAX_PUBLICATIONS {
            let keep = target.acknowledged == Some(target.sent[0].0);
            target.sent.remove(usize::from(keep));
        }
        // Two restores can first discover a host at the same revision
        // but with different filters. Give each delivery its own ID.
        target.sent.push((self.revision, Publication::fresh()?));
        Ok(true)
    }

    /// Never publish a restored grant over a different host history.
    /// Follow the authenticated host revision with a pause, even when
    /// the restored desktop used that number for a different operation.
    pub fn pause_after_restore(&mut self, host: &str, revision: u64, head: [u8; 16], now: u64) -> Result<()> {
        let index = self.hosts.iter().position(|h| h.host == host).ok_or(Error::Missing)?;
        self.revision = self.revision.max(revision);
        self.next_revision()?;
        let target = &mut self.hosts[index];
        target.recovering |= target.permitted;
        target.permitted = false;
        target.policy_revision = self.revision;
        target.acknowledged = None;
        target.sent.clear();
        target.sent.push((revision, Publication(head)));
        self.record(now, Action::SetHost { permitted: false }, Vec::new(), Some(Scope::Host { host: host.to_owned() }), None);
        Ok(())
    }

    pub fn acknowledge(&mut self, host: &str, revision: u64, label: Option<&str>) -> Result<bool> {
        if revision > self.revision {
            return Err(Error::Conflict);
        }
        let target = self.hosts.iter_mut().find(|h| h.host == host).ok_or(Error::Missing)?;
        if target.acknowledged.is_some_and(|seen| revision <= seen) {
            return Ok(false);
        }
        target.acknowledged = Some(revision);
        target.sent.retain(|(version, _)| *version >= revision);
        if let Some(label) = label.map(str::trim).filter(|s| s.len() <= 128 && text(s).is_ok() && !s.contains(['\u{061c}', '\u{200e}', '\u{200f}'])) {
            target.last_label = Some(HostLabel(label.to_owned()));
        }
        Ok(true)
    }

    fn add(&mut self, entries: Vec<NewItem>, cancel: &AtomicBool) -> Result<Vec<String>> {
        if entries.is_empty() {
            return Err(Error::Invalid);
        }
        if entries.len() > MAX_ITEMS - self.rows.len() {
            return Err(Error::Limit);
        }
        let mut linked: HashSet<_> = self.rows.values().filter(|row| row.source != Source::Custom).map(|row| row.source.clone()).collect();
        let mut ids = Vec::with_capacity(entries.len());
        for entry in entries {
            check_cancel(cancel)?;
            let row = Row::from_new(entry)?;
            if row.source != Source::Custom && !linked.insert(row.source.clone()) {
                return Err(Error::Duplicate);
            }
            let mut random = [0; 16];
            getrandom::fill(&mut random).map_err(|_| Error::Unavailable)?;
            let id = format!("{:032x}", u128::from_be_bytes(random));
            if self.rows.insert(id.clone(), row).is_some() {
                return Err(Error::Unavailable);
            }
            ids.push(id);
        }
        Ok(ids)
    }

    fn edit(&mut self, updates: Vec<Update>, deletes: Vec<String>, linked: bool, cancel: &AtomicBool) -> Result<(Vec<String>, Vec<String>)> {
        if updates.is_empty() && deletes.is_empty() && !linked {
            return Err(Error::Invalid);
        }
        let mut changed = Vec::new();
        let mut seen = HashSet::new();
        for update in updates {
            check_cancel(cancel)?;
            let id = update.id.clone();
            if !seen.insert(id.clone()) {
                return Err(Error::Duplicate);
            }
            if self.rows.get_mut(&id).ok_or(Error::Missing)?.update(update, linked)? {
                changed.push(id);
            }
        }
        if !deletes.is_empty() {
            for id in &deletes {
                check_cancel(cancel)?;
                if !seen.insert(id.clone()) {
                    return Err(Error::Duplicate);
                }
                if linked && self.rows.get(id).ok_or(Error::Missing)?.source == Source::Custom {
                    return Err(Error::Linked);
                }
            }
            let removed: HashSet<_> = deletes.iter().map(String::as_str).collect();
            let before = self.rows.len();
            self.rows.retain(|id, _| !removed.contains(id.as_str()));
            if before - self.rows.len() != deletes.len() {
                return Err(Error::Missing);
            }
        }
        Ok((changed, deletes))
    }

    fn grants(&mut self, ids: Vec<String>, cancel: &AtomicBool, mut apply: impl FnMut(&mut Row) -> Result<bool>) -> Result<Vec<String>> {
        if ids.is_empty() {
            return Err(Error::Invalid);
        }
        let mut changed = Vec::new();
        let mut seen = HashSet::new();
        for id in &ids {
            check_cancel(cancel)?;
            if !seen.insert(id) {
                return Err(Error::Duplicate);
            }
            if apply(self.rows.get_mut(id).ok_or(Error::Missing)?)? {
                changed.push(id.clone());
            }
        }
        Ok(changed)
    }

    fn revoke_selected(&mut self, selection: Vec<(String, Scope)>, now: u64, cancel: &AtomicBool) -> Result<bool> {
        if selection.is_empty() {
            return Err(Error::Invalid);
        }
        let mut groups: IndexMap<Scope, Vec<String>> = IndexMap::new();
        let mut seen = HashSet::new();
        for (id, scope) in &selection {
            check_cancel(cancel)?;
            scope.validate()?;
            if !seen.insert((id, scope)) {
                return Err(Error::Duplicate);
            }
            let row = self.rows.get_mut(id).ok_or(Error::Missing)?;
            let at = row.grants.iter().position(|g| g.scope == *scope).ok_or(Error::Missing)?;
            row.grants.remove(at);
            groups.entry(scope.clone()).or_default().push(id.clone());
        }
        self.next_revision()?;
        for (scope, ids) in groups {
            self.record(now, Action::Revoke, ids, Some(scope), None);
        }
        Ok(true)
    }

    /// The caller discards this entire decrypted copy on any error.
    pub fn apply(&mut self, change: Change, now: u64, cancel: &AtomicBool) -> Result<bool> {
        let mut deleted = Vec::new();
        let (action, ids, scope, until) = match change {
            Change::Add(entries) => (Action::Add, self.add(entries, cancel)?, None, None),
            Change::Update(updates) => {
                let (ids, _) = self.edit(updates, Vec::new(), false, cancel)?;
                (Action::Update, ids, None, None)
            }
            Change::Refresh { updates, deleted: removals } => {
                let (ids, removed) = self.edit(updates, removals, true, cancel)?;
                deleted = removed;
                (Action::Refresh, ids, None, None)
            }
            Change::Delete(selection) => {
                let (_, ids) = self.edit(Vec::new(), selection, false, cancel)?;
                (Action::Delete, ids, None, None)
            }
            Change::Share { ids, grant } => {
                grant.scope.validate()?;
                if !grant.active(now) {
                    return Err(Error::Invalid);
                }
                if let Some(host) = grant.scope.host() {
                    match self.hosts.iter().find(|target| target.host == host) {
                        Some(target) if !target.permitted => return Err(Error::Denied),
                        Some(_) => {}
                        None => self.track(host, true, true)?,
                    }
                }
                let ids = self.grants(ids, cancel, |row| row.share(&grant))?;
                (Action::Share, ids, Some(grant.scope), grant.until)
            }
            Change::SetHosts { ids, permitted } => return self.set_hosts(ids, permitted, now, cancel),
            Change::RevokeGrants(selection) => return self.revoke_selected(selection, now, cancel),
            Change::Revoke { ids, scope } => {
                if let Some(target) = &scope {
                    target.validate()?;
                }
                let ids = self.grants(ids, cancel, |row| {
                    let before = row.grants.len();
                    row.grants.retain(|g| scope.as_ref().is_some_and(|target| g.scope != *target));
                    Ok(row.grants.len() != before)
                })?;
                (Action::Revoke, ids, scope, None)
            }
        };
        if ids.is_empty() && deleted.is_empty() {
            return Ok(false);
        }
        self.next_revision()?;
        if !ids.is_empty() {
            self.record(now, action, ids, scope, until);
        }
        if !deleted.is_empty() {
            self.record(now, Action::Delete, deleted, None, None);
        }
        Ok(true)
    }
}
