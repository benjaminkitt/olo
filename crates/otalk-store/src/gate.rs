//! Grants belong to this installation. A records backup contains no grant decisions.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{
    Mutex,
    atomic::{AtomicU64, Ordering},
};

use anyhow::{Result, ensure};
use otalk_lang::access::Access;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::{Ready, Space, Store};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum May {
    Yes,
    No,
    Ask,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Long {
    Once,
    Quarter,
    Hour,
    Day,
    Always,
}

impl Long {
    fn duration(self) -> Option<i64> {
        Some(match self {
            Self::Always => return None,
            Self::Quarter => 900_000,
            Self::Once | Self::Hour => 3_600_000,
            Self::Day => 86_400_000,
        })
    }
}

/// The trusted host sets the originating caller and layer before dispatch.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Scope {
    pub caller: String,
    pub layer: String,
}

/// A choice for the trusted access picker. Keep a narrower read intact
/// when the person withdraws it or changes how long it should last.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessChoice {
    pub scope: Scope,
    pub operation: String,
    pub always: bool,
    pub active: bool,
    pub limited: Option<BTreeSet<String>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Purpose {
    Check,
    Dispatch,
    Observe,
    Receipt,
    Persist,
}

pub(crate) struct Gate {
    pub(crate) decisions: Mutex<Connection>,
    generation: AtomicU64,
    authority: AtomicU64,
}

impl Gate {
    pub(crate) fn open(profile: Option<(&Path, &str)>) -> Result<Self> {
        let mut c = match profile {
            Some((path, _)) => {
                let db = Connection::open(path.join("access.sqlite3"))?;
                configure_journal(&db)?;
                db
            }
            None => Connection::open_in_memory()?,
        };
        c.execute_batch(
            "create table if not exists grants(
            app integer not null, revision integer not null, scope text not null, key text not null,
            source text not null, fields text not null, allowed integer not null, once_only integer not null,
            issued integer not null, expires integer,
            primary key(app, revision, scope, key)) without rowid;
            update grants set expires=issued+3600000 where once_only and expires is null",
        )?;
        if let Some((_, identity)) = profile {
            let t = c.transaction()?;
            t.execute("create table if not exists profile(id text primary key) without rowid", [])?;
            if !t.prepare("select 1 from profile where id=?")?.exists([identity])? {
                t.execute("delete from grants", [])?;
                t.execute("delete from profile", [])?;
                t.execute("insert into profile values(?)", [identity])?;
            }
            t.commit()?;
        }
        Ok(Self { decisions: Mutex::new(c), generation: AtomicU64::new(0), authority: AtomicU64::new(0) })
    }
}

fn configure_journal(db: &Connection) -> Result<()> {
    // SQLite can open a read-only connection when the writer lacks access.
    // The live owner must be able to record a denial or spend a single use.
    ensure!(!db.is_readonly("main")?, "The permissions database is read-only.");
    let mode = db.query_row("pragma journal_mode = wal", [], |r| r.get::<_, String>(0))?;
    // A filesystem without WAL support may keep its rollback journal.
    ensure!(matches!(mode.as_str(), "wal" | "delete" | "truncate" | "persist"), "SQLite cannot keep a durable journal for permissions.");
    db.execute_batch("pragma synchronous = full;")?;
    Ok(())
}

impl Ready {
    /// Include predicate inputs even when the result omits those fields.
    pub fn required_fields(&self, access: &Access) -> Result<BTreeSet<String>> {
        let Some(need) = self.program.needs.iter().find(|n| &n.access == access) else {
            anyhow::bail!("This app did not declare the operation.");
        };
        let k = match access {
            Access::Read(k) | Access::Change(k) | Access::Add(k) | Access::Delete(k) => k,
            _ => return Ok(BTreeSet::new()),
        };
        let names = need.fields.clone().unwrap_or_else(|| self.fields(k));
        let mut fields = self.yours(k, names.clone()).iter().map(ToString::to_string).collect::<BTreeSet<_>>();
        if matches!(access, Access::Add(_) | Access::Change(_)) {
            for name in names {
                fields.extend(self.writes(k, &name).iter().map(ToString::to_string))
            }
        }
        Ok(fields)
    }

