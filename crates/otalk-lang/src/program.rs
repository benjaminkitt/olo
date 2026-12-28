//! Compiled app bundle ready for execution in `otalk-runtime`.

use std::sync::Arc;

use crate::check::{About, Check, Checked, Global, Inputs, Interface, Keep, Need, Offer, On, Setting, check};
use crate::emit::{Code, Tables, emit};
use crate::facts::{Facts, facts};
use crate::files;
use crate::lens::Lens;
use crate::problem::{Problem, Span};
use crate::types::Types;

#[derive(Clone, Debug, Default)]
pub struct Program {
    pub name: Arc<str>,
    pub about: About,
    pub types: Types,
    pub needs: Vec<Need>,
    pub globals: Vec<Global>,
    /// Topological initialization order for app state globals.
    pub order: Vec<u16>,
    pub settings: Vec<Setting>,
    pub keeps: Vec<Keep>,
    pub funcs: Vec<Code>,
    pub tables: Tables,
    pub ons: Vec<On>,
    pub view: Option<u32>,
    pub busy: Option<u32>,
    pub menus: Option<u32>,
    /// File extensions this app opens by default.
    pub opens: Vec<Arc<str>>,
    /// Additional file extensions this app can open via "Open with".
    pub also: Vec<Arc<str>>,
    /// Types referenced by `to_text`/`from_text` calls for runtime serialization.
    pub told: Vec<crate::types::Type>,
    pub checks: Vec<Check>,
    pub offers: Vec<Offer>,
    /// Direct providers in the order used to assign this program's type indices.
    pub dependencies: Vec<Arc<str>>,
    pub from_others: Vec<(Arc<str>, Offer)>,
    pub(crate) imports: crate::offers::Imports,
    pub brings: Vec<u16>,
    pub lenses: Vec<Lens>,
    pub facts: Facts,
    /// Resolved references, in the same order as `funcs`.
    pub uses: Vec<crate::check::Uses>,
    /// Package-local IDs for declarations. Closures refer to their owner.
    pub declarations: Vec<crate::index::Declaration>,
    pub(crate) symbols: crate::symbols::Symbols,
    /// Spec line IDs implemented by each function.
    pub lines: Vec<Vec<Arc<str>>>,
    /// Combined app and check source retained for error reporting and source locations.
    pub source: Arc<str>,
    /// Byte offset where app code ends and check code begins.
    pub ends: usize,
}

impl Program {
    /// Look up an exact expression in the compiled source. This lets a
    /// host bind a format to a value without building an editor index.
    pub fn expression_type(&self, at: Span) -> Option<&crate::types::Type> {
        self.symbols.expressions.iter().find_map(|(span, ty)| (*span == at).then_some(ty))
    }

