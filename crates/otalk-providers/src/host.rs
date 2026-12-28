//! The runtime gets the intersection of declared and approved fields.
//! Queries for unbound kinds continue through the app's local data host.

use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use otalk_lang::{Program, Span, access::Access, ast::BinOp};
use otalk_runtime::{Cause, Edit, Effect, Host, Query, Thing};
use serde_json::Value;

use crate::{Error, Preview, Principal, Projection, id};

impl Principal {
    pub fn for_program(app: &str, program: &Program) -> Self {
        Self { app: app.to_owned(), revision: revision(program), layer: None, caller: String::new() }
    }
}

fn revision(program: &Program) -> String {
    id((program.ends, program.source.as_ref()))
}

struct Unbound;
impl Host for Unbound {}

pub struct NativeHost {
    projection: Projection,
    fields: BTreeMap<&'static str, BTreeSet<String>>,
    origins: Vec<(Span, String)>,
    caller: String,
    layer: Option<String>,
    fallback: Box<dyn Host>,
}

impl NativeHost {
    pub fn new(program: &Program, projection: Projection) -> crate::Result<Self> {
        if revision(program) != projection.principal.revision {
            return Err(Error::Denied);
        }
        let mut fields = BTreeMap::new();
        for (&kind, grant) in &projection.sources {
            let need = program.needs.iter().find(|n| matches!(&n.access, Access::Read(name) if &**name == kind)).ok_or(Error::Denied)?;
            let record = program.types.records.iter().find(|r| r.shared && &*r.name == kind).ok_or(Error::Invalid)?;
            let mut allowed = BTreeSet::new();
            for field in &record.fields[..record.declared()] {
                if need.fields.as_ref().is_some_and(|names| !names.contains(&field.name)) {
                    continue;
                }
                if !grant.allows(&field.name) {
                    return Err(Error::Denied);
                }
                let expected = crate::schema::field_type(&field.name);
                if field.ty != expected {
                    return Err(Error::Invalid);
                }
                allowed.insert(field.name.to_string());
            }
            fields.insert(kind, allowed);
        }
        Ok(Self { projection, fields, origins: Vec::new(), caller: String::new(), layer: None, fallback: Box::new(Unbound) })
    }

