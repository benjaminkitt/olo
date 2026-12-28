//! App versioning and lifecycle. Binding and [`Store::switch_in`] share
//! one transaction path for adding, updating, and removing apps.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use otalk_lang::access::{Access, many, one};
use otalk_lang::check::{Interface, Need};
use otalk_lang::lens::Lens;
use otalk_lang::types::{Type, Types};
use otalk_lang::{Inputs, Program, compile, interface_of, uses_apps};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as J, json};

use crate::data::{Row, Space, Who, put};
use crate::db::Store;

use crate::lens::Glass;

mod migration;
pub mod preflight;

/// Versioned contents of an app that a change can modify.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Parts {
    /// Display title of the app.
    pub title: String,
    /// The spec as text.
    pub spec: String,
    pub code: String,
    pub checks: String,
    /// User-chosen setting overrides; omitted settings use the defaults declared in code.
    pub settings: Map<String, J>,
    /// Extra app metadata such as named images and sounds, line origins, and check details.
    pub extra: Map<String, J>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Version {
    pub id: i64,
    pub app: i64,
    /// Internal identifier used when other apps reference this app in code.
    pub name: Arc<str>,
    pub change: i64,
    pub at: i64,
    pub parts: Arc<Parts>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct App {
    pub id: i64,
    pub name: Arc<str>,
    /// Stable installation ID.
    pub origin: String,
    pub auto: bool,
    /// A private app is hidden from agents.
    pub private: bool,
    pub added: i64,
    pub version: Version,
}

/// What a change does to one app.
#[derive(Clone, Debug, PartialEq)]
pub enum To {
    /// A new installation.
    New {
        origin: String,
        auto: bool,
        parts: Parts,
    },
    /// Updated version of an existing app; `from` is the expected current version ID.
    Parts {
        app: i64,
        from: i64,
        parts: Parts,
    },
    Remove {
        app: i64,
    },
}

/// Atomic update switching in one or more app changes together.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Change {
    /// `you`, or the name of a person whose update it is.
    pub who: String,
    /// Such as `asked`, `value`, `added`, `update`, `undo`, `back`, `removed`.
    pub sort: String,
    /// One sentence for History.
    pub title: String,
    /// Structured details for History (questions and answers, searches, pages, and check results).
    pub body: J,
    pub apps: Vec<To>,
    pub at: i64,
    /// When rolling back, restores any app private data whose schema differs from this version's
    /// expected shape.
    pub restore: bool,
}

/// One entry of History.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub id: i64,
    pub at: i64,
    pub who: String,
    pub sort: String,
    pub title: String,
    pub body: J,
    /// For each app, the versions before and after.
    pub apps: Vec<Step>,
    /// ID of the change that undid this one, if any.
    pub undone: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Step {
    pub app: i64,
    pub name: Arc<str>,
    pub from: Option<i64>,
    pub to: Option<i64>,
}

/// Why a change couldn't be switched in.
#[derive(Clone, Debug, PartialEq)]
pub enum Stop {
    /// The app was modified by another change since this one started.
    Moved { app: i64, name: Arc<str> },
    /// Compilation failed; `problems` contains diagnostics for the developer.
    Broken { name: Arc<str>, problems: String },
    /// Another app depends on an item this change would remove.
    Needed { by: Arc<str>, what: String },
    /// A lens for one of your kinds failed validation against your data; `problems` is for the developer.
    Unfit { name: Arc<str>, kind: Arc<str>, problems: String },
    /// A new rule on a kind rejects existing records; `problems` is for the developer.
    Stricter { name: Arc<str>, kind: Arc<str>, many: usize, problems: String },
    /// Any other user-facing rejection reason.
    Other(String),
}

impl Stop {
    /// Returns detailed compiler or validation diagnostics meant for the developer.
    pub fn diagnostics(&self) -> String {
        match self {
            Stop::Broken { problems, .. } | Stop::Unfit { problems, .. } | Stop::Stricter { problems, .. } => problems.clone(),
            s => s.to_string(),
        }
    }
}

impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Stop::Moved { name, .. } => write!(f, "{name} has changed since this was started."),
            Stop::Broken { name, .. } => write!(f, "The new version of {name} doesn't work."),
            Stop::Needed { by, what } => write!(f, "{by} uses {what}, which would be removed."),
            Stop::Unfit { name, kind, .. } => {
                write!(f, "{name} describes {} in its own way, which doesn't match yours.", one(kind))
            }
            Stop::Stricter { name, kind, many: n, .. } => {
                write!(f, "{name} has a rule for {} that {} of yours breaks.", many(kind), crate::words::count(*n, kind))
            }
            Stop::Other(s) => f.write_str(s),
        }
    }
}
impl std::error::Error for Stop {}

pub struct Switched {
    pub change: i64,
    pub apps: Vec<Step>,
}

/// Maps an app's kind name to the underlying kind in your data and any lenses between them.
#[derive(Clone, Debug, PartialEq)]
pub struct Via {
    /// Stored kind name in your data.
    pub kind: Arc<str>,
    /// Lens chain from the app's kind to your stored kind, ordered from the app's side outward.
    pub lenses: Vec<Arc<Lens>>,
    /// Optional field allowlist in the app's own field names.
    pub fields: Option<Arc<[Arc<str>]>>,
}

/// Compiled app version together with its data mappings (`vias`).
#[derive(Clone, Debug)]
pub struct Ready {
    pub app: i64,
    pub version: Version,
    pub program: Arc<Program>,
    pub vias: HashMap<Arc<str>, Via>,
    // Another app can migrate our source schema without updating our code.
    pub(crate) mapped_at: i64,
}

impl Ready {
    /// Translates an access's field allowlist through lenses into your stored field names so
    /// prompts show meaningful names.
    pub fn sees_only(&self, need: &Need) -> Option<Vec<Arc<str>>> {
        let names = need.fields.clone()?;
        match &need.access {
            Access::Read(k) | Access::Add(k) | Access::Change(k) | Access::Delete(k) => Some(self.yours(k, names)),
            _ => Some(names),
        }
    }

    /// Maps app `Kind.field` references through lenses back to your stored kinds and fields (for
    /// example, `Busy.color` to `Event.title`).
    pub fn yours_in(&self, from: &[Arc<str>]) -> Vec<Arc<str>> {
        let mut out: Vec<Arc<str>> = Vec::new();
        for f in from {
            let (kind, field) = f.split_once('.').map_or((&**f, None), |(k, f)| (k, Some(f)));
            let all: Vec<Arc<str>> = match (self.vias.get(kind), field) {
                (None, _) => vec![f.clone()],
                (Some(v), None) => vec![v.kind.clone()],
                (Some(v), Some(n)) => {
                    let names = self.yours(&kind.into(), vec![n.into()]);
                    names.iter().map(|n| format!("{}.{n}", v.kind).into()).collect()
                }
            };
            all.into_iter().for_each(|f| {
                if !out.contains(&f) {
                    out.push(f)
                }
            });
        }
        out
    }

    /// Maps field names on an app's kind through its lenses back to your stored field names.
    pub fn yours(&self, kind: &Arc<str>, mut names: Vec<Arc<str>>) -> Vec<Arc<str>> {
        for l in self.vias.get(kind).map_or(&[][..], |v| &v.lenses[..]) {
            let mut out: Vec<Arc<str>> = Vec::new();
            let of = |n: &Arc<str>| l.fields.iter().find(|f| f.0 == *n).map_or(vec![n.clone()], |f| f.1.reads());
            // Include fields referenced by lens `where` filters, since visibility leaks their
            // values.
            for f in names.iter().flat_map(of).chain(l.only.iter().map(|o| o.field.clone())) {
                if !out.contains(&f) {
                    out.push(f);
                }
            }
            names = out;
        }
        names
    }

    /// Resolves an app's access through its lenses to the underlying kind in your data (for
    /// example, reading a lensed appointment reads `Event`).
    pub fn real(&self, a: &Access) -> Access {
        let kind = |k: &Arc<str>| self.vias.get(k).map_or(k.clone(), |v| v.kind.clone());
        match a {
            Access::Read(k) => Access::Read(kind(k)),
            Access::Add(k) => Access::Add(kind(k)),
            Access::Change(k) => Access::Change(kind(k)),
            Access::Delete(k) => Access::Delete(kind(k)),
            a => a.clone(),
        }
    }

    /// Returns a 16-hex-character fingerprint of the code and lenses behind an access.
    pub fn code_of(&self, need: &Need) -> String {
        let fact = self.program.facts.accesses.iter().find(|f| f.need.access == need.access);
        let via = match &need.access {
            Access::Read(k) | Access::Add(k) | Access::Change(k) | Access::Delete(k) => self.vias.get(k),
            _ => None,
        };
        let lens = via.map(|v| format!("{:?} {:?}", v.lenses, v.fields)).unwrap_or_default();
        let parts = [fact.map_or(0, |f| f.fingerprint).to_string(), lens];
        format!("{:016x}", otalk_lang::facts::fingerprint(parts))
    }
}

/// Stored schema metadata for a shared kind and any extra fields added by apps.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct KindRow {
    /// Each app-declared field as `(name, type_shape, description)`.
    fields: Vec<(String, String, String)>,
    /// Previous schemas for this kind, each with the app version and lens name migrating from it.
    #[serde(default)]
    was: Vec<Was>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Was {
    fields: Vec<(String, String, String)>,
    version: i64,
    lens: String,
    // Older releases converted only the base record.
    #[serde(default)]
    converted_dates: bool,
}