    /// Formats a byte offset as "line 12" (or "line 12 of cells.otalk" in multi-file apps).
    pub fn place(&self, at: usize) -> String {
        let code = &self.source[..self.ends.min(self.source.len())];
        if at > code.len() && code.len() < self.source.len() {
            let (piece, line) = files::place(&self.source[code.len() + 1..], files::CHECKS, at - code.len() - 1);
            return format!("line {line} of {}", piece.name);
        }
        let (piece, line) = files::place(code, files::APP, at);
        if files::split(code, files::APP).len() == 1 { format!("line {line}") } else { format!("line {line} of {}", piece.name) }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Failed {
    pub problems: Vec<Problem>,
    /// Byte offset where check code begins in the diagnostic source buffer.
    pub checks_from: usize,
    pub source: String,
}

impl Failed {
    /// Formats all compiler problems for the author.
    pub fn show(&self) -> String {
        let one = |p: &Problem| {
            let at = p.at.start as usize;
            let in_checks = at > self.checks_from;
            let (base, main) = if in_checks { (self.checks_from + 1, files::CHECKS) } else { (0, files::APP) };
            let text = if in_checks { &self.source[base..] } else { &self.source[..self.checks_from] };
            // Compute line numbers relative to the virtual file containing `at`.
            let (piece, _) = files::place(text, main, at - base);
            let from = base + piece.from;
            let back = |s: Span| Span::new((s.start as usize).max(from) - from, (s.end as usize).max(from) - from);
            let mut p = p.clone();
            p.at = back(p.at);
            p.fix = p.fix.map(|mut f| {
                f.at = back(f.at);
                f
            });
            let said = p.show(piece.text);
            match (in_checks, piece.name == main) {
                (true, true) => format!("in the checks, {said}"),
                (false, true) if files::split(text, main).len() == 1 => said,
                _ => format!("in {}, {said}", piece.name),
            }
        };
        self.problems.iter().map(one).collect::<Vec<_>>().join("\n")
    }
}

impl Program {
    /// Returns spec line IDs attributed to `func` (closures inherit their enclosing function's
    /// lines).
    pub fn lines_of(&self, func: u32) -> Vec<Arc<str>> {
        let own = self.lines.get(func as usize).filter(|l| !l.is_empty());
        if let Some(l) = own {
            return l.clone();
        }
        let Some(at) = self.funcs.get(func as usize).map(|f| f.at) else { return vec![] };
        let around = self.funcs.iter().zip(&self.lines);
        let around = around.filter(|(f, l)| !l.is_empty() && f.at.start <= at.start && f.at.end >= at.end);
        around.min_by_key(|(f, _)| f.at.end - f.at.start).map(|(_, l)| l.clone()).unwrap_or_default()
    }
}

pub(crate) fn whole(inputs: &Inputs<'_>) -> String {
    files::joined(inputs.app, inputs.checks)
}

pub fn compile(inputs: Inputs<'_>) -> Result<Program, Failed> {
    let source = whole(&inputs);
    let ends = inputs.app.len();
    if source.len() > 2_000_000 {
        let problems = vec![Problem::new(Span::default(), "The code is too long.")];
        return Err(Failed { problems, checks_from: inputs.app.len(), source });
    }
    let file = crate::Compiler::default().parse(inputs, &source, || Ok(()))?;
    let (checked, problems, checks_from) = crate::check::check_file(inputs, &source, &file, Vec::new());
    if !problems.is_empty() {
        return Err(Failed { problems, checks_from, source });
    }
    let facts = facts(&checked, &source);
    let (funcs, tables) = emit(&checked);
    validated(assemble(checked, source, ends, facts, funcs, tables, inputs.others))
}

pub(crate) fn validated(program: Program) -> Result<Program, Failed> {
    if let Err(p) = program.validate() {
        return Err(Failed { problems: vec![p], checks_from: program.ends, source: program.source.to_string() });
    }
    Ok(program)
}

pub(crate) fn assemble(c: Checked, source: String, ends: usize, facts: Facts, funcs: Vec<Code>, tables: Tables, others: &[Interface]) -> Program {
    let order = crate::facts::order(&c).unwrap_or_else(|_| (0..c.globals.len() as u16).collect());
    Program {
        ends,
        name: c.name,
        about: c.about,
        types: c.types,
        imports: crate::offers::imports(&c.needs, others),
        needs: c.needs,
        order,
        globals: c.globals,
        settings: c.settings,
        keeps: c.keeps,
        funcs,
        tables,
        ons: c.ons,
        view: c.view,
        busy: c.busy,
        menus: c.menus,
        opens: c.opens,
        also: c.also,
        told: c.told,
        checks: c.checks,
        offers: c.offers,
        dependencies: others.iter().map(|i| i.app.clone()).collect(),
        from_others: c.from_others,
        brings: c.brings,
        lenses: c.lenses,
        facts,
        uses: c.uses,
        declarations: c.declarations,
        symbols: c.symbols,
        lines: c.lines,
        source: source.into(),
    }
}

/// Extracts an app's exported offers statically without resolving its external dependencies.
pub fn interface_of(app: &str) -> Interface {
    let (c, ..) = check(Inputs { app, ..Inputs::default() });
    Interface { app: c.name, offers: c.offers, types: c.types }
}

/// Extracts all `needs` accesses declared by an app without compiling its bodies.
pub fn accesses_of(app: &str) -> Vec<crate::access::Access> {
    needs_of(app).into_iter().map(|n| n.0).collect()
}

/// Extracts all `needs` accesses along with any field-level read restrictions.
pub fn needs_of(app: &str) -> Vec<(crate::access::Access, Option<Vec<Arc<str>>>)> {
    check(Inputs { app, ..Inputs::default() }).0.needs.into_iter().map(|n| (n.access, n.fields)).collect()
}

/// Returns names of other apps this app imports offers from.
pub fn uses_apps(app: &str) -> Vec<Arc<str>> {
    let needs = crate::parse::parse(app).0.app.map(|a| a.needs).unwrap_or_default();
    let mut out: Vec<Arc<str>> = Vec::new();
    for n in needs {
        if let crate::ast::NeedWhat::App(app, _) = n.what
            && !out.contains(&app.text)
        {
            out.push(app.text);
        }
    }
    out
}

impl Program {
    /// Builds the exported offer interface other apps compile against.
    pub fn interface(&self) -> Interface {
        Interface { app: self.name.clone(), offers: self.offers.clone(), types: self.types.clone() }
    }

    /// Returns true if the compiled app calls stdlib function `key` anywhere.
    pub fn calls(&self, key: &str) -> bool {
        let all = &crate::library::library().entries;
        self.tables.used.iter().any(|id| all[*id as usize].key == key)
    }

    pub fn global(&self, name: &str) -> Option<u16> {
        self.globals.iter().position(|g| &*g.name == name).map(|i| i as u16)
    }
}