    /// Use the byte ranges from the package manager's Effective::origins.
    pub fn origins<'a>(mut self, ranges: impl IntoIterator<Item = (Span, &'a str)>) -> Self {
        self.origins = ranges.into_iter().map(|(span, layer)| (span, layer.to_owned())).collect();
        self
    }

    pub fn with_fallback(mut self, local: Box<dyn Host>) -> Self {
        if self.origins.is_empty() {
            self.origins = local.origins();
        }
        self.fallback = local;
        self
    }

    /// Isolated actions see a frozen copy and their own staged writes.
    /// Drop the local host so the candidate cannot send offers or effects.
    pub fn preview(mut self, program: &Program) -> crate::Result<PreviewHost> {
        self.validate(program).map_err(|_| Error::Denied)?;
        self.fallback = Box::new(Unbound);
        let copy = self.projection.preview()?;
        let mut edits = BTreeMap::new();
        for need in &program.needs {
            let Access::Change(kind) = &need.access else { continue };
            if let Some(read) = self.fields.get(kind.as_ref()) {
                let mut fields = read.clone();
                if let Some(names) = &need.fields {
                    fields.retain(|field| names.iter().any(|n| n.as_ref() == field));
                }
                edits.insert(kind.clone(), fields);
            }
        }
        Ok(PreviewHost { host: self, copy, staged: None, edits })
    }

    fn check_scope(&self) -> crate::Result<()> {
        let expected = &self.projection.principal;
        if self.caller != expected.caller || self.layer != expected.layer {
            return Err(Error::Denied);
        }
        Ok(())
    }

    fn query_native(&self, query: &Query, allowed: &BTreeSet<String>, preview: Option<&Preview>) -> crate::Result<Vec<Thing>> {
        self.check_scope()?;
        let mut filters = Vec::new();
        for (field, op, _) in &query.filters {
            if !matches!(op, BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge) {
                return Err(Error::Invalid);
            }
            if &**field != "id" {
                if !allowed.contains(&**field) {
                    return Err(Error::Denied);
                }
                filters.push(field.as_ref());
            }
        }
        if query.between.is_some() && (!allowed.contains("start") || !allowed.contains("end")) {
            return Err(Error::Denied);
        }
        let mut rows = self.projection.select(&query.kind, query.get.as_deref(), query.between, &filters, preview)?;
        let grant = &self.projection.sources[query.kind.as_ref()];
        if allowed.len() != grant.0.kind.fields().len() {
            rows.sort_by(|a, b| a.id.cmp(&b.id));
        }
        let mut visible = Vec::new();
        for mut row in rows {
            let body = row.body.as_object_mut().ok_or(Error::Invalid)?;
            body.retain(|name, _| allowed.contains(name));
            if query.filters.iter().all(|(name, op, expected)| {
                let order = if &**name == "id" { expected.as_str().map(|s| row.id.as_str().cmp(s)) } else { body.get(name.as_ref()).and_then(|v| compare(v, expected)) };
                matches!(
                    (op, order),
                    (BinOp::Eq | BinOp::Le | BinOp::Ge, Some(Ordering::Equal))
                        | (BinOp::Lt | BinOp::Le | BinOp::Ne, Some(Ordering::Less))
                        | (BinOp::Gt | BinOp::Ge | BinOp::Ne, Some(Ordering::Greater))
                )
            }) {
                visible.push(Thing { id: row.id.into(), waiting: false, body: Arc::new(row.body) });
            }
        }
        match grant.access(|_| visible) {
            Err(Error::Denied) => Ok(Vec::new()),
            result => result,
        }
    }
}

fn compare(value: &Value, expected: &Value) -> Option<Ordering> {
    match (value, expected) {
        (Value::String(a), Value::String(b)) => Some(a.cmp(b)),
        (Value::Bool(a), Value::Bool(b)) => Some(a.cmp(b)),
        (Value::Array(a), Value::Array(b)) => {
            for (left, right) in a.iter().zip(b) {
                let order = compare(left, right)?;
                if order != Ordering::Equal {
                    return Some(order);
                }
            }
            Some(a.len().cmp(&b.len()))
        }
        (Value::Number(a), Value::Number(b)) => Some(a.as_i64()?.cmp(&b.as_i64()?)),
        _ => None,
    }
}

impl Host for NativeHost {
    fn origins(&self) -> Vec<(Span, String)> {
        self.origins.clone()
    }

    fn validate(&self, program: &Program) -> Result<(), String> {
        let local = self.fallback.origins();
        if (!local.is_empty() && local != self.origins) || self.projection.principal.revision != revision(program) {
            return Err(Error::Denied.to_string());
        }
        self.fallback.validate(program)
    }

    fn source(&mut self, stack: &[Span]) -> Result<(), String> {
        self.layer = None;
        for at in stack {
            for (_, origin) in self.origins.iter().filter(|(r, _)| r.start <= at.start && at.start < r.end) {
                if self.layer.as_ref().is_some_and(|l| l != origin) {
                    return Err(Error::Denied.to_string());
                }
                self.layer = Some(origin.clone());
            }
        }
        self.fallback.source(stack)
    }

    fn caller(&mut self, caller: Option<&str>) {
        self.caller = caller.unwrap_or_default().to_owned();
        self.fallback.caller(caller);
    }

    fn query(&mut self, query: &Query) -> Result<Vec<Thing>, String> {
        match self.fields.get(query.kind.as_ref()) {
            Some(fields) => self.query_native(query, fields, None).map_err(|e| e.to_string()),
            None => self.fallback.query(query),
        }
    }

