//! Paging and field selection. A continuation belongs to one sequence so a
//! write between pages cannot silently skip or repeat a record.

use std::cmp::Ordering;
use std::sync::Arc;

use anyhow::{Result, ensure};
use otalk_lang::access::Access;
use otalk_lang::lens::How;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{Door, Find, May, Seen};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Query {
    pub find: Find,
    /// Empty selects all readable fields.
    pub fields: Vec<String>,
    pub sort: Option<String>,
    pub descending: bool,
    pub limit: u16,
    pub cursor: Option<Cursor>,
}

impl From<Find> for Query {
    fn from(find: Find) -> Self {
        Self { find, fields: vec![], sort: None, descending: false, limit: 100, cursor: None }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    pub sequence: i64,
    pub offset: u32,
    query: String,
}

impl Cursor {
    // Earlier clients preserve only sequence, offset and the opaque query
    // string. Keep the first page's time in that string for rolling ranges.
    fn as_of(&self) -> Option<i64> {
        self.query.split_once('/')?.0.parse().ok()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Page {
    pub sequence: i64,
    pub rows: Vec<Seen>,
    pub next: Option<Cursor>,
}

impl Door {
    pub fn page(&mut self, query: &Query, now: i64) -> Result<Page> {
        let page = self.unobserved_page(query, now)?;
        self.delivered(&query.find.kind, &page.rows);
        Ok(page)
    }

    fn page_sequence(&self) -> Result<i64> {
        if self.store.is_live() {
            return self.store.newest();
        }
        // A preview writes to its own in-memory table. Its row revisions are negative.
        self.store.read(|c| Ok(c.query_row("select -coalesce(max(seq), 0) from mine", [], |r| r.get(0))?))
    }

    pub fn unobserved_page(&mut self, query: &Query, now: i64) -> Result<Page> {
        self.refresh_binding()?;
        ensure!((1..=1024).contains(&query.limit) && query.fields.len() <= 128, "A page holds 1 to 1024 records and at most 128 selected fields.");
        let find = &query.find;
        let access = Access::Read(find.kind.clone());
        let generation = self.store.gate_count();
        ensure!(self.may_now(&access, now)? == May::Yes, "This app cannot read the requested records.");
        self.check_fields(&find.kind, query.fields.iter().chain(query.sort.iter()).map(String::as_str))?;
        let via = self.readable(&find.kind)?;
        let local = self.local_page(&via.kind);
        let expands = via.lenses.iter().any(|lens| lens.one_by_one);
        let uses_zone = expands || find.between.is_some() || via.lenses.iter().any(|lens| lens.fields.iter().any(|(_, how)| matches!(how, How::Day(_) | How::Minute(_))));
        let as_of = (expands && find.id.is_none()).then(|| query.cursor.as_ref().and_then(Cursor::as_of).unwrap_or(now));
        let zone = uses_zone.then(|| self.page_zone());
        let view = (self.ready.version.id, &self.scope, find, &query.fields, &query.sort, query.descending, &via.fields);
        let fingerprint = match (&zone, &local) {
            (Some(key), _) => {
                let stamp = crate::batch::digest(&(view, &local, key, as_of))?;
                match as_of {
                    Some(at) => format!("{at}/{stamp}"),
                    None => stamp,
                }
            }
            (None, Some(marker)) => crate::batch::digest(&(view, marker))?,
            (None, None) => crate::batch::digest(&view)?,
        };
        let offset = query.cursor.as_ref().map_or(0, |c| c.offset);
        let check = |sequence: i64| -> Result<()> {
            ensure!(query.cursor.as_ref().is_none_or(|c| c.sequence == sequence && c.query == fingerprint), "The result changed. Start again with the first page.");
            Ok(())
        };
        let simple = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        let fields = if query.fields.is_empty() { via.fields.iter().flat_map(|f| f.iter().map(ToString::to_string)).collect::<Vec<_>>() } else { query.fields.clone() };
        let direct = self.store.space().is_live()
            && local.is_none()
            && via.lenses.is_empty()
            && *find == (Find { kind: find.kind.clone(), ..Default::default() })
            && fields.iter().chain(query.sort.iter()).all(|f| simple(f))
            && fields.len() <= 128;
        let (sequence, mut rows) = if direct {
            let (sequence, rows) = self.store.read(|c| {
                let t = c.unchecked_transaction()?;
                let sequence = crate::batch::cursor(&t)?;
                check(sequence)?;
                let rows = direct_page(&t, &via.kind, &fields, query)?;
                t.commit()?;
                Ok((sequence, rows))
            })?;
            ensure!(generation == self.store.gate_count() && self.dispatch(&access, now)? == May::Yes, "This permission has changed.");
            (sequence, rows)
        } else {
            let sequence = self.page_sequence()?;
            check(sequence)?;
            let mut rows = self.unobserved_at(find, now, as_of.unwrap_or(now))?;
            ensure!(sequence == self.page_sequence()?, "The records changed during the query.");
            if let Some(field) = &query.sort {
                rows.sort_by(|a, b| {
                    let order = if field == "id" { a.id.cmp(&b.id) } else { cmp(&a.body[field], &b.body[field]) };
                    (if query.descending { order.reverse() } else { order }).then_with(|| a.id.cmp(&b.id))
                });
            } else if query.descending {
                rows.reverse()
            }
            let mut rows = rows.into_iter().skip(offset as usize).take(query.limit as usize + 1).collect::<Vec<_>>();
            if !query.fields.is_empty() {
                for r in &mut rows {
                    if let Some(map) = Arc::make_mut(&mut r.body).as_object_mut() {
                        map.retain(|name, _| query.fields.contains(name))
                    }
                }
            }
            (sequence, rows)
        };
        let next = if rows.len() > query.limit as usize {
            rows.pop();
            Some(Cursor { sequence, offset: offset.saturating_add(u32::from(query.limit)), query: fingerprint })
        } else {
            None
        };
        Ok(Page { sequence, rows, next })
    }
}

/// Column names have passed the identifier and grant checks in Door::page.
fn direct_page(c: &Connection, kind: &str, fields: &[String], query: &Query) -> Result<Vec<Seen>> {
    let mut sql = "select seq,id".to_string();
    for field in fields {
        sql.push_str(&format!(",body -> '$.{field}'"));
    }
    let key = match query.sort.as_deref() {
        Some("id") => "id".into(),
        Some(f) => format!("json_extract(body,'$.{f}')"),
        None => "born".into(),
    };
    let order = if query.descending { "desc" } else { "asc" };
    sql.push_str(&format!(" from things where kind=? and next is null and body is not null order by {key} {order},id limit ? offset ?"));
    let mut q = c.prepare_cached(&sql)?;
    let mut rows = q.query(params![kind, u32::from(query.limit) + 1, query.cursor.as_ref().map_or(0, |c| c.offset)])?;
    let mut out = vec![];
    while let Some(r) = rows.next()? {
        let mut body = Map::new();
        for (i, f) in fields.iter().enumerate() {
            if let Some(s) = r.get::<_, Option<String>>(i + 2)? {
                body.insert(f.clone(), serde_json::from_str(&s)?);
            }
        }
        out.push(Seen { revision: r.get(0)?, id: r.get::<_, String>(1)?.into(), body: Arc::new(Value::Object(body)), waiting: false });
    }
    Ok(out)
}

fn cmp(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Less,
        (_, Value::Null) => Ordering::Greater,
        (Value::Number(x), Value::Number(y)) => crate::data::number_order(x, y),
        (Value::String(x), Value::String(y)) => x.cmp(y),
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        _ => a.to_string().cmp(&b.to_string()),
    }
}

/// A page in the owner's inspector. The caller supplies the desktop's
/// search predicate. An empty search can seek directly to the requested page.
pub struct Browse<'a> {
    pub kind: &'a str,
    pub field: &'a str,
    pub deleted: bool,
    pub sort: Option<(usize, bool)>,
    pub offset: usize,
    pub limit: usize,
    pub sequence: Option<i64>,
}

pub struct Summary {
    pub id: String,
    pub revision: i64,
    pub value: Value,
}

pub struct Summaries {
    pub sequence: i64,
    pub total: usize,
    pub rows: Vec<Summary>,
}

pub type Predicate<'a> = dyn Fn(&str, &Value) -> bool + 'a;

impl crate::Store {
    pub fn browse(&self, query: Browse<'_>, matches: Option<&Predicate<'_>>) -> Result<Summaries> {
        ensure!(self.is_live() && !query.kind.starts_with("keep "), "Select shared records in a live profile.");
        ensure!((1..=1024).contains(&query.limit) && !query.field.contains(['"', '\\']), "Invalid page or field.");
        self.read(|c| {
            let tx = c.unchecked_transaction()?;
            let sequence = crate::data::shared_revision_in(&tx)?;
            ensure!(query.sequence.is_none_or(|s| s == sequence), "Records changed. Refresh the list.");
            let source = if query.deleted {
                "things n join things v on v.kind=n.kind and v.id=n.id and v.next=n.seq where n.kind=?1 and n.next is null and n.body is null and v.body is not null"
            } else {
                "things n where n.kind=?1 and n.next is null and n.body is not null"
            };
            let body = if query.deleted { "v.body" } else { "n.body" };
            let path = format!("$.\"{}\"", query.field);
            let (key, ascending) = match query.sort {
                Some((0, asc)) => ("n.id".into(), asc),
                Some((1, asc)) => (format!("json_extract({body},?2)"), asc),
                Some((_, asc)) => ("n.seq".into(), asc),
                None if query.deleted => ("n.seq".into(), false),
                None => ("n.born".into(), true),
            };
            let order = if ascending { "asc" } else { "desc" };
            let sql = format!("select n.id,n.seq,{body} -> ?2 from {source} order by {key} {order},n.id limit ?3 offset ?4");
            let mut total = 0;
            let (limit, offset) = if matches.is_none() {
                total = usize::try_from(tx.query_row(&format!("select count(*) from {source}"), [query.kind], |r| r.get::<_, i64>(0))?)?;
                (i64::try_from(query.limit)?, i64::try_from(query.offset)?)
            } else {
                (-1, 0)
            };
            let mut rows = vec![];
            {
                let mut statement = tx.prepare_cached(&sql)?;
                let mut result = statement.query(params![query.kind, path, limit, offset])?;
                while let Some(row) = result.next()? {
                    let id: String = row.get(0)?;
                    let raw: Option<String> = row.get(2)?;
                    let value = raw.as_deref().map(serde_json::from_str).transpose()?.unwrap_or(Value::Null);
                    if let Some(matches) = matches {
                        if !matches(&id, &value) {
                            continue;
                        }
                        total += 1;
                        if total <= query.offset || rows.len() == query.limit {
                            continue;
                        }
                    }
                    rows.push(Summary { id, revision: row.get(1)?, value });
                }
            }
            tx.commit()?;
            Ok(Summaries { sequence, total, rows })
        })
    }
}
