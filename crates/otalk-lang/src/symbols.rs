//! Editor metadata stays separate from bytecode, stable IDs and access checks.
//! Captures refer back to the declaration even when the VM allocates a new slot.

use crate::source::Offsets;
use crate::{Definition, Program, SourceMap, Span, types::Type};
use std::{collections::HashMap, sync::Arc};

#[derive(Clone, Debug, Default)]
pub(crate) struct Symbols {
    pub locals: Vec<Local>,
    pub expressions: Vec<(Span, Type)>,
}

#[derive(Clone, Debug)]
pub(crate) struct Local {
    pub at: Span,
    pub scope: Span,
    pub name: Arc<str>,
    pub ty: Type,
    pub kind: &'static str,
    pub uses: Vec<Span>,
}

#[derive(Clone, Debug)]
pub(crate) struct Lookup {
    offsets: Offsets,
    app_end: usize,
    inline_checks: Vec<Span>,
    locals: Vec<(Span, Definition)>,
    expressions: Vec<(Span, usize)>,
    types: Vec<String>,
}

impl Lookup {
    pub fn new(p: &Program, map: &SourceMap<'_>) -> Self {
        let mut locals = Vec::new();
        for l in &p.symbols.locals {
            let mut uses = l.uses.clone();
            uses.sort_unstable_by_key(|s| (s.start, s.end));
            uses.dedup();
            let definition = Definition {
                id: format!("local:{}", l.at.start),
                name: l.name.to_string(),
                kind: l.kind.into(),
                ty: p.types.show(&l.ty),
                at: map.locate(l.at),
                references: uses.into_iter().map(|s| map.locate(s)).collect(),
                fingerprint: crate::facts::fingerprint([l.at.of(&p.source)]),
                dependencies: Vec::new(),
            };
            locals.push((l.scope, definition));
        }
        let mut types = Vec::new();
        let mut ids = HashMap::new();
        let mut expressions = Vec::with_capacity(p.symbols.expressions.len());
        for (at, ty) in &p.symbols.expressions {
            let i = *ids.entry(ty).or_insert_with(|| {
                types.push(p.types.show(ty));
                types.len() - 1
            });
            expressions.push((*at, i));
        }
        let inline_checks = p.checks.iter().map(|check| check.at).filter(|at| (at.start as usize) < p.ends).collect();
        Self { offsets: map.offsets(), app_end: p.ends, inline_checks, locals, expressions, types }
    }

    // App files and layers can both contain inline checks.
    pub fn in_checks(&self, file: &str, byte: usize) -> bool {
        if !file.starts_with("layers/") && crate::files::is_checks(file) {
            return true;
        }
        // A caret can sit after the last byte of a check.
        let pos = self.offsets.byte(file, byte).or_else(|| self.offsets.byte(file, byte.checked_sub(1)?));
        pos.is_some_and(|p| p as usize > self.app_end || self.inline_checks.iter().any(|at| (at.start..at.end).contains(&p)))
    }

    // Definitions use editable file positions. Type and scope ranges use
    // the compiled byte even when the editor shows a generated name.
    pub fn position<'a>(&'a self, file: &'a str, byte: usize) -> (&'a str, usize, Option<u32>) {
        let pos = self.offsets.byte(file, byte);
        if !file.starts_with("layers/")
            && let Some((layer, original)) = pos.and_then(|p| self.offsets.editable_at(p))
        {
            return (layer, original, pos);
        }
        (file, byte, pos)
    }

    pub fn local_at(&self, file: &str, byte: usize) -> Option<&Definition> {
        let matches = |at: &crate::Location| at.file == file && (at.start.byte..at.end.byte).contains(&byte);
        self.locals.iter().map(|(_, def)| def).find(|d| matches(&d.at) || d.references.iter().any(matches))
    }

    pub fn local(&self, id: &str) -> Option<&Definition> {
        self.locals.iter().map(|(_, d)| d).find(|d| d.id == id)
    }

    pub fn type_at(&self, file: &str, byte: usize) -> Option<&str> {
        let (file, byte, pos) = self.position(file, byte);
        if let Some(local) = self.local_at(file, byte) {
            return Some(&local.ty);
        }
        let pos = pos?;
        self.expressions.iter().filter(|(span, _)| (span.start..span.end).contains(&pos)).min_by_key(|(span, _)| span.end - span.start).map(|(_, i)| self.types[*i].as_str())
    }

    pub fn names<'a>(&'a self, file: &'a str, byte: usize, prefix: &'a str) -> impl Iterator<Item = String> + 'a {
        let (file, _, pos) = self.position(file, byte);
        self.locals
            .iter()
            .filter(move |(scope, d)| pos.is_some_and(|p| (scope.start..scope.end).contains(&p)) && d.name.starts_with(prefix) && (d.at.file == file || d.kind == "parameter"))
            .map(|(_, d)| d.name.clone())
    }
}