    fn edit(&mut self, edit: Edit, cause: &Cause) -> Result<String, String> {
        let kind = match &edit {
            Edit::Add { kind, .. } | Edit::Delete { kind, .. } | Edit::Change { kind, .. } => kind,
        };
        if self.fields.contains_key(kind.as_ref()) {
            return Err(Error::ReadOnly.to_string());
        }
        self.fallback.edit(edit, cause)
    }

    fn begin(&mut self, action: u64) -> Result<(), String> {
        self.fallback.begin(action)
    }
    fn commit(&mut self) -> Result<(), String> {
        self.fallback.commit()
    }
    fn rollback(&mut self) {
        self.fallback.rollback();
    }
    fn clock(&mut self, now: i64) {
        self.fallback.clock(now);
    }
    fn kept(&mut self, name: &str, shape: &str) -> Result<Option<Value>, String> {
        self.fallback.kept(name, shape)
    }
    fn keep(&mut self, name: &str, shape: &str, value: Value) -> Result<(), String> {
        self.fallback.keep(name, shape, value)
    }
    fn ask(&mut self, app: &str, offer: &str, args: &[Value]) -> Result<Value, String> {
        self.fallback.ask(app, offer, args)
    }
    fn offer(&mut self, app: &str, offer: &str, args: &[Value], cause: &Cause) -> Result<(), String> {
        self.fallback.offer(app, offer, args, cause)
    }
    fn effect(&mut self, effect: Effect, cause: &Cause) -> Result<(), String> {
        self.fallback.effect(effect, cause)
    }
}

/// A preview never delegates to the live host. Each turn starts from the
/// last successful copy. A failed action drops the trial rows.
pub struct PreviewHost {
    host: NativeHost,
    copy: Preview,
    staged: Option<Preview>,
    edits: BTreeMap<Arc<str>, BTreeSet<String>>,
}

impl Host for PreviewHost {
    fn isolated(&self) -> bool {
        true
    }

    fn origins(&self) -> Vec<(Span, String)> {
        self.host.origins.clone()
    }

    fn validate(&self, program: &Program) -> Result<(), String> {
        self.host.validate(program)
    }

    fn source(&mut self, stack: &[Span]) -> Result<(), String> {
        self.host.source(stack)
    }

    fn caller(&mut self, caller: Option<&str>) {
        self.host.caller(caller);
    }

    fn begin(&mut self, _action: u64) -> Result<(), String> {
        if self.staged.is_some() {
            return Err(Error::Conflict.to_string());
        }
        self.staged = Some(self.copy.fork().map_err(|e| e.to_string())?);
        Ok(())
    }

    fn rollback(&mut self) {
        self.staged = None;
    }

    fn commit(&mut self) -> Result<(), String> {
        self.copy = self.staged.take().ok_or_else(|| Error::Conflict.to_string())?;
        Ok(())
    }

    fn query(&mut self, query: &Query) -> Result<Vec<Thing>, String> {
        let fields = self.host.fields.get(query.kind.as_ref()).ok_or_else(|| Error::Denied.to_string())?;
        let copy = self.staged.as_ref().unwrap_or(&self.copy);
        self.host.query_native(query, fields, Some(copy)).map_err(|e| e.to_string())
    }

    fn edit(&mut self, edit: Edit, _cause: &Cause) -> Result<String, String> {
        self.host.check_scope().map_err(|e| e.to_string())?;
        let Edit::Change { kind, id, fields } = edit else { return Err(Error::ReadOnly.to_string()) };
        let allowed = self.edits.get(&kind).ok_or_else(|| Error::Denied.to_string())?;
        let mut patch = serde_json::Map::new();
        for (field, value) in fields {
            if !allowed.contains(field.as_ref()) || patch.insert(field.to_string(), value).is_some() {
                return Err(Error::Denied.to_string());
            }
        }
        let copy = self.staged.as_mut().ok_or_else(|| Error::Conflict.to_string())?;
        copy.simulate(&kind, &id, &Value::Object(patch)).map_err(|e| e.to_string())?;
        Ok(id.to_string())
    }
}
