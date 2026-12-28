//! Versioned storage for your data. Writes append new versions instead of overwriting, and copies
//! store only deltas over a base snapshot.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use anyhow::{Result, anyhow};
use jiff::civil::Date;
use jiff::tz::TimeZone;
use rusqlite::types::Value as Sql;
use rusqlite::{Connection, params, params_from_iter};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as J};

use crate::db::{Store, new_id, none_if_missing};
use crate::repeat;

const DAY: i64 = 86_400_000;

/// Identifies either the live store or a snapshot copy at `base`. Copy writes go into an in-memory
/// `mine` table private to that copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Space {
    pub copy: i64,
    /// Highest live `seq` visible to this copy.
    pub base: i64,
}

impl Space {
    pub const LIVE: Space = Space { copy: 0, base: i64::MAX };
    /// Empty copy containing apps but none of your data, used for replaying saved steps.
    pub const EMPTY: Space = Space { copy: -1, base: 0 };

    pub fn is_live(&self) -> bool {
        self.copy == 0
    }
    /// Returns the table name (`things` for live, `mine` for copies) where writes go.
    fn table(&self) -> &'static str {
        if self.is_live() { "things" } else { "mine" }
    }
}

/// Attribution metadata for a data write.
#[derive(Clone, Debug, PartialEq, Default, Serialize, Deserialize)]
pub struct Who {
    /// `you`, or an app by its number, as in `app 3`.
    pub app: String,
    pub why: String,
    /// Groups all writes triggered by a single user action.
    pub action: i64,
    pub at: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Is {
    Same,
    Less,
    More,
    AtMost,
    AtLeast,
}

/// Query specification for records of a single kind.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Find {
    pub kind: Arc<str>,
    pub id: Option<String>,
    /// Optional `[from, to)` millisecond range; returns records overlapping it plus repeating
    /// records that might.
    pub between: Option<(i64, i64)>,
    /// Conservative field predicates used to prune SQL results; callers re-check returned rows, and
    /// records missing a filtered field are kept.
    pub filters: Vec<(Arc<str>, Is, J)>,
    /// A lens can request individual occurrences even without a time range.
    pub each: bool,
    /// When true, queries only `far = 1` records (repeating or longer than one day).
    pub long: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Row {
    pub revision: i64,
    pub id: Arc<str>,
    pub body: Arc<J>,
    /// Creation sequence number used to keep records in creation order.
    pub born: i64,
}

/// One historical version of a record.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Version {
    pub seq: i64,
    /// Record JSON body, or `None` for a deletion tombstone.
    pub body: Option<J>,
    pub at: i64,
    pub app: String,
    pub why: String,
    pub action: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Edit {
    Add { kind: Arc<str>, id: Arc<str>, body: J },
    Change { kind: Arc<str>, id: Arc<str>, fields: Map<String, J> },
    Delete { kind: Arc<str>, id: Arc<str> },
}

/// Reserve the final date suffix even when the new ID contains an earlier “@”.
/// Older archives can already contain literal IDs with that spelling.
pub(crate) fn check_new_id(id: &str) -> Result<()> {
    anyhow::ensure!(dated(id).is_none(), "A new record ID cannot end in “@” followed by a date.");
    Ok(())
}

pub(crate) fn dated(id: &str) -> Option<(&str, Date)> {
    let (base, suffix) = id.rsplit_once('@')?;
    Some((base, suffix.parse().ok()?))
}

// Before the final date suffix was reserved, an ID with two @ signs
// could name a stored record. Keep the name through deletion and undo.
fn resolve<'a>(id: &'a str, literal: impl FnOnce() -> Result<bool>) -> Result<(&'a str, Option<Date>)> {
    let Some((base, day)) = dated(id) else { return Ok((id, None)) };
    // Date parsing also accepts timestamps. Resolve an ambiguous name
    // only if it matches the ID that a range query would generate.
    if base.contains('@') && (id != format!("{base}@{day}") || literal()?) {
        return Ok((id, None));
    }
    Ok((base, Some(day)))
}

pub(crate) fn target<'a>(c: &Connection, space: Space, kind: &str, id: &'a str) -> Result<(&'a str, Option<Date>)> {
    resolve(id, || Ok(revision(c, space, kind, id)? != 0))
}