    pub fn fields(&self, kind: &str) -> Vec<std::sync::Arc<str>> {
        let types = &self.program.types;
        let Some(i) = types.record(kind) else { return vec![] };
        let r = &types.records[i as usize];
        r.fields[..r.declared()].iter().map(|f| f.name.clone()).collect()
    }
}

impl Store {
    pub fn gate_count(&self) -> u64 {
        self.0.gate.generation.load(Ordering::Acquire)
    }

    /// A dispatched one-use read can still deliver its own result. A new
    /// decision, version or clock setting invalidates that delivery.
    pub fn access_revision(&self) -> u64 {
        self.0.gate.authority.load(Ordering::Acquire)
    }

    pub(crate) fn invalidate(&self) {
        self.0.gate.authority.fetch_add(1, Ordering::Release);
        self.wake_readers();
    }

    fn wake_readers(&self) {
        self.0.gate.generation.fetch_add(1, Ordering::Release);
        self.notify();
    }

    pub fn grant(&self, ready: &Ready, access: &Access, long: Long, now: i64) -> Result<()> {
        self.grant_scoped(ready, access, &Scope::default(), long, now)
    }

    pub fn grant_scoped(&self, ready: &Ready, access: &Access, scope: &Scope, long: Long, now: i64) -> Result<()> {
        self.decide(ready, access, scope, Some(long), now)
    }

    pub fn revoke(&self, ready: &Ready, access: &Access) -> Result<()> {
        self.decide(ready, access, &Scope::default(), None, 0)
    }

    pub fn decide(&self, ready: &Ready, access: &Access, scope: &Scope, long: Option<Long>, now: i64) -> Result<()> {
        self.decide_fields(ready, access, scope, long, now, &ready.required_fields(access)?)
    }

    /// The owner chooses stored field names. A renamed or calculated value
    /// is readable only if every source it depends on was included.
    pub fn grant_read(&self, ready: &Ready, kind: &str, scope: &Scope, long: Long, now: i64, fields: &[&str]) -> Result<()> {
        let fields = fields.iter().map(|s| s.to_string()).collect();
        self.decide_read(ready, kind, scope, Some(long), now, &fields)
    }

    pub fn decide_read(&self, ready: &Ready, kind: &str, scope: &Scope, long: Option<Long>, now: i64, fields: &BTreeSet<String>) -> Result<()> {
        let kind: std::sync::Arc<str> = kind.into();
        let access = Access::Read(kind.clone());
        ensure!(fields.is_subset(&ready.required_fields(&access)?), "This app did not request those fields.");
        ensure!(ready.yours(&kind, vec![]).iter().all(|f| fields.contains(&**f)), "The lens filters by a protected field.");
        self.decide_fields(ready, &access, scope, long, now, fields)
    }

    fn decide_fields(&self, ready: &Ready, access: &Access, scope: &Scope, long: Option<Long>, now: i64, fields: &BTreeSet<String>) -> Result<()> {
        let _activation = self.write_guard()?;
        ensure!(self.is_live() && self.active(ready)?, "The app has changed. Review the new version.");
        let fields = serde_json::to_string(fields)?;
        let source = ready.real(access).to_string();
        let end = long.and_then(Long::duration).map(|d| now.saturating_add(d));
        // A withdrawal can arrive from a terminal that only names the
        // operation. Keep the last field limit for the next review.
        self.0.gate.decisions.lock().unwrap().execute(
            "insert into grants values(?,?,?,?,?,?,?,?,?,?)
             on conflict(app,revision,scope,key) do update set
                fields=case when excluded.allowed or grants.source<>excluded.source then excluded.fields else grants.fields end,
                source=excluded.source, allowed=excluded.allowed, once_only=excluded.once_only, issued=excluded.issued, expires=excluded.expires",
            params![ready.app, ready.version.id, serde_json::to_string(scope)?, access.to_string(), source, fields, long.is_some(), long == Some(Long::Once), now, end],
        )?;
        self.invalidate();
        Ok(())
    }

