//! The cache lives on one compiler worker. Keep only the last set of
//! modules and function bodies. A removed module leaves no executable code.

use crate::ast::{File, Sort};
use crate::emit::{Code, Const, Op, Tables};
use crate::hir::Func;
use crate::lex::{Piece, Tok, Token, lex};
use crate::types::Types;
use crate::{Failed, Inputs, Interface, Problem, Program, Span, check, files};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

pub const COMPILER_VERSION: u32 = 1;
pub const HOST_API: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub compiler: u32,
    pub host: u32,
    pub architecture: String,
}

impl Default for Target {
    fn default() -> Self {
        Self { compiler: COMPILER_VERSION, host: HOST_API, architecture: std::env::consts::ARCH.into() }
    }
}

#[derive(Default, Clone, Debug, serde::Serialize)]
pub struct BuildStats {
    pub lexed: Vec<String>,
    pub parsed: Vec<String>,
    pub reused_files: Vec<String>,
    pub emitted: Vec<String>,
    pub reused: Vec<String>,
}

struct Module {
    source: String,
    tokens: Vec<Token>,
    syntax: Option<(usize, File)>,
}

struct Unit {
    body: Func,
    code: Code,
    tables: Tables,
}

#[derive(Default)]
pub struct Compiler {
    target: Target,
    imports: Vec<Interface>,
    types: Types,
    files: BTreeMap<String, Module>,
    units: HashMap<(Arc<str>, usize), Unit>,
    pub stats: BuildStats,
}

impl Compiler {
    pub fn with_target(target: Target) -> Self {
        Self { target, ..Default::default() }
    }

    pub fn compile(&mut self, inputs: Inputs<'_>) -> Result<Program, Failed> {
        self.cancellable(inputs, || false)
    }

