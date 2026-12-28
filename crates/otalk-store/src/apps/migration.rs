//! Convert the series and the edits to individual meetings together.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, ensure};
use otalk_lang::Program;
use otalk_lang::emit::Op;
use otalk_lang::lens::{How, Lens};
use otalk_lang::types::{Field, Type, Types};
use rusqlite::{Connection, params};
use serde_json::{Map, Value as J};

use crate::{
    data::same,
    lens::{Glass, missing_value},
    repeat::{self, MOVED},
};

fn unchanged(lens: &Lens, key: &str) -> bool {
    lens.fields.iter().any(|(name, how)| **name == *key && matches!(how, How::Same(k) if **k == *key))
}

// Function, constant and enum IDs are local to each compiled program.
// Compare the typed literal without running either app's initializer.
fn literal(p: &Program, f: &Field) -> Option<Op> {
    let Some(id) = f.default else { return matches!(f.ty, Type::Option(_)).then_some(Op::None) };
    let [value, Op::Return] = p.funcs.get(id as usize)?.ops.as_slice() else { return None };
    Some(*value)
}

fn same_default(prior: &Program, a: &Field, next: &Program, b: &Field) -> bool {
    if prior.types.shape(&a.ty) != next.types.shape(&b.ty) {
        return false;
    }
    match literal(prior, a).zip(literal(next, b)) {
        Some((Op::Const(i), Op::Const(j))) => prior.tables.consts[i as usize] == next.tables.consts[j as usize],
        Some((Op::Case(i, a), Op::Case(j, b))) => {
            let (x, left) = &prior.types.enums[i as usize].cases[a as usize];
            let (y, right) = &next.types.enums[j as usize].cases[b as usize];
            x == y && left.is_empty() && right.is_empty()
        }
        Some((a @ (Op::Int(_) | Op::Bool(_) | Op::None | Op::List(0) | Op::Map(0)), b)) => a == b,
        _ => false,
    }
}

// A kept field can supply a literal even if the incoming declaration
// names a different default. Compare the value the lens will write.
fn matches_fallback(p: &Program, f: &Field, value: &J) -> bool {
    use otalk_lang::emit::Const;
    match literal(p, f) {
        Some(Op::None) => value.is_null(),
        Some(Op::Bool(b)) => value.as_bool() == Some(b),
        Some(Op::Int(i)) => value.as_i64() == Some(i64::from(i)),
        Some(Op::Const(i)) => match &p.tables.consts[i as usize] {
            Const::Int(n) | Const::Duration(n) => value.as_i64() == Some(*n),
            Const::Num(n) => n.is_finite() && same(value, &J::from(*n)),
            Const::Text(text) => value.as_str() == Some(text),
            _ => false,
        },
        Some(Op::Case(i, j)) => {
            let (name, fields) = &p.types.enums[i as usize].cases[j as usize];
            fields.is_empty() && value.as_str() == Some(name)
        }
        _ => false,
    }
}