    pub(crate) fn read_fields(&self, ready: &Ready, kind: &str, scope: &Scope) -> Result<Option<BTreeSet<String>>> {
        if !self.is_live() {
            return Ok(None);
        }
        let c = self.0.gate.decisions.lock().unwrap();
        let row = c
            .prepare_cached("select fields from grants where app=? and revision=? and scope=? and key=? and allowed")?
            .query_row(params![ready.app, ready.version.id, serde_json::to_string(scope)?, format!("read {kind}")], |r| r.get::<_, String>(0))
            .optional()?;
        Ok(row.map(|text| serde_json::from_str(&text)).transpose()?)
    }

    pub fn active(&self, ready: &Ready) -> Result<bool> {
        if !self.is_live() {
            return Ok(true);
        }
        let Some(epoch) = self.schema_epoch(ready)? else { return Ok(false) };
        Ok(epoch == ready.mapped_at || self.resolve_version(ready.version.id, epoch)?.vias == ready.vias)
    }

    pub(crate) fn schema_epoch(&self, ready: &Ready) -> Result<Option<i64>> {
        self.read(|c| {
            Ok(c.prepare_cached("select (select coalesce(max(id),0) from changes) from apps where id=? and version=? and removed is null")?
                .query_row(params![ready.app, ready.version.id], |r| r.get(0))
                .optional()?)
        })
    }

    /// Allow an explicit subset of operations on the private preview.
    pub fn agree(&self, all: impl IntoIterator<Item = (i64, String)>) {
        *self.0.agreed.lock().unwrap() = all.into_iter().collect();
    }

    pub(crate) fn permission(&self, ready: &Ready, access: &Access, scope: &Scope, now: i64, purpose: Purpose) -> Result<May> {
        if !ready.program.needs.iter().any(|n| n.access == *access) {
            return Ok(May::No);
        }
        if self.space() == Space::EMPTY {
            return Ok(May::Yes);
        }
        if !self.is_live() {
            return Ok(if self.0.agreed.lock().unwrap().contains(&(ready.app, access.to_string())) { May::Yes } else { May::No });
        }
        if !self.active(ready)? {
            return Ok(May::No);
        }
        let scope = serde_json::to_string(scope)?;
        let key = access.to_string();
        let c = self.0.gate.decisions.lock().unwrap();
        let row = c
            .prepare_cached("select allowed,once_only,issued,expires,source,fields from grants where app=? and revision=? and scope=? and key=?")?
            .query_row(params![ready.app, ready.version.id, scope, key], |r| {
                Ok((r.get::<_, bool>(0)?, r.get::<_, bool>(1)?, r.get::<_, i64>(2)?, r.get::<_, Option<i64>>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?))
            })
            .optional()?;
        let Some((allow, once, issued, end, source, fields)) = row else { return Ok(May::Ask) };
        // A spent one-use grant can acknowledge its original operation
        // until expiry. A later explicit denial replaces that marker.
        if !allow && !once {
            return Ok(May::No);
        }
        if !allow && purpose != Purpose::Receipt {
            return Ok(May::Ask);
        }
        if once && matches!(purpose, Purpose::Observe | Purpose::Persist) {
            return Ok(May::No);
        }
        let actual: BTreeSet<String> = serde_json::from_str(&fields)?;
        let required = ready.required_fields(access)?;
        let covers = match access {
            Access::Read(kind) if purpose != Purpose::Persist => actual.is_subset(&required) && ready.yours(kind, vec![]).iter().all(|n| actual.contains(&**n)),
            _ => actual == required,
        };
        if end.is_some_and(|t| now < issued || now >= t) || source != ready.real(access).to_string() || !covers {
            return Ok(May::Ask);
        }
        if purpose == Purpose::Dispatch && once {
            let _activation = self.write_guard()?;
            c.execute("update grants set allowed=0 where app=? and revision=? and scope=? and key=?", params![ready.app, ready.version.id, scope, key])?;
            self.wake_readers();
        }
        Ok(May::Yes)
    }

