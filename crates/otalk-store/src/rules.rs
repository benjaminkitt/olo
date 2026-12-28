//! Validation rules (`must`) for stored records. Every write passes through here, whether from an
//! app, a lens, an agent, or direct user edits.
//!
//! Records that already violated a rule before the rule was added can still be edited as long as
//! the edit does not break any additional rule.

use std::sync::Arc;

use anyhow::Result;
use jiff::tz::TimeZone;
use otalk_lang::ast::BinOp;
use otalk_lang::lens::Const;
use otalk_lang::rules::{Must, Of, Path, Rule};
use otalk_lang::types::Record;
use rusqlite::{Connection, params};
use serde_json::Value as J;

use crate::data::{Find, Is, Space, same, select};
use crate::db::Store;
use crate::repeat;

/// Validation error explaining which rule prevented a write.
#[derive(Clone, Debug, PartialEq)]
pub struct Broken(pub Arc<str>);

impl std::fmt::Display for Broken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = self.0.trim_end();
        write!(f, "{s}{}", if s.ends_with(['.', '!', '?']) { "" } else { "." })
    }
}
impl std::error::Error for Broken {}

/// A value that can be compared.
enum Held<'a> {
    None,
    Num(f64),
    Text(&'a str),
    Bool(bool),
    Other(&'a J),
}

fn at<'a>(p: &Path, body: &'a J) -> &'a J {
    p.iter().fold(body, |b, f| b.get(&**f).unwrap_or(&J::Null))
}

fn plain(v: &J) -> Held<'_> {
    match v {
        J::Null => Held::None,
        J::Bool(b) => Held::Bool(*b),
        J::Number(n) => Held::Num(n.as_f64().unwrap_or(0.0)),
        J::String(s) => Held::Text(s),
        // Extract the tag name (`case`) for enum variants that carry fields.
        v => v.get("case").and_then(J::as_str).map_or(Held::Other(v), Held::Text),
    }
}

fn value<'a>(of: &'a Of, body: &'a J) -> Held<'a> {
    let both = |a: &'a Of, b: &'a Of, f: fn(f64, f64) -> f64| match (value(a, body), value(b, body)) {
        (Held::Num(a), Held::Num(b)) => Held::Num(f(a, b)),
        _ => Held::None,
    };
    match of {
        Of::Field(p) => plain(at(p, body)),
        Of::Trimmed(p) => match plain(at(p, body)) {
            Held::Text(t) => Held::Text(t.trim()),
            v => v,
        },
        Of::Count(o) => match (&**o, value(o, body)) {
            (_, Held::Text(t)) => Held::Num(t.chars().count() as f64),
            (_, Held::Other(J::Array(l))) => Held::Num(l.len() as f64),
            (_, Held::Other(J::Object(m))) => Held::Num(m.len() as f64),
            // Treat an absent top-level list field as having length 0.
            (Of::Field(p), Held::None) if p.len() == 1 => Held::Num(0.0),
            _ => Held::None,
        },
        Of::Fixed(c) => match c {
            Const::None => Held::None,
            Const::Bool(b) => Held::Bool(*b),
            Const::Int(v) => Held::Num(*v as f64),
            Const::Num(v) => Held::Num(*v),
            Const::Text(t) | Const::Case(t) => Held::Text(t),
        },
        Of::Sum(a, b) => both(a, b, |a, b| a + b),
        Of::Less(a, b) => both(a, b, |a, b| a - b),
    }
}

/// Evaluates a `Must` predicate on `body`, returning `None` if required fields are missing or
/// incomparable.
fn is_so(m: &Must, body: &J) -> Option<bool> {
    match m {
        Must::Yes(p) => at(p, body).as_bool(),
        Must::Unique(_) => None,
        Must::Not(m) => is_so(m, body).map(|b| !b),
        Must::All(l) => {
            let all: Vec<Option<bool>> = l.iter().map(|m| is_so(m, body)).collect();
            if all.contains(&Some(false)) { Some(false) } else { all.into_iter().collect::<Option<Vec<_>>>().map(|_| true) }
        }
        Must::Any(l) => {
            let all: Vec<Option<bool>> = l.iter().map(|m| is_so(m, body)).collect();
            if all.contains(&Some(true)) { Some(true) } else { all.into_iter().collect::<Option<Vec<_>>>().map(|_| false) }
        }
        Must::Compare(op, a, b) => {
            let none = |o: &Of| matches!(o, Of::Fixed(Const::None));
            let (x, y) = (value(a, body), value(b, body));
            let order = match (&x, &y) {
                (Held::None, Held::None) if none(a) || none(b) => Some(std::cmp::Ordering::Equal),
                (Held::None, _) | (_, Held::None) if none(a) || none(b) => return Some(*op == BinOp::Ne),
                (Held::Num(a), Held::Num(b)) => a.partial_cmp(b),
                // ISO dates (`YYYY-MM-DD`) compare lexicographically as strings.
                (Held::Text(a), Held::Text(b)) => Some(a.cmp(b)),
                (Held::Bool(a), Held::Bool(b)) => Some(a.cmp(b)),
                (Held::Other(a), Held::Other(b)) => {
                    return matches!(op, BinOp::Eq | BinOp::Ne).then(|| same(a, b) == (*op == BinOp::Eq));
                }
                _ => None,
            }?;
            Some(match op {
                BinOp::Eq => order.is_eq(),
                BinOp::Ne => order.is_ne(),
                BinOp::Lt => order.is_lt(),
                BinOp::Le => order.is_le(),
                BinOp::Gt => order.is_gt(),
                BinOp::Ge => order.is_ge(),
                _ => return None,
            })
        }
    }
}

