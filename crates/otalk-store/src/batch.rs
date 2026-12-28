//! A retry names the original operation. A cause can span several apps or
//! layers and is the unit of selective undo.

use std::collections::BTreeSet;

use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    Edit, Space, Store, Who,
    data::{edit_in, one, revision},
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub operation: String,
    pub cause: String,
    pub actor: String,
    pub layer: String,
}

impl Request {
    pub fn new(actor: impl Into<String>) -> Self {
        let operation = crate::db::new_id();
        Self { cause: operation.clone(), operation, actor: actor.into(), layer: String::new() }
    }

    pub(crate) fn check(&self) -> Result<()> {
        ensure!([&self.operation, &self.cause, &self.actor].iter().all(|s| !s.is_empty() && s.len() <= 512) && self.layer.len() <= 512, "Invalid operation identity.");
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Proposed {
    /// Use zero for a new ID. A deletion also has a revision.
    pub expected: i64,
    pub edit: Edit,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub operation: String,
    pub first: i64,
    pub last: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Conflict {
    pub kind: String,
    pub id: String,
    pub expected: i64,
    pub actual: i64,
    pub current: Option<Value>,
    pub proposal: Option<Value>,
}

impl std::fmt::Display for Conflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "The {} record changed. Review revisions {} and {}.", self.kind, self.expected, self.actual)
    }
}
impl std::error::Error for Conflict {}

pub(crate) fn digest<T: Serialize>(body: &T) -> Result<String> {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;
    let mut digest = String::with_capacity(64);
    for byte in Sha256::digest(serde_json::to_vec(body)?) {
        write!(digest, "{byte:02x}")?;
    }
    Ok(digest)
}

pub(crate) fn cursor(c: &Connection) -> Result<i64> {
    Ok(c.query_row("select coalesce((select seq from sqlite_sequence where name='things'),0)", [], |r| r.get(0))?)
}

pub(crate) fn replay(c: &Connection, operation: &str, body: &str) -> Result<Option<Receipt>> {
    let saved = c.query_row("select body,result from requests where operation=?", [operation], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).optional()?;
    let Some((hash, receipt)) = saved else { return Ok(None) };
    ensure!(hash == body, "The operation ID belongs to a different request.");
    Ok(Some(serde_json::from_str(&receipt)?))
}

pub(crate) fn attribute(c: &Connection, request: &Request, after: i64) -> Result<()> {
    c.execute("insert into attribution select seq,?,?,?,? from things where seq>?", params![request.actor, request.layer, request.cause, request.operation, after])?;
    Ok(())
}

pub(crate) fn record(c: &Connection, request: &Request, body: &str, after: i64) -> Result<Receipt> {
    check_cycle(c, request)?;
    let last = cursor(c)?;
    let receipt = Receipt { operation: request.operation.clone(), first: if after == last { 0 } else { after + 1 }, last };
    c.execute("insert into requests values(?,?,?,?,?)", params![request.operation, body, serde_json::to_string(&receipt)?, receipt.first, receipt.last])?;
    Ok(receipt)
}

impl Store {
    /// The inspector uses this trusted path for local records. An app must
    /// send its own schema and scope through Door instead.
    pub fn apply(&self, writes: &[Proposed], who: &Who, request: &Request) -> Result<Receipt> {
        request.check()?;
        ensure!(self.is_live() && !writes.is_empty() && writes.len() <= 4096, "Supply a batch of 1 to 4096 records.");
        let hash = digest(&(writes, &who.app, &who.why, request))?;
        let zone = self.zone();
        let (receipt, changed) = self.step(|t| {
            if let Some(receipt) = replay(t, &request.operation, &hash)? {
                return Ok((receipt, false));
            }
            let mut seen = BTreeSet::new();
            for w in writes {
                let e = &w.edit;
                let (id, day) = crate::data::target(t, Space::LIVE, e.kind(), e.id())?;
                ensure!(!e.kind().starts_with("keep ") && seen.insert((e.kind(), id)), "Choose each shared record once.");
                let actual = revision(t, Space::LIVE, e.kind(), id)?;
                if actual != w.expected {
                    let current = one(t, Space::LIVE, e.kind(), id)?.flatten();
                    let proposal = e.apply_on(current.as_ref(), &zone, day).ok().flatten();
                    return Err(Conflict { kind: e.kind().to_string(), id: id.into(), expected: w.expected, actual, current, proposal }.into());
                }
            }
            let before = cursor(t)?;
            let edits = writes.iter().map(|w| w.edit.clone()).collect::<Vec<_>>();
            edit_in(t, Space::LIVE, &edits, who, &zone)?;
            attribute(t, request, before)?;
            let receipt = record(t, request, &hash, before)?;
            let changed = receipt.first != 0;
            Ok((receipt, changed))
        })?;
        if changed {
            self.changed(writes.iter().map(|w| w.edit.kind().clone()))
        }
        Ok(receipt)
    }
}

/// The profile owner can stop a sequence of mutually triggered actions or
/// resume after fixing the named rules. Neither option replays a write.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cycle {
    pub cause: String,
    pub rules: Vec<Trigger>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trigger {
    pub app: String,
    pub layer: String,
    pub rule: String,
    pub kind: String,
    pub id: String,
}
impl std::fmt::Display for Cycle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "The same rules keep triggering one another. The data service stopped the action.")
    }
}
impl std::error::Error for Cycle {}

pub(crate) fn check_cycle(c: &Connection, request: &Request) -> Result<()> {
    let saved = c.query_row("select after_seq,cycle from suspended where cause=?", [&request.cause], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))).optional()?;
    if let Some((_, Some(text))) = &saved {
        return Err(serde_json::from_str::<Cycle>(text)?.into());
    }
    let cutoff = saved.map_or(0, |(seq, _)| seq);
    let mut q = c.prepare_cached(
        "select t.app,a.layer,t.why,t.kind,t.id,a.operation from attribution a join things t using(seq)
        where a.cause=? and a.seq>? order by a.seq desc limit 64",
    )?;
    let mut rows = q.query(params![request.cause, cutoff])?;
    let mut operations = BTreeSet::new();
    let mut triggers = vec![];
    while let Some(row) = rows.next()? {
        if operations.insert(row.get::<_, String>(5)?) {
            triggers.push(Trigger { app: row.get(0)?, layer: row.get(1)?, rule: row.get(2)?, kind: row.get(3)?, id: row.get(4)? });
        }
    }
    // Require two complete repetitions before suspending the next trigger.
    // One action may visit the same record several times while computing it.
    for period in 1..=8 {
        if triggers.len() <= 2 * period {
            break;
        }
        if triggers[..=period] == triggers[period..=2 * period] {
            return Err(Cycle { cause: request.cause.clone(), rules: triggers[..period].to_vec() }.into());
        }
    }
    Ok(())
}

impl Store {
    pub fn suspended(&self) -> Result<Vec<Cycle>> {
        self.read(|c| {
            let mut q = c.prepare_cached("select cycle from suspended where cycle is not null")?;
            let rows = q.query_map([], |r| r.get::<_, String>(0))?;
            rows.map(|r| Ok(serde_json::from_str(&r?)?)).collect()
        })
    }

    pub fn resume_after_review(&self, review: &Cycle) -> Result<()> {
        self.step(|t| {
            let n = t.execute("update suspended set cycle=null,after_seq=? where cause=? and cycle=?", params![cursor(t)?, review.cause, serde_json::to_string(review)?])?;
            ensure!(n == 1, "Review the current rules before resuming.");
            Ok(())
        })
    }
}
