//! The service grants each app a view of its own kinds. A turn sees its
//! staged edits. Commit checks the visible revisions again under the writer lock.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::gate::Purpose;
use anyhow::Result;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use otalk_lang::access::Access;
use otalk_lang::check::Need;
use otalk_lang::rules::Rule;
use rusqlite::Connection;
use serde_json::{Map, Value as J, json};

use crate::apps::{Ready, Via, keeps};
use crate::data::{Edit, Find, Is, Row, Space, Touched, Who, one, put, same_field};
use crate::db::Store;
use crate::gate::{May, Scope};
use crate::lens::Glass;
use crate::repeat::{self, split_id};
use crate::rules::{Broken, broken_by, rules_of};

/// A record projected into the app's schema and field allowlist.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Seen {
    pub revision: i64,
    pub id: Arc<str>,
    /// True if this record reflects a held change waiting for user approval.
    pub waiting: bool,
    pub body: Arc<J>,
}

/// A data mutation expressed in the app's own kind and field names.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Do {
    Add { kind: Arc<str>, body: J },
    Change { kind: Arc<str>, id: Arc<str>, fields: Vec<(Arc<str>, J)> },
    Delete { kind: Arc<str>, id: Arc<str> },
}

/// Optional `(interpolated_reason, template_reason)` provided by the app for one access use.
pub type Said = Option<(Arc<str>, Arc<str>)>;

pub type Snapshot = (i64, Vec<(Arc<str>, Seen)>);

pub type Kept = (Arc<str>, J, Arc<str>);

fn gone(kind: &str) -> String {
    format!("The {kind} record is no longer available.")
}

struct Pending {
    edit: Edit,
    base: Arc<str>,
    day: Option<Date>,
    access: Access,
    scope: Scope,
    reason: Said,
    expected: i64,
    digest: Option<String>,
}

type Overlay = BTreeMap<Arc<str>, (i64, Option<J>, bool)>;

struct Saved {
    name: Arc<str>,
    revision: i64,
    changed: Option<J>,
}

/// The original record and fields remain relevant even if a later app
/// version renames an alias or removes the corresponding read declaration.
#[derive(Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
struct SavedRead {
    layer: String,
    source: Arc<str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    offer: Option<Arc<str>>,
    fields: std::collections::BTreeSet<String>,
    filter: Option<String>,
}

impl SavedRead {
    fn covered(&self, current: &[Self]) -> bool {
        current.iter().any(|read| {
            self.layer == read.layer
                && self.source == read.source
                && self.offer == read.offer
                && (read.filter.is_none() || self.filter == read.filter)
                // Every record read carries id and waiting, including
                // declarations that list only the stored fields.
                && self.fields.iter().all(|field| read.fields.contains(field) || otalk_lang::types::HIDDEN.contains(&field.as_str()))
        })
    }
}

// A page of staged or preview data belongs to one reader. Keep only
// the position of each kind's latest edit, never a copy of its values.
struct LocalPages {
    reader: Arc<str>,
    indexed: usize,
    changes: BTreeMap<Arc<str>, u64>,
}

pub struct Door {
    pub store: Store,
    pub ready: Arc<Ready>,
    space: Space,
    zone: TimeZone,
    open: Vec<Pending>,
    pages: Option<Box<LocalPages>>,
    count: u64,
    /// Rule violation that caused the last edit to fail, if any.
    pub broken: Option<Broken>,
    observed: BTreeMap<(Arc<str>, Arc<str>), i64>,
    // If a literal takes a generated name, the revision seen under its
    // old meaning still guards that name. Siblings share the series revision.
    occurrences: BTreeMap<(Arc<str>, Arc<str>), i64>,
    // A series with an @ in its ID and each of its occurrences share a
    // revision. Preserve the link until the app receives the selected page.
    sources: BTreeMap<i64, Arc<str>>,
    pub scope: Scope,
    pub waits: bool,
    request: Option<crate::Request>,
}

impl Door {
    pub fn new(store: &Store, ready: Arc<Ready>) -> Door {
        let (zone, space) = (store.zone(), store.space());
        Door {
            store: store.clone(),
            ready,
            space,
            zone,
            open: Vec::new(),
            pages: None,
            count: 0,
            broken: None,
            observed: BTreeMap::new(),
            occurrences: BTreeMap::new(),
            sources: BTreeMap::new(),
            scope: Scope::default(),
            waits: false,
            request: None,
        }
    }

    pub fn refresh_zone(&mut self) {
        self.zone = self.store.zone();
    }

    pub(crate) fn page_zone(&mut self) -> Arc<str> {
        let (zone, key) = self.store.page_zone();
        self.zone = zone;
        key
    }

    /// An open client can keep its app code while a provider migrates its
    /// records. Never reinterpret edits staged under a previous mapping.
    pub fn refresh_binding(&mut self) -> Result<()> {
        if !self.space.is_live() {
            return Ok(());
        }
        let epoch = self.store.schema_epoch(&self.ready)?.ok_or_else(|| anyhow::anyhow!("The installed app has changed. Reconnect."))?;
        if epoch != self.ready.mapped_at {
            let updated = self.store.resolve_version(self.ready.version.id, epoch)?;
            anyhow::ensure!(self.open.is_empty() || updated.vias == self.ready.vias, "The data mapping changed. Read the records again.");
            self.ready = updated;
        }
        Ok(())
    }

    fn need(&self, app_access: &Access) -> Option<&Need> {
        self.ready.program.needs.iter().find(|n| n.access == *app_access)
    }

    /// Returns a generation counter that changes whenever queries for `kind` might return different
    /// results.
    pub fn count_of(&self, kind: &str) -> u64 {
        let Some(via) = self.ready.vias.get(kind) else { return 0 };
        self.store.count_of(&via.kind) + self.count + if self.space.is_live() { self.store.gate_count() } else { 0 }
    }

    pub(crate) fn readable(&self, kind: &Arc<str>) -> Result<Via> {
        let mut via = self.ready.vias.get(kind).cloned().ok_or_else(|| anyhow::anyhow!("Unknown kind."))?;
        let mut names = self.ready.fields(kind);
        if let Some(only) = &via.fields {
            names.retain(|name| only.contains(name));
        }
        if let Some(fields) = self.store.read_fields(&self.ready, kind, &self.scope)? {
            names.retain(|name| self.ready.yours(kind, vec![name.clone()]).iter().all(|n| fields.contains(&**n)));
        }
        via.fields = Some(names.into());
        Ok(via)
    }

    // ---- reading ----

    pub fn count(&mut self, find: &Find, now: i64) -> Result<usize> {
        self.refresh_binding()?;
        let Some(via) = self.ready.vias.get(&find.kind) else { return Ok(0) };
        if self.open.is_empty() && self.space.is_live() && via.lenses.is_empty() && *find == (Find { kind: find.kind.clone(), ..Default::default() }) {
            let access = Access::Read(find.kind.clone());
            if self.may_now(&access, now)? != May::Yes {
                return Ok(0);
            }
            let count = self.store.how_many(&via.kind)?;
            return Ok(if self.dispatch(&access, now)? == May::Yes { count } else { 0 });
        }
        let count = self.unobserved(find, now)?.len();
        self.sources.clear();
        Ok(count)
    }
    pub fn things(&mut self, find: &Find, now: i64) -> Result<Vec<Seen>> {
        let rows = self.unobserved(find, now)?;
        self.delivered(&find.kind, &rows);
        Ok(rows)
    }