    /// Older pickers can only label unrestricted decisions for the app
    /// and its layers. A caller's permission belongs on a separate row.
    pub fn always_allowed(&self, ready: &Ready) -> Result<BTreeSet<(String, String)>> {
        Ok(self.access_choices(ready, 0)?.into_iter().filter(|p| p.scope.caller.is_empty() && p.always && p.limited.is_none()).map(|p| (p.scope.layer, p.operation)).collect())
    }

    /// Include a caller after revocation so the person can reconsider
    /// the same request. Reading this list never consumes a single use.
    pub fn access_choices(&self, ready: &Ready, now: i64) -> Result<Vec<AccessChoice>> {
        ensure!(self.is_live() && self.active(ready)?, "The app has changed. Review the new version.");
        let c = self.0.gate.decisions.lock().unwrap();
        // A new base needs fresh consent. Keep the most recent fields
        // for a caller's read as a review option only. The picker checks
        // the exact calling revision and the owner checks it again.
        let mut query = c.prepare_cached(
            "with latest as (
                select scope,key,max(revision) as revision from grants
                where app=?1 and revision<=?2
                  and (revision=?2 or (key glob 'read *' and json_extract(scope,'$.caller')<>''))
                group by scope,key
             )
             select scope,key,source,fields,
                    revision=?2 and allowed and not once_only and expires is null,
                    revision=?2 and allowed and (expires is null or (issued<=?3 and expires>?3))
             from latest join grants using(scope,key,revision) where grants.app=?1 order by scope,key",
        )?;
        let mut rows = query.query(params![ready.app, ready.version.id, now])?;
        let mut decisions = Vec::new();
        while let Some(row) = rows.next()? {
            let scope: Scope = serde_json::from_str(row.get_ref(0)?.as_str()?)?;
            let key = row.get_ref(1)?.as_str()?;
            let Some(need) = ready.program.needs.iter().find(|n| n.access.to_string() == key) else { continue };
            if ready.real(&need.access).to_string() != row.get_ref(2)?.as_str()? {
                continue;
            }
            let fields: BTreeSet<String> = serde_json::from_str(row.get_ref(3)?.as_str()?)?;
            let required = ready.required_fields(&need.access)?;
            let limited = if fields == required {
                None
            } else {
                let Access::Read(kind) = &need.access else { continue };
                if !fields.is_subset(&required) || !ready.yours(kind, vec![]).iter().all(|f| fields.contains(&**f)) {
                    continue;
                }
                Some(fields)
            };
            decisions.push(AccessChoice { scope, operation: key.into(), always: row.get(4)?, active: row.get(5)?, limited });
        }
        Ok(decisions)
    }

    /// Remove both sides of saved requests on uninstall. The records
    /// and package history can outlive this installation.
    pub fn forget_installation_access(&self, origin: &str) -> Result<()> {
        ensure!(self.is_live() && !origin.is_empty(), "Choose an installed app.");
        let _activation = self.write_guard()?;
        let app = self.read(|c| Ok(c.query_row("select id from apps where origin=?", [origin], |r| r.get::<_, i64>(0)).optional()?))?;
        let removed = self.0.gate.decisions.lock().unwrap().execute("delete from grants where app=?1 or instr(json_extract(scope,'$.caller'),?2)=1", params![app, format!("{origin}@")])?;
        if removed != 0 {
            self.invalidate();
        }
        Ok(())
    }

    pub fn next_expiry(&self, ready: &Ready, now: i64) -> Result<Option<i64>> {
        Ok(self
            .0
            .gate
            .decisions
            .lock()
            .unwrap()
            .query_row("select min(expires) from grants where app=? and revision=? and allowed and expires>?", params![ready.app, ready.version.id, now], |r| r.get(0))?)
    }

    pub(crate) fn readers_and_writers(&self, kind: &str, now: i64) -> Result<(Vec<i64>, Vec<i64>)> {
        let mut readers = BTreeSet::new();
        let mut writers = BTreeSet::new();
        let c = self.0.gate.decisions.lock().unwrap();
        let mut q = c.prepare_cached("select app,revision,source from grants where allowed and (expires is null or expires>?)")?;
        let rows = q.query_map([now], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?)))?;
        for row in rows {
            let (app, revision, source) = row?;
            if !self.read(|c| Ok(c.prepare_cached("select 1 from apps where id=? and version=? and removed is null")?.exists(params![app, revision])?))? {
                continue;
            }
            if let Some((verb, k)) = source.split_once(' ')
                && k == kind
            {
                if verb == "read" {
                    readers.insert(app);
                } else {
                    writers.insert(app);
                }
            }
        }
        Ok((readers.into_iter().collect(), writers.into_iter().collect()))
    }
}