// The lens describes both formats. Check what the installed apps read
// before converting an omitted field, including during rollback.
pub(super) fn check_defaults(t: &Connection, before: Option<i64>, kind: &str, next: &Program, migration: &Conversion<'_>, row: &super::KindRow, rows: &[crate::data::Row]) -> Result<()> {
    let lens = migration.glass.lens;
    let mut missing = BTreeMap::new();
    for (name, ..) in &row.fields {
        let fallback = match migration.inputs {
            Some(inputs) => inputs.iter().find(|f| &*f.name == name).and_then(|f| missing_value(lens, f)),
            // Reading a missing source as null would discard a default
            // when the old field has a different name or representation.
            None if migration.mapped.contains(name.as_str()) && lens.same_default(name) != Some(true) => Some(J::Null),
            None => None,
        };
        if (fallback.is_some() || lens.same_default(name) == Some(true)) && rows.iter().any(|r| r.body.get(name).is_none()) {
            missing.insert(name.as_str(), (fallback, false));
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    let target = &next.types.records[next.types.record(&lens.from).context("The new kind is missing.")? as usize];
    let mut history = BTreeMap::new();
    let mut inspect = |prior: &Program, names: &BTreeMap<String, String>, missing: &mut BTreeMap<&str, (Option<J>, bool)>| -> Result<()> {
        for &i in &prior.brings {
            let record = &prior.types.records[i as usize];
            if names.get(&*record.name).map_or(&*record.name, String::as_str) != kind || prior.lenses.iter().any(|l| l.name == record.name) {
                continue;
            }
            let Some(path) = row.projections(&super::told(&prior.types, i)) else { continue };
            for w in path {
                if let std::collections::btree_map::Entry::Vacant(slot) = history.entry(w.version) {
                    slot.insert(Earlier::load(t, w)?.lens);
                }
            }
            'fields: for f in &record.fields[..record.declared()] {
                // Follow direct mappings to today's field. Kept values and
                // derived fields belong to the earlier view. A rename reads
                // a missing key as null, bypassing the reader's default.
                let mut field = &*f.name;
                let mut omitted = true;
                for w in path {
                    let step = &history[&w.version];
                    let Some((_, How::Same(source))) = step.fields.iter().find(|(name, _)| &**name == field) else { continue 'fields };
                    omitted &= step.same_default(field) == Some(true);
                    field = source;
                }
                let Some((fallback, found)) = missing.get_mut(field) else { continue };
                let safe = match fallback {
                    Some(value) if !omitted => value.is_null(),
                    Some(value) => matches_fallback(prior, f, value),
                    None if !omitted => continue,
                    // On rollback a visitor can keep supplying its own
                    // default even if the owner omits the field.
                    None => target.field(field).map_or(migration.inputs.is_none(), |j| same_default(prior, f, next, &target.fields[j as usize])),
                };
                ensure!(safe, "Save an explicit value for `{kind}.{field}` before changing its default.");
                *found = true;
            }
        }
        Ok(())
    };

    let unavailable = |e: anyhow::Error| match e.downcast_ref::<super::Stop>() {
        Some(super::Stop::Broken { .. }) => anyhow!("OTalk can't check the previous defaults for {kind}. Save a value for each missing field before converting {kind}."),
        _ => e,
    };
    let previous = super::version(t, before.context("The previous app version is missing.")?)?;
    let program = super::build(t, &previous.parts, &[]).map_err(unavailable)?;
    inspect(&program, &super::stored_names(t, previous.id)?, &mut missing)?;
    // A stored fallback replaces each reader's own default. Check every
    // reader before writing the value, even when the owner agrees.
    missing.retain(|_, (fallback, found)| fallback.is_some() || !*found);
    if !missing.is_empty() {
        // An extension can supply a field missing from the owner's code.
        // All active declarations for that collection must agree.
        let origin: String = t.query_row("select coalesce(nullif(origin,''),name) from apps where id=?", [previous.app], |r| r.get(0))?;
        super::active_declarations(t, &lens.from, Some(&origin), |p, names, _| inspect(p, names, &mut missing)).map_err(unavailable)?;
        if let Some((field, _)) = missing.iter().find(|(_, (_, found))| !*found) {
            anyhow::bail!("The previous default for `{kind}.{field}` is unknown. Save an explicit value for that field before converting {kind}.");
        }
    }
    Ok(())
}

pub(super) struct Conversion<'a> {
    glass: Glass<'a>,
    inputs: Option<&'a [Field]>,
    old: BTreeSet<&'a str>,
    sources: BTreeMap<Arc<str>, Vec<Arc<str>>>,
    mapped: BTreeSet<Arc<str>>,
    kept: BTreeMap<Arc<str>, Arc<str>>,
}

impl<'a> Conversion<'a> {
    pub fn new(glass: Glass<'a>, inputs: Option<&'a [Field]>, fields: &'a [(String, String, String)]) -> Self {
        let old = fields.iter().map(|(name, ..)| name.as_str()).collect::<BTreeSet<_>>();
        let backwards = inputs.is_none();
        let mut sources: BTreeMap<Arc<str>, Vec<Arc<str>>> = BTreeMap::new();
        let mut kept = BTreeMap::new();
        let dates = old.contains("repeat");
        if dates || backwards {
            // A later series edit can make a shared value equal to an
            // override. Keep explicit edits even when a field is renamed.
            for (name, how) in &glass.lens.fields {
                let keys = match how {
                    How::Kept(_) => vec![glass.kept_as(name).into()],
                    How::Migrated { .. } => how.writes(),
                    _ if !dates => continue,
                    _ if backwards => how.reads(),
                    _ => how.writes(),
                };
                for key in keys {
                    if backwards && matches!(how, How::Kept(_) | How::Migrated { .. }) {
                        kept.insert(key.clone(), name.clone());
                    }
                    if dates {
                        let (from, to) = if backwards { (key, name.clone()) } else { (name.clone(), key) };
                        sources.entry(to).or_default().push(from);
                    }
                }
            }
        }
        let mapped = if backwards { glass.lens.fields.iter().flat_map(|(_, how)| how.reads()).collect() } else { BTreeSet::new() };
        Self { glass, inputs, old, sources, mapped, kept }
    }

    // A newer app can add fields that the previous lens never reads.
    // Retain those values as extras until the newer version returns.
    fn extra(&self, field: &str) -> bool {
        !self.old.contains(field) || (self.inputs.is_none() && !self.mapped.contains(field))
    }

    fn turn(&self, b: &J) -> Result<Map<String, J>> {
        let converted = if let Some(inputs) = self.inputs {
            // A record can predate an extension. Use the lens's declared
            // default without running app code during migration.
            let view = inputs
                .iter()
                .filter_map(|f| {
                    let value = b.get(&*f.name).cloned().or_else(|| missing_value(self.glass.lens, f))?;
                    Some((f.name.to_string(), value))
                })
                .collect();
            self.glass.convert(&view).map_err(|e| anyhow!(e))?
        } else {
            self.glass.previous(b).context("It can't be converted to the old format.")?
        };
        let J::Object(mut new) = converted else { return Err(anyhow!("The lens must produce a record.")) };
        if self.inputs.is_none() {
            // A lens can round a duration for display. Write the old view
            // onto a fresh record to see what a later upgrade would recover.
            let restored = self.glass.convert(&new).map_err(|e| anyhow!(e))?;
            for field in &self.mapped {
                ensure!(same(&b[&**field], &restored[&**field]), "The old format would change `{field}`. Review that field before rolling back.");
            }
        }
        for (k, v) in b.as_object().into_iter().flatten() {
            if k != MOVED && self.extra(k) {
                // A duplicate would hide an edit made after rollback.
                // Keep both values when the two views disagree.
                if self.kept.get(k.as_str()).is_some_and(|name| new.get(&**name).is_some_and(|restored| same(restored, v))) {
                    continue;
                }
                if let Some(converted) = new.get(k) {
                    ensure!(!self.old.contains(k.as_str()) || same(converted, v), "The previous app used `{k}` for a different value. Review that field before rolling back.");
                } else {
                    new.insert(k.clone(), v.clone());
                }
            }
        }
        Ok(new)
    }

    pub fn row(&self, source: &J, keep: &BTreeSet<String>) -> Result<J> {
        let has_overrides = source.get(MOVED).and_then(J::as_object).is_some_and(|m| !m.is_empty());
        if self.old.contains("repeat") && (has_overrides || repeat::repeats(source)) {
            ensure!(["start", "end", "repeat"].iter().all(|k| unchanged(self.glass.lens, k)), "Keep `start`, `end` and `repeat` unchanged to preserve recurring meetings.");
        }
        let mut target = self.turn(source)?;
        let Some(mut dates) = source.get(MOVED).cloned() else { return Ok(J::Object(target)) };
        if self.old.contains("repeat")
            && let Some(entries) = dates.as_object_mut()
        {
            let mut shared = None;
            for (day, entry) in entries {
                let Some(fields) = entry.get(2).and_then(J::as_object) else { continue };
                if keep.contains(day) || fields.keys().all(|k| unchanged(self.glass.lens, k)) {
                    continue;
                }
                // These fields pass through unchanged. Keep the complete exception
                // list on the series, outside the loop that converts each date.
                let base = shared.get_or_insert_with(|| {
                    let mut base = source.as_object().into_iter().flatten().filter(|(k, _)| !matches!(k.as_str(), MOVED | "repeat")).map(|(k, v)| (k.clone(), v.clone())).collect::<Map<_, _>>();
                    base.insert("repeat".into(), J::Null);
                    base
                });
                let mut before = base.clone();
                before.insert("start".into(), entry[0].clone());
                before.insert("end".into(), entry[1].clone());
                crate::lens::prefer_date(self.glass.lens, &mut before, fields);
                before.extend(fields.clone());
                let mut after = self.turn(&J::Object(before))?;
                after.retain(|k, v| {
                    !matches!(k.as_str(), "start" | "end" | "repeat")
                        && (target.get(k) != Some(v) || self.sources.get(k.as_str()).is_some_and(|names| names.iter().any(|n| fields.contains_key(&**n))) || (fields.contains_key(k) && self.extra(k)))
                });
                entry[2] = J::Object(after);
            }
        }
        target.insert(MOVED.into(), dates);
        Ok(J::Object(target))
    }
}

pub(super) fn bound(source: &Lens, origin: &str, direct: bool) -> Lens {
    let mut lens = source.clone();
    for (name, how) in &mut lens.fields {
        if let How::Kept(usual) = how {
            let original = format!("{}.{name}", lens.name);
            let scoped = format!("@{origin}.{original}");
            *how = How::Migrated { original: original.into(), scoped: scoped.into(), usual: usual.clone().map(Arc::new), direct };
        }
    }
    lens
}

pub(super) struct History<'a> {
    pub app: i64,
    pub entry: &'a super::Entry,
    pub installed: Option<i64>,
}