    /// A filter, count or page can inspect rows that never reach the app.
    /// Only the caller knows which revisions the app actually saw.
    pub fn unobserved(&mut self, find: &Find, now: i64) -> Result<Vec<Seen>> {
        self.unobserved_at(find, now, now)
    }

    // The first page sets the rolling end date. Each read still checks
    // the grant against the current time.
    pub(crate) fn unobserved_at(&mut self, find: &Find, now: i64, as_of: i64) -> Result<Vec<Seen>> {
        self.read_with(find, now, as_of, Self::rows)
    }

    fn read_with(&mut self, find: &Find, now: i64, as_of: i64, load: impl FnOnce(&Self, &Connection, &Via, &Find) -> Result<Vec<(Row, bool)>>) -> Result<Vec<Seen>> {
        self.refresh_binding()?;
        self.waits = false;
        let generation = self.store.gate_count();
        let access = Access::Read(find.kind.clone());
        let may = self.may_now(&access, now)?;
        self.waits = may == May::Ask;
        if may != May::Yes {
            return Ok(vec![]);
        }
        let via = self.readable(&find.kind)?;
        let Some(f) = self.translated(&via, find)? else { return Ok(vec![]) };
        let (rows, out) = self.store.read_records(f.id.as_deref(), f.between.is_some() || f.each, |c| {
            let rows = load(self, c, &via, &f)?;
            let out = self.show(&via, find, &f, &rows, as_of, Some(c))?;
            Ok((rows, out))
        })?;
        if generation != self.store.gate_count() || self.store.permission(&self.ready, &access, &self.scope, now, Purpose::Dispatch)? != May::Yes {
            return Ok(vec![]);
        }
        self.sources.clear();
        if f.between.is_some() || f.each || f.id.is_some() {
            self.sources.extend(rows.into_iter().filter_map(|(row, _)| (row.id.contains('@') && repeat::repeats(&row.body)).then_some((row.revision, row.id))));
        }
        Ok(out)
    }

    pub fn delivered(&mut self, alias: &str, rows: &[Seen]) {
        let Some(kind) = self.ready.vias.get(alias).map(|via| &via.kind) else { return };
        for row in rows {
            if let Some(base) = self.sources.get(&row.revision)
                && base != &row.id
            {
                let alias = (kind.clone(), row.id.clone());
                self.observed.remove(&alias);
                self.occurrences.insert(alias, row.revision);
                self.observed.insert((kind.clone(), base.clone()), row.revision);
            } else {
                let key = (kind.clone(), split_id(&row.id).0.into());
                self.occurrences.remove(&key);
                self.observed.insert(key, row.revision);
            }
        }
        self.sources.clear();
    }

    fn translated(&self, via: &Via, find: &Find) -> Result<Option<Find>> {
        anyhow::ensure!(!find.long && !find.each && find.filters.len() <= 128, "Unsupported query.");
        self.check_fields(&find.kind, find.filters.iter().map(|(f, ..)| &**f).chain(find.between.into_iter().flat_map(|_| ["start", "end"])))?;
        let mut f = find.clone();
        for l in &via.lenses {
            match (Glass { lens: l, zone: &self.zone }).ask(&f) {
                Some(next) => f = next,
                None => return Ok(None),
            }
        }
        f.kind = via.kind.clone();
        Ok(Some(f))
    }

