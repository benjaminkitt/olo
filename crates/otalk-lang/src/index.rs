//! Declarations and use sites resolved by the type checker.

use crate::ast::{self, Sort};
use crate::check::{Checked, GlobalKind};
use crate::{Problem, Span};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Target {
    Function(u32),
    Global(u16),
    Record(u16),
    Enum(u16),
    Lens(u16),
    Import(u16),
}

#[derive(Clone, Debug)]
pub struct Declaration {
    pub id: String,
    pub name: String,
    pub kind: &'static str,
    pub at: Span,
    pub target: Target,
}

pub(crate) fn declarations(c: &Checked, file: &ast::File, source: &str, problems: &mut Vec<Problem>) -> Vec<Declaration> {
    let mut declarations = Vec::new();
    // An extended function and the helper it calls can share one block.
    // Only the last declaration in that block owns the published ID.
    let mut markers = BTreeMap::new();
    let mut start = None;
    let mut offset = 0;
    let mut seen = BTreeSet::new();
    for line in source.split_inclusive('\n') {
        let text = line.trim();
        if let Some(id) = text.strip_prefix("// @id ") {
            let id = id.trim();
            if !seen.insert(id) {
                problems.push(Problem::new(Span::new(offset, offset + text.len()), format!("The definition ID `{id}` is already in use.")));
            }
            start = Some((offset, id));
        } else if text == "// @end"
            && let Some((from, id)) = start.take()
        {
            markers.insert(from as u32, (offset as u32, id));
        }
        offset += line.len();
    }

    let mut add = |name: &str, kind: &'static str, at: Span, target: Target| {
        let id = match target {
            Target::Global(_) => format!("{kind}:{name}"),
            Target::Function(_) if kind == "check" => format!("check:{name}"),
            Target::Function(_) => name.to_string(),
            _ => format!("{kind}:{name}"),
        };
        declarations.push(Declaration { id, name: name.into(), kind, at, target });
    };
    for (g, global) in c.globals.iter().enumerate().filter(|(_, g)| !g.own) {
        let kind = match global.kind {
            GlobalKind::State => "state",
            GlobalKind::Setting => "setting",
            GlobalKind::Keep => "keep",
            GlobalKind::Let => "let",
        };
        add(&global.name, kind, global.at, Target::Global(g as u16));
    }
    let mut functions: BTreeMap<u32, (&str, Option<&str>)> = BTreeMap::new();
    for f in &file.fns {
        functions.insert(f.at.start, (&f.name, None));
    }
    for (kind, records) in [("kind", &file.kinds), ("record", &file.records), ("extend", &file.extends)] {
        for r in records {
            if let Some(index) = c.types.record(&r.name) {
                add(&r.name, kind, r.at, Target::Record(index));
            }
            for f in &r.fns {
                functions.insert(f.at.start, (&f.name, Some(&r.name)));
            }
        }
    }
    for e in &file.enums {
        if let Some(index) = c.types.enumeration(&e.name) {
            add(&e.name, "enum", e.at, Target::Enum(index));
        }
        for f in &e.fns {
            functions.insert(f.at.start, (&f.name, Some(&e.name)));
        }
    }
    for (n, l) in file.lenses.iter().enumerate() {
        add(&l.name, "lens", l.at, Target::Lens(n as u16));
    }
    for (n, (app, offer)) in c.from_others.iter().enumerate() {
        if let Some(need) = c.needs.iter().find(|n| matches!(&n.access,crate::access::Access::App(a,o) if a == app && *o==offer.name)) {
            add(&format!("{app}.{}", offer.name), "import", need.at, Target::Import(n as u16));
        }
    }
    for (f, func) in c.funcs.iter().enumerate() {
        let f = f as u32;
        let target = Target::Function(f);
        if c.view == Some(f) || c.menus == Some(f) || c.busy == Some(f) {
            add(&func.name, func.sort.word(), func.at, target);
        } else if c.ons.iter().any(|on| on.body == f) {
            add(&func.name, "handler", func.at, target);
        } else if let Some(check) = c.checks.iter().find(|check| check.body == f) {
            add(&format!("{}:{}", check.line, check.how), "check", func.at, target);
        } else if let Some((name, owner)) = functions.get(&func.at.start)
            && *name == &*func.name
        {
            let kind = if c.offers.iter().any(|o| o.func == f) {
                "offer"
            } else if func.sort == Sort::Check {
                "check helper"
            } else {
                func.sort.word()
            };
            let name = if let Some(owner) = owner {
                format!("{owner}.{name}")
            } else if kind == "check helper" {
                format!("checks.{name}")
            } else {
                name.to_string()
            };
            add(&name, kind, func.at, target);
        }
    }
    declarations.sort_by_key(|d| d.at.start);
    for (from, (end, id)) in markers.iter().rev() {
        let i = declarations.partition_point(|d| d.at.start < *end);
        let first = declarations.partition_point(|d| d.at.start < *from);
        if let Some(d) = declarations[first..i].iter_mut().max_by_key(|d| d.at.end) {
            d.id = (*id).into();
        }
    }
    let mut ids = BTreeSet::new();
    for d in &mut declarations {
        if !ids.insert(d.id.clone()) {
            if matches!(d.kind, "handler" | "extend") {
                let id = &d.id;
                d.id = (2..).map(|n| format!("{id}:{n}")).find(|s| ids.insert(s.clone())).unwrap();
            } else {
                problems.push(Problem::new(d.at, format!("Use a distinct ID for `{}`. Another declaration uses `{}`.", d.name, d.id)));
            }
        }
    }
    declarations
}

