//! Persist the checked field types with the records. Inspection and validation
//! still work after the package that supplied the schema has been removed.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use otalk_lang::{
    Program,
    types::{self, Type, Types},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{
    Find, Space, Store,
    data::{one, select},
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Shape {
    Int,
    Num,
    Text,
    Bool,
    Date,
    Time,
    Duration,
    Color,
    Picture,
    Json,
    Id(String),
    List(Box<Shape>),
    Map(Box<Shape>, Box<Shape>),
    Option(Box<Shape>),
    Record(String),
    Enum(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Field {
    pub name: String,
    pub shape: Shape,
    pub defaulted: bool,
    pub about: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Schema {
    fields: Vec<Field>,
    records: BTreeMap<String, Vec<Field>>,
    enums: BTreeMap<String, BTreeMap<String, Vec<Field>>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kind {
    pub name: String,
    pub owner: Option<i64>,
    pub private: bool,
    pub fields: Vec<Field>,
    pub rules: Vec<String>,
    pub readers: Vec<i64>,
    pub writers: Vec<i64>,
    pub count: usize,
}

struct Builder<'a> {
    types: &'a Types,
    aliases: &'a BTreeMap<String, String>,
    schema: Schema,
}

impl Builder<'_> {
    fn fields(&mut self, fields: &[types::Field]) -> Result<Vec<Field>> {
        fields.iter().map(|f| Ok(Field { name: f.name.to_string(), shape: self.shape(&f.ty)?, defaulted: f.default.is_some(), about: f.about.as_deref().unwrap_or("").to_owned() })).collect()
    }

    fn shape(&mut self, ty: &Type) -> Result<Shape> {
        Ok(match ty {
            Type::Text => Shape::Text,
            Type::Bool => Shape::Bool,
            Type::Int => Shape::Int,
            Type::Num => Shape::Num,
            Type::Date => Shape::Date,
            Type::Time => Shape::Time,
            Type::Duration => Shape::Duration,
            Type::Color => Shape::Color,
            Type::Json => Shape::Json,
            Type::Picture => Shape::Picture,
            Type::List(t) => Shape::List(Box::new(self.shape(t)?)),
            Type::Option(t) => Shape::Option(Box::new(self.shape(t)?)),
            Type::Map(k, v) => Shape::Map(Box::new(self.shape(k)?), Box::new(self.shape(v)?)),
            Type::Id(i) => {
                let k = &self.types.records[*i as usize].name;
                Shape::Id(self.aliases.get(&**k).cloned().unwrap_or_else(|| k.to_string()))
            }
            Type::Record(i) => {
                let r = &self.types.records[*i as usize];
                if !self.schema.records.contains_key(&*r.name) {
                    self.schema.records.insert(r.name.to_string(), vec![]);
                    let fields = self.fields(&r.fields[..r.declared()])?;
                    self.schema.records.insert(r.name.to_string(), fields);
                }
                Shape::Record(r.name.to_string())
            }
            Type::Enum(i) => {
                let e = &self.types.enums[*i as usize];
                if !self.schema.enums.contains_key(&*e.name) {
                    self.schema.enums.insert(e.name.to_string(), BTreeMap::new());
                    let mut cases = BTreeMap::new();
                    for (case, fields) in &e.cases {
                        cases.insert(case.to_string(), self.fields(fields)?);
                    }
                    self.schema.enums.insert(e.name.to_string(), cases);
                }
                Shape::Enum(e.name.to_string())
            }
            _ => bail!("This field type cannot be stored in shared records."),
        })
    }
}

// Installation IDs can contain dots. The last two names identify
// the lens and its field.
fn installation(field: &str) -> Option<&str> {
    field.strip_prefix('@')?.rsplitn(3, '.').nth(2)
}

impl Schema {
    pub(crate) fn new(types: &Types, i: u16, aliases: &BTreeMap<String, String>) -> Result<Self> {
        let mut builder = Builder { types, aliases, schema: Self::default() };
        let r = &types.records[i as usize];
        builder.schema.fields = builder.fields(&r.fields[..r.declared()])?;
        Ok(builder.schema)
    }

    // Removing a field from an app can leave its values in shared records.
    // Keep those types so a later edit still checks their references.
    fn retain_fields(&mut self, c: &Connection, kind: &str, prior: &Schema, rows: &[crate::data::Row], origin: &str) -> Result<()> {
        let mut missing = prior.fields.iter().filter(|f| !self.fields.iter().any(|current| current.name == f.name)).map(|f| f.name.as_str()).collect::<BTreeSet<_>>();
        if missing.is_empty() {
            return Ok(());
        }
        let mut saved = BTreeSet::new();
        for row in rows {
            let overrides = row.body.get(crate::repeat::MOVED).and_then(Value::as_object).into_iter().flat_map(|dates| dates.values()).filter_map(|entry| entry.get(2));
            for source in std::iter::once(&*row.body).chain(overrides) {
                for (name, value) in source.as_object().into_iter().flatten() {
                    if !value.is_null() && missing.remove(name.as_str()) {
                        saved.insert(name.as_str());
                    }
                }
                if missing.is_empty() {
                    break;
                }
            }
            if missing.is_empty() {
                break;
            }
        }
        // An app can extend this kind before anyone sets the new field.
        // The kind declaration records those names across owner updates.
        let declared = if missing.is_empty() { BTreeSet::new() } else { crate::apps::declared_fields(c, kind, &missing)? };
        for field in &prior.fields {
            let present = saved.contains(field.name.as_str());
            let foreign = installation(&field.name).is_some_and(|other| other != origin);
            if (present || missing.contains(field.name.as_str()) && (foreign || declared.contains(&field.name))) && !self.retain_field(prior, field, present || foreign)? {
                crate::apps::check_unused_field(c, kind, &field.name, origin)?;
            }
        }
        Ok(())
    }

    fn retain_field(&mut self, prior: &Self, field: &Field, required: bool) -> Result<bool> {
        let mut nested = Schema::default();
        prior.dependencies(&field.shape, &mut nested)?;
        if !self.compatible(&nested) {
            ensure!(!required, "A type used by `{}` conflicts with a stored definition. Check the fields of that type.", field.name);
            return Ok(false);
        }
        for (name, definition) in nested.records {
            self.records.entry(name).or_insert(definition);
        }
        for (name, definition) in nested.enums {
            self.enums.entry(name).or_insert(definition);
        }
        // Older apps must still be able to create rows without this field.
        self.fields.push(Field { defaulted: field.defaulted || !matches!(field.shape, Shape::Option(_)), ..field.clone() });
        Ok(true)
    }

    fn compatible(&self, other: &Self) -> bool {
        let same = |a: &[Field], b: &[Field]| a.len() == b.len() && a.iter().all(|f| b.iter().any(|g| f.name == g.name && f.shape == g.shape && f.defaulted == g.defaulted));
        other.records.iter().all(|(name, fields)| self.records.get(name).is_none_or(|current| same(current, fields)))
            && other.enums.iter().all(|(name, cases)| {
                self.enums.get(name).is_none_or(|current| cases.len() == current.len() && cases.iter().all(|(case, fields)| current.get(case).is_some_and(|active| same(active, fields))))
            })
    }

    // Store only the definitions this field uses. Insert each definition
    // before visiting its members so recursive records stop at the first copy.
    fn dependencies(&self, shape: &Shape, nested: &mut Self) -> Result<()> {
        match shape {
            Shape::List(inner) | Shape::Option(inner) => self.dependencies(inner, nested)?,
            Shape::Map(key, value) => {
                self.dependencies(key, nested)?;
                self.dependencies(value, nested)?;
            }
            Shape::Record(name) if !nested.records.contains_key(name) => {
                let fields = self.records.get(name).with_context(|| format!("The stored definition of {name} is missing."))?;
                nested.records.insert(name.clone(), fields.clone());
                for field in fields {
                    self.dependencies(&field.shape, nested)?;
                }
            }
            Shape::Enum(name) if !nested.enums.contains_key(name) => {
                let cases = self.enums.get(name).with_context(|| format!("The stored definition of {name} is missing."))?;
                nested.enums.insert(name.clone(), cases.clone());
                for field in cases.values().flatten() {
                    self.dependencies(&field.shape, nested)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn occurrence_links(&self, body: &Value) -> BTreeSet<(String, String)> {
        let mut links = BTreeSet::new();
        for (_, fields) in crate::repeat::overrides(body) {
            self.links_in(&self.fields, fields, &mut links);
        }
        links
    }

    // A different day or field can already contain the same missing ID.
    // Only the original field on its own date can retain that link.
    fn checked_links(&self, before: &Value, after: &Value) -> BTreeSet<(String, String)> {
        let previous: BTreeMap<_, _> = crate::repeat::overrides(before).collect();
        let mut links = BTreeSet::new();
        // Older stores did not protect kept links. Permit an unchanged
        // value there, but still check every ordinary field on the record.
        for field in &self.fields {
            if let Some(value) = after.get(&field.name)
                && (!field.name.contains('.') || before.get(&field.name) != Some(value))
            {
                self.links(&field.shape, value, &mut links);
            }
        }
        for (day, fields) in crate::repeat::overrides(after) {
            let prior = previous.get(day);
            for field in &self.fields {
                if let Some(value) = fields.get(&field.name)
                    && prior.and_then(|old| old.get(&field.name)) != Some(value)
                {
                    self.links(&field.shape, value, &mut links);
                }
            }
        }
        links
    }

    // Older stores can contain malformed overrides. Collect each declared
    // ID, even if another field or list item needs repair.
    fn links_in(&self, fields: &[Field], body: &Value, out: &mut BTreeSet<(String, String)>) {
        for field in fields {
            if let Some(v) = body.get(&field.name) {
                self.links(&field.shape, v, out)
            }
        }
    }

    fn links(&self, shape: &Shape, v: &Value, out: &mut BTreeSet<(String, String)>) {
        match shape {
            Shape::Id(kind) => {
                if let Some(id) = v.as_str() {
                    out.insert((kind.clone(), id.to_string()));
                }
            }
            Shape::Option(inner) if !v.is_null() => self.links(inner, v, out),
            Shape::List(inner) => {
                for item in v.as_array().into_iter().flatten() {
                    self.links(inner, item, out);
                }
            }
            Shape::Map(key, value) if matches!(&**key, Shape::Text | Shape::Id(_)) => {
                for (k, item) in v.as_object().into_iter().flatten() {
                    if let Shape::Id(kind) = &**key {
                        out.insert((kind.clone(), k.clone()));
                    }
                    self.links(value, item, out);
                }
            }
            Shape::Map(key, value) => {
                for pair in v.as_array().into_iter().flatten() {
                    self.links(key, &pair[0], out);
                    self.links(value, &pair[1], out);
                }
            }
            Shape::Record(name) => {
                if let Some(fields) = self.records.get(name) {
                    self.links_in(fields, v, out);
                }
            }
            Shape::Enum(name) => {
                if let Some(fields) = v["case"].as_str().and_then(|case| self.enums.get(name)?.get(case)) {
                    self.links_in(fields, v, out);
                }
            }
            _ => {}
        }
    }

    // A reader and a writer have to resolve every shared ID to the
    // same collection, including IDs in nested records and enum cases.
    fn targets(&self, view: &Schema) -> BTreeSet<(String, String)> {
        fn pair<'a>(work: &mut Vec<(&'a Shape, &'a Shape)>, stored: &'a [Field], declared: &'a [Field]) {
            for field in declared {
                if let Some(saved) = stored.iter().find(|f| f.name == field.name) {
                    work.push((&saved.shape, &field.shape));
                }
            }
        }
        let mut work = Vec::new();
        let mut seen = BTreeSet::new();
        let mut targets = BTreeSet::new();
        pair(&mut work, &self.fields, &view.fields);
        while let Some((stored, declared)) = work.pop() {
            match (stored, declared) {
                (Shape::Id(target), Shape::Id(name)) => {
                    targets.insert((name.clone(), target.clone()));
                }
                (Shape::List(a), Shape::List(b)) | (Shape::Option(a), Shape::Option(b)) => work.push((a, b)),
                (Shape::Map(a, b), Shape::Map(c, d)) => work.extend([(&**a, &**c), (&**b, &**d)]),
                (Shape::Record(a), Shape::Record(b)) if seen.insert((a, b)) => {
                    if let (Some(old), Some(new)) = (self.records.get(a), view.records.get(b)) {
                        pair(&mut work, old, new)
                    }
                }
                (Shape::Enum(a), Shape::Enum(b)) if seen.insert((a, b)) => {
                    if let (Some(old), Some(new)) = (self.enums.get(a), view.enums.get(b)) {
                        for (case, fields) in new {
                            if let Some(prior) = old.get(case) {
                                pair(&mut work, prior, fields);
                            }
                        }
                    }
                }
                _ => (),
            }
        }
        targets
    }

    // An ID can still have the same spelling after its target collection
    // changes. Check each affected field before converting the rows.
    fn check_targets(&self, prior: &Schema, rows: &[crate::data::Row], scope: Option<&str>) -> Result<()> {
        let nested = self.records != prior.records || self.enums != prior.enums;
        let changed = prior
            .fields
            .iter()
            .filter(|f| installation(&f.name) == scope)
            .filter_map(|old| {
                let new = self.fields.iter().find(|f| f.name == old.name)?;
                (nested || new.shape != old.shape).then_some((old, &new.shape))
            })
            .collect::<Vec<_>>();
        if changed.is_empty() {
            return Ok(());
        }
        for row in rows {
            for body in std::iter::once(&*row.body).chain(crate::repeat::overrides(&row.body).map(|(_, values)| values)) {
                for (old, current) in &changed {
                    let Some(value) = body.get(&old.name) else { continue };
                    let mut before = BTreeSet::new();
                    let mut after = BTreeSet::new();
                    prior.links(&old.shape, value, &mut before);
                    self.links(current, value, &mut after);
                    ensure!(before.is_subset(&after), "The saved links in `{}` would point to another collection. Review those links before changing the app.", old.name);
                }
            }
        }
        Ok(())
    }

    // The index identifies the row, but a different app can contribute
    // another field pointing to the same target. Check only this lens.
    pub(crate) fn has_link(&self, c: &Connection, kind: &str, target: &str) -> Result<bool> {
        if !self.can_reference(Some(target)) {
            return Ok(false);
        }
        let mut query = c.prepare_cached(
            "select body from things where kind=?1 and next is null and body is not null
             and id in (select id from refs where kind=?1 and target=?2)",
        )?;
        let mut rows = query.query(params![kind, target])?;
        while let Some(row) = rows.next()? {
            let body = serde_json::from_str(row.get_ref(0)?.as_str()?)?;
            let mut links = self.occurrence_links(&body);
            self.links_in(&self.fields, &body, &mut links);
            if links.iter().any(|(name, _)| name == target) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(crate) fn fields_referencing(&self, targets: &BTreeSet<&str>) -> Result<BTreeSet<String>> {
        let mut names = BTreeSet::new();
        for field in &self.fields {
            let mut column = Schema::default();
            self.dependencies(&field.shape, &mut column)?;
            column.fields.push(field.clone());
            if targets.iter().any(|name| column.can_reference(Some(name))) {
                names.insert(field.name.clone());
            }
        }
        Ok(names)
    }

    fn can_reference(&self, target: Option<&str>) -> bool {
        fn points_to(shape: &Shape, target: Option<&str>) -> bool {
            match shape {
                Shape::Id(kind) => target.is_none_or(|want| kind == want),
                Shape::Option(shape) | Shape::List(shape) => points_to(shape, target),
                Shape::Map(key, value) => points_to(key, target) || points_to(value, target),
                _ => false,
            }
        }
        // The schema lists nested records and enum cases once, even for recursive types.
        let nested = self.records.values().flatten();
        let cases = self.enums.values().flat_map(|cases| cases.values().flatten());
        self.fields.iter().chain(nested).chain(cases).any(|field| points_to(&field.shape, target))
    }

    fn check(&self, fields: &[Field], body: &Value, refs: &mut BTreeSet<(String, String)>) -> Result<()> {
        ensure!(body.is_object(), "Expected a record.");
        for f in fields {
            match body.get(&f.name) {
                None if f.defaulted || matches!(f.shape, Shape::Option(_)) => (),
                None => bail!("The record needs a value for `{}`.", f.name),
                Some(v) => ensure!(self.accepts(&f.shape, v, refs)?, "Check the type of `{}`.", f.name),
            }
        }
        Ok(())
    }

    fn accepts(&self, shape: &Shape, v: &Value, refs: &mut BTreeSet<(String, String)>) -> Result<bool> {
        Ok(match shape {
            Shape::Int | Shape::Duration => v.is_i64(),
            Shape::Time => v.as_i64().is_some_and(|v| jiff::Timestamp::from_millisecond(v).is_ok()),
            Shape::Date => v.as_str().is_some_and(|s| s.parse::<jiff::civil::Date>().is_ok()),
            Shape::Bool => v.is_boolean(),
            Shape::Num => v.is_number(),
            Shape::Text => v.is_string(),
            Shape::Color => v.as_str().is_some_and(|s| s.strip_prefix('#').is_some_and(|s| matches!(s.len(), 6 | 8) && s.bytes().all(|b| b.is_ascii_hexdigit()))),
            Shape::Picture => v.get("picture").is_some_and(Value::is_string),
            Shape::Json => true,
            Shape::Option(inner) => v.is_null() || self.accepts(inner, v, refs)?,
            Shape::List(inner) => {
                let Some(items) = v.as_array() else { return Ok(false) };
                for item in items {
                    if !self.accepts(inner, item, refs)? {
                        return Ok(false);
                    }
                }
                true
            }
            Shape::Map(key, value) => {
                if matches!(&**key, Shape::Text | Shape::Id(_)) {
                    let Some(map) = v.as_object() else { return Ok(false) };
                    for (k, item) in map {
                        if !self.accepts(key, &Value::String(k.clone()), refs)? || !self.accepts(value, item, refs)? {
                            return Ok(false);
                        }
                    }
                } else {
                    let Some(items) = v.as_array() else { return Ok(false) };
                    for item in items {
                        if item.as_array().map(Vec::len) != Some(2) || !self.accepts(key, &item[0], refs)? || !self.accepts(value, &item[1], refs)? {
                            return Ok(false);
                        }
                    }
                }
                true
            }
            Shape::Id(kind) => {
                let Some(id) = v.as_str() else { return Ok(false) };
                refs.insert((kind.clone(), id.to_string()));
                true
            }
            Shape::Record(name) => {
                self.check(&self.records[name], v, refs)?;
                true
            }
            Shape::Enum(name) => {
                let case = v.as_str().or_else(|| v["case"].as_str());
                let Some(fields) = case.and_then(|case| self.enums[name].get(case)) else { return Ok(false) };
                if !fields.is_empty() {
                    self.check(fields, v, refs)?
                }
                true
            }
        })
    }
}

// A lens on a built-in kind does not make the app its owner. Until an
// app explicitly extends the kind, store only these additional columns.
fn built_in_columns(c: &Connection, kind: &str) -> Result<Option<Schema>> {
    let saved: Option<String> = c.prepare_cached("select value from meta where name='otalk.builtin_links.'||?")?.query_row([kind], |r| r.get(0)).optional()?;
    Ok(saved.map(|s| serde_json::from_str(&s)).transpose()?)
}

fn save_columns(c: &Connection, kind: &str, schema: &Schema) -> Result<()> {
    let mut links = Schema::default();
    for field in &schema.fields {
        if installation(&field.name).is_some() {
            links.retain_field(schema, field, true)?;
        }
    }
    if links.fields.is_empty() {
        c.execute("delete from meta where name='otalk.builtin_links.'||?", [kind])?;
    } else {
        c.execute("insert or replace into meta values('otalk.builtin_links.'||?,?)", params![kind, serde_json::to_string(&links)?])?;
    }
    Ok(())
}

fn built_in(c: &Connection, types: &Types, i: u16) -> Result<Schema> {
    let mut base = Schema::new(types, i, &BTreeMap::new())?;
    if let Some(extra) = built_in_columns(c, &types.records[i as usize].name)? {
        for field in &extra.fields {
            base.retain_field(&extra, field, true)?;
        }
    }
    Ok(base)
}

fn load(c: &Connection, kind: &str) -> Result<Option<Schema>> {
    let saved: Option<String> = c.prepare_cached("select schema from fields where kind=?")?.query_row([kind], |r| r.get(0)).optional()?;
    if let Some(schema) = saved {
        return Ok(Some(serde_json::from_str(&schema)?));
    }
    let types = &otalk_lang::library::library().types;
    if let Some(i) = types.record(kind)
        && types.records[i as usize].shared
    {
        return Ok(Some(built_in(c, types, i)?));
    }
    Ok(None)
}

// Older migrations saved links in the lens columns without recording
// their types. Restore only fields whose original definition is available.
fn index_kept_links(c: &Connection) -> Result<()> {
    let mut kinds = c.prepare("select name from kinds where json_array_length(fields,'$.was')>0")?;
    let mut plan = BTreeMap::new();
    for kind in kinds.query_map([], |r| r.get::<_, String>(0))? {
        let kind = kind?;
        let columns = crate::apps::historical_links(c, &kind)?;
        if !columns.is_empty() {
            plan.insert(kind, columns);
        }
    }
    // An older writer may have installed the first explicit extension.
    // Move those declarations into its schema in this transaction.
    let mut adopted = c.prepare(
        "delete from meta where name glob 'otalk.builtin_links.*'
         and exists(select 1 from fields where kind=substr(meta.name,length('otalk.builtin_links.')+1))
         returning substr(name,length('otalk.builtin_links.')+1),value",
    )?;
    let mut rows = adopted.query([])?;
    while let Some(row) = rows.next()? {
        let columns = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
        plan.entry(row.get(0)?).or_default().push(columns);
    }
    crate::apps::active_links(c, &mut plan)?;
    for (kind, applications) in plan {
        let Some(mut schema) = load(c, &kind)? else { continue };
        let start = schema.fields.len();
        for extra in applications {
            for field in &extra.fields {
                if !schema.fields.iter().any(|f| f.name == field.name) {
                    schema.retain_field(&extra, field, false)?;
                }
            }
        }
        if start == schema.fields.len() {
            continue;
        }
        if c.execute("update fields set schema=? where kind=?", params![serde_json::to_string(&schema)?, &kind])? == 0 {
            save_columns(c, &kind, &schema)?;
        }
        index_base(c, &kind, &schema, start, 0)?;
    }
    Ok(())
}

fn index_base(c: &Connection, kind: &str, schema: &Schema, start: usize, since: i64) -> Result<()> {
    let sql = if since == 0 {
        "select id,body from things where kind=?1 and seq>?2 and next is null and body is not null"
    } else {
        "select id,body from things not indexed where kind=?1 and seq>?2 and next is null and body is not null"
    };
    let mut rows = c.prepare_cached(sql)?;
    let mut add = c.prepare_cached("insert or ignore into refs values(?,?,?,?)")?;
    let mut records = rows.query(params![kind, since])?;
    while let Some(row) = records.next()? {
        let id = row.get_ref(0)?.as_str()?;
        let body = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
        let mut links = BTreeSet::new();
        schema.links_in(&schema.fields[start..], &body, &mut links);
        for (target, item) in links {
            add.execute(params![kind, id, target, item])?;
        }
    }
    Ok(())
}

// A previous writer did not know about the columns on built-in kinds.
// It rebuilt the base references when it changed a record.
fn refresh_built_ins(c: &Connection, since: i64) -> Result<()> {
    let mut q = c.prepare("select substr(name,length('otalk.builtin_links.')+1),value from meta where name glob 'otalk.builtin_links.*'")?;
    let mut rows = q.query([])?;
    while let Some(row) = rows.next()? {
        let kind = row.get_ref(0)?.as_str()?;
        let schema: Schema = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
        index_base(c, kind, &schema, 0, since)?;
    }
    Ok(())
}

// An older writer can replace an edited series and rebuild only its base
// references. Revisit rows written since the last open. An app change can
// replace a schema without writing a record, so it needs a full pass.
pub(crate) fn refresh_occurrence_index(c: &mut Connection) -> Result<()> {
    const KEY: &str = "otalk.occurrence_refs.v4";
    let tx = c.transaction()?;
    let saved: Option<String> = tx.query_row("select value from meta where name=?", [KEY], |r| r.get(0)).optional()?;
    let last = saved.and_then(|v| serde_json::from_str::<(i64, i64)>(&v).ok());
    let apps: i64 = tx.query_row("select coalesce((select seq from sqlite_sequence where name='changes'),0)", [], |r| r.get(0))?;
    let current = (crate::batch::cursor(&tx)?, apps);
    if last == Some(current) {
        tx.commit()?;
        return Ok(());
    }
    let from = last.filter(|&(seq, at)| at == apps && (0..=current.0).contains(&seq)).map_or(0, |(seq, _)| seq);
    let since = last.filter(|(s, _)| (0..=current.0).contains(s)).map_or(0, |(s, _)| s);
    if since != current.0 {
        refresh_built_ins(&tx, since)?;
    }
    if from == 0 {
        index_kept_links(&tx)?;
    }
    {
        // The partial index excludes old versions on the first pass. Later
        // passes start at the saved sequence in the primary key.
        let table = if from == 0 { "things indexed by things_far" } else { "things" };
        let sql = format!(r#"select kind,id,body from {table} where next is null and far=1 and seq>? and kind not like 'keep %' and json_type(body,'$."@moved"')='object'"#);
        let mut rows = tx.prepare(&sql)?;
        let mut add = tx.prepare("insert or ignore into refs values(?,?,?,?)")?;
        let mut schemas = BTreeMap::new();
        let mut rows = rows.query([from])?;
        while let Some(row) = rows.next()? {
            let kind = row.get_ref(0)?.as_str()?;
            if !schemas.contains_key(kind) {
                schemas.insert(kind.to_string(), load(&tx, kind)?);
            }
            if let Some(schema) = &schemas[kind] {
                let id = row.get_ref(1)?.as_str()?;
                let body = serde_json::from_str(row.get_ref(2)?.as_str()?)?;
                for (target, item) in schema.occurrence_links(&body) {
                    add.execute(params![kind, id, target, item])?;
                }
            }
        }
    }
    tx.execute("insert or replace into meta values(?,?)", params![KEY, serde_json::to_string(&current)?])?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn local_fingerprint(c: &Connection, kind: &str) -> Result<Option<String>> {
    load(c, kind)?.as_ref().map(crate::batch::digest).transpose()
}

pub(crate) fn declared_fingerprint(types: &Types, index: u16) -> Result<String> {
    crate::batch::digest(&Schema::new(types, index, &BTreeMap::new())?)
}

// The migration can move an ordinary field into a kept column. The
// previous record and its link type are both available before that write.
pub(crate) fn check_inputs(c: &Connection, kind: &str, types: &Types, lens: &str, names: &BTreeMap<String, String>, rows: &[crate::data::Row]) -> Result<()> {
    if !rows.is_empty()
        && let Some(prior) = load(c, kind)?
        && prior.can_reference(None)
    {
        let i = types.record(lens).context("The earlier kind is missing.")?;
        Schema::new(types, i, names)?.check_targets(&prior, rows, None)?;
    }
    Ok(())
}

pub(crate) fn references(c: &Connection, kind: &str, types: &Types, i: u16, earlier: Option<Schema>) -> Result<BTreeSet<(String, String)>> {
    let saved = match earlier {
        Some(saved) => Some(saved),
        None => load(c, kind)?,
    };
    let Some(saved) = saved.filter(|s| s.can_reference(None)) else { return Ok(BTreeSet::new()) };
    Ok(saved.targets(&Schema::new(types, i, &BTreeMap::new())?))
}

pub(crate) fn previous_fields(types: &Types, kind: &str, names: &BTreeMap<String, String>, fields: &[(String, String, String)]) -> Result<Schema> {
    let Some(index) = types.record(kind) else { bail!("The previous kind is missing.") };
    let prior = &types.records[index as usize];
    let mut builder = Builder { types, aliases: names, schema: Schema::default() };
    for (name, shape, about) in fields {
        let Some(field) = prior.fields[..prior.declared()].iter().find(|f| *f.name == **name && types.shape(&f.ty) == *shape) else {
            bail!("The previous lens needs the original definition of `{name}`.");
        };
        let shape = builder.shape(&field.ty)?;
        builder.schema.fields.push(Field { name: name.clone(), shape, defaulted: field.default.is_some(), about: about.clone() });
    }
    Ok(builder.schema)
}

pub(crate) fn kept_links(types: &Types, lens: &otalk_lang::lens::Lens, names: &BTreeMap<String, String>) -> Result<Option<Schema>> {
    use otalk_lang::lens::How;
    let mut links = Schema::default();
    let index = types.record(&lens.name).context("The earlier kind is missing.")?;
    let prior = &types.records[index as usize];
    for (name, how) in &lens.fields {
        let keys = match how {
            How::Migrated { original, scoped, .. } => vec![original.clone(), scoped.clone()],
            How::Kept(_) => vec![format!("{}.{name}", lens.name).into()],
            _ => continue,
        };
        let Some(field) = prior.fields[..prior.declared()].iter().find(|f| f.name == *name) else { continue };
        let mut builder = Builder { types, aliases: names, schema: Schema::default() };
        let shape = builder.shape(&field.ty)?;
        for key in &keys {
            builder.schema.fields.push(Field { name: key.to_string(), shape: shape.clone(), defaulted: true, about: field.about.as_deref().unwrap_or("").to_owned() });
        }
        if !builder.schema.can_reference(None) {
            continue;
        }
        links.fields.extend(builder.schema.fields);
        links.records.extend(builder.schema.records);
        links.enums.extend(builder.schema.enums);
    }
    Ok((!links.fields.is_empty()).then_some(links))
}

// Glass stores a kept field on the source record under the installation
// ID and the lens name. Its links use the app's local kind names.
pub(crate) fn scoped_links(p: &Program, names: &BTreeMap<String, String>, origin: &str) -> Result<BTreeMap<Arc<str>, Schema>> {
    let mut all = BTreeMap::<Arc<str>, Schema>::new();
    for lens in &p.lenses {
        if !lens.fields.iter().any(|(_, how)| matches!(how, otalk_lang::lens::How::Kept(_))) || p.lenses.iter().any(|l| l.name == lens.from) {
            continue;
        }
        let kind = names.get(&*lens.from).map_or(lens.from.clone(), |n| n.as_str().into());
        let schema = all.entry(kind).or_default();
        let Some(links) = kept_links(&p.types, lens, names)? else { continue };
        for field in links.fields {
            schema.fields.push(Field { name: format!("@{origin}.{}", field.name), ..field });
        }
        schema.records.extend(links.records);
        schema.enums.extend(links.enums);
    }
    Ok(all)
}

// A lens can store its own links even on Event without declaring an
// extension. Use the stored field types, including the built-in columns.
pub(crate) fn check_scoped_links(c: &Connection, p: &Program, names: &BTreeMap<String, String>, origin: &str) -> Result<()> {
    for (kind, columns) in scoped_links(p, names, origin)? {
        if !columns.fields.is_empty()
            && let Some(saved) = load(c, &kind)?
        {
            for (current, target) in saved.targets(&columns) {
                ensure!(current == target, "The saved {kind} links to {current} use a different collection. Review those links before opening the app.");
            }
        }
    }
    Ok(())
}

pub(crate) fn register(c: &Connection, p: &Program, names: &BTreeMap<String, String>, app: i64, space: Space, mut restored: BTreeMap<Arc<str>, Schema>) -> Result<()> {
    if p.brings.is_empty() {
        return Ok(());
    }
    let origin: String = c.prepare_cached("select coalesce(nullif(origin,''),name) from apps where id=?")?.query_row([app], |r| r.get(0))?;
    let mut scoped = scoped_links(p, names, &origin)?;
    let mut sources = p.brings.clone();
    for kind in scoped.keys() {
        if let Some(i) = p.types.record(kind)
            && p.types.records[i as usize].own
            && !sources.contains(&i)
        {
            sources.push(i);
        }
    }
    for (position, i) in sources.iter().enumerate() {
        let r = &p.types.records[*i as usize];
        if p.lenses.iter().any(|l| l.name == r.name) {
            continue;
        }
        let kind = names.get(&*r.name).map_or(&*r.name, String::as_str);
        let old: Option<(String, i64)> = c.query_row("select schema,app from fields where kind=?", [kind], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        let mut schema = Schema::new(&p.types, *i, names)?;
        let declared = position < p.brings.len();
        let implicit = !declared && old.is_none();
        let mut prior = if r.own && old.is_none() && declared { built_in_columns(c, kind)? } else { None };
        if let Some(extra) = restored.remove(kind) {
            schema.fields.extend(extra.fields);
            schema.records.extend(extra.records);
            schema.enums.extend(extra.enums);
        }
        if let Some(extra) = scoped.remove(kind) {
            for field in &extra.fields {
                if !schema.fields.iter().any(|f| f.name == field.name) {
                    schema.retain_field(&extra, field, true)?;
                }
            }
        }
        let current = match &old {
            Some((saved, owner)) => Some((serde_json::from_str(saved)?, *owner != app || !declared)),
            None if implicit => Some((built_in(c, &p.types, *i)?, true)),
            None => None,
        };
        if let Some((prev, visitor)) = current {
            if schema == prev {
                continue;
            }
            if visitor {
                let mut merged = prev.clone();
                // Only the visitor can retire its scoped fields. Retain
                // any saved values below, as for an owner update.
                merged.fields.retain(|field| installation(&field.name) != Some(origin.as_str()));
                for f in &schema.fields {
                    if merged.fields.iter().any(|o| o.name == f.name) {
                        continue;
                    }
                    ensure!(f.defaulted || matches!(f.shape, Shape::Option(_)), "An extension needs a default for `{}`.", f.name);
                    // An extension can introduce a record with the same
                    // name as a type that protects an existing link.
                    merged.retain_field(&schema, f, true)?;
                }
                if merged == prev {
                    continue;
                }
                schema = merged;
            }
            prior = Some(prev);
        }
        let rows = select(c, space, &Find { kind: kind.into(), ..Default::default() })?;
        if let Some(prior) = prior {
            schema.check_targets(&prior, &rows, Some(&origin))?;
            schema.retain_fields(c, kind, &prior, &rows, &origin)?;
            if schema == prior {
                continue;
            }
        }
        if implicit {
            save_columns(c, kind, &schema)?;
        } else {
            c.execute("insert into fields(kind,schema,app) values(?,?,?) on conflict(kind) do update set schema=excluded.schema", params![kind, serde_json::to_string(&schema)?, app])?;
            if r.own && old.is_none() {
                c.execute("delete from meta where name='otalk.builtin_links.'||?", [kind])?;
            }
        }
        for row in rows {
            validate(c, space, kind, &row.id, Some(&row.body))?;
        }
    }
    Ok(())
}

pub(crate) fn validate(c: &Connection, space: Space, kind: &str, id: &str, body: Option<&Value>) -> Result<()> {
    validate_group(c, space, kind, id, body, None)
}

type RecordIds = BTreeSet<(std::sync::Arc<str>, std::sync::Arc<str>)>;
pub(crate) fn validate_group(c: &Connection, space: Space, kind: &str, id: &str, body: Option<&Value>, pending: Option<&RecordIds>) -> Result<()> {
    validate_write(c, space, kind, id, body, pending, None)
}

pub(crate) fn validate_edit(c: &Connection, space: Space, kind: &str, id: &str, body: Option<&Value>, overrides: Option<&Map<String, Value>>) -> Result<()> {
    validate_write(c, space, kind, id, body, None, overrides)
}

fn validate_write(c: &Connection, space: Space, kind: &str, id: &str, body: Option<&Value>, pending: Option<&RecordIds>, overrides: Option<&Map<String, Value>>) -> Result<()> {
    ensure!(!id.is_empty() && id.len() <= 512 && !kind.is_empty(), "Invalid record identity.");
    let mut refs = BTreeSet::new();
    if let Some(body) = body {
        ensure!(body.is_object(), "Expected a record.");
        if let Some(schema) = load(c, kind)? {
            schema.check(&schema.fields, body, &mut refs)?;
            // Older stores can contain invalid overrides. Check only the submitted
            // fields so the owner can repair one field without fixing every meeting.
            let mut submitted = BTreeSet::new();
            if let Some(overrides) = overrides {
                for field in &schema.fields {
                    if let Some(value) = overrides.get(&field.name) {
                        ensure!(schema.accepts(&field.shape, value, &mut submitted)?, "Check the type of `{}`.", field.name);
                    }
                }
            }
            let days = schema.occurrence_links(body);
            let mut changed = None;
            for link @ (k, item) in refs.union(&days) {
                if (k == kind && item == id) || pending.is_some_and(|ids| ids.contains(&(k.as_str().into(), item.as_str().into()))) || one(c, space, k, item)?.flatten().is_some() {
                    continue;
                }
                // A missing link from an earlier release must not prevent
                // unrelated edits. Reject any new link to a missing record.
                if !submitted.contains(link) {
                    if changed.is_none() {
                        let before = one(c, space, kind, id)?.flatten().unwrap_or(Value::Null);
                        changed = Some(schema.checked_links(&before, body));
                    }
                    if changed.as_ref().is_some_and(|added| !added.contains(link)) {
                        continue;
                    }
                }
                bail!("The referenced {k} record does not exist.");
            }
            refs.extend(days);
        }
    } else if space.is_live() {
        let referenced = c.prepare_cached("select 1 from refs where target=?1 and item=?2 and (kind!=?1 or id!=?2)")?.exists(params![kind, id])?;
        ensure!(!referenced, "Another record refers to this one.");
    } else {
        let check = |k: &str, schema: Schema| -> Result<()> {
            if !schema.can_reference(Some(kind)) {
                return Ok(());
            }
            for row in select(c, space, &Find { kind: k.into(), ..Default::default() })? {
                if kind == k && id == &*row.id {
                    continue;
                }
                let mut links = BTreeSet::new();
                schema.check(&schema.fields, &row.body, &mut links)?;
                links.extend(schema.occurrence_links(&row.body));
                ensure!(!links.contains(&(kind.to_string(), id.to_string())), "Another record refers to this one.");
            }
            Ok(())
        };
        let mut kinds = c.prepare_cached("select kind,schema from fields")?;
        let rows = kinds.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut registered = BTreeSet::new();
        for row in rows {
            let (name, schema) = row?;
            check(&name, serde_json::from_str(&schema)?)?;
            registered.insert(name);
        }
        // A built-in kind has no stored schema until an app extends it.
        let types = &otalk_lang::library::library().types;
        for (index, record) in types.records.iter().enumerate() {
            if record.shared && !registered.contains(&*record.name) {
                check(&record.name, built_in(c, types, index as u16)?)?;
            }
        }
    }
    if space.is_live() {
        c.prepare_cached("delete from refs where kind=? and id=?")?.execute(params![kind, id])?;
        for (k, item) in refs {
            c.prepare_cached("insert into refs values(?,?,?,?)")?.execute(params![kind, id, k, item])?;
        }
    }
    Ok(())
}

impl Store {
    /// Check one stored kind without listing other collections or counting
    /// their records. A missing owner cannot authorize a selected preview.
    pub fn owns_public_kind(&self, app: i64, kind: &str) -> Result<bool> {
        if kind.starts_with("keep ") {
            return Ok(false);
        }
        self.read(|c| {
            Ok(c.prepare_cached(
                "select 1 from fields f join apps a on a.id=f.app
                 where a.id=? and f.kind=? and a.private=0 and a.removed is null and a.version>0",
            )?
            .exists(params![app, kind])?)
        })
    }

    /// Resolve a display type without counting all collections.
    pub fn fields_for(&self, kind: &str) -> Result<Vec<Field>> {
        self.read(|c| Ok(load(c, kind)?.unwrap_or_default().fields))
    }

    /// Only the profile owner can inspect unprojected schemas and app-private counts.
    pub fn inspect(&self, now: i64) -> Result<Vec<Kind>> {
        let names = self.read(|c| {
            let mut q = c.prepare_cached("select kind,app from fields union all select distinct kind,null from things where kind not in (select kind from fields) order by kind")?;
            Ok(q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        names
            .into_iter()
            .map(|(name, owner)| {
                let private = name.starts_with("keep ");
                let owner = owner.or_else(|| name.strip_prefix("keep ")?.parse().ok());
                let fields = self.fields_for(&name)?;
                let rules = self.rules(&name)?.into_iter().map(|(r, _)| r.code.to_string()).collect();
                let (readers, writers) = self.readers_and_writers(&name, now)?;
                let count = self.how_many(&name)?;
                Ok(Kind { name, owner, private, fields, rules, readers, writers, count })
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Column {
    pub name: String,
    pub shape: String,
    pub reads: Vec<Arc<str>>,
    pub writes: Vec<Arc<str>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mapping {
    /// Stable across package changes and reinstalls under the same ID.
    pub id: String,
    pub source_schema: String,
    pub target_schema: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Description {
    pub provider: String,
    pub collection: String,
    pub kind: String,
    pub version: i64,
    pub mapping: Option<Mapping>,
    pub fields: Vec<Column>,
    pub insert: bool,
    pub delete: bool,
}

impl crate::Door {
    /// Describe only the source fields this grant permits the app to read.
    pub fn describe(&self, kind: String, now: i64) -> Result<Description> {
        use crate::May;
        use otalk_lang::access::Access;
        let generation = self.store.gate_count();
        let alias: Arc<str> = kind.as_str().into();
        ensure!(self.may_now(&Access::Read(alias.clone()), now)? == May::Yes, "This app cannot read that kind.");
        let ready = &self.ready;
        let via = ready.vias.get(&alias).context("Unknown collection.")?;
        let writable = Access::Change(alias.clone());
        let allowed = self.may_now(&writable, now)? == May::Yes;
        let only = ready.program.needs.iter().find(|n| n.access == writable).and_then(|n| n.fields.as_ref());
        let mut fields = vec![];
        for name in ready.fields(&alias) {
            if self.check_fields(&kind, [&*name]).is_err() {
                continue;
            }
            let shape = crate::apps::field_type(&ready.program.types, &kind, &name);
            let reads = ready.yours(&alias, vec![name.clone()]);
            let writes = if allowed && only.is_none_or(|only| only.contains(&name)) { ready.writes(&alias, &name) } else { vec![] };
            fields.push(Column { name: name.to_string(), shape: ready.program.types.shape(&shape), reads, writes });
        }
        let insert = self.may_now(&Access::Add(alias.clone()), now)? == May::Yes;
        let delete = self.may_now(&Access::Delete(alias), now)? == May::Yes;
        let mapping = if via.lenses.is_empty() {
            None
        } else {
            let types = &ready.program.types;
            let target_schema = declared_fingerprint(types, types.record(&kind).context("Unknown kind.")?)?;
            let (origin, source) = self.store.read(|c| {
                let origin = c.query_row("select origin from apps where id=?", [ready.app], |r| r.get::<_, String>(0))?;
                let source = local_fingerprint(c, &via.kind)?.context("The source schema is missing.")?;
                Ok((origin, source))
            })?;
            let id = format!("{origin}/{kind}");
            Some(Mapping { id, source_schema: source, target_schema })
        };
        ensure!(self.store.gate_count() == generation, "Access has changed. Open the record again.");
        Ok(Description { mapping, provider: "local".into(), collection: via.kind.to_string(), kind, version: ready.version.id, fields, insert, delete })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_records_require_a_known_active_public_owner() -> Result<()> {
        let dir = tempfile::tempdir_in("/var/tmp")?;
        let db = Store::open(dir.path())?;
        let source = r#"app Hours {
            needs Entry read because "Show logged entries"
            view { for e in Entry.all() { Text(e.note) } }
        }
        kind Entry { note: Text }"#;
        let ready = db.bind("hours", crate::Parts { title: "Hours".into(), code: source.into(), ..Default::default() }, 0)?;
        let app = ready.app;
        assert!(db.owns_public_kind(app, "Entry")?);
        assert!(!db.owns_public_kind(app + 1, "Entry")?);
        assert!(!db.owns_public_kind(app, "Unknown")?);
        db.step(|c| {
            c.execute("insert into fields(kind,schema,app) values(?, '{}', ?)", params![crate::keeps(app), app])?;
            Ok(())
        })?;
        assert!(!db.owns_public_kind(app, &crate::keeps(app))?);
        db.step(|c| Ok(c.execute("update apps set private=1 where id=?", [app])?))?;
        assert!(!db.owns_public_kind(app, "Entry")?);
        db.step(|c| Ok(c.execute("update apps set private=0, removed=1 where id=?", [app])?))?;
        assert!(!db.owns_public_kind(app, "Entry")?);
        Ok(())
    }
}