/// Yields single-record rules violated by `body` (excluding cross-record uniqueness rules).
pub fn broken_by<'a>(rules: &'a [Rule], body: &'a J) -> impl Iterator<Item = &'a Rule> {
    rules.iter().filter(move |r| is_so(&r.must, body) == Some(false))
}

/// Returns true if `a` and `b` share the same non-empty values across all `fields` (case- and
/// whitespace-insensitive for strings).
fn has_same(fields: &Path, a: &J, b: &J) -> bool {
    let key = |j: &J| match j {
        // Normalize strings by trimming and lowercasing for uniqueness checks.
        J::String(s) => J::String(s.trim().to_lowercase()),
        j => j.clone(),
    };
    let given = |j: &J| !j.is_null() && *j != J::String(String::new());
    fields.iter().all(|f| {
        let (x, y) = (key(&a[&**f]), key(&b[&**f]));
        given(&x) && given(&y) && same(&x, &y)
    })
}

/// Returns all active rules for `kind`, combining built-in otalk rules with rules from installed
/// apps.
pub(crate) fn rules_of(c: &Connection, kind: &str) -> Result<Vec<Rule>> {
    let own = &otalk_lang::library::library().types;
    let record = own.record(kind).map(|r| &own.records[r as usize]).filter(|r| r.shared);
    let mut out = record.map(|r| r.rules.clone()).unwrap_or_default();
    let mut q =
        c.prepare_cached("select r.rule from rules r join apps a on a.id = r.app where r.kind = ?1 and (a.removed is null or r.app=(select app from fields where kind=?1)) order by r.rowid")?;
    for text in q.query_map([kind], |r| r.get::<_, String>(0))? {
        let Some(r) = otalk_lang::rules::read(&text?) else { continue };
        if !out.iter().any(|o| o.must == r.must) {
            out.push(r);
        }
    }
    Ok(out)
}

/// Replaces stored rules contributed by `app` for `kind` with those in `record`.
pub(crate) fn keep(t: &Connection, app: i64, kind: &str, record: &Record) -> Result<()> {
    t.execute("delete from rules where app = ?1 and kind = ?2", params![app, kind])?;
    let own = &otalk_lang::library::library().types;
    let known = own.record(&record.name).map_or(&[][..], |r| &own.records[r as usize].rules);
    for r in record.rules.iter().filter(|r| !known.contains(r)) {
        t.execute("insert into rules(kind, app, rule) values(?1, ?2, ?3)", params![kind, app, &*r.code])?;
    }
    Ok(())
}

/// Returns the first rule newly violated by `new` (compared to `old`), checking `@date` occurrences
/// and cross-record uniqueness against both stored records and staged `open` edits.
pub(crate) fn check(
    c: &Connection,
    space: Space,
    (kind, base, day): (&str, &str, Option<jiff::civil::Date>),
    rules: &[Rule],
    (old, new): (Option<&J>, &J),
    zone: &TimeZone,
    open: &[(Arc<str>, J)],
) -> Result<Option<Broken>> {
    let was = |r: &Rule| old.is_some_and(|o| broken_by(std::slice::from_ref(r), o).next().is_some());
    if let Some(r) = broken_by(rules, new).find(|r| !was(r)) {
        return Ok(Some(Broken(r.because.clone())));
    }
    // Also validate the materialized single occurrence when editing an `@date` ID.
    let once = day.and_then(|d| repeat::on_day(new, d, zone)).map(|o| repeat::as_once(new, &o));
    if let Some(b) = &once
        && let Some(r) = broken_by(rules, b).find(|r| !was(r))
    {
        return Ok(Some(Broken(r.because.clone())));
    }
    for r in rules {
        let Must::Unique(fields) = &r.must else { continue };
        if old.is_some_and(|o| has_same(fields, o, new)) || !has_same(fields, new, new) {
            continue;
        }
        let mut find = Find { kind: kind.into(), ..Find::default() };
        // Only push non-string uniqueness fields into SQL filters, since string matching is
        // case-insensitive.
        let exact = fields.iter().filter(|f| !new[&***f].is_string());
        find.filters = exact.map(|f| (f.clone(), Is::Same, new[&**f].clone())).collect();
        let stored = select(c, space, &find)?;
        let other = |i: &str| i != base && !open.iter().any(|(o, _)| **o == *i);
        let there = stored.iter().any(|x| other(&x.id) && has_same(fields, &x.body, new)) || open.iter().any(|(o, b)| **o != *base && has_same(fields, b, new));
        if there {
            return Ok(Some(Broken(r.because.clone())));
        }
    }
    Ok(None)
}