impl History<'_> {
    // The same type can represent different units. Check the owner
    // before accepting even a field list that matches exactly.
    pub(super) fn check_owner(&self, t: &Connection, name: &str, row: &super::KindRow) -> Result<()> {
        let Some(step) = self.entry.apps.iter().find(|step| step.app == self.app) else { return Ok(()) };
        let (Some(_), Some(start)) = (step.from, step.to) else { return Ok(()) };
        // A newer owner can add a conversion or reverse an older one.
        // In the second case there is no new entry left in row.was.
        if self.installed != Some(start) && (self.entry.sort == "undo" || t.prepare_cached("select 1 from changes where undone=?")?.exists([self.entry.id])?) {
            return Err(anyhow!("The app that owns {name} changed after Undo. Review its changes before restoring this version."));
        }
        if row.was.iter().rev().filter(|w| w.version >= start).nth(1).is_some() {
            return Err(anyhow!("Undo the later conversions for {name} one at a time."));
        }
        Ok(())
    }
}

pub(super) enum Direction {
    Ordinary,
    Declared,
    Backward,
    Replay(i64, Box<Program>),
}

pub(super) fn inputs<'a>(program: &'a Program, lens: &Lens, row: &super::KindRow) -> Option<&'a [Field]> {
    let prior = &program.types.records[program.types.record(&lens.name)? as usize];
    let fields = &prior.fields[..prior.declared()];
    let complete = row.fields.iter().all(|(name, shape, _)| fields.iter().any(|f| *f.name == **name && program.types.shape(&f.ty) == *shape));
    complete.then_some(fields)
}