// Include deleted and filtered records. A range query must not generate
// an ID that a literal record already owns in this snapshot.
pub(crate) fn reserved(c: &Connection, space: Space, kind: &str, base: &str) -> Result<BTreeSet<String>> {
    let prefix = format!("{base}@");
    // In the binary ID index, 'A' immediately follows '@'.
    let limit = format!("{base}A");
    let mut q = c.prepare_cached("select id from things where kind=?1 and id>=?2 and id<?3 and seq<=?4 and (next is null or next>?4)")?;
    let rows = q.query_map(params![kind, prefix, limit, space.base], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

impl Edit {
    pub fn kind(&self) -> &Arc<str> {
        match self {
            Edit::Add { kind, .. } | Edit::Change { kind, .. } | Edit::Delete { kind, .. } => kind,
        }
    }
    pub fn id(&self) -> &Arc<str> {
        match self {
            Edit::Add { id, .. } | Edit::Change { id, .. } | Edit::Delete { id, .. } => id,
        }
    }

    /// Applies this edit to a supplied body. Only a store can distinguish a
    /// generated occurrence from an older literal ID with several @ signs.
    /// Without that lookup, such IDs keep their original literal meaning.
    pub fn apply(&self, body: Option<&J>, zone: &TimeZone) -> Result<Option<J>> {
        self.apply_on(body, zone, repeat::split_id(self.id()).1)
    }

    pub(crate) fn apply_on(&self, body: Option<&J>, zone: &TimeZone, day: Option<Date>) -> Result<Option<J>> {
        match self {
            Edit::Add { id, body, .. } => {
                check_new_id(id)?;
                Ok(Some(body.clone()))
            }
            Edit::Delete { .. } => match (day, body) {
                (Some(day), Some(b)) => {
                    let mut b = b.clone();
                    if repeat::on_day(&b, day, zone).is_some() {
                        repeat::leave_out(&mut b, day);
                    }
                    Ok(Some(b))
                }
                _ => Ok(None),
            },
            Edit::Change { fields, .. } => {
                let body = body.ok_or_else(|| anyhow!("That no longer exists."))?;
                let once = match day {
                    Some(day) => Some(repeat::on_day(body, day, zone).ok_or_else(|| anyhow!("That occurrence no longer exists."))?),
                    None => None,
                };
                let mut b = body.clone();
                let (mut start, mut end, mut own) = (None, None, serde_json::Map::new());
                for (f, v) in fields {
                    // Edits to a single occurrence (`id@date`) apply only to that day; `repeat`
                    // updates the whole series.
                    match (&once, f.as_str()) {
                        (Some(_), "start") => start = Some(v.as_i64().ok_or_else(|| anyhow!("Check the type of `start`."))?),
                        (Some(_), "end") => end = Some(v.as_i64().ok_or_else(|| anyhow!("Check the type of `end`."))?),
                        (Some(_), f) if f != "repeat" => drop(own.insert(f.into(), v.clone())),
                        _ => {
                            b[f.as_str()] = v.clone();
                        }
                    }
                }
                if let Some(o) = &once
                    && (start.is_some() || end.is_some() || !own.is_empty())
                {
                    repeat::change_one(&mut b, o.day, start.unwrap_or(o.start), end.unwrap_or(o.end), own);
                }
                Ok(Some(b))
            }
        }
    }
}

/// Integers keep all their bits even when they exceed a double's precision.
pub(crate) fn number_order(a: &serde_json::Number, b: &serde_json::Number) -> std::cmp::Ordering {
    let whole = |n: &serde_json::Number| n.as_i64().map(i128::from).or_else(|| n.as_u64().map(i128::from)).or_else(|| n.as_f64().filter(|v| v.fract() == 0.0).map(|v| v as i128));
    match (whole(a), whole(b)) {
        (Some(x), Some(y)) if a.is_i64() || a.is_u64() || b.is_i64() || b.is_u64() => x.cmp(&y),
        _ => a.as_f64().partial_cmp(&b.as_f64()).unwrap_or(std::cmp::Ordering::Equal),
    }
}

/// Compare numeric values and treat a missing object field as `null`.
pub fn same(a: &J, b: &J) -> bool {
    match (a, b) {
        (J::Number(a), J::Number(b)) => number_order(a, b).is_eq(),
        (J::Array(a), J::Array(b)) => a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b)),
        (J::Object(a), J::Object(b)) => {
            // Treat missing fields as equal to `null`.
            a.iter().all(|(k, v)| same(v, b.get(k).unwrap_or(&J::Null))) && b.iter().all(|(k, v)| a.contains_key(k) || v.is_null())
        }
        (a, b) => a == b,
    }
}

// An absent field can supply a default. Writing an explicit null
// clears that default, even when the two compare equal in a query.
pub(crate) fn same_field(body: &J, name: &str, value: &J) -> bool {
    body.get(name).is_some_and(|old| if name == repeat::MOVED { repeat::same_overrides(old, value) } else { same(old, value) })
}

pub(crate) fn same_record(old: &J, new: &J) -> bool {
    match (old, new) {
        (J::Object(a), J::Object(b)) => a.len() == b.len() && b.iter().all(|(name, value)| same_field(old, name, value)),
        _ => same(old, new),
    }
}

pub fn passes(have: &J, is: Is, want: &J) -> bool {
    use std::cmp::Ordering::*;
    let order = match (have, want) {
        (J::Number(a), J::Number(b)) => Some(number_order(a, b)),
        (J::String(a), J::String(b)) => Some(a.cmp(b)),
        (J::Bool(a), J::Bool(b)) => Some(a.cmp(b)),
        (a, b) => same(a, b).then_some(Equal),
    };
    match is {
        Is::Same => order == Some(Equal),
        Is::Less => order == Some(Less),
        Is::More => order == Some(Greater),
        Is::AtMost => matches!(order, Some(Less | Equal)),
        Is::AtLeast => matches!(order, Some(Greater | Equal)),
    }
}