use crate::emit::Op;
use crate::facts::{fingerprint, plain};
use crate::types::Type;
use crate::{Diagnostic, Location, Program, SourceMap};
use serde::Serialize;

#[derive(Clone, Debug, Serialize)]
pub struct Definition {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub ty: String,
    pub at: Location,
    pub dependencies: Vec<String>,
    pub references: Vec<Location>,
    pub fingerprint: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Rule {
    pub definitions: Vec<String>,
    pub checks: Vec<usize>,
    pub accesses: Vec<String>,
    pub fingerprint: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct CheckInfo {
    pub rule: String,
    pub name: String,
    pub at: Location,
    pub fingerprint: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct SettingInfo {
    pub ty: String,
    pub choices: String,
    pub step: Option<f64>,
    pub default: String,
    pub effect: Option<String>,
    pub rules: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Request {
    pub operation: String,
    pub reason: String,
    pub fields: Option<Vec<String>>,
    pub declared: Location,
    pub uses: Vec<Location>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SourceIndex {
    pub package: String,
    pub revision: String,
    pub definitions: Vec<Definition>,
    pub rules: BTreeMap<String, Rule>,
    pub checks: Vec<CheckInfo>,
    pub settings: BTreeMap<String, SettingInfo>,
    pub requests: Vec<Request>,
    #[serde(skip)]
    lookup: crate::symbols::Lookup,
    #[serde(skip)]
    enum_cases: BTreeMap<Arc<str>, Vec<Arc<str>>>,
    #[serde(skip)]
    schema: u64,
    #[serde(skip)]
    uncertain: bool,
}

fn signature(program: &Program, target: Target) -> String {
    let types = &program.types;
    match target {
        Target::Function(i) => {
            let f = &program.funcs[i as usize];
            let inputs = f.inputs.iter().map(|t| types.show(t)).collect::<Vec<_>>();
            format!("({}) -> {}", inputs.join(", "), types.show(f.result.as_ref().unwrap_or(&Type::Nothing)))
        }
        Target::Global(i) => types.show(&program.globals[i as usize].ty),
        Target::Record(i) => types.shape(&Type::Record(i)),
        Target::Enum(i) => types.shape(&Type::Enum(i)),
        Target::Lens(i) => format!("{} from {}", program.lenses[i as usize].name, program.lenses[i as usize].from),
        Target::Import(i) => {
            let (app, offer) = &program.from_others[i as usize];
            program.imports[&**app][&*offer.name].clone()
        }
    }
}

fn dependencies(t: &Type, out: &mut BTreeSet<Target>) {
    match t {
        Type::Record(r) | Type::Id(r) => {
            out.insert(Target::Record(*r));
        }
        Type::Enum(e) => {
            out.insert(Target::Enum(*e));
        }
        Type::List(t) | Type::Option(t) => dependencies(t, out),
        Type::Map(k, v) => {
            dependencies(k, out);
            dependencies(v, out);
        }
        Type::Fn(params, result) => {
            for t in params.iter() {
                dependencies(t, out);
            }
            dependencies(result, out);
        }
        _ => {}
    }
}

fn functions(program: &Program, target: Target) -> Vec<u32> {
    let mut roots = Vec::new();
    match target {
        Target::Function(i) => {
            roots.push(i);
            if let Some(event) = program.ons.iter().find(|on| on.body == i) {
                roots.extend(event.when);
                roots.extend(event.every);
            }
        }
        Target::Global(i) => {
            roots.extend(program.globals[i as usize].init);
            if let Some(setting) = program.settings.iter().find(|s| s.global == i) {
                roots.extend(setting.effect);
                roots.extend(setting.reads);
                if let crate::check::Choices::List(f) = setting.choices {
                    roots.push(f);
                }
            }
            if let Some(keep) = program.keeps.iter().find(|k| k.global == i) {
                roots.extend(keep.limit);
                roots.extend(keep.convert.as_ref().map(|(_, f)| *f));
            }
        }
        Target::Record(i) => roots.extend(program.types.records[i as usize].fields.iter().filter_map(|f| f.default)),
        _ => {}
    }
    roots
}

/// A reader can change its result when a handler changes what it writes,
/// even if both the reader and the global initializer stay the same.
fn writers(program: &Program) -> Vec<BTreeSet<u32>> {
    let mut callers = vec![Vec::new(); program.uses.len()];
    let mut writers = vec![BTreeSet::new(); program.globals.len()];
    for (f, uses) in program.uses.iter().enumerate() {
        for &callee in &uses.calls {
            callers[callee as usize].push(f as u32);
        }
        for &g in &uses.writes {
            writers[g as usize].insert(f as u32);
        }
    }
    for set in &mut writers {
        let mut todo = set.iter().copied().collect::<Vec<_>>();
        while let Some(f) = todo.pop() {
            for &caller in &callers[f as usize] {
                if set.insert(caller) {
                    todo.push(caller);
                }
            }
        }
    }
    writers
}

fn closure(start: impl IntoIterator<Item = String>, defs: &[Definition], ids: &BTreeMap<String, usize>) -> Vec<String> {
    let mut todo = start.into_iter().collect::<Vec<_>>();
    let mut done = BTreeSet::new();
    while let Some(id) = todo.pop() {
        if !done.insert(id.clone()) {
            continue;
        }
        if let Some(&n) = ids.get(&id) {
            todo.extend(defs[n].dependencies.iter().cloned());
        }
    }
    done.into_iter().collect()
}

#[derive(Clone, Copy)]
enum Completion {
    Catalog,
    App,
    Checks,
}

impl SourceIndex {
    pub fn new(program: &Program, map: &SourceMap<'_>) -> Self {
        let locate = |s: Span| map.locate(s);
        let targets = program.declarations.iter().map(|d| (d.target, d.id.clone())).collect::<BTreeMap<_, _>>();
        let ids = program.declarations.iter().enumerate().map(|(n, d)| (d.id.clone(), n)).collect::<BTreeMap<_, _>>();
        let mut refs: BTreeMap<Target, Vec<Location>> = BTreeMap::new();
        for uses in &program.uses {
            for (target, at) in &uses.references {
                refs.entry(*target).or_default().push(locate(*at));
            }
        }
        let writers = writers(program);
        let mut definitions = Vec::new();
        let mut enum_cases = BTreeMap::new();
        let mut uncertain = false;
        for d in &program.declarations {
            let mut todo = functions(program, d.target);
            let mut seen = BTreeSet::new();
            let mut direct = BTreeSet::new();
            match d.target {
                Target::Enum(i) => {
                    let ty = &program.types.enums[i as usize];
                    enum_cases.insert(ty.name.clone(), ty.cases.iter().map(|(name, _)| name.clone()).collect());
                }
                Target::Record(i) => {
                    for field in &program.types.records[i as usize].fields {
                        dependencies(&field.ty, &mut direct);
                    }
                }
                Target::Global(i) => {
                    dependencies(&program.globals[i as usize].ty, &mut direct);
                    direct.extend(writers[i as usize].iter().copied().map(Target::Function));
                }
                Target::Lens(i) => {
                    let l = &program.lenses[i as usize];
                    for name in [&l.name, &l.from] {
                        if let Some(r) = program.types.record(name) {
                            direct.insert(Target::Record(r));
                        }
                    }
                }
                _ => {}
            }
            while let Some(i) = todo.pop() {
                if !seen.insert(i) {
                    continue;
                }
                let Some(uses) = program.uses.get(i as usize) else { continue };
                let f = &program.funcs[i as usize];
                for t in f.inputs.iter().chain(f.result.iter()) {
                    dependencies(t, &mut direct);
                }
                for callee in &uses.calls {
                    let target = Target::Function(*callee);
                    if targets.contains_key(&target) {
                        direct.insert(target);
                    } else {
                        todo.push(*callee);
                    }
                }
                direct.extend(uses.reads.iter().chain(&uses.writes).copied().map(Target::Global));
                for op in &f.ops {
                    match *op {
                        Op::Record(i) | Op::Add(i, _) | Op::Delete(i, _, _) | Op::Give(i) => {
                            direct.insert(Target::Record(i));
                        }
                        Op::Case(e, _) => {
                            direct.insert(Target::Enum(e));
                        }
                        Op::Change(k) => {
                            direct.insert(Target::Record(program.tables.changes[k as usize].kind));
                        }
                        Op::Query(k) => {
                            direct.insert(Target::Record(program.tables.queries[k as usize].kind));
                        }
                        Op::Offer(i, _) => {
                            direct.insert(Target::Import(i));
                        }
                        Op::CallValue(_) => uncertain = true,
                        _ => {}
                    }
                }
            }
            let ty = signature(program, d.target);
            let deps = direct.iter().filter_map(|t| targets.get(t).cloned()).collect();
            let hash = fingerprint([plain(d.at.of(&program.source)), ty.clone()]);
            definitions.push(Definition {
                id: d.id.clone(),
                name: d.name.clone(),
                kind: d.kind.into(),
                ty,
                at: locate(d.at),
                dependencies: deps,
                references: refs.remove(&d.target).unwrap_or_default(),
                fingerprint: hash,
            });
        }
        let hashes = |items: &[String]| items.iter().map(|id| format!("{id}:{}", definitions[ids[id]].fingerprint)).collect::<Vec<_>>();
        let mut checks = Vec::new();
        for c in &program.checks {
            let start = targets.get(&Target::Function(c.body)).cloned();
            let deps = closure(start, &definitions, &ids);
            let fingerprint = fingerprint(hashes(&deps));
            checks.push(CheckInfo { rule: c.line.to_string(), name: c.how.to_string(), at: locate(c.at), fingerprint });
        }
        let mut rules = BTreeMap::new();
        for (id, line) in &program.facts.lines {
            let roots = line.funcs.iter().map(|i| Target::Function(*i)).chain(line.globals.iter().map(|i| Target::Global(*i))).filter_map(|t| targets.get(&t).cloned());
            let deps = closure(roots, &definitions, &ids);
            let related = program.facts.accesses.iter().filter(|a| a.lines.contains(id));
            let accesses = related.clone().map(|a| a.need.access.to_string()).collect();
            let mut parts = hashes(&deps);
            parts.extend(related.map(|a| format!("{}:{}:{:?}", a.need.access, a.need.because, a.need.fields)));
            parts.push(line.fingerprint.to_string());
            let cases = checks.iter().enumerate().filter(|(_, c)| c.rule == **id).map(|(i, _)| i).collect();
            rules.insert(id.to_string(), Rule { definitions: deps, checks: cases, accesses, fingerprint: fingerprint(parts) });
        }
        let requests = program
            .facts
            .accesses
            .iter()
            .map(|a| Request {
                operation: a.need.access.to_string(),
                reason: a.need.because.to_string(),
                declared: locate(a.need.at),
                fields: a.need.fields.as_ref().map(|fields| fields.iter().map(ToString::to_string).collect()),
                uses: a.places.iter().copied().map(locate).collect(),
            })
            .collect();
        let src = |i: u32| program.funcs[i as usize].at.of(&program.source).to_owned();
        let settings = program
            .settings
            .iter()
            .map(|s| {
                use crate::check::Choices;
                let g = &program.globals[s.global as usize];
                let choices = match &s.choices {
                    Choices::Ints(lo, hi) => format!("{lo}...{hi}"),
                    Choices::Nums(lo, hi) => format!("{lo}...{hi}"),
                    Choices::Durations(lo, hi) => format!("{lo}ms...{hi}ms"),
                    Choices::List(i) => src(*i),
                    Choices::Any => match g.ty {
                        Type::Bool => "false, true".into(),
                        Type::Enum(i) => program.types.enums[i as usize].cases.iter().map(|(n, _)| format!(".{n}")).collect::<Vec<_>>().join(", "),
                        _ => program.types.show(&g.ty),
                    },
                };
                let rules = g.lines.iter().map(ToString::to_string).collect();
                (g.name.to_string(), SettingInfo { ty: program.types.show(&g.ty), choices, step: s.step, default: g.init.map(src).unwrap_or_default(), effect: s.effect.map(src), rules })
            })
            .collect();
        let schema = fingerprint(definitions.iter().filter(|d| matches!(&*d.kind, "record" | "kind" | "lens" | "enum" | "extend" | "import")).map(|d| format!("{}:{}", d.id, d.fingerprint)));
        Self {
            enum_cases,
            lookup: crate::symbols::Lookup::new(program, map),
            package: map.package.clone(),
            revision: map.revision.clone(),
            definitions,
            rules,
            checks,
            requests,
            settings,
            schema,
            uncertain,
        }
    }

    pub fn definition(&self, id: &str) -> Option<&Definition> {
        self.definitions.iter().find(|d| d.id == id).or_else(|| self.definitions.iter().find(|d| d.name == id)).or_else(|| self.lookup.local(id))
    }

    pub fn definition_at(&self, file: &str, byte: usize) -> Option<&Definition> {
        // A layer may add a control inside a view declared in the app.
        let (owner, offset, _) = self.lookup.position(file, byte);
        if owner != file
            && let Some(found) = self.definition_in(owner, offset)
        {
            return Some(found);
        }
        self.definition_in(file, byte)
    }

    fn definition_in(&self, file: &str, byte: usize) -> Option<&Definition> {
        if let Some(local) = self.lookup.local_at(file, byte) {
            return Some(local);
        }
        let contains = |at: &Location| at.file == file && (at.start.byte..at.end.byte).contains(&byte);
        self.definitions.iter().find(|d| d.references.iter().any(contains)).or_else(|| self.definitions.iter().filter(|d| contains(&d.at)).min_by_key(|d| d.at.end.byte - d.at.start.byte))
    }

    /// The narrowest expression under a file-local UTF-8 byte offset.
    pub fn type_at(&self, file: &str, byte: usize) -> Option<&str> {
        self.lookup.type_at(file, byte).or_else(|| self.definition_at(file, byte).map(|d| d.ty.as_str()))
    }

    pub fn complete_at(&self, file: &str, byte: usize, prefix: &str) -> Vec<String> {
        let scope = if self.lookup.in_checks(file, byte) { Completion::Checks } else { Completion::App };
        let mut names = self.candidates(prefix, scope);
        names.extend(self.lookup.names(file, byte, prefix));
        names.sort();
        names.dedup();
        names
    }

    pub fn complete(&self, prefix: &str) -> Vec<String> {
        self.candidates(prefix, Completion::Catalog)
    }

    // The catalog uses `checks.logTime` and `check click` to distinguish
    // checks from app functions. Authors call `logTime` and `click` in source.
    fn candidates(&self, prefix: &str, scope: Completion) -> Vec<String> {
        let mut names = self
            .definitions
            .iter()
            .filter_map(|d| {
                let name = match (scope, d.kind.as_str()) {
                    (_, "check") | (Completion::App, "check helper") => return None,
                    (Completion::Checks, "check helper") => d.name.strip_prefix("checks.")?,
                    _ => &d.name,
                };
                name.starts_with(prefix).then(|| name.to_owned())
            })
            .collect::<BTreeSet<_>>();
        names.extend(crate::guide::operations(prefix).into_iter().filter_map(|op| match (scope, op.context) {
            (Completion::App, "check") => None,
            (Completion::Checks, "check") => op.name.strip_prefix("check ").filter(|s| s.starts_with(prefix)).map(str::to_owned),
            _ => Some(op.name),
        }));
        let library = &crate::library::library().types.enums;
        if let Some((name, member)) = prefix.split_once('.') {
            let mut add = |case: &str| {
                if case.starts_with(member) {
                    names.insert(format!("{name}.{case}"));
                }
            };
            // The checker supplies .all unless the enum declares it.
            if let Some(cases) = self.enum_cases.get(name) {
                add("all");
                for case in cases {
                    add(case);
                }
            } else if let Some(ty) = library.iter().find(|ty| ty.name.as_ref() == name)
                && !self.definitions.iter().any(|d| d.name == name && matches!(d.kind.as_str(), "record" | "kind"))
            {
                add("all");
                for (case, _) in &ty.cases {
                    add(case);
                }
            }
        } else {
            names.extend(library.iter().filter(|ty| ty.name.starts_with(prefix)).map(|ty| ty.name.to_string()));
        }
        names.into_iter().collect()
    }

    pub fn invalidated(&self, before: &Self, check: usize) -> Option<&'static str> {
        let c = self.checks.get(check)?;
        if self.package != before.package {
            return Some("The package changed.");
        }
        if self.schema != before.schema {
            return Some("A record, lens or imported signature changed.");
        }
        let old = before.checks.iter().find(|o| o.rule == c.rule && o.name == c.name);
        if !old.is_some_and(|o| o.fingerprint == c.fingerprint) {
            return Some("The check or a helper changed.");
        }
        let Some(rule) = self.rules.get(&c.rule) else {
            return Some("The check has no matching rule.");
        };
        if !before.rules.get(&c.rule).is_some_and(|r| r.fingerprint == rule.fingerprint) {
            return Some("The rule, a dependency or its access changed.");
        }
        if (self.uncertain || before.uncertain) && self.definitions.iter().map(|d| d.fingerprint).ne(before.definitions.iter().map(|d| d.fingerprint)) {
            return Some("The app calls a function chosen at runtime.");
        }
        None
    }

    pub fn affected_checks(&self, before: &Self) -> Vec<usize> {
        (0..self.checks.len()).filter(|i| self.invalidated(before, *i).is_some()).collect()
    }

    pub fn validate(&self, text: &str) -> Vec<Diagnostic> {
        let map = SourceMap::single_file(&self.package, &self.revision, "spec.md", text);
        self.validate_spec(&otalk_spec::Spec::read_with_ranges(text), &map)
    }

    /// Use the spec's own source map when a layer contributes rules.
    pub fn validate_spec(&self, parsed: &otalk_spec::ParsedSpec, map: &SourceMap<'_>) -> Vec<Diagnostic> {
        let locate = |range: &std::ops::Range<usize>| map.locate(Span::new(range.start, range.end));
        let mut out = parsed.troubles_with_ranges().into_iter().map(|(at, problem)| Diagnostic::error(locate(&at), problem.0)).collect::<Vec<_>>();
        for (line, range) in parsed.rules() {
            let Some(id) = &range.id else {
                out.push(Diagnostic::error(locate(&range.bullet), format!("End the rule with a stable ID such as `{{{}}}`.", line.id)));
                continue;
            };
            if !self.rules.contains_key(&line.id) {
                out.push(Diagnostic::error(locate(id), format!("Tag a definition with `for line {}` or remove this rule.", line.id)));
            }
            for (_, name) in line.values() {
                if !self.settings.get(name).is_some_and(|s| s.rules.contains(&line.id)) {
                    out.push(Diagnostic::error(locate(id), format!("Link `{name}` to `{}` in its setting declaration.", line.id)));
                }
            }
        }
        let spec = parsed.spec();
        for (id, rule) in &self.rules {
            if spec.line(id).is_none() {
                let at = rule.definitions.iter().find_map(|def| self.definition(def).map(|d| d.at.clone())).unwrap_or_else(|| map.locate(Span::default()));
                out.push(Diagnostic::error(at, format!("Add a rule ending in `{{{id}}}` to spec.md.")));
            }
        }
        for c in &self.checks {
            if !self.rules.contains_key(&c.rule) || spec.line(&c.rule).is_none() {
                out.push(Diagnostic::error(c.at.clone(), format!("Check `{}` names a missing rule. Use an implemented rule ID.", c.name)));
            }
        }
        out
    }
}