// A field type can recur with different units. Undo links identify the
// conversion. Its version must be last in the history to reverse it.
pub(super) fn direction(
    t: &Connection,
    history: &History<'_>,
    kind: &str,
    row: &super::KindRow,
    fields: &[(String, String, String)],
    names: &BTreeMap<String, String>,
    declared: Option<&Lens>,
) -> Result<Direction> {
    let app = history.app;
    let undo = history.entry;
    let Some(step) = undo.apps.iter().find(|step| step.app == app) else { return Ok(Direction::Ordinary) };
    let (Some(mut target), Some(installed)) = (step.from, step.to) else { return Ok(Direction::Ordinary) };
    if row.was.last().is_some_and(|w| w.version == installed) {
        return Ok(Direction::Backward);
    }
    let mismatch = || anyhow!("The recorded conversion for {kind} no longer matches this version. Include a migration for the saved fields.");
    let mut owner = t.prepare_cached("select 1 from versions where id=? and app=? and change=?")?;
    let mut bound = |id, change| -> Result<bool> { Ok(owner.exists([id, app, change])? && super::stored_names(t, id)? == *names) };
    let mut steps = t.prepare_cached(
        "select c.id, json_extract(step.value, '$.from'), json_extract(step.value, '$.to')
         from changes c, json_each(c.apps) step
         where c.undone=?1 and c.id<?1 and json_extract(step.value, '$.app')=?2
         order by c.id limit ?3",
    )?;
    let mut same_code = t.prepare_cached(
        "select 1 from versions v join versions source on source.id in (?2,?3)
         where v.id=?1 and v.code=source.code and v.checks=source.checks",
    )?;
    let mut cursor = undo.id;
    let mut reverse = false;
    let (change, before, id) = loop {
        let limit = if declared.is_some() { -1 } else { 3 };
        let rows = steps.query_map(params![cursor, app, limit], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, Option<i64>>(2)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
        if rows.is_empty() {
            if cursor == undo.id && undo.sort == "undo" {
                return Err(mismatch());
            }
            // Undo also rolls back later changes to this app. A title
            // edit can precede the conversion we now need to reverse.
            if cursor == undo.id
                && let Some(last) = row.was.last().filter(|w| w.version > installed)
            {
                if history.installed.is_none_or(|current| current < last.version)
                    || !bound(installed, undo.id)?
                    || !t.prepare_cached("select 1 from versions where id=? and app=?")?.exists([last.version, app])?
                    || super::stored_names(t, last.version)? != *names
                    || !super::differ(fields, &last.fields).is_empty()
                {
                    return Err(mismatch());
                }
                return Ok(Direction::Backward);
            }
            return Ok(Direction::Declared);
        }
        if cursor == undo.id && (history.installed != Some(installed) || !bound(installed, undo.id)?) {
            return Err(mismatch());
        }
        match rows.as_slice() {
            [(change, Some(from), Some(to))] if *to == target && bound(*to, *change)? => {
                reverse = !reverse;
                cursor = *change;
                target = *from;
            }
            [(change, Some(before), Some(id)), later @ ..] if !later.is_empty() && (later.len() == 1 || declared.is_some()) => {
                let mut previous = *id;
                for &(update, from, to) in later {
                    let Some(to) = to else { return Err(mismatch()) };
                    if from != Some(previous) || previous >= to || !bound(to, update)? {
                        return Err(mismatch());
                    }
                    if to != target && !same_code.exists([to, *id, target])? {
                        return Err(mismatch());
                    }
                    previous = to;
                }
                if previous != target {
                    return Err(mismatch());
                }
                break (*change, *before, *id);
            }
            _ => return Err(mismatch()),
        }
    };
    for version in [before, id] {
        if super::stored_names(t, version)? != *names {
            return Err(mismatch());
        }
    }
    let version = super::version(t, id)?;
    let earlier = super::version(t, before)?;
    if version.change != change || version.app != app || earlier.app != app || earlier.id >= id || id >= target {
        return Err(mismatch());
    }

    if reverse {
        return if row.was.last().is_some_and(|w| w.version == id) { Ok(Direction::Backward) } else { Err(mismatch()) };
    }
    let old = super::build(t, &earlier.parts, &[])?;
    let Some(i) = old.types.record(kind) else { return Err(mismatch()) };
    if !old.brings.contains(&i) || old.lenses.iter().any(|l| &*l.name == kind) || super::differ(&super::told(&old.types, i), fields).is_empty() {
        return Err(mismatch());
    }

    let program = super::build(t, &version.parts, &[])?;
    let [lens] = program.lenses.as_slice() else { return Err(mismatch()) };
    let Some(index) = program.types.record(&lens.from) else { return Err(mismatch()) };
    if &*lens.from != kind || !program.brings.contains(&index) || program.brings.iter().any(|&i| i != index && program.types.records[i as usize].name != lens.name) {
        return Err(mismatch());
    }
    if row.was.iter().any(|w| w.version == id) || inputs(&program, lens, row).is_none() {
        return Err(mismatch());
    }
    let original = super::told(&program.types, index);
    // A later declaration can add fields, but its units must still
    // match the lens that originally converted the rows.
    if let Some(current) = declared {
        if current != lens || !super::differ(&original, fields).is_empty() {
            return Err(mismatch());
        }
        return Ok(Direction::Declared);
    }
    if !fields.iter().all(|(name, shape, _)| original.iter().any(|(n, s, _)| n == name && s == shape)) {
        return Err(mismatch());
    }
    Ok(Direction::Replay(id, Box::new(program)))
}

pub(super) struct Earlier {
    pub lens: Lens,
    pub types: Types,
    app: i64,
    action: i64,
    version: i64,
    current: i64,
    origin: String,
    names: BTreeMap<String, String>,
}

impl Earlier {
    pub fn load(t: &Connection, w: &super::Was) -> Result<Self> {
        Self::recorded(t, w, false)?.context("the lens is gone")
    }

    fn recorded(t: &Connection, w: &super::Was, kept_only: bool) -> Result<Option<Self>> {
        let (code, checks, app, change, current, origin) = t
            .prepare_cached(
                "select v.code,v.checks,v.app,v.change,a.version,coalesce(nullif(a.origin,''),v.name)
             from versions v join apps a on a.id=v.app where v.id=?",
            )?
            .query_row([w.version], |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)?, r.get(4)?, r.get(5)?)))?;
        // Most migrations have no kept fields. Avoid compiling those on open.
        if kept_only && !code.contains("kept") {
            return Ok(None);
        }
        let theirs = super::build(t, &super::Parts { code, checks, ..Default::default() }, &[])?;
        let Some(lens) = theirs.lenses.into_iter().find(|l| *l.name == *w.lens) else { return Ok(None) };
        let names = if lens.fields.iter().any(|(_, how)| matches!(how, How::Kept(_))) { super::stored_names(t, w.version)? } else { BTreeMap::new() };
        Ok(Some(Self { lens, types: theirs.types, app, action: -change, origin, names, current, version: w.version }))
    }

    fn kind(&self) -> &str {
        self.names.get(&*self.lens.from).map_or(&*self.lens.from, String::as_str)
    }

    pub fn kept(t: &Connection, kind: &str, by: &str, w: &super::Was) -> Result<Option<crate::schema::Schema>> {
        let Some(old) = Self::recorded(t, w, true)? else { return Ok(None) };
        if old.kind() != kind || old.app.to_string() != by {
            return Ok(None);
        }
        let lens = old.previous(t, kind, by, None)?;
        crate::schema::kept_links(&old.types, &lens, &old.names)
    }

    fn matches(&self, types: &Types, lens: &Lens) -> bool {
        let fields = |types: &Types, name: &str| types.record(name).map(|i| super::told(types, i));
        *lens == self.lens && [&lens.name, &lens.from].iter().all(|name| fields(types, name) == fields(&self.types, name))
    }

    fn matching(t: &Connection, app: i64, kind: &str, types: &Types, lens: &Lens) -> Result<Option<Self>> {
        let Some((row, by)) = super::kind_row(t, kind)? else { return Ok(None) };
        if by != app.to_string() {
            return Ok(None);
        }
        let Some(w) = row.was.last().filter(|w| *w.lens == *lens.name) else { return Ok(None) };
        let prior = Self::load(t, w)?;
        Ok((prior.app == app && prior.kind() == kind && prior.matches(types, lens)).then_some(prior))
    }

    // Id<Project> can refer to a public kind in one version and an
    // app's own kind in the next, even when the lens text is unchanged.
    pub fn check_targets(t: &Connection, app: i64, p: &otalk_lang::Program, names: &BTreeMap<String, String>, separate: &BTreeSet<&str>) -> Result<()> {
        for lens in &p.lenses {
            if !lens.fields.iter().any(|(_, how)| matches!(how, How::Kept(_))) {
                continue;
            }
            let kind = names.get(&*lens.from).map_or(&*lens.from, String::as_str);
            let Some(prior) = Self::matching(t, app, kind, &p.types, lens)? else { continue };
            let old = bound(&prior.lens, &prior.origin, false);
            let Some(columns) = crate::schema::kept_links(&prior.types, &old, &prior.names)? else { continue };
            for target in separate {
                ensure!(!columns.has_link(t, kind, target)?, "The saved {kind} links to {target} would point to another collection. Review those links before changing the app.");
            }
        }
        Ok(())
    }

    fn shared(&self, aliases: Option<&Map<String, J>>, direct: bool) -> Result<Lens> {
        let mut lens = bound(&self.lens, &self.origin, direct);
        let changed = self
            .names
            .keys()
            .chain(aliases.into_iter().flat_map(|map| map.keys()))
            .filter_map(|source| {
                let original = self.names.get(source).map_or(source.as_str(), String::as_str);
                let active = aliases.and_then(|m| m.get(source)).and_then(J::as_str).unwrap_or(source);
                (active != original).then_some(source.as_str())
            })
            .collect::<BTreeSet<_>>();
        if !changed.is_empty()
            && let Some(columns) = crate::schema::kept_links(&self.types, &self.lens, &BTreeMap::new())?
        {
            let independent = columns.fields_referencing(&changed)?;
            for ((_, how), (_, before)) in lens.fields.iter_mut().zip(&self.lens.fields) {
                if let How::Migrated { original, .. } = how
                    && independent.contains(&**original)
                {
                    *how = before.clone();
                }
            }
        }
        Ok(lens)
    }

    // An app can reuse the name of its migration lens for a different
    // view. The older reader must keep the previous mapping in that case.
    pub fn previous(&self, t: &Connection, kind: &str, by: &str, before: Option<i64>) -> Result<Lens> {
        if self.kind() != kind || self.app.to_string() != by || !self.lens.fields.iter().any(|(_, h)| matches!(h, How::Kept(_))) {
            return Ok(self.lens.clone());
        }
        let active = before.unwrap_or(self.current);
        if active != self.version {
            let v = super::version(t, active)?;
            let target = v.parts.extra.get("kinds").and_then(|m| m.get(&*self.lens.from)).and_then(J::as_str).unwrap_or(&self.lens.from);
            let p = super::build(t, &v.parts, &[])?;
            if v.app != self.app || target != kind || !p.lenses.iter().any(|l| self.matches(&p.types, l)) {
                return Ok(self.lens.clone());
            }
            return self.shared(v.parts.extra.get("kinds").and_then(J::as_object), false);
        }
        Ok(bound(&self.lens, &self.origin, false))
    }

    pub fn direct(t: &Connection, app: i64, origin: &str, kind: &str, types: &Types, lens: &mut Lens, aliases: Option<&Map<String, J>>) -> Result<()> {
        if let Some(prior) = Self::matching(t, app, kind, types, lens)?
            && prior.origin == origin
        {
            *lens = prior.shared(aliases, true)?;
        }
        Ok(())
    }

    // Old writers copied the map without converting its fields. On rollback
    // retain the old values only where a complete chain shows no later edit.
    pub fn preserve(&self, t: &Connection, kind: &str, id: &str, dates: &Map<String, J>, backwards: bool) -> Result<BTreeSet<String>> {
        let mut tracked = Vec::new();
        for (day, entry) in dates {
            let Some(fields) = entry.get(2).and_then(J::as_object) else { continue };
            for (key, value) in fields {
                if !unchanged(&self.lens, key) {
                    tracked.push((day, key, value, false));
                }
            }
        }
        if tracked.is_empty() {
            return Ok(BTreeSet::new());
        }
        const REVIEW: &str = "The saved history does not show which meeting edits changed format. Review the recurring meetings before converting them.";
        let mut sql = t.prepare_cached(
            r#"select seq,born,next,app,action,body -> '$."@moved"',body is null
                from things where kind=? and id=? order by seq desc"#,
        )?;
        let mut rows = sql.query(params![kind, id])?;
        let mut following = None;
        let author = format!("app {}", self.app);
        let mut copied = None::<J>;
        let mut deleted = false;
        while let Some(row) = rows.next()? {
            ensure!(row.get::<_, Option<i64>>(2)? == following, REVIEW);
            let seq: i64 = row.get(0)?;
            following = Some(seq);
            let moves: J = row.get::<_, Option<String>>(5)?.map(|s| serde_json::from_str(&s)).transpose()?.unwrap_or_default();
            // Compare the conversion with its immediate predecessor. For
            // a date mixing old and new fields, a lens can join several
            // fields into one. Stop when no single direction is safe.
            if let Some(after) = copied {
                let mut keep = BTreeSet::new();
                let mut convert = BTreeSet::new();
                for (day, key, value, edited) in tracked {
                    if moves[day][2].get(key) == Some(value) && after[day][2].get(key) == Some(value) {
                        ensure!(backwards && !edited, REVIEW);
                        keep.insert(day.clone());
                    } else {
                        convert.insert(day.clone());
                    }
                }
                ensure!(keep.is_disjoint(&convert), REVIEW);
                return Ok(keep);
            }
            if row.get::<_, i64>(4)? == self.action && row.get_ref(3)?.as_str()? == author {
                copied = Some(moves);
                continue;
            }
            deleted |= row.get::<_, bool>(6)?;
            // A complete history without a migration belongs to a record
            // added afterwards, unless it was deleted and then restored.
            if row.get::<_, i64>(1)? == seq {
                ensure!(!deleted, REVIEW);
                return Ok(BTreeSet::new());
            }
            for (day, key, value, edited) in &mut tracked {
                *edited |= moves[day.as_str()][2].get(key.as_str()) != Some(*value);
            }
        }
        Err(anyhow!(REVIEW))
    }
}