/// Compiles `find.filters` into conservative SQL WHERE clauses; callers re-verify results.
///
/// `near` filters single-day non-repeating rows (`far = 0`), and `far` filters repeating or
/// multi-day rows (`far = 1`).
fn as_sql(find: &Find, occurrences: bool, near: &mut String, far: &mut String, args: &mut Vec<Sql>) {
    for (field, is, want) in &find.filters {
        let v = match want {
            J::Number(n) if n.is_i64() => Sql::Integer(n.as_i64().unwrap_or_default()),
            J::Number(n) => Sql::Real(n.as_f64().unwrap_or_default()),
            J::String(s) => Sql::Text(s.clone()),
            J::Bool(b) => Sql::Integer(*b as i64),
            _ => continue,
        };
        // Include rows where the extracted JSON field is null, since apps may apply defaults.
        let op = match is {
            Is::Same => "=",
            Is::Less => "<",
            Is::More => ">",
            Is::AtMost => "<=",
            Is::AtLeast => ">=",
        };
        args.push(v);
        let n = args.len();
        // Every occurrence has its own ID and times. Other fields can differ
        // from the series when someone edits a single occurrence.
        let (test, overrides) = match &**field {
            "start" | "end" => {
                let t = if &**field == "start" { "t0" } else { "t1" };
                (format!("{t} {op} ?{n}"), "repeat")
            }
            "id" => (format!("id {op} ?{n}"), "repeat"),
            f if f.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') => {
                let x = format!("json_extract(body, '$.{f}')");
                (format!("({x} {op} ?{n} or {x} is null)"), repeat::MOVED)
            }
            _ => {
                args.pop();
                continue;
            }
        };
        near.push_str(" and ");
        near.push_str(&test);
        far.push_str(" and ");
        if occurrences {
            far.push_str(&format!(r#"({test} or json_type(body, '$."{overrides}"') = 'object')"#));
        } else {
            far.push_str(&test);
        }
    }
}

fn collect(c: &Connection, sql: &str, args: &[Sql], out: &mut Vec<Row>) -> Result<()> {
    let mut q = c.prepare_cached(sql)?;
    let mut rows = q.query(params_from_iter(args))?;
    while let Some(r) = rows.next()? {
        let id: Arc<str> = r.get_ref(1)?.as_str()?.into();
        let body = serde_json::from_str(r.get_ref(2)?.as_str()?)?;
        out.push(Row { id, body: Arc::new(body), born: r.get(0)?, revision: r.get(3)? });
    }
    Ok(())
}

/// Queries records of `find.kind` in `space` that conservatively match `find`, ordered by `born`.
pub(crate) fn select(c: &Connection, space: Space, find: &Find) -> Result<Vec<Row>> {
    let mut args = vec![Sql::Text(find.kind.to_string())];
    let (mut near, mut far) = (" and far = 0".to_string(), " and far = 1".to_string());
    let occurrences = if let Some(id) = &find.id {
        let (base, day) = target(c, space, &find.kind, id)?;
        args.push(Sql::Text(base.to_string()));
        for t in [&mut near, &mut far] {
            t.push_str(&format!(" and id = ?{}", args.len()));
        }
        day.is_some()
    } else {
        find.each || find.between.is_some()
    };
    as_sql(find, occurrences, &mut near, &mut far, &mut args);
    // A moved occurrence can land before the series starts.
    if let Some((from, to)) = find.between {
        args.push(Sql::Integer(from));
        args.push(Sql::Integer(to));
        let (f, t) = (args.len() - 1, args.len());
        near.push_str(&format!(" and t0 >= ?{f} - {DAY} and t0 < ?{t} and (t1 > ?{f} or t0 >= ?{f})"));
        far.push_str(&format!(r#" and (t0 < ?{t} or json_type(body, '$."{}"') = 'object')"#, repeat::MOVED));
    }
    let ways = [near, far];
    let ways = if find.long { &ways[1..] } else { &ways[..] };
    let mut out: Vec<Row> = Vec::new();
    let mut hidden = Vec::new();
    if !space.is_live() {
        // Overlay rows modified in `mine` on top of the base snapshot.
        let mut q = c.prepare_cached("select id from mine where kind = ?1 and next is null")?;
        hidden = q.query_map([&*find.kind], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<String>>>()?;
        if !hidden.is_empty() {
            hidden.sort_unstable();
            for w in ways {
                let sql = format!("select born, id, body, -seq from mine where kind = ?1 and next is null and body is not null{w}");
                collect(c, &sql, &args, &mut out)?;
            }
        }
    }
    let mut live = Vec::new();
    let base = if space.is_live() { String::new() } else { format!(" and seq <= {}", space.base) };
    for w in ways {
        let from = "select born, id, body, seq from things where kind = ?1 and body is not null";
        collect(c, &format!("{from} and next is null{base}{w}"), &args, &mut live)?;
        if !space.is_live() {
            // Include live rows that were superseded after `space.base` so the copy still sees its
            // snapshot.
            collect(c, &format!("{from} and next > {}{base}{w}", space.base), &args, &mut live)?;
        }
    }
    out.extend(live.into_iter().filter(|r| hidden.binary_search_by(|h| h.as_str().cmp(&r.id)).is_err()));
    out.sort_by_key(|r| r.born);
    Ok(out)
}

/// Fetches the current body of `(kind, id)` in `space`: `None` if it never existed, `Some(None)` if
/// deleted.
pub(crate) fn one(c: &Connection, space: Space, kind: &str, id: &str) -> Result<Option<Option<J>>> {
    let row = |r: &rusqlite::Row<'_>| r.get::<_, Option<String>>(0);
    let mut found = None;
    if !space.is_live() {
        let mut q = c.prepare_cached("select body from mine where kind = ?1 and id = ?2 and next is null")?;
        found = q.query_row(params![kind, id], row).map(Some).or_else(none_if_missing)?;
    }
    if found.is_none() {
        let mut q = c.prepare_cached("select body from things where kind = ?1 and id = ?2 and seq <= ?3 and (next is null or next > ?3)")?;
        found = q.query_row(params![kind, id, space.base], row).map(Some).or_else(none_if_missing)?;
    }
    found.map(|b| Ok(b.map(|b| serde_json::from_str(&b)).transpose()?)).transpose()
}

/// Returns the record's original `born` sequence number, if it exists.
fn place(c: &Connection, space: Space, kind: &str, id: &str) -> Result<Option<i64>> {
    let mut q = c.prepare_cached("select min(born) from things where kind = ?1 and id = ?2 and seq <= ?3")?;
    let mut born: Option<i64> = q.query_row(params![kind, id, space.base], |r| r.get(0))?;
    if born.is_none() && !space.is_live() {
        let mut q = c.prepare_cached("select min(born) from mine where kind = ?1 and id = ?2")?;
        born = q.query_row(params![kind, id], |r| r.get(0))?;
    }
    Ok(born)
}

/// Returns `(born, current_body)` for `(kind, id)` in `space`, or `None` if it never existed.
pub(crate) fn born(c: &Connection, space: Space, kind: &str, id: &str) -> Result<Option<(i64, Option<J>)>> {
    let Some(body) = one(c, space, kind, id)? else { return Ok(None) };
    Ok(Some((place(c, space, kind, id)?.unwrap_or(i64::MAX), body)))
}

/// Appends a new version row (or deletion tombstone) for `(kind, id)`. All record writes go through
/// here.
pub(crate) fn put(t: &Connection, space: Space, kind: &str, id: &str, body: Option<&J>, who: &Who) -> Result<i64> {
    let table = space.table();
    let time = |f: &str| body.and_then(|b| b[f].as_i64());
    let (t0, t1) = (time("start"), time("end"));
    let far = body.is_some_and(repeat::repeats) || matches!((t0, t1), (Some(a), Some(b)) if b.saturating_sub(a) > DAY);
    let born = match place(t, space, kind, id)? {
        Some(b) => b,
        None => {
            let mut q = t.prepare_cached(&format!("select coalesce((select seq from sqlite_sequence where name='{table}'),0)+1"))?;
            let next: i64 = q.query_row([], |r| r.get(0))?;
            if space.is_live() { next } else { space.base + next }
        }
    };
    // Clear `next IS NULL` on the prior latest row first to satisfy the unique partial index.
    let mut aside = t.prepare_cached(&format!("update {table} set next = 0 where kind = ?1 and id = ?2 and next is null"))?;
    let had = aside.execute(params![kind, id])? > 0;
    let mut add = t.prepare_cached(&format!(
        "insert into {table}(kind, id, body, t0, t1, far, at, app, why, action, born)
         values(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)"
    ))?;
    let text = body.map(|b| b.to_string());
    add.execute(params![kind, id, text, t0, t1, far, who.at, who.app, who.why, who.action, born])?;
    let seq = t.last_insert_rowid();
    if had {
        let mut after = t.prepare_cached(&format!("update {table} set next = ?3 where kind = ?1 and id = ?2 and next = 0"))?;
        after.execute(params![kind, id, seq])?;
    }
    Ok(seq)
}

/// Summary of a single record addition, edit, or deletion.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Touched {
    pub seq: i64,
    pub kind: Arc<str>,
    pub id: Arc<str>,
    pub before: Option<Arc<J>>,
    /// None if it was deleted.
    pub after: Option<Arc<J>>,
    pub app: String,
    pub why: String,
    pub action: i64,
    pub at: i64,
}

impl Touched {
    fn read(r: &rusqlite::Row<'_>) -> rusqlite::Result<Touched> {
        let body = |t: Option<String>| t.and_then(|t| serde_json::from_str(&t).ok()).map(Arc::new);
        Ok(Touched {
            seq: r.get(0)?,
            kind: r.get::<_, String>(1)?.into(),
            id: r.get::<_, String>(2)?.into(),
            app: r.get(3)?,
            after: body(r.get(4)?),
            before: body(r.get(5)?),
            why: r.get(6)?,
            action: r.get(7)?,
            at: r.get(8)?,
        })
    }
}

/// Column projection for constructing a `Touched` from `things n`.
const TOUCHED: &str = "n.seq, n.kind, n.id, n.app, n.body,
    (select o.body from things o where o.kind = n.kind and o.id = n.id and o.next = n.seq), n.why, n.action, n.at";

impl Store {
    /// A durable change counter for shared records, including permanent removals.
    pub fn shared_revision(&self) -> Result<i64> {
        self.read(shared_revision_in)
    }

    /// Returns the highest `seq` in `things`, or 0 if empty.
    pub fn newest(&self) -> Result<i64> {
        self.read(crate::batch::cursor)
    }

    /// Returns up to 1,000 changes to your data after `seq`, oldest first, excluding app private
    /// data.
    pub fn touched_since(&self, seq: i64) -> Result<Vec<Touched>> {
        self.read(|c| {
            let mut q = c.prepare_cached(&format!("select {TOUCHED} from things n where n.seq > ?1 and n.kind not like 'keep %' order by n.seq limit 1000"))?;
            Ok(q.query_map([seq], Touched::read)?.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Returns up to `most` recent changes for `kind` (optionally filtered to `id`), newest first.
    pub fn latest(&self, kind: &str, id: Option<&str>, most: usize) -> Result<Vec<Touched>> {
        self.read(|c| {
            let mut q = c.prepare_cached(&format!("select {TOUCHED} from things n where n.kind = ?1 and (?2 is null or n.id = ?2) order by n.seq desc limit ?3"))?;
            Ok(q.query_map(params![kind, id, most as i64], Touched::read)?.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Returns up to `most` currently deleted records of `kind` that can be restored, most recent
    /// first.
    pub fn deleted(&self, kind: &str, most: usize) -> Result<Vec<Touched>> {
        self.read(|c| {
            let mut q = c.prepare_cached(&format!("select {TOUCHED} from things n where n.kind = ?1 and n.next is null and n.body is null order by n.seq desc limit ?2"))?;
            let all = q.query_map(params![kind, most as i64], Touched::read)?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(all.into_iter().filter(|t| t.before.is_some()).collect())
        })
    }

    /// Returns all non-empty user data kinds and their active record counts, sorted by name.
    pub fn kinds(&self) -> Result<Vec<(Arc<str>, usize)>> {
        self.read(|c| {
            let mut q = c.prepare_cached(
                "select kind, count(*) from things where next is null and body is not null and kind not like 'keep %'
                 group by kind order by kind",
            )?;
            let rows = q.query_map([], |r| Ok((r.get::<_, String>(0)?.into(), r.get::<_, i64>(1)? as usize)))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    // Resolving a name or expanding a series can require a second query
    // to tell whether an older record owns the generated ID. A preview
    // already holds its writer lock and reads from a fixed base.
    pub(crate) fn read_records<T>(&self, id: Option<&str>, expand: bool, query: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let multiple = id.map_or(expand, |id| id.rsplit_once('@').is_some_and(|(base, _)| base.contains('@')));
        if !multiple || !self.is_live() {
            return self.read(query);
        }
        self.read(|c| {
            let t = c.unchecked_transaction()?;
            let out = query(&t)?;
            t.commit()?;
            Ok(out)
        })
    }

    /// Queries records matching `find`, ordered by creation time (`born`).
    pub fn find(&self, find: &Find) -> Result<Vec<Row>> {
        self.read_records(find.id.as_deref(), false, |c| select(c, self.space(), find))
    }

    pub(crate) fn target<'a>(&self, kind: &str, id: &'a str) -> Result<(&'a str, Option<Date>)> {
        resolve(id, || self.read(|c| Ok(revision(c, self.space(), kind, id)? != 0)))
    }

    pub fn get(&self, kind: &str, id: &str) -> Result<Option<J>> {
        let (body, day) = self.read_records(Some(id), false, |c| {
            let (base, day) = target(c, self.space(), kind, id)?;
            Ok((one(c, self.space(), kind, base)?.flatten(), day))
        })?;
        Ok(match (body, day) {
            (Some(b), Some(day)) => repeat::on_day(&b, day, &self.zone()).map(|o| repeat::as_once(&b, &o)),
            (b, _) => b,
        })
    }

    /// Applies `edits` atomically in a single transaction.
    pub fn edit(&self, edits: &[Edit], who: &Who) -> Result<()> {
        if edits.is_empty() {
            return Ok(());
        }
        let zone = self.zone();
        self.step(|t| edit_in(t, self.space(), edits, who, &zone))?;
        self.changed(edits.iter().map(|e| e.kind().clone()));
        Ok(())
    }

    /// Increments the change counter for each affected kind.
    pub(crate) fn changed(&self, kinds: impl Iterator<Item = Arc<str>>) {
        let mut counts = self.0.counts.lock().expect("the counts");
        let kinds = kinds.collect::<std::collections::BTreeSet<_>>();
        for k in &kinds {
            *counts.entry(k.clone()).or_insert(1) += 1;
        }
        drop(counts);
        if !kinds.is_empty() {
            self.notify_kinds(Some(&kinds))
        }
    }

    /// Notifications coalesce until the reader acknowledges its pending wakeup.
    pub fn subscribe(&self) -> Result<Subscription> {
        self.subscribe_to(None)
    }

    /// An empty set listens only for access, clock and binding changes.
    pub fn subscribe_kinds(&self, kinds: std::collections::BTreeSet<Arc<str>>) -> Result<Subscription> {
        self.subscribe_to(Some(kinds))
    }

    fn subscribe_to(&self, kinds: Option<std::collections::BTreeSet<Arc<str>>>) -> Result<Subscription> {
        let (reader, writer) = std::os::unix::net::UnixStream::pair()?;
        writer.set_nonblocking(true)?;
        let signal = Arc::new(Signal { writer, pending: Default::default(), kinds });
        let mut sinks = self.0.wake.lock().unwrap();
        sinks.retain(|s| s.strong_count() > 0);
        sinks.push(Arc::downgrade(&signal));
        Ok(Subscription { reader, signal })
    }

    pub(crate) fn notify(&self) {
        self.notify_kinds(None)
    }

    fn notify_kinds(&self, changed: Option<&std::collections::BTreeSet<Arc<str>>>) {
        use std::io::Write;
        self.0.wake.lock().unwrap().retain(|s| {
            let Some(signal) = s.upgrade() else { return false };
            if let (Some(kinds), Some(changed)) = (&signal.kinds, changed)
                && changed.is_disjoint(kinds)
            {
                return true;
            }
            if !signal.pending.swap(true, std::sync::atomic::Ordering::AcqRel) {
                let _ = (&signal.writer).write_all(&[1]);
            }
            true
        });
    }

    /// An occurrence shares its series revision. An older record whose
    /// literal ID ends in a date retains its own revision through deletion.
    pub fn revision(&self, kind: &str, id: &str) -> Result<i64> {
        self.read_records(Some(id), false, |c| {
            let base = if kind.starts_with("keep ") { id } else { target(c, self.space(), kind, id)?.0 };
            revision(c, self.space(), kind, base)
        })
    }

    /// Returns a monotonic generation counter incremented whenever `kind` changes.
    pub fn count_of(&self, kind: &str) -> u64 {
        self.0.counts.lock().expect("the counts").get(kind).copied().unwrap_or(1)
    }

    /// Returns the full version history of `(kind, id)`, oldest first.
    pub fn versions(&self, kind: &str, id: &str) -> Result<Vec<Version>> {
        self.read(|c| versions_of(c, kind, id))
    }

    pub fn how_many(&self, kind: &str) -> Result<usize> {
        self.read(|c| {
            let mut q = c.prepare_cached("select count(*) from things where kind = ?1 and next is null and body is not null")?;
            Ok(q.query_row([kind], |r| r.get::<_, i64>(0))? as usize)
        })
    }

    // ---- copies ----

    /// Creates a lightweight snapshot copy pinned at the current `seq`. Open it with
    /// [`Store::open_copy`] in this or another process.
    pub fn copy(&self, what: &str, at: i64) -> Result<Space> {
        self.step(|t| {
            let base = crate::batch::cursor(t)?;
            t.execute("insert into copies(base, at, what) values(?1, ?2, ?3)", params![base, at, what])?;
            Ok(Space { copy: t.last_insert_rowid(), base })
        })
    }

    pub fn oldest_cursor(&self) -> Result<i64> {
        self.read(|c| Ok(c.query_row("select floor from retention", [], |r| r.get(0))?))
    }

    /// Unregisters a snapshot copy so [`Store::thin`] can reclaim versions pinned only by it.
    pub fn drop_copy(&self, space: Space) -> Result<()> {
        self.step(|t| {
            t.execute("delete from copies where id = ?1", [space.copy])?;
            Ok(())
        })
    }

    /// Returns `(kind, id)` pairs modified in this copy's `mine` table.
    pub fn differs(&self) -> Result<Vec<(String, String)>> {
        if self.space().is_live() {
            return Ok(Vec::new());
        }
        self.read(|c| {
            let mut q = c.prepare_cached("select kind, id from mine where next is null order by seq")?;
            let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Deletes superseded versions older than `before`, keeping any still visible to an active
    /// copy.
    pub fn thin(&self, before: i64) -> Result<usize> {
        self.step(|t| {
            if let Some(last) = t.query_row("select max(next) from things where next is not null and at<?", [before], |r| r.get::<_, Option<i64>>(0))? {
                t.execute("update retention set floor=max(floor,?)", [last])?;
            }
            // Keep rows that were current at any active copy's `base` snapshot.
            let n = t.execute(
                "delete from things where next is not null and at < ?1
                   and (select n.at from things n where n.seq = things.next) < ?1
                   and not exists(select 1 from things n where n.seq=things.next and n.body is null and n.next is null)
                   and not exists(select 1 from attribution a where a.seq=things.seq or a.seq=things.next)
                   and not exists(select 1 from copies c where things.seq <= c.base and things.next > c.base)",
                [before],
            )?;
            Ok(n)
        })
    }
}

pub(crate) fn edit_in(t: &Connection, space: Space, edits: &[Edit], who: &Who, zone: &TimeZone) -> Result<()> {
    let mut rules: HashMap<Arc<str>, Vec<otalk_lang::rules::Rule>> = HashMap::new();
    for e in edits {
        let (id, day) = target(t, space, e.kind(), e.id())?;
        let old = one(t, space, e.kind(), id)?.flatten();
        anyhow::ensure!(!matches!(e, Edit::Add { .. }) || old.is_none(), "A record already has this ID.");
        if matches!(e, Edit::Delete { .. }) && old.is_none() {
            continue;
        }
        let new = e.apply_on(old.as_ref(), zone, day)?;
        // Skip no-op edits that leave the record unchanged.
        if matches!((&old, &new), (Some(a), Some(b)) if same_record(a, b)) {
            continue;
        }
        if let Some(new) = &new {
            if !rules.contains_key(e.kind()) {
                rules.insert(e.kind().clone(), crate::rules::rules_of(t, e.kind())?);
            }
            let both = (old.as_ref(), new);
            if let Some(broken) = crate::rules::check(t, space, (e.kind(), id, day), &rules[e.kind()], both, zone, &[])? {
                return Err(broken.into());
            }
        }
        let overrides = match (day, e) {
            (Some(_), Edit::Change { fields, .. }) => Some(fields),
            _ => None,
        };
        crate::schema::validate_edit(t, space, e.kind(), id, new.as_ref(), overrides)?;
        put(t, space, e.kind(), id, new.as_ref(), who)?;
    }
    Ok(())
}

pub(crate) fn versions_of(c: &Connection, kind: &str, id: &str) -> Result<Vec<Version>> {
    let mut q = c.prepare_cached("select seq, body, at, app, why, action from things where kind = ?1 and id = ?2 order by seq")?;
    let mut out = Vec::new();
    let mut rows = q.query(params![kind, id])?;
    while let Some(r) = rows.next()? {
        let body: Option<String> = r.get(1)?;
        out.push(Version { seq: r.get(0)?, body: body.map(|b| serde_json::from_str(&b)).transpose()?, at: r.get(2)?, app: r.get(3)?, why: r.get(4)?, action: r.get(5)? });
    }
    Ok(out)
}

pub(crate) fn shared_revision_in(c: &Connection) -> Result<i64> {
    Ok(c.query_row("select counter from shared_revision where id=1", [], |r| r.get(0))?)
}

pub(crate) fn revision(c: &Connection, space: Space, kind: &str, id: &str) -> Result<i64> {
    use rusqlite::OptionalExtension;
    if !space.is_live()
        && let Some(revision) = c.query_row("select -seq from mine where kind=? and id=? and next is null", params![kind, id], |r| r.get(0)).optional()?
    {
        return Ok(revision);
    }
    Ok(c.query_row("select coalesce(max(seq),0) from things where kind=? and id=? and seq<=?", params![kind, id, space.base], |r| r.get(0))?)
}

impl Store {
    pub(crate) fn new_id(&self) -> Arc<str> {
        if self.is_live() { new_id().into() } else { format!("new{}", self.0.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)).into() }
    }
}

/// Creates an `Edit::Add` with a freshly generated unique ID.
pub fn adding(kind: &str, body: J) -> Edit {
    Edit::Add { kind: kind.into(), id: new_id().into(), body }
}

pub(crate) struct Signal {
    kinds: Option<std::collections::BTreeSet<Arc<str>>>,
    writer: std::os::unix::net::UnixStream,
    pending: std::sync::atomic::AtomicBool,
}

pub struct Subscription {
    reader: std::os::unix::net::UnixStream,
    signal: Arc<Signal>,
}

impl Subscription {
    pub fn wait(&mut self) -> std::io::Result<()> {
        use std::io::Read;
        self.reader.read_exact(&mut [0])?;
        self.signal.pending.store(false, std::sync::atomic::Ordering::Release);
        Ok(())
    }
}

impl std::os::fd::AsFd for Subscription {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.reader.as_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde_json::json;
    use std::collections::BTreeMap;

    fn store() -> (tempfile::TempDir, Store) {
        let d = tempfile::tempdir_in("/var/tmp").expect("a folder");
        let s = Store::open(d.path()).expect("a store");
        s.set_zone(TimeZone::get("Europe/Oslo").expect("a zone"));
        (d, s)
    }
    fn who(app: &str) -> Who {
        Who { app: app.into(), why: "To test".into(), action: 1, at: 1000 }
    }
    fn change(kind: &str, id: &str, fields: J) -> Edit {
        let J::Object(fields) = fields else { panic!("fields") };
        Edit::Change { kind: kind.into(), id: id.into(), fields }
    }
    fn all(s: &Store, kind: &str) -> BTreeMap<String, J> {
        let found = s.find(&Find { kind: kind.into(), ..Find::default() }).expect("found");
        found.into_iter().map(|r| (r.id.to_string(), (*r.body).clone())).collect()
    }

    #[test]
    fn saving_keeps_every_version() {
        let (_d, s) = store();
        let add = adding("Event", json!({ "title": "Dentist", "start": 5, "end": 9 }));
        let id = add.id().clone();
        s.edit(&[add], &who("you")).expect("added");
        s.edit(&[change("Event", &id, json!({ "title": "Tooth" }))], &who("app 1")).expect("changed");
        s.edit(&[change("Event", &id, json!({ "title": "Tooth" }))], &who("app 2")).expect("changed");
        let v = s.versions("Event", &id).expect("versions");
        assert_eq!(v.len(), 2, "saving it as it was adds nothing");
        assert_eq!(v[0].body.as_ref().expect("a body")["title"], "Dentist");
        assert_eq!(v[1].app, "app 1");
        s.edit(&[Edit::Delete { kind: "Event".into(), id: id.clone() }], &who("you")).expect("deleted");
        assert_eq!(s.get("Event", &id).expect("asked"), None);
        assert_eq!(s.versions("Event", &id).expect("versions").len(), 3);
    }

    #[test]
    fn a_step_happens_whole_or_not_at_all() {
        let (_d, s) = store();
        let edits = [adding("Task", json!({ "text": "a" })), change("Task", "nobody", json!({ "done": true }))];
        assert!(s.edit(&edits, &who("you")).is_err());
        assert!(all(&s, "Task").is_empty());
    }

    #[test]
    fn a_moved_day_of_something_that_repeats_leaves_the_rest() {
        let (_d, s) = store();
        let zone = s.zone();
        let at = |d: &str, h| repeat::moment(d.parse().expect("a day"), jiff::civil::Time::constant(h, 0, 0, 0), &zone);
        let body = json!({ "title": "Yoga", "start": at("2026-12-01", 18), "end": at("2026-12-01", 19), "repeat": { "every": "week" } });
        let e = Edit::Add { kind: "Event".into(), id: "yoga".into(), body: body.clone() };
        s.edit(&[e], &who("you")).expect("added");
        let new = json!({ "title": "Yoga with Ann", "start": at("2026-12-09", 12), "end": at("2026-12-09", 13) });
        s.edit(&[change("Event", "yoga@2026-12-08", new)], &who("you")).expect("changed");
        let one = s.get("Event", "yoga@2026-12-08").expect("asked").expect("there");
        assert_eq!((&one["title"], &one["start"]), (&json!("Yoga with Ann"), &json!(at("2026-12-09", 12))));
        let next = s.get("Event", "yoga@2026-12-15").expect("asked").expect("there");
        assert_eq!((&next["title"], &next["start"]), (&json!("Yoga"), &json!(at("2026-12-15", 18))));
        let whole = s.get("Event", "yoga").expect("asked").expect("there");
        assert_eq!((&whole["repeat"], &whole["start"]), (&body["repeat"], &body["start"]));
        s.edit(&[Edit::Delete { kind: "Event".into(), id: "yoga@2026-12-15".into() }], &who("you")).expect("left out");
        assert_eq!(s.get("Event", "yoga@2026-12-15").expect("asked"), None);
        assert!(s.get("Event", "yoga@2026-12-22").expect("asked").is_some());
    }

    #[test]
    fn an_invalid_occurrence_field_rejects_the_whole_edit() -> Result<()> {
        let (_dir, db) = store();
        let start = repeat::moment("2026-12-01".parse()?, jiff::civil::Time::constant(18, 0, 0, 0), &db.zone());
        let body = json!({"title":"Planning","start":start,"end":start+3_600_000,"repeat":{"every":"week"}});
        db.edit(&[Edit::Add { kind: "Event".into(), id: "weekly".into(), body: body.clone() }], &who("you"))?;
        let expected = db.revision("Event", "weekly")?;
        for fields in
            [json!({"title":false}), json!({"people":["Ada", 5]}), json!({"title":"Partial","start":"10:00"}), json!({"title":"Partial","end":null}), json!({"start":false}), json!({"end":i64::MAX})]
        {
            for id in ["weekly", "weekly@2026-12-01"] {
                let edit = change("Event", id, fields.clone());
                let result = db.apply(&[crate::Proposed { expected, edit }], &who("you"), &crate::Request::new("person"));
                assert!(result.is_err(), "Accepted {fields} for {id}");
                assert_eq!(db.revision("Event", id)?, expected);
                assert_eq!(db.get("Event", "weekly")?.as_ref(), Some(&body));
            }
        }
        Ok(())
    }

    #[test]
    fn a_missing_occurrence_cannot_change_the_series_or_a_single_event() -> Result<()> {
        let (_dir, s) = store();
        let start = repeat::moment("2026-12-01".parse()?, jiff::civil::Time::constant(18, 0, 0, 0), &s.zone());
        for id in ["weekly", "single"] {
            let mut body = json!({"title":"Planning","start":start,"end":start+3_600_000});
            if id == "weekly" {
                body["repeat"] = json!({"every":"week"});
            }
            s.edit(&[Edit::Add { kind: "Event".into(), id: id.into(), body }], &who("you"))?;
            let occurrence = format!("{id}@2026-12-01");
            let delete = Edit::Delete { kind: "Event".into(), id: occurrence.as_str().into() };
            if id == "weekly" {
                s.edit(std::slice::from_ref(&delete), &who("you"))?;
            }
            let expected = s.revision("Event", id)?;
            let submit = |edit| s.apply(&[crate::Proposed { expected, edit }], &who("you"), &crate::Request::new("person"));
            assert!(s.get("Event", &occurrence)?.is_none());
            assert!(submit(change("Event", &occurrence, json!({"title":"Kickoff"}))).is_err());
            assert_eq!(submit(delete)?.first, 0);
            assert_eq!(s.revision("Event", id)?, expected);
            assert_eq!(s.get("Event", id)?.unwrap()["title"], "Planning");

            submit(change("Event", id, json!({"title":"Review"})))?;
            assert_eq!(s.get("Event", id)?.unwrap()["title"], "Review");
            if id == "weekly" {
                s.apply_inverse(&s.plan_inverse(expected)?, 1001)?;
                assert_eq!(s.get("Event", &occurrence)?.unwrap()["title"], "Review");
            }
        }
        Ok(())
    }

    #[test]
    fn old_versions_go_but_not_those_a_copy_shows() {
        let (_d, s) = store();
        let e = Edit::Add { kind: "Note".into(), id: "n".into(), body: json!({ "title": "1" }) };
        s.edit(&[e], &who("you")).expect("added");
        s.edit(&[change("Note", "n", json!({ "title": "2" }))], &who("you")).expect("changed");
        let space = s.copy("test", 1).expect("a copy");
        let copy = Store::open_copy(s.folder(), space).expect("it opens");
        s.edit(&[change("Note", "n", json!({ "title": "3" }))], &who("you")).expect("changed");
        assert_eq!(s.thin(5000).expect("thinned"), 1);
        assert_eq!(copy.get("Note", "n").expect("asked").expect("there")["title"], "2");
        drop(copy);
        s.drop_copy(space).expect("dropped");
        assert_eq!(s.thin(5000).expect("thinned"), 1);
        assert_eq!(s.get("Note", "n").expect("asked").expect("there")["title"], "3");
    }

    #[test]
    fn a_damaged_file_is_replaced_by_the_newest_good_backup() {
        let (d, s) = store();
        s.edit(&[adding("Note", json!({ "title": "kept" }))], &who("you")).expect("added");
        for day in 10..20 {
            s.back_up(&format!("2026-12-{day}")).expect("backed up");
        }
        drop(s);
        let backups = Store::backups(d.path());
        assert_eq!(backups.len(), 7);
        std::fs::write(&backups[6].1, b"nonsense").expect("damaged");
        std::fs::write(d.path().join("records.sqlite3"), vec![7u8; 50_000]).expect("damaged");
        let _ = std::fs::remove_file(d.path().join("records.sqlite3-wal"));
        let (s, day) = Store::open_or_mend(d.path()).expect("mended");
        assert_eq!(day.as_deref(), Some("2026-12-18"));
        assert_eq!(all(&s, "Note").len(), 1);
        assert!(d.path().join("damaged.db").exists());
    }
}