/// Finds all existing records of `kind` that violate any rule in `rules`.
pub(crate) fn faults(c: &Connection, space: Space, kind: &str, rules: &[Rule]) -> Result<Vec<(crate::data::Row, Arc<str>)>> {
    if rules.is_empty() {
        return Ok(Vec::new());
    }
    let all = select(c, space, &Find { kind: kind.into(), ..Find::default() })?;
    let mut out = Vec::new();
    let mut seen: Vec<std::collections::HashSet<String>> = vec![Default::default(); rules.len()];
    for row in all {
        let mut broke = broken_by(rules, &row.body).next().map(|r| r.because.clone());
        for (r, seen) in rules.iter().zip(&mut seen) {
            let Must::Unique(fields) = &r.must else { continue };
            if !has_same(fields, &row.body, &row.body) {
                continue;
            }
            let key: Vec<String> = fields
                .iter()
                .map(|f| {
                    let v = &row.body[&**f];
                    v.as_str().map_or_else(|| v.to_string(), |s| s.trim().to_lowercase())
                })
                .collect();
            if !seen.insert(serde_json::to_string(&key)?) {
                broke = broke.or(Some(r.because.clone()));
            }
        }
        out.extend(broke.map(|b| (row, b)));
    }
    Ok(out)
}

/// Checks that all existing records satisfy `new` rules, returning `Stop::Stricter` with examples
/// for an agent if any fail.
pub(crate) fn all_keep_to(c: &Connection, space: Space, p: &otalk_lang::Program, name: &str, kind: &Arc<str>, new: &[Rule]) -> Result<()> {
    let faults = faults(c, space, kind, new)?;
    if faults.is_empty() {
        return Ok(());
    }
    Err(crate::apps::Stop::Stricter { name: p.about.title.clone(), kind: kind.clone(), many: faults.len(), problems: format!("The new rule rejects {} existing records of `{name}`.", faults.len()) }
        .into())
}

impl Store {
    /// Returns all active rules for `kind` alongside the owning app ID (`None` for built-in otalk
    /// rules).
    pub fn rules(&self, kind: &str) -> Result<Vec<(Rule, Option<i64>)>> {
        self.read(|c| {
            let of = |r: &Rule| -> Result<Option<i64>> {
                let mut q =
                    c.prepare_cached("select r.app, r.rule from rules r join apps a on a.id = r.app where r.kind = ?1 and (a.removed is null or r.app=(select app from fields where kind=?1))")?;
                let all = q.query_map([kind], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
                let all = all.collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(all.into_iter().find(|(_, t)| otalk_lang::rules::read(t).is_some_and(|x| x.must == r.must)).map(|(a, _)| a))
            };
            rules_of(c, kind)?.into_iter().map(|r| Ok((r.clone(), of(&r)?))).collect()
        })
    }

    /// Returns existing records of `kind` that currently violate a rule (for example, data
    /// predating the rule).
    pub fn faults(&self, kind: &str) -> Result<Vec<(crate::data::Row, Arc<str>)>> {
        self.read(|c| faults(c, self.space(), kind, &rules_of(c, kind)?))
    }

    /// Dry-runs `edit` against active rules and returns the first violation, if any.
    pub fn would_break(&self, edit: &crate::data::Edit) -> Result<Option<Broken>> {
        self.read_records(Some(edit.id()), false, |c| {
            let (base, day) = crate::data::target(c, self.space(), edit.kind(), edit.id())?;
            let old = crate::data::one(c, self.space(), edit.kind(), base)?.flatten();
            let Some(new) = edit.apply_on(old.as_ref(), &self.zone(), day)? else { return Ok(None) };
            let rules = rules_of(c, edit.kind())?;
            check(c, self.space(), (edit.kind(), base, day), &rules, (old.as_ref(), &new), &self.zone(), &[])
        })
    }
}