    pub fn cancellable(&mut self, inputs: Inputs<'_>, cancelled: impl Fn() -> bool) -> Result<Program, Failed> {
        self.stats = BuildStats::default();
        let source = files::joined(inputs.app, inputs.checks);
        let checks_from = inputs.app.len();
        let error = |p| Failed { problems: vec![p], checks_from, source: source.clone() };
        let stop = || if cancelled() { Err(error(Problem::new(Span::default(), "Compilation cancelled."))) } else { Ok(()) };
        stop()?;
        if self.target.compiler != COMPILER_VERSION || self.target.host != HOST_API {
            return Err(error(Problem::new(Span::default(), "Unsupported otalk compiler or host API.")));
        }
        if source.len() > 2_000_000 {
            return Err(error(Problem::new(Span::default(), "The app and its checks exceed 2,000,000 bytes.")));
        }
        let file = self.parse(inputs, &source, stop)?;
        stop()?;
        let (mut c, problems, _) = check::check_file(inputs, &source, &file, Vec::new());
        if !problems.is_empty() {
            return Err(Failed { problems, checks_from, source });
        }
        stop()?;
        let facts = crate::facts::facts(&c, &source);
        let mut units = if self.imports == inputs.others && self.types == c.types {
            std::mem::take(&mut self.units)
        } else {
            self.units.clear();
            self.types = c.types.clone();
            self.imports = inputs.others.to_vec();
            HashMap::new()
        };
        let mut tables = Tables::default();
        let mut texts = HashMap::new();
        let mut funcs = Vec::with_capacity(c.funcs.len());
        let mut ordinals = HashMap::new();
        for mut body in std::mem::take(&mut c.funcs) {
            stop()?;
            let ordinal = ordinals.entry(body.name.clone()).or_insert(0);
            let key = (body.name.clone(), *ordinal);
            *ordinal += 1;
            let base = body.at.start;
            let relative = |at: &mut Span| shift(at, base.wrapping_neg());
            relative(&mut body.at);
            body.body.spans(&mut |at| relative(at));
            // Compare the actual typed tree, including imported symbols,
            // callee slots, capture layout and source maps. No hash collisions.
            let unit = if let Some(old) = units.remove(&key).filter(|old| old.body == body) {
                self.stats.reused.push(body.name.to_string());
                old
            } else {
                self.stats.emitted.push(body.name.to_string());
                let (code, tables) = crate::emit::emit_unit(&c, &body);
                Unit { body, code, tables }
            };
            funcs.push(link(&unit, base, &mut tables, &mut texts));
            self.units.insert(key, unit);
        }
        stop()?;
        let program = crate::program::assemble(c, source, checks_from, facts, funcs, tables, inputs.others);
        crate::program::validated(program)
    }
    /// Parse each module independently. A syntax error in one file cannot
    /// swallow the start of another. Moved modules keep their tokens but
    /// need a fresh syntax tree because its spans are package-relative.
    pub(crate) fn parse(&mut self, inputs: Inputs<'_>, source: &str, stop: impl Fn() -> Result<(), Failed>) -> Result<File, Failed> {
        let checks_from = inputs.app.len();
        let error = |p| Failed { problems: vec![p], checks_from, source: source.to_owned() };
        let mut old = std::mem::take(&mut self.files);
        let mut file = File::default();
        let mut token_count = 0;
        for (text, main, base) in [(inputs.app, files::APP, 0), (inputs.checks, files::CHECKS, checks_from + 1)] {
            if text.is_empty() && main == files::CHECKS {
                continue;
            }
            for piece in files::split(text, main) {
                stop()?;
                let offset = base + piece.from;
                if files::is_checks(piece.name) != (main == files::CHECKS) || self.files.contains_key(piece.name) {
                    return Err(error(Problem::new(Span::new(offset, offset), format!("Put `{}` once in its own module group.", piece.name))));
                }
                let mut unit = if let Some(unit) = old.remove(piece.name).filter(|m| m.source == piece.text) {
                    self.stats.reused_files.push(piece.name.to_owned());
                    unit
                } else {
                    self.stats.lexed.push(piece.name.to_owned());
                    let mut local = lex(piece.text).map_err(|mut p| {
                        shift(&mut p.at, offset as u32);
                        if let Some(fix) = &mut p.fix {
                            shift(&mut fix.at, offset as u32);
                        }
                        error(p)
                    })?;
                    local.pop();
                    Module { source: piece.text.into(), tokens: local, syntax: None }
                };
                token_count += unit.tokens.len();
                if token_count > 200_000 {
                    return Err(error(Problem::new(Span::new(offset, offset), "Split the package into smaller apps. It exceeds 200,000 tokens.")));
                }
                if unit.syntax.as_ref().is_none_or(|(base, _)| *base != offset) {
                    self.stats.parsed.push(piece.name.to_owned());
                    let mut tokens = Vec::with_capacity(unit.tokens.len() + 1);
                    for mut token in unit.tokens.iter().cloned() {
                        shift(&mut token.at, offset as u32);
                        if let Tok::Text(parts) = &mut token.tok {
                            for part in parts {
                                if let Piece::Code { at, .. } = part {
                                    *at += offset;
                                }
                            }
                        }
                        tokens.push(token);
                    }
                    let end = offset + piece.text.len();
                    tokens.push(Token { tok: Tok::End, at: Span::new(end, end), first: true });
                    let member = main == files::APP && piece.name != files::APP;
                    let beside = if member { offset..end } else { 0..0 };
                    let (part, problems) = crate::parse::parse_tokens(source, beside, tokens, member);
                    if !problems.is_empty() {
                        return Err(Failed { problems, checks_from, source: source.to_owned() });
                    }
                    if main == files::CHECKS
                        && (part.app.is_some()
                            || !part.kinds.is_empty()
                            || !part.extends.is_empty()
                            || !part.lenses.is_empty()
                            || !part.records.is_empty()
                            || !part.enums.is_empty()
                            || !part.lets.is_empty()
                            || part.fns.iter().any(|f| f.offer.is_some() || f.sort == Sort::View))
                    {
                        return Err(error(Problem::new(Span::new(offset, offset), "Put app definitions in a source module. Check files contain checks and their helper functions.")));
                    }
                    unit.syntax = Some((offset, part));
                }
                let part = unit.syntax.as_ref().unwrap().1.clone();
                if piece.name == files::APP {
                    file = part;
                } else {
                    append(&mut file, part).map_err(error)?;
                }
                self.files.insert(piece.name.into(), unit);
            }
        }

        Ok(file)
    }
}