    /// All filters, sort keys and projected fields must be readable.
    pub fn check_fields<'a>(&self, kind: &str, names: impl IntoIterator<Item = &'a str>) -> Result<()> {
        let via = self.readable(&kind.into())?;
        let allowed = self.ready.fields(kind);
        for f in names {
            anyhow::ensure!(f == "id" || (allowed.iter().any(|a| &**a == f) && via.fields.as_ref().is_none_or(|only| only.iter().any(|a| &**a == f))), "The app cannot read that field.");
        }
        Ok(())
    }

    pub fn dispatch(&self, access: &Access, now: i64) -> Result<May> {
        self.store.permission(&self.ready, access, &self.scope, now, Purpose::Dispatch)
    }

    pub fn may_now(&self, access: &Access, now: i64) -> Result<May> {
        self.store.permission(&self.ready, access, &self.scope, now, Purpose::Check)
    }

    /// A one-use grant belongs to the next explicit read. Passive watches
    /// require permission to deliver later updates, too.
    pub fn may_observe(&self, kind: &Arc<str>, now: i64) -> Result<bool> {
        Ok(self.may_observe_access(&Access::Read(kind.clone()), now)? == May::Yes)
    }

    pub fn may_observe_access(&self, access: &Access, now: i64) -> Result<May> {
        self.store.permission(&self.ready, access, &self.scope, now, Purpose::Observe)
    }

    /// Only the host that dispatched the original request can match its
    /// receipt. A spent approval never permits another dispatch.
    pub fn receipt(&self, access: &Access, now: i64) -> Result<May> {
        self.store.permission(&self.ready, access, &self.scope, now, Purpose::Receipt)
    }

    pub fn may_read_all_fields(&self, kind: &str, now: i64) -> Result<bool> {
        Ok(self.store.permission(&self.ready, &Access::Read(kind.into()), &self.scope, now, Purpose::Persist)? == May::Yes)
    }

    /// Bind the initial rows and sequence in one SQLite read transaction.
    pub fn snapshot(&self, queries: &[Find], now: i64) -> Result<Snapshot> {
        anyhow::ensure!(self.space.is_live() && self.open.is_empty(), "Only committed records can be watched.");
        let mut reads = vec![];
        for find in queries {
            if !self.may_observe(&find.kind, now)? {
                continue;
            }
            let via = self.readable(&find.kind)?;
            if let Some(f) = self.translated(&via, find)? {
                reads.push((via, find, f));
            }
        }
        let (seq, mut out) = self.store.read(|c| {
            let t = c.unchecked_transaction()?;
            let seq = crate::batch::cursor(&t)?;
            let mut out = vec![];
            for (via, find, f) in &reads {
                let rows = crate::data::select(&t, self.space, f)?.into_iter().map(|r| (r, false)).collect::<Vec<_>>();
                out.extend(self.show(via, find, f, &rows, now, Some(&t))?.into_iter().map(|row| (find.kind.clone(), row)));
            }
            t.commit()?;
            Ok((seq, out))
        })?;
        for (_, find, _) in reads {
            if !self.may_observe(&find.kind, now)? {
                out.retain(|(kind, _)| kind != &find.kind);
            }
        }
        Ok((seq, out))
    }

    /// Match both versions so a row that stops satisfying a predicate leaves the view.
    pub fn project_change(&self, find: &Find, change: &Touched, now: i64) -> Result<(Vec<Seen>, Vec<Seen>)> {
        let none = (vec![], vec![]);
        let Some(via) = self.ready.vias.get(&find.kind) else { return Ok(none) };
        if via.kind != change.kind || !self.may_observe(&find.kind, now)? {
            return Ok(none);
        }
        if let Some(id) = &find.id
            && self.store.target(&via.kind, id)?.0 != &*change.id
        {
            return Ok(none);
        }
        let via = self.readable(&find.kind)?;
        let Some(f) = self.translated(&via, find)? else { return Ok(none) };
        let side = |body: &Option<Arc<J>>| {
            let Some(body) = body else { return Ok(vec![]) };
            let row = Row { id: change.id.clone(), body: body.clone(), revision: change.seq, born: 0 };
            self.show(&via, find, &f, &[(row, false)], now, None)
        };
        Ok((side(&change.before)?, side(&change.after)?))
    }

    /// Apply the same projection to a change as to an initial query.
    pub fn noticed(&self, t: &Touched, now: i64) -> Result<Vec<(Arc<str>, Seen, bool)>> {
        let mut out = Vec::new();
        for (kind, _) in self.ready.vias.iter().filter(|(_, v)| v.kind == t.kind) {
            if !self.may_observe(kind, now)? {
                continue;
            }
            let via = self.readable(kind)?;
            let see = |b: &Option<Arc<J>>| b.as_ref().and_then(|b| self.through(kind, &via, b));
            // If a record stops matching the lens filter, report it to the app as deleted.
            let (body, gone) = match (see(&t.after), see(&t.before)) {
                (Some(b), _) => (b, false),
                (None, Some(b)) => (b, true),
                (None, None) => continue,
            };
            out.push((kind.clone(), Seen { revision: t.seq, id: t.id.clone(), waiting: false, body }, gone));
        }
        Ok(out)
    }

    /// Reads include this turn's staged changes.
    fn rows(&self, c: &Connection, via: &Via, f: &Find) -> Result<Vec<(Row, bool)>> {
        let mut rows: Vec<(Row, bool)> = crate::data::select(c, self.space, f)?.into_iter().map(|r| (r, false)).collect();
        let over = self.over(c, &via.kind)?;
        if over.is_empty() {
            return Ok(rows);
        }
        rows.retain(|(r, _)| !over.contains_key(&r.id));
        let id = f.id.as_deref().map(|i| crate::data::target(c, self.space, &via.kind, i)).transpose()?.map(|(base, _)| base);
        for (i, (born, body, waiting)) in over {
            if let Some(b) = body
                && id.is_none_or(|id| *id == *i)
            {
                rows.push((Row { revision: crate::data::revision(c, self.space, &via.kind, &i)?, id: i, body: Arc::new(b), born }, waiting));
            }
        }
        rows.sort_by_key(|(r, _)| r.born);
        Ok(rows)
    }

    fn over(&self, c: &Connection, kind: &str) -> Result<Overlay> {
        let mut out: BTreeMap<Arc<str>, (i64, Option<J>, bool)> = BTreeMap::new();
        for pending in &self.open {
            let e = &pending.edit;
            if **e.kind() != *kind {
                continue;
            }
            let id = pending.base.clone();
            if !out.contains_key(&id) {
                let now = crate::data::born(c, self.space, kind, &id)?;
                let (born, body) = now.unwrap_or((i64::MAX, None));
                out.insert(id.clone(), (born, body, false));
            }
            let entry = out.get_mut(&id).expect("just added");
            // If an overlaid edit targets a record that was already deleted, omit it.
            entry.1 = e.apply_on(entry.1.as_ref(), &self.zone, pending.day).unwrap_or(None);
        }
        Ok(out)
    }

    fn show(&self, via: &Via, asked: &Find, f: &Find, rows: &[(Row, bool)], now: i64, snapshot: Option<&Connection>) -> Result<Vec<Seen>> {
        let one_by_one = via.lenses.iter().any(|l| l.one_by_one);
        let touches = |b: &J, (from, to): (i64, i64)| match (b["start"].as_i64(), b["end"].as_i64()) {
            (Some(s), Some(e)) => s < to && (e > from || (s == e && s >= from)),
            _ => false,
        };
        let named = f.id.as_deref().and_then(crate::data::dated);
        // A named occurrence bypasses range expansion. A lens can also
        // postpone the range check until it computes the displayed times.
        let check_range = if named.is_some() || f.between.is_none() { asked.between } else { None };
        let mut out = Vec::new();
        for (r, waiting) in rows {
            let mut add = |id: Arc<str>, body: &Arc<J>| {
                let Some(body) = self.through(&asked.kind, via, body) else { return };
                if check_range.is_some_and(|b| !touches(&body, b)) {
                    return;
                }
                out.push(Seen { revision: r.revision, id, waiting: *waiting, body });
            };
            if let Some((base, day)) = named
                && base == &*r.id
            {
                if let Some(o) = repeat::on_day(&r.body, day, &self.zone) {
                    add(f.id.as_deref().unwrap_or(&r.id).into(), &Arc::new(occurrence(via, &r.body, &o)));
                }
            } else if repeat::repeats(&r.body) && f.id.is_none() && (f.between.is_some() || one_by_one) {
                let (from, to) = f.between.unwrap_or_else(|| stretch(f, &r.body, now));
                let times = repeat::times(&r.body, from, to, &self.zone);
                if times.is_empty() {
                    continue;
                }
                let reserved = if r.id.contains('@') {
                    let names = |c: &Connection| crate::data::reserved(c, self.space, &via.kind, &r.id);
                    if let Some(c) = snapshot { names(c)? } else { self.store.read(names)? }
                } else {
                    Default::default()
                };
                for o in times {
                    let id = format!("{}@{}", r.id, o.day);
                    if !reserved.contains(&id) {
                        add(id.into(), &Arc::new(occurrence(via, &r.body, &o)));
                    }
                }
            } else if f.between.is_none_or(|b| touches(&r.body, b)) {
                add(r.id.clone(), &r.body);
            }
        }
        out.retain(|s| asked.filters.iter().all(|(f, op, want)| if &**f == "id" { crate::data::passes(&json!(s.id), *op, want) } else { crate::data::passes(&s.body[&**f], *op, want) }));
        if f.between.is_some() {
            out.sort_by_key(|s| s.body["start"].as_i64());
        }
        Ok(out)
    }

    /// Projects a stored record through the lens chain and strips fields outside `via.fields`.
    fn through(&self, kind: &str, via: &Via, body: &Arc<J>) -> Option<Arc<J>> {
        let mut body = body.clone();
        for l in via.lenses.iter().rev() {
            body = Arc::new(Glass { lens: l, zone: &self.zone }.show(&body)?);
        }
        let declared;
        let only = if let Some(fields) = &via.fields {
            fields.as_ref()
        } else {
            declared = self.ready.fields(kind);
            &declared
        };
        {
            let kept = body.as_object()?.iter().filter(|(k, _)| only.iter().any(|o| **o == ***k));
            body = Arc::new(J::Object(kept.map(|(k, v)| (k.clone(), v.clone())).collect()));
        }
        Some(body)
    }

    // ---- changing ----

    fn added_id(&self, request: &crate::Request, index: usize) -> Result<Arc<str>> {
        Ok(crate::batch::digest(&(self.ready.app, &request.operation, index))?[..26].into())
    }

    /// Resolve a lost acknowledgement before testing the old revisions or
    /// reapplying the edits. Retrying a deletion works even after a restart.
    pub fn replay_batch<'a>(&self, request: &crate::Request, edits: impl Iterator<Item = (&'a Do, &'a Said, i64)>, now: i64) -> Result<Option<Vec<Arc<str>>>> {
        request.check()?;
        anyhow::ensure!(self.store.is_live() && self.store.active(&self.ready)?, "Reconnect to the active app.");
        let mut ids = vec![];
        let mut inputs = vec![];
        let mut checked = std::collections::BTreeSet::new();
        for (edit, reason, expected) in edits {
            let access = match edit {
                Do::Add { kind, .. } => Access::Add(kind.clone()),
                Do::Delete { kind, .. } => Access::Delete(kind.clone()),
                Do::Change { kind, .. } => Access::Change(kind.clone()),
            };
            if checked.insert(access.clone()) && self.store.permission(&self.ready, &access, &self.scope, now, Purpose::Receipt)? != May::Yes {
                return Ok(None);
            }
            let id = match edit {
                Do::Add { .. } => self.added_id(request, ids.len())?,
                Do::Change { id, .. } | Do::Delete { id, .. } => id.clone(),
            };
            inputs.push((Some(crate::batch::digest(edit)?), reason, &self.scope, expected));
            ids.push(id);
        }
        let values: &[Kept] = &[];
        let hash = crate::batch::digest(&(self.ready.app, self.ready.version.id, inputs, values, request))?;
        self.store.read(|c| Ok(crate::batch::replay(c, &request.operation, &hash)?.map(|_| ids)))
    }

    /// Reusing the operation ID after a lost reply cannot commit a second copy.
    pub fn begin_request(&mut self, request: crate::Request) -> Result<()> {
        request.check()?;
        self.begin();
        self.request = Some(request);
        Ok(())
    }

    pub(crate) fn local_page(&mut self, kind: &Arc<str>) -> Option<(Arc<str>, u64)> {
        if self.space.is_live() && self.open.is_empty() {
            return None;
        }
        let pages = self.pages.get_or_insert_with(|| Box::new(LocalPages { reader: crate::db::new_id().into(), indexed: 0, changes: BTreeMap::new() }));
        for pending in &self.open[pages.indexed..] {
            if !matches!(&pending.edit, Edit::Change { fields, .. } if fields.is_empty()) {
                pages.changes.insert(pending.edit.kind().clone(), self.count);
            }
        }
        pages.indexed = self.open.len();
        let change = pages.changes.get(kind).copied().unwrap_or(0);
        (!self.space.is_live() || change != 0).then(|| (pages.reader.clone(), change))
    }

    fn clear_page_edits(&mut self) {
        if let Some(pages) = self.pages.as_mut() {
            pages.indexed = 0;
            pages.changes.clear();
        }
    }

    pub fn begin(&mut self) {
        self.request = None;
        self.open.clear();
        self.clear_page_edits();
    }

    pub fn rollback(&mut self) {
        if !self.open.is_empty() {
            self.count += 1;
        }
        self.open.clear();
        self.clear_page_edits();
    }

    pub fn expect_revision(&mut self, kind: &str, id: &str, expected: i64) -> Result<()> {
        let via = self.ready.vias.get(kind).ok_or_else(|| anyhow::anyhow!("Unknown kind."))?;
        let key = (via.kind.clone(), split_id(id).0.into());
        self.occurrences.remove(&key);
        self.observed.insert(key, expected);
        Ok(())
    }

    fn edit_target(&mut self, kind: &Arc<str>, id: &Arc<str>) -> Result<(Arc<str>, Option<Date>, i64)> {
        let (base, day) = self.store.target(kind, id)?;
        let base: Arc<str> = if day.is_some() { base.into() } else { id.clone() };
        let key = (kind.clone(), base.clone());
        // An import or a permanent removal may have changed which record
        // owns this name since the app read it. Prefer that original revision.
        let alias = (kind.clone(), id.clone());
        let seen = self.observed.get(&alias).or_else(|| self.observed.get(&key)).or_else(|| if day.is_none() { self.occurrences.get(&alias) } else { None });
        let expected = if let Some(&revision) = seen {
            revision
        } else {
            let revision = self.store.read(|c| crate::data::revision(c, self.space, kind, &base))?;
            self.observed.insert(key, revision);
            revision
        };
        Ok((base, day, expected))
    }

    pub fn edit(&mut self, what: Do, said: Said) -> std::result::Result<Arc<str>, String> {
        self.refresh_binding().map_err(|e| e.to_string())?;
        let digest = self.request.as_ref().map(|_| crate::batch::digest(&what)).transpose().map_err(|e| e.to_string())?;
        let kind = match &what {
            Do::Add { kind, .. } | Do::Change { kind, .. } | Do::Delete { kind, .. } => kind.clone(),
        };
        let access = match &what {
            Do::Add { .. } => Access::Add(kind.clone()),
            Do::Change { .. } => Access::Change(kind.clone()),
            Do::Delete { .. } => Access::Delete(kind.clone()),
        };
        let Some(need) = self.need(&access) else { return Err("The app never declared this permission.".into()) };
        let only = need.fields.clone();
        let Some(via) = self.ready.vias.get(&kind).cloned() else { return Err("That kind doesn't exist.".into()) };
        let declared = self.ready.fields(&kind);
        let permitted = |name: &str| declared.iter().any(|f| &**f == name) && only.as_ref().is_none_or(|fields| fields.iter().any(|f| &**f == name));
        if match &what {
            Do::Add { body, .. } => body.as_object().is_none_or(|v| v.keys().any(|f| !permitted(f))),
            Do::Change { fields, .. } => fields.iter().any(|(f, _)| !permitted(f)),
            Do::Delete { .. } => false,
        } {
            return Err("The app cannot write that field.".into());
        }
        self.broken = None;
        // Validation rules declared by the app on its own kind.
        let types = &self.ready.program.types;
        let own = types.record(&kind).map_or(vec![], |r| types.records[r as usize].rules.clone());
        let (edit, base, day, expected) = match what {
            Do::Add { body, .. } => {
                let mut body = body;
                self.keeps_to(&own, None, &body)?;
                for l in &via.lenses {
                    let J::Object(m) = &body else { return Err("There is nothing to add.".into()) };
                    body = Glass { lens: l, zone: &self.zone }.save(None, m)?;
                }
                let id = match &self.request {
                    Some(request) => self.added_id(request, self.open.len()).map_err(|e| e.to_string())?,
                    None => self.store.new_id(),
                };
                (Edit::Add { kind: via.kind.clone(), id: id.clone(), body }, id, None, 0)
            }
            Do::Delete { id, .. } => {
                let (base, day, expected) = self.edit_target(&via.kind, &id).map_err(|e| e.to_string())?;
                let stored = self.stored(&via, &base, day).map_err(|e| e.to_string())?.ok_or_else(|| gone(&kind))?;
                self.through(&kind, &via, &Arc::new(stored)).ok_or_else(|| gone(&kind))?;
                (Edit::Delete { kind: via.kind.clone(), id }, base, day, expected)
            }
            Do::Change { id, fields, .. } => {
                let (base, day, expected) = self.edit_target(&via.kind, &id).map_err(|e| e.to_string())?;
                let stored = self.stored(&via, &base, day).map_err(|e| e.to_string())?.ok_or_else(|| gone(&kind))?;
                if let Some((f, _)) = fields.iter().find(|(f, _)| only.as_ref().is_some_and(|o| !o.contains(f))) {
                    return Err(format!("The app never declared that it changes `{f}`."));
                }
                let mut fields: Map<String, J> = fields.into_iter().map(|(f, v)| (f.to_string(), v)).collect();
                // Project the record step-by-step through the lens chain so updates can be saved
                // back in reverse.
                let mut stages = vec![stored];
                for l in via.lenses.iter().rev() {
                    let below = stages.last().expect("one at least");
                    stages.push(Glass { lens: l, zone: &self.zone }.show(below).ok_or_else(|| gone(&kind))?);
                }
                if !via.lenses.is_empty() {
                    let was = stages.last().expect("one at least").clone();
                    let mut new = was.clone();
                    fields.iter().for_each(|(f, v)| new[f.as_str()] = v.clone());
                    self.keeps_to(&own, Some(&was), &new)?;
                }
                for (l, below) in via.lenses.iter().zip(stages.iter().rev().skip(1)) {
                    let new = Glass { lens: l, zone: &self.zone }.save(Some(below), &fields)?;
                    fields = changed(below, &new);
                }
                let fields = fields.into_iter().filter(|(f, v)| !same_field(&stages[0], f, v)).collect();
                (Edit::Change { kind: via.kind.clone(), id, fields }, base, day, expected)
            }
        };
        // Validate the post-edit record against data rules (deletions skip rule checks).
        let id = edit.id().clone();
        if !matches!(edit, Edit::Delete { .. }) {
            let found = self.breaks(&via, &own, &base, day, &edit).map_err(|e| e.to_string())?;
            if let Some(b) = found {
                let says = b.to_string();
                self.broken = Some(b);
                return Err(says);
            }
        }
        self.count += 1;
        self.open.push(Pending { edit, base, day, access, expected, scope: self.scope.clone(), reason: said, digest });
        Ok(id)
    }

    /// Checks whether `new` violates any rule declared on the app's own kind that `was` did not
    /// already break.
    fn keeps_to(&mut self, own: &[Rule], was: Option<&J>, new: &J) -> std::result::Result<(), String> {
        let before = |r: &Rule| was.is_some_and(|w| broken_by(std::slice::from_ref(r), w).next().is_some());
        let Some(r) = broken_by(own, new).find(|r| !before(r)) else { return Ok(()) };
        let b = Broken(r.because.clone());
        let says = b.to_string();
        self.broken = Some(b);
        Err(says)
    }

    /// Checks whether `edit` breaks any rule on the stored kind, taking other staged edits in this
    /// batch into account.
    fn breaks(&self, via: &Via, own: &[Rule], base: &str, day: Option<Date>, edit: &Edit) -> Result<Option<Broken>> {
        self.store.read(|c| {
            let mut over = self.over(c, &via.kind)?;
            let mine = over.remove(base).map(|(_, b, _)| b);
            let mut rules = rules_of(c, &via.kind)?;
            // Include the app's own rules directly when testing an uncommitted version whose rules
            // are not in the DB yet.
            if via.lenses.is_empty() {
                rules.extend(own.iter().filter(|r| !rules.iter().any(|o| o.must == r.must)).cloned().collect::<Vec<_>>());
            }
            let old = match mine {
                Some(b) => b,
                None => one(c, self.space, &via.kind, base)?.flatten(),
            };
            let Some(new) = edit.apply_on(old.as_ref(), &self.zone, day)? else { return Ok(None) };
            let open: Vec<(Arc<str>, J)> = over.into_iter().filter_map(|(id, (_, b, _))| Some((id.to_string().into(), b?))).collect();
            crate::rules::check(c, self.space, (&via.kind, base, day), &rules, (old.as_ref(), &new), &self.zone, &open)
        })
    }

    /// Fetches the current stored body (including staged edits), expanding an `@date`
    /// occurrence ID if present.
    fn stored(&self, via: &Via, base: &str, day: Option<Date>) -> Result<Option<J>> {
        let body = self.store.read(|c| match self.over(c, &via.kind)?.remove(base) {
            Some((_, b, _)) => Ok(b),
            None => Ok(one(c, self.space, &via.kind, base)?.flatten()),
        })?;
        Ok(match (body, day) {
            (Some(b), Some(d)) => repeat::on_day(&b, d, &self.zone).map(|o| occurrence(via, &b, &o)),
            (b, _) => b,
        })
    }

    /// Seeds a record into a copy's store as test setup before running a check.
    pub fn give(&mut self, kind: &str, body: J, now: i64) -> std::result::Result<(), String> {
        self.give_id(kind, &self.store.new_id(), body, now)
    }

    pub fn give_id(&mut self, kind: &str, id: &str, body: J, now: i64) -> std::result::Result<(), String> {
        if self.space.is_live() {
            return Err("Only a check can do this.".into());
        }
        let Some(via) = self.ready.vias.get(kind).cloned() else { return Err("That kind doesn't exist.".into()) };
        let mut body = body;
        for l in &via.lenses {
            let J::Object(m) = &body else { return Err("There is nothing to add.".into()) };
            body = Glass { lens: l, zone: &self.zone }.save(None, m)?;
        }
        let who = Who { app: "you".into(), why: "It was there when the check began".into(), action: 0, at: now };
        let edit = Edit::Add { kind: via.kind.clone(), id: id.into(), body };
        self.count += 1;
        self.store.edit(&[edit], &who).map_err(|e| e.to_string())
    }

    pub fn has_changes(&self) -> bool {
        !self.open.is_empty()
    }

    pub fn commit(&mut self, action: i64, now: i64) -> Result<May> {
        self.commit_with_keep(action, now, &[])
    }

    pub fn commit_with_keep(&mut self, action: i64, now: i64, values: &[Kept]) -> Result<May> {
        self.commit_at(action, now, now, values)
    }

    pub fn commit_at(&mut self, action: i64, at: i64, now: i64, values: &[Kept]) -> Result<May> {
        let open = std::mem::take(&mut self.open);
        self.clear_page_edits();
        if open.is_empty() && values.is_empty() {
            return Ok(May::Yes);
        }
        self.count += 1;
        let explicit = self.request.is_some();
        let request = self.request.take().unwrap_or_else(|| crate::Request::new("person"));
        let hash = if self.space.is_live() && explicit {
            let inputs = open.iter().map(|p| (&p.digest, &p.reason, &p.scope, p.expected)).collect::<Vec<_>>();
            crate::batch::digest(&(self.ready.app, self.ready.version.id, inputs, values, &request))?
        } else {
            String::new()
        };
        let mut saved = vec![];
        let mut revisions = vec![];
        let result = self.store.step(|t| {
            if !self.store.active(&self.ready)? {
                return Ok(May::No);
            }
            if self.space.is_live() && explicit && crate::batch::replay(t, &request.operation, &hash)?.is_some() {
                for pending in &open {
                    let may = self.store.permission(&self.ready, &pending.access, &pending.scope, now, Purpose::Receipt)?;
                    if may != May::Yes {
                        return Ok(may);
                    }
                }
                return Ok(May::Yes);
            }
            let mut operations = std::collections::BTreeSet::new();
            for Pending { edit: e, base, day, access, scope, expected, .. } in &open {
                if operations.insert((access, scope)) {
                    let may = self.store.permission(&self.ready, access, scope, now, Purpose::Check)?;
                    if may != May::Yes {
                        return Ok(may);
                    }
                }
                let target = crate::data::target(t, self.space, e.kind(), e.id())?;
                let actual = crate::data::revision(t, self.space, e.kind(), target.0)?;
                if actual != *expected || target != (base.as_ref(), *day) {
                    // Report the alias and occurrence the app edited. The underlying record can include other fields.
                    let kind = match access {
                        Access::Add(kind) | Access::Change(kind) | Access::Delete(kind) => kind.to_string(),
                        _ => unreachable!("Only record edits are pending."),
                    };
                    let conflict = crate::Conflict { kind, id: e.id().to_string(), expected: *expected, actual, current: None, proposal: None };
                    return Err(anyhow::Error::new(conflict).context("The record changed. Read it again before saving."));
                }
            }
            let Some(changes) = self.prepare_kept(t, values)? else { return Ok(May::No) };
            saved = changes;
            for (access, scope) in operations {
                if self.store.permission(&self.ready, access, scope, now, Purpose::Dispatch)? != May::Yes {
                    return Ok(May::No);
                }
            }
            let mut who = Who { app: format!("app {}", self.ready.app), action, at, ..Default::default() };
            let mut prev = crate::batch::cursor(t)?;
            let first = prev;
            for Pending { edit: e, base, access: a, reason: said, scope, .. } in &open {
                who.why = said.as_ref().map(|(s, _)| s.to_string()).or_else(|| self.need(a).map(|n| n.because.to_string())).unwrap_or_default();
                crate::data::edit_in(t, self.space, std::slice::from_ref(e), &who, &self.zone)?;
                if self.space.is_live() {
                    let mut origin = request.clone();
                    origin.layer = scope.layer.clone();
                    if !scope.caller.is_empty() {
                        origin.actor = scope.caller.clone()
                    }
                    crate::batch::attribute(t, &origin, prev)?;
                    let next = crate::batch::cursor(t)?;
                    // A no-op leaves the previous observation in place. Each
                    // write gets its own revision even if more edits follow.
                    if next != prev {
                        revisions.push(((e.kind().clone(), base.clone()), next));
                    }
                    prev = next;
                } else if base.contains('@') {
                    revisions.push(((e.kind().clone(), base.clone()), crate::data::revision(t, self.space, e.kind(), base)?));
                }
            }
            self.store_kept(t, &mut saved, action, at)?;
            if self.space.is_live() {
                crate::batch::attribute(t, &request, prev)?;
                if explicit {
                    crate::batch::record(t, &request, &hash, first)?;
                }
            }
            Ok(May::Yes)
        })?;
        if result == May::Yes {
            self.remember(saved);
            self.observed.extend(revisions);
            for Pending { edit, base, expected, .. } in &open {
                if base.contains('@') && edit.id() != base {
                    // The app may have learned this ID from a watch and the
                    // edit result without ever reading it through this door.
                    let revision = *self.observed.entry((edit.kind().clone(), base.clone())).or_insert(*expected);
                    let alias = (edit.kind().clone(), edit.id().clone());
                    self.observed.remove(&alias);
                    self.occurrences.insert(alias, revision);
                } else if !self.space.is_live() && !base.contains('@') {
                    self.observed.remove(&(edit.kind().clone(), base.clone()));
                }
            }
            self.store.changed(open.iter().map(|p| p.edit.kind().clone()));
        }
        Ok(result)
    }

    // Validate every private slot before spending a grant on an accompanying
    // record edit. Equal contents already agree with the proposed write.
    fn prepare_kept(&self, t: &rusqlite::Connection, values: &[Kept]) -> Result<Option<Vec<Saved>>> {
        let kind = keeps(self.ready.app);
        let mut saved = Vec::with_capacity(values.len());
        let mut names = std::collections::BTreeSet::new();
        for (name, value, shape) in values {
            anyhow::ensure!(names.insert(name), "Save each private value once per action.");
            let Some(reads) = self.saved_reads(&self.ready, Some(name), true)? else { return Ok(None) };
            let revision = crate::data::revision(t, self.space, &kind, name)?;
            let prior = one(t, self.space, &kind, name)?.flatten();
            if let Some(prior) = &prior {
                anyhow::ensure!(self.covers_original(Some(name), prior.get("reads"), &reads)?, "Restore the original read access before replacing this saved value.");
            }
            let changed = prior.is_none_or(|prior| prior.get("value") != Some(value) || prior["shape"].as_str() != Some(shape));
            if changed {
                let seen = self.observed.get(&(kind.clone(), name.clone())).copied().unwrap_or(0);
                anyhow::ensure!(seen == revision, "This saved value changed in another window. Reopen it before saving.");
            }
            saved.push(Saved { name: name.clone(), revision, changed: changed.then(|| json!({"value":value,"shape":shape,"reads":reads})) });
        }
        Ok(Some(saved))
    }

    fn store_kept(&self, t: &rusqlite::Connection, saved: &mut [Saved], action: i64, now: i64) -> Result<()> {
        let kind = keeps(self.ready.app);
        let who = Who { app: format!("app {}", self.ready.app), action, at: now, ..Default::default() };
        for slot in saved {
            if let Some(body) = slot.changed.take() {
                let seq = put(t, self.space, &kind, &slot.name, Some(&body), &who)?;
                slot.revision = if self.space.is_live() { seq } else { -seq };
            }
            anyhow::ensure!(self.may_reuse(&slot.name)?, "Access changed while saving. Review access and try again.");
        }
        Ok(())
    }

    fn remember(&mut self, saved: Vec<Saved>) {
        for slot in saved {
            self.observed.insert((keeps(self.ready.app), slot.name), slot.revision);
        }
    }

    // A draft may contain a copy of any readable value. Preserve it when
    // access lapses and reopen it only after the original access returns.
    fn may_reuse(&self, name: &str) -> Result<bool> {
        Ok(self.saved_reads(&self.ready, Some(name), true)?.is_some())
    }

    /// Stamp a window with every active layer's source fields. Only the
    /// trusted host holds this metadata alongside the window snapshot.
    pub fn window_reads(&self) -> Result<J> {
        let reads = self.saved_reads(&self.ready, None, true)?.ok_or_else(|| anyhow::anyhow!("Review access before saving this window."))?;
        Ok(serde_json::to_value(reads)?)
    }

    pub fn allow_window(&self, previous: Option<J>) -> Result<()> {
        let revision = self.store.access_revision();
        let current = self.saved_reads(&self.ready, None, true)?.ok_or_else(|| anyhow::anyhow!("Review access before restoring this window."))?;
        anyhow::ensure!(
            self.covers_original(None, previous.as_ref(), &current)? && revision == self.store.access_revision() && self.saved_reads(&self.ready, None, true)?.is_some(),
            "Restore the original read access before reopening this window."
        );
        Ok(())
    }

    fn covers_original(&self, name: Option<&str>, prior: Option<&J>, current: &[SavedRead]) -> Result<bool> {
        if let Some(stored) = prior {
            let required = Vec::<SavedRead>::deserialize(stored)?;
            return Ok(required.iter().all(|read| read.covered(current)));
        }
        // Older records identify the installation but not the app version
        // that saved them. Require coverage of every possible writer.
        if !self.space.is_live() {
            return Ok(self.space == Space::EMPTY);
        }
        let layer = name.and_then(|name| name.strip_prefix("layer/")?.split_once('/').map(|(owner, _)| owner));
        let mut writer = false;
        for version in self.store.versions_of_app(self.ready.app)? {
            if let Some(owner) = layer
                && let Some(installed) = version.parts.extra.get("otalk_layers").and_then(J::as_object)
                && !installed.contains_key(owner)
            {
                continue;
            }
            writer = true;
            let Ok(ready) = self.store.resolve_version(version.id, self.ready.mapped_at) else { return Ok(false) };
            let Ok(Some(reads)) = self.saved_reads(&ready, name, false) else { return Ok(false) };
            if !reads.iter().all(|read| read.covered(current)) {
                return Ok(false);
            }
        }
        Ok(writer)
    }

    fn saved_reads(&self, ready: &Ready, name: Option<&str>, check: bool) -> Result<Option<Vec<SavedRead>>> {
        if self.space == Space::EMPTY {
            return Ok(Some(vec![]));
        }
        if self.scope != Scope::default() {
            return Ok(None);
        }
        let layer = match name.and_then(|n| n.strip_prefix("layer/")) {
            Some(key) => match key.split_once('/') {
                Some((layer, slot)) if !layer.is_empty() && !slot.is_empty() => layer,
                _ => return Ok(None),
            },
            None => "",
        };
        let now = jiff::Timestamp::now().as_millisecond();
        let mut sources = vec![];
        let mut add = |owner: &str, alias: &str| -> Result<bool> {
            let access = Access::Read(alias.into());
            let Some(via) = ready.vias.get(alias) else { return Ok(false) };
            if check {
                let scope = Scope { layer: owner.into(), ..Default::default() };
                if self.store.permission(ready, &access, &scope, now, Purpose::Persist)? != May::Yes {
                    return Ok(false);
                }
            }
            // A newly filtered lens may hide the row a draft came from.
            let filter = if via.lenses.iter().any(|lens| !lens.only.is_empty()) { Some(crate::batch::digest(&format!("{:?}", via.lenses))?) } else { None };
            let fields = ready.required_fields(&access)?;
            if let Some(prior) = sources.iter_mut().find(|r: &&mut SavedRead| r.layer == owner && r.source == via.kind && r.filter == filter) {
                prior.fields.extend(fields);
            } else {
                sources.push(SavedRead { layer: owner.into(), source: via.kind.clone(), offer: None, fields, filter });
            }
            Ok(true)
        };
        if let Some(reads) = ready.version.parts.extra.get("otalk_reads") {
            let Some(map) = reads.as_object() else { return Ok(None) };
            if !map.contains_key("") || !map.contains_key(layer) {
                return Ok(None);
            }
            for owner in map.keys().filter(|o| name.is_none() || o.is_empty() || o.as_str() == layer) {
                let Some(kinds) = reads.get(owner).and_then(J::as_array) else { return Ok(None) };
                for kind in kinds {
                    let Some(kind) = kind.as_str() else { return Ok(None) };
                    if !add(owner, kind)? {
                        return Ok(None);
                    }
                }
            }
        } else {
            if !layer.is_empty() {
                return Ok(None);
            }
            for need in &ready.program.needs {
                if let Access::Read(kind) = &need.access
                    && !add("", kind)?
                {
                    return Ok(None);
                }
            }
        }
        // A saved result requires the caller's original read offer. This
        // local check cannot observe a later change to the recipient's own
        // data grants. Never invoke the recipient while restoring a window.
        let mut methods = ready
            .program
            .needs
            .iter()
            .filter_map(|need| {
                let Access::App(app, operation) = &need.access else { return None };
                ready.program.from_others.iter().any(|(provider, offer)| provider == app && offer.name == *operation && !offer.acts).then_some((app.clone(), operation.clone()))
            })
            .peekable();
        if methods.peek().is_some() {
            type Methods = BTreeMap<String, std::collections::BTreeSet<(Arc<str>, Arc<str>)>>;
            let owners = ready.version.parts.extra.get("otalk_offer_reads").map(Methods::deserialize).transpose()?;
            for method in methods {
                let scopes = match &owners {
                    Some(map) => map.iter().filter(|(_, names)| names.contains(&method)).map(|(owner, _)| owner.as_str()).collect::<Vec<_>>(),
                    None if ready.version.parts.extra.contains_key("otalk_reads") => return Ok(None),
                    None => vec![""],
                };
                if scopes.is_empty() {
                    return Ok(None);
                }
                let (app, operation) = method;
                let access = Access::App(app.clone(), operation.clone());
                for owner in scopes {
                    if name.is_some() && !owner.is_empty() && owner != layer {
                        continue;
                    }
                    let scope = Scope { layer: owner.into(), ..Default::default() };
                    if check && self.store.permission(ready, &access, &scope, now, Purpose::Persist)? != May::Yes {
                        return Ok(None);
                    }
                    sources.push(SavedRead { layer: scope.layer, source: app.clone(), offer: Some(operation.clone()), fields: Default::default(), filter: None });
                }
            }
        }
        sources.sort();
        Ok(Some(sources))
    }

    /// Reads a private-data key for this app, returning `(value, stored_type_shape)`.
    pub fn kept(&mut self, name: &str) -> Result<Option<(J, Arc<str>)>> {
        self.read_kept(name, false)
    }

    pub fn strict_kept(&mut self, name: &str) -> Result<Option<(J, Arc<str>)>> {
        self.read_kept(name, true)
    }

    fn read_kept(&mut self, name: &str, strict: bool) -> Result<Option<(J, Arc<str>)>> {
        self.discard_kept_read(name);
        let blocked = || {
            anyhow::ensure!(!strict, "Restore the original read access before opening this saved value.");
            Ok(None)
        };
        let revision = self.store.access_revision();
        let kind = keeps(self.ready.app);
        let Some(current) = self.saved_reads(&self.ready, Some(name), true)? else {
            if strict
                && self.space.is_live()
                && !self.store.read(|c| Ok(c.prepare_cached("select 1 from things where kind=? and id=? and next is null and body is not null")?.exists(rusqlite::params![kind, name])?))?
            {
                return Ok(None);
            }
            return blocked();
        };
        let (seq, b) = self.store.read(|c| {
            let tx = c.unchecked_transaction()?;
            let seq = crate::data::revision(&tx, self.space, &kind, name)?;
            let body = one(&tx, self.space, &kind, name)?.flatten();
            tx.commit()?;
            Ok((seq, body))
        })?;
        if let Some(body) = &b
            && !self.covers_original(Some(name), body.get("reads"), &current)?
        {
            return blocked();
        }
        if revision != self.store.access_revision() || !self.may_reuse(name)? {
            return blocked();
        }
        self.observed.insert((kind, name.into()), seq);
        Ok(b.map(|mut b| {
            let shape = b["shape"].as_str().unwrap_or("").into();
            (b["value"].take(), shape)
        }))
    }

    pub fn discard_kept_read(&mut self, name: &str) {
        self.observed.remove(&(keeps(self.ready.app), name.into()));
    }

    /// Saves multiple private-data keys for this app in a single transaction.
    pub fn keep(&mut self, values: &[Kept], action: i64, now: i64) -> Result<()> {
        let saved = self.store.step(|t| {
            anyhow::ensure!(self.store.active(&self.ready)?, "The app has changed.");
            let mut saved = self.prepare_kept(t, values)?.ok_or_else(|| anyhow::anyhow!("Review access before saving private values."))?;
            self.store_kept(t, &mut saved, action, now)?;
            Ok(saved)
        })?;
        self.remember(saved);
        Ok(())
    }

    pub fn setting(&self, name: &str) -> Option<J> {
        self.ready.version.parts.settings.get(name).cloned()
    }
}