enum Transfer<'a> {
    Next(&'a [Scope]),
    Rollback(i64),
    AfterSafeStart { during: i64, scopes: &'a [Scope] },
}

impl Store {
    pub fn previous_version(&self, current: &Ready) -> Result<Option<i64>> {
        self.read(|c| Ok(c.query_row("select max(id) from versions where app=? and id<?", params![current.app, current.version.id], |r| r.get(0))?))
    }

    /// During an update the broker checks the exact caller and layer
    /// together for each decision on the previous version.
    pub fn decision_scopes(&self, previous: &Ready) -> Result<Vec<Scope>> {
        let c = self.0.gate.decisions.lock().unwrap();
        let mut query = c.prepare_cached("select distinct scope from grants where app=? and revision=?")?;
        let mut rows = query.query(params![previous.app, previous.version.id])?;
        let mut scopes = Vec::new();
        while let Some(row) = rows.next()? {
            scopes.push(serde_json::from_str(row.get_ref(0)?.as_str()?)?);
        }
        Ok(scopes)
    }

    /// The broker calls this after verifying the package and publisher.
    /// A later decision on the new revision always takes precedence.
    pub fn carry_grants(&self, old: &Ready, new: &Ready, scope: &Scope, now: i64) -> Result<usize> {
        self.carry_grants_for(old, new, std::slice::from_ref(scope), now)
    }

    /// Move the broker's verified scopes in one transaction. A caller and
    /// a layer keep separate decisions even when both need the same fields.
    pub fn carry_grants_for(&self, old: &Ready, new: &Ready, scopes: &[Scope], now: i64) -> Result<usize> {
        ensure!(self.is_live() && old.app == new.app && self.active(new)?, "Only successive revisions of one app may retain access.");
        if old.version.id == new.version.id {
            return Ok(0);
        }
        ensure!(self.previous_version(new)? == Some(old.version.id), "Review access again after skipping a local revision.");
        self.transfer_grants(old, new, Transfer::Next(scopes), now)
    }

    /// Only the immediate rollback of a failed activation can restore a
    /// previous decision. The broker verifies the reverted package receipt.
    pub fn restore_grants(&self, prior: &Ready, failed: &Ready, restored: &Ready, now: i64) -> Result<usize> {
        self.check_return(prior, failed, restored)?;
        self.transfer_grants(prior, restored, Transfer::Rollback(failed.version.id), now)
    }

    /// The broker has matched the published base to a safe launch at
    /// this exact revision. Restore only lasting choices for scopes that
    /// were absent during recovery. A decision made there takes precedence.
    pub fn resume_grants(&self, prior: &Ready, safe: &Ready, restored: &Ready, scopes: &[Scope], now: i64) -> Result<usize> {
        self.check_return(prior, safe, restored)?;
        self.transfer_grants(prior, restored, Transfer::AfterSafeStart { during: safe.version.id, scopes }, now)
    }

    fn check_return(&self, prior: &Ready, interim: &Ready, restored: &Ready) -> Result<()> {
        ensure!(self.is_live() && prior.app == restored.app && interim.app == restored.app && self.active(restored)?, "Restore access only for the same installed app.");
        ensure!(
            self.previous_version(restored)? == Some(interim.version.id) && self.previous_version(interim)? == Some(prior.version.id),
            "Restore access only when returning directly to the previous version."
        );
        ensure!(
            prior.version.parts == restored.version.parts
                && self.version(prior.version.id)? == prior.version
                && self.version(interim.version.id)? == interim.version
                && self.version(restored.version.id)? == restored.version,
            "The restored package differs from its original version."
        );
        Ok(())
    }

    fn transfer_grants(&self, old: &Ready, new: &Ready, transfer: Transfer<'_>, now: i64) -> Result<usize> {
        let _activation = self.write_guard()?;
        let selected = |scopes: &[Scope]| scopes.iter().map(|scope| serde_json::to_string(scope).map(Some)).collect::<Result<Vec<_>, _>>();
        let (scopes, interim, safe) = match transfer {
            Transfer::Next(scopes) => (selected(scopes)?, None, false),
            Transfer::Rollback(id) => (vec![None], Some(id), false),
            Transfer::AfterSafeStart { during, scopes } => (selected(scopes)?, Some(during), true),
        };
        let mut grants = self.0.gate.decisions.lock().unwrap();
        let tx = grants.transaction()?;
        let mut count = 0;
        for need in &new.program.needs {
            let access = &need.access;
            let Some(previous) = old.program.needs.iter().find(|n| n.access == *access && n.fields == need.fields && n.because == need.because) else { continue };
            if interim.is_some() && old.code_of(previous) != new.code_of(need) {
                continue;
            }
            if let Access::Read(k) | Access::Add(k) | Access::Change(k) | Access::Delete(k) = access {
                let (Some(a), Some(b)) = (old.vias.get(k), new.vias.get(k)) else { continue };
                if a.kind != b.kind || a.lenses != b.lenses || a.fields != b.fields || old.required_fields(access)? != new.required_fields(access)? {
                    continue;
                }
                let shape = |r: &Ready| {
                    let types = &r.program.types;
                    r.fields(k).iter().map(|name| (name.clone(), types.shape(&crate::apps::field_type(types, k, name)))).collect::<Vec<_>>()
                };
                if shape(old) != shape(new) {
                    continue;
                }
            }
            // During a rollback a denial follows the source, even through an
            // alias. After a safe launch any intervening choice rules out
            // reviving the old grant, including an expired replacement.
            let key = access.to_string();
            let mut insert = tx.prepare_cached(
                "with candidates as (
                     select a.*, not exists (
                         select 1 from grants b where b.app=a.app and b.revision=?7 and b.scope=a.scope
                         and (b.key=a.key or b.source=a.source) and (?8 or (not b.allowed and not b.once_only))
                     ) as permitted
                     from grants a where a.app=?2 and a.revision=?3 and (?4 is null or a.scope=?4) and a.key=?5
                         and (a.allowed or not a.once_only) and (a.expires is null or (a.issued<=?6 and a.expires>?6))
                         and (not ?8 or (not a.once_only and a.expires is null and a.issued<=?6))
                 )
                 insert or ignore into grants
                 select app,?1,scope,key,source,fields,allowed and permitted,once_only and permitted,issued,expires
                 from candidates where not ?8 or permitted",
            )?;
            for scope in &scopes {
                let changed = insert.execute(params![new.version.id, new.app, old.version.id, scope, key, now, interim, safe])?;
                // A single use moves to the new revision. A rollback must never
                // revive the old copy after that use has been spent.
                if changed > 0 {
                    tx.execute("delete from grants where app=?1 and revision=?2 and (?3 is null or scope=?3) and key=?4 and once_only", params![old.app, old.version.id, scope, key])?;
                    count += changed;
                }
            }
        }
        tx.commit()?;
        drop(grants);
        if count > 0 {
            self.invalidate()
        }
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_live_gate_requires_writes_and_full_sync() -> Result<()> {
        let dir = tempfile::tempdir_in("/var/tmp")?;
        let gate = Gate::open(Some((dir.path(), "test")))?;
        let db = gate.decisions.lock().unwrap();
        assert_eq!(db.query_row("pragma synchronous", [], |r| r.get::<_, i32>(0))?, 2);
        let reader = Connection::open_with_flags(dir.path().join("access.sqlite3"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        assert!(configure_journal(&reader).is_err());
        Ok(())
    }
}