impl KindRow {
    // A reader uses the current format when it fits. Otherwise start
    // at the first compatible format and apply each later projection.
    fn projections(&self, fields: &[(String, String, String)]) -> Option<&[Was]> {
        if differ(fields, &self.fields).is_empty() {
            return Some(&[]);
        }
        let from = self.was.iter().position(|w| differ(fields, &w.fields).is_empty())?;
        Some(&self.was[from..])
    }
}

fn version_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<(Version, [String; 2])> {
    let parts = Parts { title: r.get(9)?, spec: r.get(5)?, code: r.get(6)?, checks: r.get(7)?, settings: Map::new(), extra: Map::new() };
    let v = Version { id: r.get(0)?, app: r.get(1)?, name: r.get::<_, String>(4)?.into(), change: r.get(2)?, at: r.get(3)?, parts: Arc::new(parts) };
    Ok((v, [r.get(8)?, r.get(10)?]))
}

const VERSION: &str = "select v.id, v.app, v.change, v.at, v.name, v.spec, v.code, v.checks, v.settings, v.title, v.extra from versions v";

fn whole((mut v, [settings, extra]): (Version, [String; 2])) -> Result<Version> {
    let p = Arc::make_mut(&mut v.parts);
    p.settings = serde_json::from_str(&settings)?;
    p.extra = serde_json::from_str(&extra)?;
    Ok(v)
}

fn version(c: &Connection, id: i64) -> Result<Version> {
    let mut q = c.prepare_cached(&format!("{VERSION} where v.id = ?1"))?;
    whole(q.query_row([id], version_row).with_context(|| format!("there is no version {id}"))?)
}

fn newest(c: &Connection, app: i64) -> Result<Option<Version>> {
    let mut q = c.prepare_cached(&format!("{VERSION} join apps a on a.version = v.id where a.id = ?1 and a.removed is null"))?;
    q.query_row([app], version_row).optional()?.map(whole).transpose()
}

/// Compiling an interface or a compatibility lens only needs its source.
/// Keep saved settings, grants and private metadata out of package trials.
fn named_source(c: &Connection, name: &str) -> Result<Option<String>> {
    let mut q = c.prepare_cached("select v.code from versions v join apps a on a.version = v.id where a.name = ?1 order by a.removed is null desc, a.removed desc limit 1")?;
    Ok(q.query_row([name], |r| r.get(0)).optional()?)
}