/// Returns a map of fields in `new` whose values differ from `old`.
fn changed(old: &J, new: &J) -> Map<String, J> {
    let new = new.as_object().into_iter().flatten();
    new.filter(|(k, v)| !same_field(old, k, v)).map(|(k, v)| (k.clone(), v.clone())).collect()
}

fn occurrence(via: &Via, body: &J, once: &repeat::Once) -> J {
    repeat::as_once_with(body, once, |base, fields| {
        if let Some(lens) = via.lenses.last() {
            crate::lens::prefer_date(lens, base, fields);
        }
    })
}

/// Computes a default `[from, to)` expansion window (up to one year ahead) for repeating records
/// when no `between` range was given.
fn stretch(f: &Find, body: &J, now: i64) -> (i64, i64) {
    const YEAR: i64 = 366 * 86_400_000;
    let start = body["start"].as_i64().unwrap_or(now);
    let (mut from, mut to) = (start, now.max(start).saturating_add(YEAR));
    if let Some(moved) = body[repeat::MOVED].as_object() {
        from = moved.values().filter_map(|entry| entry[0].as_i64()).fold(from, i64::min);
    }
    for (name, is, v) in &f.filters {
        let (true, Some(v)) = (&**name == "start", v.as_f64()) else { continue };
        let v = v as i64;
        if matches!(is, Is::Same | Is::More | Is::AtLeast) {
            from = from.max(v);
        }
        if matches!(is, Is::Same | Is::Less | Is::AtMost) {
            to = v.saturating_add(1);
        }
    }
    (from, to)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Archive, Archived, Long, Parts};

    #[test]
    fn an_import_between_reading_a_series_and_expanding_it_keeps_one_snapshot() -> Result<()> {
        for exact in [false, true] {
            let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
            let db = Store::open(dir.path())?;
            let code = r#"app Hours {
                needs Event read because "Show the next event"
                view { for e in Event.all() { Text(e.title) } }
            }"#;
            let ready = db.bind("hours", Parts { title: "Hours".into(), code: code.into(), ..Default::default() }, 0)?;
            db.grant(&ready, &Access::Read("Event".into()), Long::Always, 0)?;
            let mut app = Door::new(&db, ready);
            let series = "atlas@work";
            let id = format!("{series}@{}", repeat::local(0, &db.zone()).0);
            let who = Who::default();
            let weekly = json!({"title":"Weekly","start":0,"end":3_600_000,"repeat":{"every":"week"}});
            db.edit(&[Edit::Add { kind: "Event".into(), id: series.into(), body: weekly }], &who)?;
            let rev = db.revision("Event", &id)?;
            let find = Find { kind: "Event".into(), id: exact.then(|| id.clone()), between: (!exact).then_some((0, 3_600_000)), ..Default::default() };
            let access = db.access_revision();
            let shown = app.read_with(&find, 0, 0, |app, c, via, query| {
                let (base, _) = crate::data::target(c, Space::LIVE, "Event", &id)?;
                let rows = app.rows(c, via, query)?;

                // After the import, the series title can change without ever
                // appearing under the ID the imported record has taken.
                let body = json!({"title":"Imported","start":0,"end":3_600_000});
                let old = Archived { kind: "Event".into(), id: id.as_str().into(), revision: 1, body: Arc::new(body) };
                db.import(&Archive { format: 1, records: vec![old], excluded: vec![], retained_by_source: vec![] }, &who)?;
                let fields = [("title".into(), json!("New series title"))].into_iter().collect();
                db.edit(&[Edit::Change { kind: "Event".into(), id: series.into(), fields }], &who)?;
                assert_eq!(one(c, Space::LIVE, "Event", base)?.flatten().unwrap()["title"], "Weekly");
                assert_eq!(crate::data::revision(c, Space::LIVE, "Event", base)?, rev);
                Ok(rows)
            })?;
            assert_eq!(shown.len(), 1);
            assert_eq!(db.access_revision(), access);
            assert_eq!(shown[0].body["title"], "Weekly");
            assert_eq!(app.things(&find, 0)?[0].body["title"], "Imported");
        }
        Ok(())
    }

    #[test]
    fn a_turn_remembers_each_revision_through_delete_add_and_a_second_save() -> Result<()> {
        let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
        let db = Store::open(dir.path())?;
        let code = r#"app Tasks {
            needs Task read, add, change, delete because "Replace and rename tasks"
            view {
                Button("New", press: () => { add Task(text: "New") })
                for t in Task.all() {
                    Button(t.text, press: () => { change t { text = "Renamed" } })
                    Button("Remove", press: () => { delete t })
                }
            }
        }"#;
        let ready = db.bind("tasks", Parts { title: "Tasks".into(), code: code.into(), ..Default::default() }, 0)?;
        for need in &ready.program.needs {
            db.grant(&ready, &need.access, Long::Always, 0)?;
        }
        let mut app = Door::new(&db, ready);
        let kind: Arc<str> = "Task".into();
        let first: Arc<str> = "first".into();
        let stage = |app: &mut Door, edit| app.edit(edit, None).map_err(anyhow::Error::msg);
        let seen = |app: &Door, id: &Arc<str>| app.observed.get(&(kind.clone(), id.clone())).copied();
        db.edit(&[Edit::Add { kind: kind.clone(), id: first.clone(), body: json!({"text":"First"}) }], &Who::default())?;
        app.things(&Find { kind: kind.clone(), ..Default::default() }, 0)?;
        app.begin();
        stage(&mut app, Do::Delete { kind: kind.clone(), id: first.clone() })?;
        let next = stage(&mut app, Do::Add { kind: kind.clone(), body: json!({"text":"Next"}) })?;
        assert_eq!(app.commit(1, 0)?, May::Yes);
        let deleted = db.revision(&kind, &first)?;
        let added = db.revision(&kind, &next)?;
        assert!(deleted < added);
        assert_eq!(seen(&app, &first), Some(deleted));
        assert_eq!(seen(&app, &next), Some(added));

        let change = |text: &str| Do::Change { kind: kind.clone(), id: next.clone(), fields: vec![("text".into(), json!(text))] };
        app.begin();
        stage(&mut app, change("Renamed"))?;
        stage(&mut app, change("Renamed"))?;
        assert_eq!(app.commit(2, 0)?, May::Yes);
        assert_eq!(seen(&app, &next), Some(db.revision(&kind, &next)?));
        let fields = [("text".into(), json!("Elsewhere"))].into_iter().collect();
        db.edit(&[Edit::Change { kind: kind.clone(), id: next.clone(), fields }], &Who::default())?;
        app.begin();
        stage(&mut app, change("Stale"))?;
        assert!(app.commit(3, 0).is_err());
        assert_eq!(db.get(&kind, &next)?.unwrap()["text"], "Elsewhere");
        Ok(())
    }
}