fn append(file: &mut File, part: File) -> Result<(), Problem> {
    file.fns.extend(part.fns);
    file.lets.extend(part.lets);
    file.records.extend(part.records);
    file.kinds.extend(part.kinds);
    file.extends.extend(part.extends);
    file.enums.extend(part.enums);
    file.checks.extend(part.checks);
    file.lenses.extend(part.lenses);
    if let Some(extra) = part.app {
        let Some(app) = &mut file.app else {
            return Err(Problem::new(Span::default(), "Start app.otalk with `app Name { … }`."));
        };
        app.about.extend(extra.about);
        app.needs.extend(extra.needs);
        app.settings.extend(extra.settings);
        app.keeps.extend(extra.keeps);
        app.states.extend(extra.states);
        app.ons.extend(extra.ons);
        app.converts.extend(extra.converts);
        app.opens.extend(extra.opens);
        app.also.extend(extra.also);
        if let Some(view) = extra.view {
            if app.view.is_some() {
                return Err(Problem::new(view.0.at, "Give the second view a name."));
            }
            app.view = Some(view);
        }
        if let Some(menus) = extra.menus {
            if app.menus.is_some() {
                return Err(Problem::new(menus.2, "Combine the app's menus in one declaration."));
            }
            app.menus = Some(menus);
        }
        if let Some(busy) = extra.busy {
            if app.busy.is_some() {
                return Err(Problem::new(busy.at, "Combine the conditions in one `busy` declaration."));
            }
            app.busy = Some(busy);
        }
    }
    Ok(())
}

fn shift(span: &mut Span, by: u32) {
    span.start = span.start.wrapping_add(by);
    span.end = span.end.wrapping_add(by);
}

/// Rebase every pool index as if the emitter had visited the modules in
/// source order. A string or path shared across modules has one pool entry.
fn link(unit: &Unit, base: u32, out: &mut Tables, texts: &mut HashMap<Arc<str>, u32>) -> Code {
    let mut code = unit.code.clone();
    let local = &unit.tables;
    let constants = local
        .consts
        .iter()
        .map(|c| {
            let index = out.consts.len() as u32;
            if let Const::Text(t) = c {
                if let Some(n) = texts.get(t) {
                    return *n;
                }
                texts.insert(t.clone(), index);
            }
            out.consts.push(c.clone());
            index
        })
        .collect::<Vec<_>>();
    let paths = local
        .paths
        .iter()
        .map(|p| {
            if let Some(i) = out.paths.iter().rposition(|path| path == p) {
                return i as u32;
            }
            out.paths.push(p.clone());
            out.paths.len() as u32 - 1
        })
        .collect::<Vec<_>>();
    shift(&mut code.at, base);
    for (op, span) in code.ops.iter_mut().zip(&mut code.spans) {
        shift(span, base);
        match op {
            Op::Const(i) => *i = constants[*i as usize],
            Op::Get(i) | Op::Set(i) | Op::Update(i, _) | Op::Take(i) | Op::Count(i) | Op::LibOn(_, _, i) => *i = paths[*i as usize],
            Op::Element(i) => *i += out.elements.len() as u32,
            Op::Query(i) => *i += out.queries.len() as u32,
            Op::Change(i) => *i += out.changes.len() as u32,
            _ => {}
        }
    }
    out.elements.extend_from_slice(&local.elements);
    out.queries.extend_from_slice(&local.queries);
    out.changes.extend_from_slice(&local.changes);
    out.used.extend(&local.used);
    code
}