fn kind_row(c: &Connection, name: &str) -> Result<Option<(KindRow, String)>> {
    let mut q = c.prepare_cached("select fields, app from kinds where name = ?1")?;
    let found: Option<(String, String)> = q.query_row([name], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    found.map(|(f, a)| Ok((serde_json::from_str(&f)?, a))).transpose()
}

fn stored_names(c: &Connection, version: i64) -> Result<BTreeMap<String, String>> {
    let mapping: Option<String> = c.prepare_cached("select json_extract(extra,'$.kinds') from versions where id=?")?.query_row([version], |r| r.get(0))?;
    let mut names = BTreeMap::new();
    if let Some(mapping) = mapping
        && let J::Object(fields) = serde_json::from_str(&mapping)?
    {
        for (key, value) in fields {
            if let J::String(name) = value {
                names.insert(key, name);
            }
        }
    }
    Ok(names)
}

// Inspect only bound versions that could contain the declaration.
// Their saved collection names can differ from today's public names.
fn active_declarations(c: &Connection, text: &str, except: Option<&str>, mut visit: impl FnMut(&Program, &BTreeMap<String, String>, &str) -> Result<()>) -> Result<()> {
    let mut versions = c.prepare(
        "select v.id,coalesce(nullif(a.origin,''),v.name),v.code,v.checks
         from apps a join versions v on a.version=v.id and v.app=a.id
         where a.removed is null and instr(v.code,?1)>0",
    )?;
    let mut rows = versions.query([text])?;
    while let Some(row) = rows.next()? {
        let version: i64 = row.get(0)?;
        let origin = row.get_ref(1)?.as_str()?;
        if except == Some(origin) {
            continue;
        }
        let parts = Parts { code: row.get(2)?, checks: row.get(3)?, ..Default::default() };
        let program = match build(c, &parts, &[]) {
            Ok(program) => program,
            // Index repair can wait for an app's missing dependency.
            // Retiring a field needs an answer from every other app.
            Err(e) if except.is_none() && matches!(e.downcast_ref::<Stop>(), Some(Stop::Broken { .. })) => continue,
            Err(e) => return Err(e),
        };
        visit(&program, &stored_names(c, version)?, origin)?;
    }
    Ok(())
}

pub(crate) fn active_links(c: &Connection, plan: &mut BTreeMap<String, Vec<crate::schema::Schema>>) -> Result<()> {
    active_declarations(c, "kept", None, |program, names, origin| {
        for (kind, columns) in crate::schema::scoped_links(program, names, origin)? {
            plan.entry(kind.to_string()).or_default().push(columns);
        }
        Ok(())
    })
}

// An owner can retire an unused type it declared. A visitor can still
// write its first value after that change, so its field must keep its type.
pub(crate) fn check_unused_field(c: &Connection, kind: &str, field: &str, origin: &str) -> Result<()> {
    active_declarations(c, field, Some(origin), |program, names, _| {
        for &i in &program.brings {
            let record = &program.types.records[i as usize];
            if names.get(&*record.name).map_or(&*record.name, String::as_str) == kind && !program.lenses.iter().any(|lens| lens.name == record.name) {
                anyhow::ensure!(!told(&program.types, i).iter().any(|(name, ..)| name == field), "Another app still uses `{kind}.{field}`. Keep its type or choose a different name for the new type.");
            }
        }
        Ok(())
    })
}

pub(crate) fn historical_links(c: &Connection, name: &str) -> Result<Vec<crate::schema::Schema>> {
    let Some((row, by)) = kind_row(c, name)? else { return Ok(Vec::new()) };
    let mut old = Vec::new();
    for w in row.was {
        match migration::Earlier::kept(c, name, &by, &w) {
            Ok(Some(columns)) => old.push(columns),
            Ok(None) => (),
            // An earlier app can depend on an interface that has since
            // changed. Retry on the next app change without guessing its type.
            Err(e) if matches!(e.downcast_ref::<Stop>(), Some(Stop::Broken { .. })) => (),
            Err(e) if matches!(e.downcast_ref::<rusqlite::Error>(), Some(rusqlite::Error::QueryReturnedNoRows)) => (),
            Err(e) => return Err(e),
        }
    }
    Ok(old)
}

pub(crate) fn declared_fields(c: &Connection, name: &str, missing: &BTreeSet<&str>) -> Result<BTreeSet<String>> {
    use otalk_lang::lens::How;
    let Some((row, by)) = kind_row(c, name)? else { return Ok(BTreeSet::new()) };
    let mut known = row.fields.into_iter().map(|(name, ..)| name).collect::<BTreeSet<_>>();
    // The ordinary kind declaration does not list app-specific columns.
    if missing.iter().any(|field| field.contains('.')) {
        for w in row.was {
            let previous = migration::Earlier::load(c, &w)?;
            let source = previous.previous(c, name, &by, None)?;
            for (field, how) in source.fields {
                match how {
                    How::Migrated { original, scoped, .. } => {
                        known.insert(original.to_string());
                        known.insert(scoped.to_string());
                    }
                    How::Kept(_) => {
                        known.insert(format!("{}.{field}", source.name));
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(known)
}

/// Collects an app's declared fields (or extra fields on a built-in kind) as `(name, shape,
/// about)`.
fn told(types: &Types, kind: u16) -> Vec<(String, String, String)> {
    let r = &types.records[kind as usize];
    let about = |f: &otalk_lang::types::Field| f.about.as_deref().unwrap_or("").to_string();
    r.fields[..r.declared()].iter().filter(|f| !r.own || f.extra).map(|f| (f.name.to_string(), types.shape(&f.ty), about(f))).collect()
}

/// Returns field names present in both schemas with incompatible types.
fn differ(a: &[(String, String, String)], b: &[(String, String, String)]) -> Vec<String> {
    let other = |n: &str| b.iter().find(|(m, ..)| m == n).map(|(_, s, _)| s);
    a.iter().filter(|(n, s, _)| other(n).is_some_and(|o| o != s)).map(|(n, ..)| n.clone()).collect()
}

/// Compiles an app version against the interfaces of any other apps it uses, preferring versions
/// staged in `new`.
pub(crate) fn build(c: &Connection, parts: &Parts, new: &[(Arc<str>, &Parts)]) -> Result<Program> {
    build_to(c, parts, new, false)
}

fn build_to(c: &Connection, parts: &Parts, new: &[(Arc<str>, &Parts)], trying: bool) -> Result<Program> {
    let others = imports(c, parts, new)?;
    compile_parts(parts, &others, trying).map_err(|e| Stop::Broken { name: parts.title.as_str().into(), problems: e.show() }.into())
}

fn imports(c: &Connection, parts: &Parts, new: &[(Arc<str>, &Parts)]) -> Result<Vec<Interface>> {
    let mut others: Vec<Interface> = Vec::new();
    for name in uses_apps(&parts.code) {
        let code = match new.iter().find(|(n, _)| *n == name) {
            Some((_, p)) => Some(p.code.clone()),
            None => named_source(c, &name)?,
        };
        others.extend(code.map(|c| interface_of(&c)));
    }
    Ok(others)
}

fn compile_parts(parts: &Parts, others: &[Interface], trying: bool) -> std::result::Result<Program, otalk_lang::Failed> {
    #[cfg(test)]
    tests::COMPILES.set(tests::COMPILES.get() + 1);
    compile(Inputs { app: &parts.code, checks: &parts.checks, others, trying })
}

/// Resolves how each shared kind in `p` maps to stored kinds, including migration lenses for older
/// schemas.
fn vias(c: &Connection, p: &Program, extra: &Map<String, J>, app: i64) -> Result<HashMap<Arc<str>, Via>> {
    // An earlier release could reuse a collection after the owning
    // app changed names. A matching field type cannot establish ownership.
    let mut names = BTreeMap::new();
    if let Some(aliases) = extra.get("kinds").and_then(J::as_object) {
        let mut owned = c.prepare_cached("select 1 from kinds k join fields f on f.kind=k.name where k.name=?1 and k.app=?2 and f.app=?2")?;
        for (name, local) in aliases {
            let Some(local) = local.as_str() else { continue };
            anyhow::ensure!(owned.exists(params![local, app])?, "The saved {name} collection doesn’t match this installation. Review the collection before opening the app.");
            names.insert(name.clone(), local.to_owned());
        }
    }
    if p.lenses.iter().any(|l| l.fields.iter().any(|(_, how)| matches!(how, otalk_lang::lens::How::Kept(_)))) {
        let origin: String = c.prepare_cached("select coalesce(nullif(origin,''),name) from apps where id=?")?.query_row([app], |r| r.get(0))?;
        crate::schema::check_scoped_links(c, p, &names, &origin)?;
    }
    selected_vias(c, p, extra, app, None, |_| true)
}

fn selected_vias(c: &Connection, p: &Program, extra: &Map<String, J>, app: i64, origin: Option<&str>, include: impl Fn(&str) -> bool) -> Result<HashMap<Arc<str>, Via>> {
    let mut out = HashMap::new();
    let renamed = extra.get("kinds").and_then(J::as_object);
    for r in p.types.records.iter().filter(|r| r.shared && include(&r.name)) {
        let only = p.needs.iter().find(|n| n.access == Access::Read(r.name.clone())).and_then(|n| n.fields.clone());
        let mut lenses = Vec::new();
        let mut kind = r.name.clone();
        let mut seen = BTreeSet::new();
        loop {
            anyhow::ensure!(seen.insert(kind.clone()), "The lens for {kind} refers back to itself.");
            let mut choices = p.lenses.iter().filter(|l| l.name == kind);
            let Some(l) = choices.next() else { break };
            anyhow::ensure!(choices.next().is_none(), "There are two lenses for {kind}.");
            let mut lens = l.clone();
            // Two packages may choose the same alias for a local extension.
            if lens.fields.iter().any(|(_, how)| matches!(how, otalk_lang::lens::How::Kept(_))) {
                let identity = c.query_row("select origin from apps where id=?", [app], |r| r.get::<_, String>(0)).optional()?;
                let owner = identity.as_deref().filter(|s| !s.is_empty()).or(origin).unwrap_or(&p.name);
                let target = renamed.and_then(|m| m.get(&*l.from)).and_then(J::as_str).unwrap_or(&l.from);
                migration::Earlier::direct(c, app, owner, target, &p.types, &mut lens, renamed)?;
                lens.name = format!("@{owner}.{}", lens.name).into();
            }
            lenses.push(Arc::new(lens));
            kind = l.from.clone();
        }
        let source = p.types.record(&kind);
        let direct = r.name == kind;
        if let Some(n) = renamed.and_then(|m| m.get(&*kind)).and_then(J::as_str) {
            kind = n.into();
        }
        // Attach migration lenses when the app expects an older schema of this kind.
        if let (Some((row, by)), Some(i)) = (kind_row(c, &kind)?, source) {
            let mine = told(&p.types, i);
            let Some(earlier) = row.projections(&mine) else {
                return Err(anyhow!("{} are stored in a format this app doesn't support.", many(&kind)));
            };
            let check_links = direct && p.brings.contains(&i);
            let mut original = None;
            for w in earlier {
                let prior = migration::Earlier::load(c, w)?;
                if check_links && original.is_none() {
                    original = Some(earlier_columns(c, w, &prior)?);
                }
                lenses.push(Arc::new(prior.previous(c, &kind, &by, None)?));
            }
            if check_links {
                for (name, target) in crate::schema::references(c, &kind, &p.types, i, original)? {
                    let active = renamed.and_then(|m| m.get(&name)).and_then(J::as_str).unwrap_or(&name);
                    anyhow::ensure!(active == target, "The saved {kind} links to {name} use a different collection. Review those links before opening the app.");
                }
            }
        }
        out.insert(r.name.clone(), Via { kind, lenses, fields: only.map(Into::into) });
    }
    Ok(out)
}

impl Store {
    // ---- looking ----

    /// Compiles an app in trial mode so exploratory steps do not require assertions.
    pub fn steps_to_try(&self, parts: &Parts, others: &[(Arc<str>, &Parts)]) -> Result<Program> {
        self.read(|c| build_to(c, parts, others, true))
    }

    pub fn apps(&self) -> Result<Vec<App>> {
        self.read(|c| {
            let mut q = c.prepare_cached("select id, name, origin, auto, added, private from apps where removed is null order by id")?;
            let rows = q.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?;
            let mut out = Vec::new();
            for row in rows {
                let (id, name, origin, auto, added, private) = row?;
                let version = newest(c, id)?.context("an app has a version")?;
                out.push(App { id, name: name.into(), origin, auto, private, added, version });
            }
            Ok(out)
        })
    }

    pub fn app(&self, id: i64) -> Result<Option<App>> {
        Ok(self.apps()?.into_iter().find(|a| a.id == id))
    }

    pub fn app_named(&self, name: &str) -> Result<Option<App>> {
        Ok(self.apps()?.into_iter().find(|a| *a.name == *name))
    }

    /// Returns removed apps that can be restored, most recently removed first, as
    /// `(removal_change_id, last_version)`.
    pub fn removed(&self) -> Result<Vec<(i64, Version)>> {
        self.read(|c| {
            let mut q = c.prepare_cached(&format!(
                "{VERSION} join apps a on a.version = v.id where a.removed is not null
                 and not exists (select 1 from apps b where b.name = a.name and b.removed is null) order by a.removed desc"
            ))?;
            let all = q.query_map([], version_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
            let mut out: Vec<(i64, Version)> = Vec::new();
            for v in all {
                let v = whole(v)?;
                let mut by = c.prepare_cached(
                    "select max(c.id) from changes c, json_each(c.apps) s where c.undone is null
                     and json_extract(s.value, '$.app') = ?1 and json_extract(s.value, '$.to') is null",
                )?;
                let change: Option<i64> = by.query_row([v.app], |r| r.get(0))?;
                if let Some(id) = change.filter(|_| !out.iter().any(|(_, o)| o.name == v.name)) {
                    out.push((id, v));
                }
            }
            Ok(out)
        })
    }

    pub fn version(&self, id: i64) -> Result<Version> {
        self.read(|c| version(c, id))
    }

    /// Every version of an app, oldest first.
    pub fn versions_of_app(&self, app: i64) -> Result<Vec<Version>> {
        self.read(|c| {
            let mut q = c.prepare_cached(&format!("{VERSION} where v.app = ?1 order by v.id"))?;
            let rows = q.query_map([app], version_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
            rows.into_iter().map(whole).collect()
        })
    }

    /// Return the last binding of each earlier package, newest first.
    /// A layer edit creates a binding but does not replace the package.
    pub fn previous_bases(&self, current: &Version) -> Result<Vec<String>> {
        let Some(base) = current.parts.extra.get("otalk_base").and_then(J::as_str) else { return Ok(Vec::new()) };
        self.read(|c| {
            let mut q = c.prepare_cached(
                "select json_extract(extra,'$.otalk_revision') from versions
                 where id in (select max(id) from versions where app=?1 and id<?2
                 and json_extract(extra,'$.otalk_base') != ?3 and json_type(extra,'$.otalk_revision')='text'
                 group by json_extract(extra,'$.otalk_base')) order by id desc",
            )?;
            Ok(q.query_map(params![current.app, current.id, base], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Compiles version `id` and resolves its data mappings.
    pub fn ready(&self, id: i64) -> Result<Ready> {
        self.read(|c| {
            let tx = c.unchecked_transaction()?;
            let mapped_at = tx.query_row("select coalesce(max(id),0) from changes", [], |r| r.get(0))?;
            let version = version(&tx, id)?;
            let program = Arc::new(build(&tx, &version.parts, &[])?);
            let vias = vias(&tx, &program, &version.parts.extra, version.app)?;
            tx.commit()?;
            Ok(Ready { app: version.app, version, program, vias, mapped_at })
        })
    }

    /// Compiles uncommitted app `parts` against staged `others` and resolves its data mappings.
    pub fn ready_to_try(&self, app: i64, parts: &Parts, others: &[(Arc<str>, &Parts)]) -> Result<Ready> {
        self.ready_for_review(app, None, parts, others)
    }

    /// The first permission review can precede a binding. Use the
    /// installation ID for any private columns a lens would write.
    pub fn ready_for_review(&self, app: i64, origin: Option<&str>, parts: &Parts, others: &[(Arc<str>, &Parts)]) -> Result<Ready> {
        self.read(|c| {
            let program = Arc::new(build(c, parts, others)?);
            let mut parts = parts.clone();
            let names = names_for_kinds(c, &program, app)?;
            set_kind_names(&mut parts, &names);
            let vias = selected_vias(c, &program, &parts.extra, app, origin, |_| true)?;
            let version = Version { id: 0, app, name: program.name.clone(), change: 0, at: 0, parts: Arc::new(parts) };
            Ok(Ready { app, version, program, vias, mapped_at: 0 })
        })
    }

    pub fn history(&self, before: i64, most: usize) -> Result<Vec<Entry>> {
        self.read(|c| {
            let mut q = c.prepare_cached("select id, at, who, sort, title, body, apps, undone from changes where id < ?1 order by id desc limit ?2")?;
            let rows = q.query_map(params![before, most as i64], |r| {
                let e = Entry { id: r.get(0)?, at: r.get(1)?, who: r.get(2)?, sort: r.get(3)?, title: r.get(4)?, body: J::Null, apps: Vec::new(), undone: r.get(7)? };
                Ok((e, r.get::<_, String>(5)?, r.get::<_, String>(6)?))
            })?;
            let mut out = Vec::new();
            for r in rows {
                let (mut e, body, apps) = r?;
                (e.body, e.apps) = (serde_json::from_str(&body)?, serde_json::from_str(&apps)?);
                out.push(e);
            }
            Ok(out)
        })
    }

    pub fn entry(&self, change: i64) -> Result<Entry> {
        self.history(change + 1, 1)?.pop().filter(|e| e.id == change).context("That change isn't in History.")
    }

    // ---- changing ----

    /// Run the same migrations and rules as publication. The transaction
    /// rolls back before returning and no query receives a notification.
    pub fn preview_change(&self, change: &Change) -> Result<MigrationPreview> {
        anyhow::ensure!(self.is_live(), "A migration preview needs the profile owner.");
        let _guard = self.write_guard()?;
        let mut writer = self.writer();
        let tx = writer.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let schema = tx.query_row("select coalesce(max(id),0) from changes", [], |r| r.get(0))?;
        let records = crate::data::shared_revision_in(&tx)?;
        let sequence = crate::batch::cursor(&tx)?;
        let old = schema_shapes(&tx)?;
        stage(&tx, change, &self.zone(), None, None, None)?;
        let new = schema_shapes(&tx)?;
        let names = old.keys().chain(new.keys()).collect::<BTreeSet<_>>();
        let mut fields = vec![];
        for pair in names {
            if old.get(pair) != new.get(pair) {
                fields.push(MigrationField { kind: pair.0.clone(), field: pair.1.clone(), before: old.get(pair).cloned(), after: new.get(pair).cloned() });
            }
        }
        let mut converted = BTreeMap::new();
        {
            let mut q = tx.prepare_cached("select kind,count(distinct id) from things where seq>? and kind not like 'keep %' group by kind")?;
            let mut rows = q.query([sequence])?;
            while let Some(row) = rows.next()? {
                converted.insert(row.get(0)?, usize::try_from(row.get::<_, i64>(1)?)?);
            }
        }
        tx.rollback()?;
        Ok(MigrationPreview { schema, records, converted, fields })
    }

    /// Atomically applies a change to one or more apps.
    pub fn switch_in(&self, change: &Change) -> std::result::Result<Switched, Stop> {
        self.switch(change, None)
    }

    fn switch(&self, change: &Change, local: Option<Arc<Program>>) -> std::result::Result<Switched, Stop> {
        self.switch_with_history(change, local, None)
    }

    pub(crate) fn restore_history(&self, change: &Change, undo: Option<&Entry>) -> std::result::Result<Switched, Stop> {
        self.switch_with_history(change, None, undo)
    }

    fn switch_with_history(&self, change: &Change, local: Option<Arc<Program>>, undo: Option<&Entry>) -> std::result::Result<Switched, Stop> {
        let zone = self.zone();
        let previous = self.0.caller.lock().unwrap().clone();
        let done = self.step(|t| stage(t, change, &zone, local, previous, undo));
        match done {
            Ok(Staged { switched, touched, binding, caller }) => {
                *self.0.caller.lock().unwrap() = caller;
                // Only a committed transaction can populate the cache.
                // bound() still reads the current version and schema epoch.
                {
                    let mut cache = self.0.bindings.lock().unwrap();
                    cache.clear();
                    if let Some(ready) = binding {
                        cache.insert(ready.version.id, Arc::new(ready));
                    }
                }
                self.changed(touched.into_iter());
                self.invalidate();
                Ok(switched)
            }
            Err(e) => Err(match e.downcast::<Stop>() {
                Ok(s) => s,
                Err(e) => Stop::Other(e.to_string()),
            }),
        }
    }

    /// Returns true if a kind with this name is registered in the store.
    pub fn knows_kind(&self, name: &str) -> Result<bool> {
        self.read(|c| Ok(kind_row(c, name)?.is_some()))
    }

    /// Marks `change` as undone by `by`.
    pub(crate) fn mark_undone(&self, change: i64, by: i64) -> Result<()> {
        self.step(|t| {
            t.execute("update changes set undone = ?2 where id = ?1", params![change, by])?;
            Ok(())
        })
    }
}

/// Find active callers before loading their settings or assets. The lexer
/// takes app names verbatim from source. Only the parser can distinguish
/// an import from a mention in a comment or caption.
fn caller_versions(c: &Connection, name: &str) -> Result<Vec<i64>> {
    let mut q = c.prepare_cached("select v.id, v.code from apps a join versions v on v.id = a.version where a.removed is null and a.name != ?1")?;
    let mut rows = q.query([name])?;
    let mut callers = Vec::new();
    while let Some(row) = rows.next()? {
        let code = row.get_ref(1)?.as_str()?;
        if code.contains(name) && uses_apps(code).iter().any(|n| n.as_ref() == name) {
            callers.push(row.get(0)?);
        }
    }
    Ok(callers)
}

fn set_kind_names(parts: &mut Parts, names: &BTreeMap<String, String>) {
    if names.is_empty() {
        parts.extra.remove("kinds");
    } else {
        parts.extra.insert("kinds".into(), json!(names));
    }
}

/// Namespaces kinds declared by `app` that collide with an incompatible existing kind owned by
/// another app.
fn names_for_kinds(c: &Connection, p: &Program, app: i64) -> Result<BTreeMap<String, String>> {
    Ok(resolve_names(c, p, app)?.0)
}

// A version can omit a collection. Find its most recent declaration,
// stopping there even if it used a public collection with the same name.
fn owned_names(c: &Connection, p: &Program, app: i64) -> Result<BTreeMap<String, String>> {
    if app <= 0 || p.brings.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut query = c.prepare_cached("select name from kinds where app=? and instr(name,'.')>0")?;
    let owned = query.query_map([app], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<BTreeSet<_>>>()?;
    let pending = owned.iter().filter_map(|name| name.rsplit_once('.').map(|(_, source)| source)).filter(|name| p.types.record(name).is_some_and(|i| p.brings.contains(&i))).collect::<BTreeSet<_>>();
    if pending.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut remembered = last_selections(c, p, app, pending)?;
    remembered.retain(|_, kind| owned.contains(kind));
    Ok(remembered)
}

fn last_selections(c: &Connection, p: &Program, app: i64, mut pending: BTreeSet<&str>) -> Result<BTreeMap<String, String>> {
    let mut selected = BTreeMap::new();
    let mut versions = c.prepare_cached("select id,code from versions where app=?1 and id<=(select version from apps where id=?1) order by id desc")?;
    let mut rows = versions.query([app])?;
    while !pending.is_empty()
        && let Some(row) = rows.next()?
    {
        let code = row.get_ref(1)?.as_str()?;
        if !pending.iter().any(|name| code.contains(name)) {
            continue;
        }
        for (name, local) in stored_names(c, row.get(0)?)? {
            if pending.remove(name.as_str()) {
                selected.insert(name, local);
            }
        }
        if pending.iter().any(|name| code.contains(name)) {
            let (file, problems) = otalk_lang::parse::parse(code);
            anyhow::ensure!(problems.is_empty(), "An earlier version of {} is unreadable. Check its collection names before changing the app.", p.name);
            for record in file.kinds {
                if !file.lenses.iter().any(|l| l.name.text == record.name.text) && pending.remove(&*record.name.text) {
                    selected.insert(record.name.text.to_string(), record.name.text.to_string());
                }
            }
        }
    }
    Ok(selected)
}

fn earlier_columns(c: &Connection, w: &Was, saved: &migration::Earlier) -> Result<crate::schema::Schema> {
    let i = saved.types.record(&saved.lens.name).context("The earlier kind is missing.")?;
    crate::schema::Schema::new(&saved.types, i, &stored_names(c, w.version)?)
}

// Renaming an app leaves its original collection names in use. Choose
// the first free name during both package matching and installation.
fn separate_name(c: &Connection, app: &str, kind: &str) -> Result<String> {
    let mut taken = c.prepare_cached("select 1 from kinds where name=?1 union all select 1 from fields where kind=?1")?;
    let mut name = format!("{app}.{kind}");
    let mut n = 2_u64;
    while taken.exists([&name])? {
        // Each part must be a valid permission identifier. The last
        // part names the original kind even after another rename.
        name = format!("{app}.Local{n}.{kind}");
        n += 1;
    }
    Ok(name)
}

fn resolve_names<'a>(c: &Connection, p: &'a Program, app: i64) -> Result<(BTreeMap<String, String>, BTreeSet<&'a str>)> {
    let mut previous = owned_names(c, p, app)?;
    let mut separate = BTreeSet::new();
    let mut out = BTreeMap::new();
    let mut shared = BTreeMap::new();
    let mut fixed = BTreeMap::new();
    for i in &p.brings {
        let r = &p.types.records[*i as usize];
        if p.lenses.iter().any(|l| l.name == r.name) {
            continue;
        }
        if let Some(name) = previous.remove(&*r.name) {
            out.insert(r.name.to_string(), name);
        }
        let kind = out.get(&*r.name).map_or(&*r.name, String::as_str);
        let Some((row, by)) = kind_row(c, kind)? else { continue };
        let mine = told(&p.types, *i);
        let changed = !differ(&mine, &row.fields).is_empty();
        if r.own || by == app.to_string() {
            // A visitor may have supplied a field before the owner added
            // it to its own declaration. The existing links still count.
            if !changed {
                let links = crate::schema::references(c, kind, &p.types, *i, None)?;
                if !links.is_empty() {
                    fixed.insert(&*r.name, links);
                }
            }
            continue;
        }
        let missing = r.fields[..r.declared()].iter().any(|f| f.default.is_none() && !matches!(f.ty, Type::Option(_)) && !row.fields.iter().any(|(name, ..)| name == &*f.name));
        let earlier = row.was.iter().find(|w| differ(&mine, &w.fields).is_empty());
        if (changed || missing) && earlier.is_none() {
            separate.insert(&*r.name);
            out.insert(r.name.to_string(), separate_name(c, &p.name, &r.name)?);
        } else {
            let original = earlier.filter(|_| changed).map(|w| earlier_columns(c, w, &migration::Earlier::load(c, w)?)).transpose()?;
            let links = crate::schema::references(c, &r.name, &p.types, *i, original)?;
            if !links.is_empty() {
                shared.insert(&*r.name, links);
            }
        }
    }
    // Assignments can depend on one another in either declaration order.
    // A separate Roster can also require a separate Reminder that names it.
    let mut dependents = BTreeMap::<&str, Vec<&str>>::new();
    let mut pending = Vec::new();
    for (&kind, links) in &shared {
        for (name, target) in links {
            if out.get(name).unwrap_or(name) != target {
                pending.push(kind);
            } else {
                dependents.entry(name).or_default().push(kind);
            }
        }
    }
    let mut affected = BTreeSet::new();
    while let Some(kind) = pending.pop() {
        if affected.insert(kind) {
            separate.insert(kind);
            out.insert(kind.to_string(), separate_name(c, &p.name, kind)?);
            if let Some(more) = dependents.remove(kind) {
                pending.extend(more);
            }
        }
    }
    for (kind, links) in fixed {
        if let Some((name, _)) = links.iter().find(|(name, target)| out.get(name).unwrap_or(name) != target) {
            anyhow::bail!("The saved {kind} links to {name} would point to another collection. Review those links before changing the app.");
        }
    }
    if app > 0
        && !affected.is_empty()
        && let Some((kind, _)) = last_selections(c, p, app, affected)?.first_key_value()
    {
        anyhow::bail!("The saved {kind} links would point to another collection. Review those links before changing the app.");
    }
    Ok((out, separate))
}

/// A migration preview includes schema names and counts, never record values.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationPreview {
    pub schema: i64,
    pub records: i64,
    pub fields: Vec<MigrationField>,
    pub converted: BTreeMap<String, usize>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationField {
    pub kind: String,
    pub field: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

fn schema_shapes(c: &Connection) -> Result<BTreeMap<(String, String), String>> {
    let mut out = BTreeMap::new();
    let mut q = c.prepare_cached("select name,fields from kinds")?;
    let mut rows = q.query([])?;
    while let Some(row) = rows.next()? {
        let name = row.get::<_, String>(0)?;
        let fields: KindRow = serde_json::from_str(&row.get::<_, String>(1)?)?;
        for (field, shape, _) in fields.fields {
            out.insert((name.clone(), field), shape);
        }
    }
    Ok(out)
}

struct Staged {
    switched: Switched,
    touched: BTreeSet<Arc<str>>,
    binding: Option<Ready>,
    caller: Option<Arc<CheckedCaller>>,
}

// Keep one caller and one imported interface from the last local edit.
// Billing can still call Hours when only the grouping code changes.
// The compiler also reads the provider's records, enums and field rules.
pub(crate) struct CheckedCaller {
    version: i64,
    code: String,
    checks: String,
    provider: Interface,
}

impl CheckedCaller {
    fn matches(&self, v: &Version, others: &[Interface]) -> bool {
        self.version == v.id && self.code == v.parts.code && self.checks == v.parts.checks && others == std::slice::from_ref(&self.provider)
    }
}

fn stage(t: &Connection, change: &Change, zone: &jiff::tz::TimeZone, mut local: Option<Arc<Program>>, previous: Option<Arc<CheckedCaller>>, undo: Option<&Entry>) -> Result<Staged> {
    let local_edit = local.is_some();
    if let Some(program) = &local {
        let [To::New { parts, .. } | To::Parts { parts, .. }] = change.apps.as_slice() else { return Err(anyhow!("Bind one app at a time.")) };
        let same = program.source.strip_prefix(&parts.code).is_some_and(|rest| if parts.checks.is_empty() { rest.is_empty() } else { rest.strip_prefix('\n') == Some(&parts.checks) });
        anyhow::ensure!(!change.restore && program.ends == parts.code.len() && same, "The app or its checks changed before binding.");
    }
    t.execute("insert into changes(at, who, sort, title, body, apps) values(?1, ?2, ?3, ?4, ?5, '[]')", params![change.at, change.who, change.sort, change.title, change.body.to_string()])?;
    let id = t.last_insert_rowid();
    let mut steps: Vec<Step> = Vec::new();
    let mut touched: BTreeSet<Arc<str>> = BTreeSet::new();
    // Derive each app's internal identifier from its `.otalk` code.
    let new: Vec<(Arc<str>, &Parts)> = change
        .apps
        .iter()
        .filter_map(|to| match to {
            To::New { parts, .. } | To::Parts { parts, .. } => Some((local.as_ref().map_or_else(|| interface_of(&parts.code).app, |p| p.name.clone()), parts)),
            To::Remove { .. } => None,
        })
        .collect();
    let mut binding = None;
    for to in &change.apps {
        let (step, ready) = switch_one(t, change, id, (to, local.take(), undo), &new, zone, &mut touched)?;
        // Another step can still migrate these kinds. A rename can also
        // change which source an imported app name resolves to.
        if change.apps.len() == 1 && !change.restore {
            binding = ready.filter(|r| r.program.dependencies.is_empty());
        }
        steps.push(step);
    }
    // Ensure no dependent app breaks because of removed or changed exports.
    let mut checked = None;
    for (name, parts) in &new {
        for caller in caller_versions(t, name)? {
            let v = version(t, caller)?;
            if new.iter().any(|(n, _)| *n == v.name) {
                continue;
            }
            let mut others = imports(t, &v.parts, &[])?;
            if local_edit && let Some(hit) = previous.as_ref().filter(|p| p.matches(&v, &others)) {
                checked = Some(hit.clone());
                continue;
            }
            if compile_parts(&v.parts, &others, false).is_err() {
                let what = format!("something from {}", parts.title);
                return Err(Stop::Needed { by: v.parts.title.as_str().into(), what }.into());
            }
            if local_edit && others.len() == 1 {
                let Parts { code, checks, .. } = Arc::unwrap_or_clone(v.parts);
                checked = Some(Arc::new(CheckedCaller { version: v.id, code, checks, provider: others.remove(0) }));
            }
        }
    }
    t.execute("update changes set apps = ?2 where id = ?1", params![id, serde_json::to_string(&steps)?])?;
    Ok(Staged { switched: Switched { change: id, apps: steps }, touched, binding, caller: checked })
}

fn switch_one(
    t: &Connection,
    change: &Change,
    id: i64,
    (to, local, undo): (&To, Option<Arc<Program>>, Option<&Entry>),
    new: &[(Arc<str>, &Parts)],
    zone: &jiff::tz::TimeZone,
    touched: &mut BTreeSet<Arc<str>>,
) -> Result<(Step, Option<Ready>)> {
    let (app, from, parts) = match to {
        To::Remove { app } => {
            let v = newest(t, *app)?.ok_or_else(|| Stop::Other("That app isn't here any more.".into()))?;
            t.execute("update apps set removed = ?2 where id = ?1", params![app, change.at])?;

            return Ok((Step { app: *app, name: v.name, from: Some(v.id), to: None }, None));
        }
        To::New { origin, auto, parts } => {
            let name = local.as_ref().map_or_else(|| interface_of(&parts.code).app, |p| p.name.clone());
            if name.is_empty() {
                build(t, parts, new)?;
            }
            let taken: i64 = t.query_row("select count(*) from apps where name = ?1 and removed is null", [&*name], |r| r.get(0))?;
            if taken > 0 {
                return Err(Stop::Other(format!("An app called {name} already exists.")).into());
            }
            t.execute("insert into apps(name, origin, version, auto, added) values(?1, ?2, 0, ?3, ?4)", params![&*name, origin, auto, change.at])?;
            (t.last_insert_rowid(), None, parts)
        }
        To::Parts { app, from, parts } => {
            let removed: Option<i64> = t.query_row("select removed from apps where id = ?1", [app], |r| r.get(0)).optional()?.flatten();
            let now: i64 = t.query_row("select version from apps where id = ?1", [app], |r| r.get(0))?;
            if now != *from {
                let v = version(t, now)?;
                return Err(Stop::Moved { app: *app, name: v.parts.title.as_str().into() }.into());
            }
            if removed.is_some() {
                // Restoring a previously removed app.
                t.execute("update apps set removed = null where id = ?1", [app]).map_err(|_| Stop::Other("Another app has that name now.".into()))?;
            }
            (*app, Some((now, removed.is_none())), parts)
        }
    };
    let program = match local {
        Some(program) => program,
        None => Arc::new(build(t, parts, new)?),
    };
    let mut parts = parts.clone();
    let (names, separate) = resolve_names(t, &program, app)?;
    // Package matching only needs declarations. Inspect live links in the
    // owner's migration preview and during publication.
    if from.is_some() && !separate.is_empty() {
        migration::Earlier::check_targets(t, app, &program, &names, &separate)?;
    }
    set_kind_names(&mut parts, &names);
    t.execute(
        "insert into versions(app, change, at, name, title, spec, code, checks, settings, extra) values(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![app, id, change.at, &*program.name, parts.title, parts.spec, parts.code, parts.checks, serde_json::to_string(&parts.settings)?, serde_json::to_string(&parts.extra)?],
    )?;
    let v = t.last_insert_rowid();
    t.execute("update apps set version = ?2, name = ?3 where id = ?1", params![app, v, &*program.name]).map_err(|_| Stop::Other(format!("An app called {} already exists.", program.name)))?;
    let who = Who { app: format!("app {app}"), why: change.title.clone(), action: -id, at: change.at };
    let undo = undo.map(|entry| migration::History { app, entry, installed: from.and_then(|(id, active)| active.then_some(id)) });
    keep_kinds(t, &program, (app, v, from.map(|(v, _)| v), undo), &names, &who, zone, touched)?;
    keep_rules(t, &program, app, &names)?;
    if change.restore {
        restore_kept(t, &program, app, &who)?;
    }
    let version = version(t, v)?;
    let ready = Ready { app, mapped_at: id, vias: vias(t, &program, &version.parts.extra, app)?, program, version };

    // Validate any new or modified lens against all existing records before committing.
    let idea = |p: &Program, vias: &HashMap<Arc<str>, Via>| -> Vec<String> {
        let how = |l: &Lens| format!("{:?} {:?}", vias[&l.name].lenses, p.types.record(&l.name).map(|i| told(&p.types, i)));
        p.lenses.iter().map(how).collect()
    };
    let mine = idea(&ready.program, &ready.vias);
    let before = |v: i64| -> Result<Vec<String>> {
        let v = self::version(t, v)?;
        let p = build(t, &v.parts, new)?;
        Ok(idea(&p, &vias(t, &p, &v.parts.extra, app)?))
    };
    if !mine.is_empty() && !from.is_some_and(|(v, _)| before(v).is_ok_and(|b| b == mine)) {
        crate::fit::try_all(t, Space::LIVE, zone, &ready, true)?;
    }
    let old = from.filter(|(_, there)| *there).map(|(v, _)| v);
    Ok((Step { app, name: ready.version.name.clone(), from: old, to: Some(v) }, Some(ready)))
}

/// Registers kinds and extra fields introduced by an app, migrating stored records through a lens
/// if a kind's schema changed.
fn keep_kinds(
    t: &Connection,
    p: &Program,
    (app, version, before, undo): (i64, i64, Option<i64>, Option<migration::History<'_>>),
    names: &BTreeMap<String, String>,
    who: &Who,
    zone: &jiff::tz::TimeZone,
    touched: &mut BTreeSet<Arc<str>>,
) -> Result<()> {
    let mut restored = BTreeMap::new();
    for i in &p.brings {
        let r = &p.types.records[*i as usize];
        if p.lenses.iter().any(|l| l.name == r.name) {
            // Lensed kinds are virtual views; nothing is stored directly under their schema.
            continue;
        }
        let name: Arc<str> = names.get(&*r.name).map_or(r.name.clone(), |n| n.as_str().into());
        let mut mine = told(&p.types, *i);
        let Some((mut row, by)) = kind_row(t, &name)? else {
            let row = KindRow { fields: mine, was: Vec::new() };
            t.execute("insert into kinds(name, about, fields, app) values(?1, '', ?2, ?3)", params![&*name, serde_json::to_string(&row)?, app.to_string()])?;
            continue;
        };
        if let Some(history) = &undo
            && by == app.to_string()
        {
            history.check_owner(t, &name, &row)?;
        }
        let clash = differ(&mine, &row.fields);
        if clash.is_empty() {
            for f in mine {
                if !row.fields.iter().any(|(n, ..)| *n == f.0) {
                    row.fields.push(f);
                }
            }
        } else if row.was.iter().any(|w| differ(&mine, &w.fields).is_empty()) && by != app.to_string() {
            // This app targets a previous schema of the kind and will read through the migration
            // lens.
            continue;
        } else if r.own || by != app.to_string() {
            let what = clash.join(", ");
            return Err(Stop::Other(format!("Another app already defines {} differently, with {}.", crate::words::plain(&what), one(&r.name))).into());
        } else {
            use migration::Direction;
            let mut candidates = p.lenses.iter().filter(|l| l.from == r.name).filter_map(|l| migration::inputs(p, l, &row).map(|fields| (l, fields))).peekable();
            let reverse = row.was.last().filter(|w| differ(&mine, &w.fields).is_empty());
            let direction = match &undo {
                Some(history) => {
                    let declared = candidates.peek().filter(|_| reverse.is_none()).map(|(lens, _)| *lens);
                    migration::direction(t, history, &r.name, &row, &mine, names, declared)?
                }
                None => Direction::Ordinary,
            };
            if let Direction::Replay(prior, conversion) = direction {
                keep_kinds(t, &conversion, (app, prior, before, None), names, who, zone, touched)?;
                continue;
            }
            let old = row.fields.clone();
            let previous = row.was.last().cloned();
            let mut recorded = None;
            let (lens, inputs) = if !matches!(direction, Direction::Backward)
                && let Some((l, fields)) = candidates.next()
            {
                anyhow::ensure!(candidates.next().is_none(), "Choose one migration for {name}.");
                (l.clone(), Some(fields))
            } else if !matches!(direction, Direction::Declared)
                && let Some(w) = reverse
            {
                let earlier = recorded.insert(migration::Earlier::load(t, w)?);
                // Other apps can have extended the previous kind. Its lens
                // still declares those fields even when the table is empty.
                let extra = w.fields.iter().filter(|(field, ..)| !mine.iter().any(|(n, ..)| n == field)).cloned().collect::<Vec<_>>();
                if !extra.is_empty() {
                    restored.insert(name.clone(), crate::schema::previous_fields(&earlier.types, &earlier.lens.name, names, &extra)?);
                    mine.extend(extra);
                }
                (earlier.previous(t, &name, &by, before)?, None)
            } else {
                return Err(Stop::Broken {
                    name: p.name.clone(),
                    problems: format!(
                        "`{0}` uses a new format for {1}. To convert saved records and keep other apps working, include every \
                         previous field in `kind Old{0} {{ … }}` and add `lens Old{0} from {0} {{ … }}`.",
                        r.name,
                        clash.join(", ")
                    ),
                }
                .into());
            };
            if inputs.is_some() && lens.fields.iter().any(|(_, how)| matches!(how, otalk_lang::lens::How::Kept(_))) {
                let owner: String = t.query_row("select coalesce(nullif(origin,''),name) from apps where id=?", [app], |r| r.get(0))?;
                if let Some(links) = crate::schema::kept_links(&p.types, &migration::bound(&lens, &owner, false), names)? {
                    restored.insert(name.clone(), links);
                }
            }
            let rows = all_of(t, &name)?;
            if inputs.is_some() {
                crate::schema::check_inputs(t, &name, &p.types, &lens.name, names, &rows)?;
            }
            let migration = migration::Conversion::new(Glass { lens: &lens, zone }, inputs, &old);
            migration::check_defaults(t, before, &name, p, &migration, &row, &rows)?;
            for r in rows {
                let mut keep = BTreeSet::new();
                if let Some(w) = previous.as_ref().filter(|w| !w.converted_dates)
                    && let Some(dates) = r.body.get(crate::repeat::MOVED).and_then(J::as_object)
                {
                    let earlier = match &recorded {
                        Some(saved) => saved,
                        None => recorded.insert(migration::Earlier::load(t, w)?),
                    };
                    keep = earlier.preserve(t, &name, &r.id, dates, inputs.is_none())?;
                }
                let new = migration.row(&r.body, &keep)?;
                put(t, Space::LIVE, &name, &r.id, Some(&new), who)?;
            }
            if inputs.is_some() {
                row.was.push(Was { fields: old, version, lens: lens.name.to_string(), converted_dates: true });
            } else {
                row.was.pop();
            }
            touched.insert(name.clone());
            row.fields = mine;
        }
        t.execute("update kinds set fields = ?2 where name = ?1", params![&*name, serde_json::to_string(&row)?])?;
    }
    crate::schema::register(t, p, names, app, Space::LIVE, restored)
}

/// Saves validation rules declared on the app's kinds, rejecting the change if existing records
/// violate any new rule.
fn keep_rules(t: &Connection, p: &Program, app: i64, names: &BTreeMap<String, String>) -> Result<()> {
    let brought: Vec<Arc<str>> = p
        .brings
        .iter()
        .map(|i| {
            let r = &p.types.records[*i as usize].name;
            names.get(&**r).map_or(r.clone(), |n| n.as_str().into())
        })
        .collect();
    // Delete rules for kinds this app no longer declares.
    t.execute("delete from rules where app = ?1 and kind not in (select value from json_each(?2))", params![app, serde_json::to_string(&brought.iter().map(|b| &**b).collect::<Vec<_>>())?])?;
    for i in &p.brings {
        let r = &p.types.records[*i as usize];
        if p.lenses.iter().any(|l| l.name == r.name) {
            continue;
        }
        let kind: Arc<str> = names.get(&*r.name).map_or(r.name.clone(), |n| n.as_str().into());
        let before = crate::rules::rules_of(t, &kind)?;
        crate::rules::keep(t, app, &kind, r)?;
        let new: Vec<_> = crate::rules::rules_of(t, &kind)?.into_iter().filter(|r| !before.iter().any(|b| b.must == r.must)).collect();
        crate::rules::all_keep_to(t, Space::LIVE, p, &r.name, &kind, &new)?;
    }
    Ok(())
}

fn all_of(t: &Connection, kind: &str) -> Result<Vec<Row>> {
    crate::data::select(t, Space::LIVE, &crate::data::Find { kind: kind.into(), ..Default::default() })
}

/// Returns the synthetic kind name (`keep <app>`) storing an app's private data.
pub fn keeps(app: i64) -> Arc<str> {
    format!("keep {app}").into()
}

/// Restores any private-data key whose current schema does not match `p` to the most recent version
/// with a matching schema, preserving the newer value in history.
fn restore_kept(t: &Connection, p: &Program, app: i64, who: &Who) -> Result<()> {
    for k in &p.keeps {
        let g = &p.globals[k.global as usize];
        let shape = p.types.shape(&g.ty);
        let all = crate::data::versions_of(t, &keeps(app), &g.name)?;
        let Some(now) = all.last().and_then(|v| v.body.as_ref()) else { continue };
        if now["shape"] == shape.as_str() {
            continue;
        }
        let old = all.iter().rev().find(|v| v.body.as_ref().is_some_and(|b| b["shape"] == shape.as_str()));
        put(t, Space::LIVE, &keeps(app), &g.name, old.and_then(|v| v.body.as_ref()), who)?;
    }
    Ok(())
}

/// Looks up the `Type` of `field` on `kind`, defaulting to `Type::Json`.
pub fn field_type(types: &Types, kind: &str, field: &str) -> Type {
    let r = types.record(kind).map(|r| &types.records[r as usize]);
    r.and_then(|r| r.field(field).map(|f| r.fields[f as usize].ty.clone())).unwrap_or(Type::Json)
}

impl Store {
    /// Resolve the stored source for an installed package, without relying on its display name.
    pub fn bound(&self, app_id: &str) -> Result<Arc<Ready>> {
        let (id, epoch) =
            self.read(|c| Ok(c.query_row("select version,(select coalesce(max(id),0) from changes) from apps where origin=? and removed is null", [app_id], |r| Ok((r.get(0)?, r.get(1)?)))?))?;
        self.resolve_version(id, epoch)
    }

    pub(crate) fn resolve_version(&self, id: i64, epoch: i64) -> Result<Arc<Ready>> {
        let mut cache = self.0.bindings.lock().unwrap();
        if let Some(ready) = cache.get(&id)
            && ready.mapped_at == epoch
        {
            return Ok(ready.clone());
        }
        let ready = Arc::new(self.ready(id)?);
        cache.insert(id, ready.clone());
        Ok(ready)
    }

    /// For a layered app without imports, let the owner verify the program and
    /// identify each layer's record and offer reads before binding the same code.
    pub fn bind_local_layers(&self, app_id: &str, mut parts: Parts, now: i64, scopes: impl FnOnce(&Program) -> Result<(J, J)>) -> Result<Arc<Ready>> {
        let program = compile_parts(&parts, &[], false).map_err(|error| anyhow!(error.show()))?;
        anyhow::ensure!(program.dependencies.is_empty() && program.from_others.is_empty() && uses_apps(&parts.code).is_empty(), "Bind imported apps with their dependencies.");
        let (reads, offers) = scopes(&program)?;
        parts.extra.insert("otalk_reads".into(), reads);
        parts.extra.insert("otalk_offer_reads".into(), offers);
        self.bind_parts(app_id, parts, now, Some(Arc::new(program)))
    }

    pub fn bind(&self, app_id: &str, parts: Parts, now: i64) -> Result<Arc<Ready>> {
        self.bind_parts(app_id, parts, now, None)
    }

    fn bind_parts(&self, app_id: &str, mut parts: Parts, now: i64, local: Option<Arc<Program>>) -> Result<Arc<Ready>> {
        anyhow::ensure!(!app_id.is_empty() && self.is_live(), "Choose an installation ID and profile.");
        let bound = self
            .read(|c| Ok(c.query_row("select id,version,removed from apps where origin=?", [app_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<i64>>(2)?))).optional()?))?;
        parts.extra.remove("kinds");
        let update = match bound {
            None => To::New { origin: app_id.to_string(), auto: false, parts },
            Some((app, from, removed)) => {
                let old = self.version(from)?;
                let mut old_parts = (*old.parts).clone();
                old_parts.extra.remove("kinds");
                if old_parts == parts && removed.is_none() {
                    return self.bound(app_id);
                }
                To::Parts { app, from, parts }
            }
        };
        self.switch(&Change { apps: vec![update], who: "host".into(), sort: "bind".into(), at: now, ..Default::default() }, local)?;
        self.bound(app_id)
    }

    pub fn for_checks(program: Arc<Program>) -> Result<crate::Door> {
        Self::for_checks_with_seed(program, 1)
    }

    pub fn for_checks_with_seed(program: Arc<Program>, seed: u64) -> Result<crate::Door> {
        Self::for_checks_with(program, seed, &[])
    }

    pub fn for_checks_with(program: Arc<Program>, seed: u64, others: &[Arc<Program>]) -> Result<crate::Door> {
        let store = Self::sandbox(seed)?;
        let app = (others.len() + 1) as i64;
        let vias = store.step(|t| {
            for (index, p) in others.iter().chain([&program]).enumerate() {
                let id = (index + 1) as i64;
                t.execute("insert into apps(id,name,origin,version,added) values(?,?,'',0,0)", params![id, &*p.name])?;
                let names = names_for_kinds(t, p, id)?;
                crate::schema::register(t, p, &names, id, Space::EMPTY, BTreeMap::new())?;
                keep_rules(t, p, id, &names)?;
            }
            vias(t, &program, &Map::new(), app)
        })?;
        let version = Version { id: 0, app, name: program.name.clone(), change: 0, at: 0, parts: Arc::default() };
        Ok(crate::Door::new(&store, Arc::new(Ready { app, program, version, vias, mapped_at: 0 })))
    }
}

impl Ready {
    /// Moving the start of a duration also moves the end. Include that
    /// implicit write when describing the operation and approving access.
    pub fn writes(&self, kind: &str, field: &str) -> Vec<Arc<str>> {
        use otalk_lang::lens::How;
        let Some(via) = self.vias.get(kind) else { return vec![] };
        let mut names = vec![field.into()];
        for lens in &via.lenses {
            let mut output = BTreeSet::new();
            for name in &names {
                let Some((_, how)) = lens.fields.iter().find(|(n, _)| n == name) else { continue };
                if matches!(how, How::Kept(_)) {
                    output.insert(format!("{}.{name}", lens.name).into());
                } else {
                    output.extend(how.writes());
                }
            }
            for (_, how) in &lens.fields {
                if let How::Between { from, to, moves_end, .. } = how {
                    let (base, moved) = if *moves_end { (from, to) } else { (to, from) };
                    if output.contains(base) {
                        output.insert(moved.clone());
                    }
                }
            }
            names = output.into_iter().collect();
        }
        names
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        pub(super) static COMPILES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    fn parts(code: &str) -> Parts {
        Parts { code: code.into(), ..Parts::default() }
    }

    fn update(old: &Ready, parts: Parts) -> To {
        To::Parts { app: old.app, from: old.version.id, parts }
    }

    #[test]
    fn local_layer_binding_compiles_once_and_checks_each_read_owner() -> Result<()> {
        use crate::{Door, Long, Scope};
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let code = r#"app Log {
            needs Project(name) read because "Show project names"
            view { Text("{now().hour}"); for p in Project.all() { Text(p.name) } }
        }
        kind Project { name: Text }"#;
        let checks = r#"check log "An empty list" { expect !screen.has("Mill") }"#;
        let mut app = parts(code);
        app.checks = checks.into();
        app.extra.insert("otalk_reads".into(), json!({"":[]}));
        app.extra.insert("otalk_offer_reads".into(), json!(null));
        let scopes = |p: &Program| {
            assert_eq!(p.ends, code.len());
            assert_eq!(&*p.source, format!("{code}\n{checks}"));
            Ok((json!({"":["Project"],"list":["Project"]}), json!({"":[],"list":[]})))
        };
        COMPILES.set(0);
        let ready = store.bind_local_layers("log", app.clone(), 1, scopes)?;
        assert_eq!(COMPILES.get(), 1);
        assert!(Arc::ptr_eq(&ready, &store.bound("log")?));
        assert_eq!(ready.version.parts.extra["otalk_offer_reads"]["list"], json!([]));
        let read = Access::Read("Project".into());
        store.grant(&ready, &read, Long::Always, 2)?;
        let door = Door::new(&store, ready.clone());
        assert!(door.window_reads().is_err());
        let layer = Scope { layer: "list".into(), ..Default::default() };
        store.grant_scoped(&ready, &read, &layer, Long::Always, 2)?;
        assert!(door.window_reads().is_ok());

        // Even an identical save must pass the owner's checks.
        assert!(store.bind_local_layers("log", app.clone(), 3, |_| Err(anyhow!("Denied"))).is_err());
        assert!(Arc::ptr_eq(&ready, &store.bound("log")?));
        app.extra.insert("otalk_revision".into(), json!("next"));
        COMPILES.set(0);
        let next = store.bind_local_layers("log", app, 4, scopes)?;
        assert_eq!(COMPILES.get(), 1);
        assert_ne!(next.version.id, ready.version.id);
        assert!(Door::new(&store, next).window_reads().is_err());
        Ok(())
    }

    #[test]
    fn local_layer_binding_never_resolves_an_undeclared_import_from_the_store() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        store.bind("sounds", parts(r#"app Sounds { offer fn volume() -> Int "Volume" { 1 } view {} }"#), 1)?;
        let game = parts(
            r#"app Game {
            needs Sounds.volume because "Show the volume"
            view { Text("{Sounds.volume() ?? 0}") }
        }"#,
        );
        let result = store.bind_local_layers("game", game.clone(), 2, |_| panic!("Imports need the package resolver."));
        let err = result.err().context("Expected the compiler to reject the missing import.")?;
        assert!(err.to_string().contains("There is no app called `Sounds`"), "{err}");
        assert!(store.bound("game").is_err());
        assert_eq!(store.bind("game", game, 3)?.program.dependencies.len(), 1);
        Ok(())
    }

    #[test]
    fn local_layer_binding_requires_the_same_source_split_and_current_version() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let app = parts(r#"app Gauge { view { Text("Ready") } }"#);
        let old = store.bind("gauge", app.clone(), 1)?;
        let mut candidate = app.clone();
        candidate.checks = r#"check gauge "Open" { expect screen.has("Ready") }"#.into();
        let program = Arc::new(compile_parts(&candidate, &[], false).unwrap());
        let switch = |p: Parts| store.switch(&Change { apps: vec![update(&old, p)], ..Default::default() }, Some(program.clone()));
        let mut changed = candidate.clone();
        changed.checks.push('\n');
        assert!(switch(changed).is_err());
        // Joining all the bytes in the code slot would hide the checks.
        assert!(switch(parts(&program.source)).is_err());
        assert!(Arc::ptr_eq(&old, &store.bound("gauge")?));
        let next = store.bind("gauge", Parts { title: "Clock".into(), ..app }, 2)?;
        assert!(matches!(switch(candidate), Err(Stop::Moved { .. })));
        assert!(Arc::ptr_eq(&next, &store.bound("gauge")?));
        Ok(())
    }

    #[test]
    fn bind_compiles_once_and_rechecks_the_schema_epoch() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let code = r#"app Log {
            needs Project(name) read because "Show project names"
            view { for p in Project.all() { Text(p.name) } }
        }
        kind Project { name: Text }"#;
        COMPILES.set(0);
        let first = store.bind("log", parts(code), 1)?;
        let next = store.bind("log", parts(&code.replace("Show project names", "Choose a project")), 2)?;
        assert!(!store.active(&first)?);
        assert!(Arc::ptr_eq(&next, &store.bound("log")?));
        assert_eq!(COMPILES.get(), 2);
        let fresh = store.ready(next.version.id)?;
        assert_eq!(next.version, fresh.version);
        assert_eq!(next.vias, fresh.vias);
        assert_eq!(next.mapped_at, fresh.mapped_at);
        assert_eq!(next.program.source, fresh.program.source);

        store.preview_change(&Change { apps: vec![update(&next, parts(code))], ..Change::default() })?;
        assert!(Arc::ptr_eq(&next, &store.bound("log")?));
        assert_eq!(store.0.bindings.lock().unwrap().len(), 1);

        // Another commit can finish between our commit and cache insertion.
        let other = store.bind("other", parts("app Other { view {} }"), 3)?;
        store.0.bindings.lock().unwrap().insert(next.version.id, next.clone());
        let remapped = store.bound("log")?;
        assert!(!Arc::ptr_eq(&remapped, &next));
        assert_eq!(remapped.mapped_at, other.version.change);
        Ok(())
    }

    #[test]
    fn a_local_edit_rechecks_callers_only_when_their_compiler_inputs_change() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let provider = r#"app Sounds { offer fn volume() -> Int "Current volume" { 4 } view {} }
            record Setting { level: Int }"#;
        let caller = r#"app Panel {
            needs Sounds.volume because "Show the volume"
            view { Text("{Sounds.volume() ?? 0}") }
        }"#;
        store.bind("sounds", parts(provider), 1)?;
        let panel = store.bind("panel", parts(caller), 2)?;
        let edit = |code: &str, at| {
            COMPILES.set(0);
            store.bind_local_layers("sounds", parts(code), at, |_| Ok((json!({"":[]}), json!({"":[]}))))
        };
        let first = edit(&provider.replace("{ 4 }", "{ 5 }"), 3)?;
        assert_eq!(COMPILES.get(), 2);
        let next = edit(&provider.replace("{ 4 }", "{ 6 }"), 4)?;
        assert_eq!(COMPILES.get(), 1, "Only Sounds changed. Panel still imports the same interface.");
        assert_ne!(first.version.id, next.version.id);

        // Reading a damaged caller under the same ID must invalidate the proof.
        let checks = |body: &str| {
            store.step(|t| {
                t.execute("update versions set checks=? where id=?", params![body, panel.version.id])?;
                Ok(())
            })
        };
        checks("check")?;
        let broken = edit(&provider.replace("{ 4 }", "{ 7 }"), 5).unwrap_err();
        assert!(matches!(broken.downcast_ref::<Stop>(), Some(Stop::Needed { .. })));
        assert!(store.active(&next)?);
        checks("")?;
        let recovered = edit(&provider.replace("{ 4 }", "{ 7 }"), 6)?;
        assert_eq!(COMPILES.get(), 1, "The rejected change left the committed inputs in place.");
        assert!(store.active(&recovered)?);
        let changed = edit(&provider.replace("level: Int", "level: Text"), 7)?;
        assert_eq!(COMPILES.get(), 2, "A caller can use a provider's types even when the offer is unchanged.");
        let removal = edit("app Sounds { view {} }", 8).unwrap_err();
        assert!(matches!(removal.downcast_ref::<Stop>(), Some(Stop::Needed { .. })));
        assert!(store.active(&panel)?);
        assert!(store.active(&changed)?);
        Ok(())
    }

    #[test]
    fn editing_an_offer_reads_only_its_callers_metadata() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let sounds = r#"app Sounds { offer fn volume() -> Int "Current volume" { 4 } view {} }"#;
        let panel = r#"app Panel {
            needs Sounds.volume because "Show the volume"
            view { Text("{Sounds.volume() ?? 0}") }
        }"#;
        let first = store.bind("sounds", parts(sounds), 1)?;
        let caller = store.bind("panel", parts(panel), 2)?;
        let note = store.bind("note", parts(r#"app Note { view { Text("Sounds.volume") } }"#), 3)?;
        let log = store.bind("log", parts("app Log { view {} }"), 4)?;
        store.step(|t| {
            t.execute("update versions set extra='{' where id in (?1,?2)", params![note.version.id, log.version.id])?;
            Ok(())
        })?;
        assert!(store.version(note.version.id).is_err());
        let next = store.bind("sounds", parts(&sounds.replace("{ 4 }", "{ 5 }")), 5)?;
        assert_ne!(first.version.id, next.version.id);
        let removal = Change { apps: vec![update(&next, parts("app Sounds { view {} }"))], ..Change::default() };
        assert!(matches!(store.switch_in(&removal), Err(Stop::Needed { .. })));
        assert!(store.active(&caller)?);
        assert!(store.active(&next)?);
        Ok(())
    }

    #[test]
    fn a_rejected_change_keeps_the_cache_and_joint_switches_and_restores_clear_it() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let sounds = r#"app Sounds {
            keep names: List<Text> = [] "The names of your sounds"
            offer fn sounds() -> List<Text> "Available sounds" { names }
            view { Text("{names.count}") }
        }"#;
        let game = r#"app Game {
            needs Sounds.sounds because "Choose a sound for the game"
            view { for s in Sounds.sounds() ?? [] { Text(s) } }
        }"#;
        store.bind("sounds", parts(sounds), 1).expect("bind the provider");
        let game = store.bind("game", parts(game), 2).expect("bind the consumer");
        let old = store.bound("sounds")?;
        let mut change = Change { apps: vec![update(&old, parts("app Sounds { view {} }"))], ..Change::default() };
        assert!(matches!(store.switch_in(&change), Err(Stop::Needed { .. })));
        assert!(Arc::ptr_eq(&old, &store.bound("sounds")?));
        assert!(Arc::ptr_eq(&game, &store.bound("game")?));

        change.apps.push(update(&game, parts("app Game { view {} }")));
        store.switch_in(&change).expect("remove both sides of the offer");
        assert!(store.0.bindings.lock().unwrap().is_empty());
        let silent = store.bound("sounds")?;
        store.switch_in(&Change { apps: vec![update(&silent, parts(sounds))], restore: true, ..Change::default() }).expect("restore the provider");
        assert!(store.0.bindings.lock().unwrap().is_empty());
        Ok(())
    }
}
