//! Name resolution, type checking, and access validation producing a fully resolved HIR.

mod calls;
mod exprs;
mod stmts;
mod views;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use crate::access::{self, Access, PLAIN};
use crate::ast::{self, Block, Expr, ExprKind, File, NeedWhat, Sort};
use crate::hir::{E, Func, K, Local, S};
use crate::library::{Library, TYPE_NAMES, hidden_fields, library, resolve};
use crate::problem::{Problem, Span, closest};
use crate::types::{Enum, Field, Record, Type, Types};

/// Public signature of an offer exported by another app.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Interface {
    /// Source identifier of the offering app (such as `SundayWalk`).
    pub app: Arc<str>,
    pub offers: Vec<Offer>,
    pub types: Types,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Offer {
    pub name: Arc<str>,
    /// Plain-English description of the offer.
    pub about: Arc<str>,
    pub params: Vec<(Arc<str>, Type)>,
    pub result: Type,
    /// True if this offer performs an action and returns no value.
    pub acts: bool,
    pub func: u32,
}

/// Error message reported when a `needs` declaration omits `because`.
pub const NO_REASON: &str = "This permission has no reason.";

#[derive(Clone, Debug, PartialEq)]
pub struct Need {
    pub access: Access,
    /// Subset of fields this access is allowed to read (`None` means all).
    pub fields: Option<Vec<Arc<str>>>,
    pub because: Arc<str>,
    pub at: Span,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlobalKind {
    State,
    Keep,
    Setting,
    Let,
}

#[derive(Clone, Debug)]
pub struct Global {
    pub name: Arc<str>,
    pub ty: Type,
    pub kind: GlobalKind,
    pub init: Option<u32>,
    pub lines: Vec<Arc<str>>,
    pub at: Span,
    /// True for view-local `state` scoped to each view instance rather than the app.
    pub own: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Choices {
    /// Inclusive integer range for a setting.
    Ints(i64, i64),
    Nums(f64, f64),
    Durations(i64, i64),
    /// Function ID returning the allowed list of values.
    List(u32),
    /// Any valid value of the type (booleans or enum variants).
    Any,
}

#[derive(Clone, Debug)]
pub struct Setting {
    pub global: u16,
    pub choices: Choices,
    pub step: Option<f64>,
    /// Optional function ID generating a preview sentence for a chosen setting value.
    pub effect: Option<u32>,
    /// Optional function ID formatting a setting value for display in the spec line.
    pub reads: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct Keep {
    pub global: u16,
    pub about: Arc<str>,
    /// Optional function ID returning the maximum item limit.
    pub limit: Option<u32>,
    /// Previous stored type and migration function ID.
    pub convert: Option<(Type, u32)>,
}

#[derive(Clone, Debug)]
pub struct On {
    pub event: Arc<str>,
    pub kind: Option<u16>,
    pub every: Option<u32>,
    /// Global hotkeys that trigger this handler regardless of which app is focused.
    pub hotkeys: Vec<Arc<str>>,
    pub when: Option<u32>,
    pub body: u32,
    pub lines: Vec<Arc<str>>,
}

#[derive(Clone, Debug)]
pub struct Check {
    pub line: Arc<str>,
    pub how: Arc<str>,
    pub body: u32,
    pub at: Span,
}

/// Single call site in code that uses a declared access.
#[derive(Clone, Debug, PartialEq)]
pub struct Use {
    pub access: Access,
    pub at: Span,
    pub gives_reason: bool,
}

/// Summary of side effects and dependencies for one function.
#[derive(Clone, Debug, Default)]
pub struct Uses {
    pub access: Vec<Use>,
    pub calls: BTreeSet<u32>,
    pub references: Vec<(crate::index::Target, Span)>,
    /// An omitted argument runs at its call site. The source reference
    /// itself stays on the default expression for editor navigation.
    pub implicit: Vec<(crate::index::Target, Span)>,
    /// Read or write and declaration sites for a local, including captures.
    pub locals: Vec<(Span, Span)>,
    pub reads: BTreeSet<u16>,
    pub writes: BTreeSet<u16>,
    /// True if this function reads UI/app state like a check.
    pub looks: bool,
    /// True if this function triggers external effects beyond mutating local state.
    pub acts: bool,
}

#[derive(Clone, Debug, Default)]
pub struct About {
    pub title: Arc<str>,
    pub icon: Arc<str>,
    pub width: f64,
    pub height: f64,
    pub width_given: bool,
    pub height_given: bool,
    pub min_width: f64,
    pub min_height: f64,
    pub category: Arc<str>,
}

#[derive(Clone, Debug, Default)]
pub struct Checked {
    pub name: Arc<str>,
    pub about: About,
    pub types: Types,
    pub needs: Vec<Need>,
    pub globals: Vec<Global>,
    pub settings: Vec<Setting>,
    pub keeps: Vec<Keep>,
    pub funcs: Vec<Func>,
    pub uses: Vec<Uses>,
    pub declarations: Vec<crate::index::Declaration>,
    pub(crate) symbols: crate::symbols::Symbols,
    /// Spec line IDs implemented by each compiled function.
    pub lines: Vec<Vec<Arc<str>>>,
    pub ons: Vec<On>,
    pub view: Option<u32>,
    pub busy: Option<u32>,
    pub menus: Option<u32>,
    pub opens: Vec<Arc<str>>,
    pub also: Vec<Arc<str>>,
    /// Types passed to `to_text` and `from_text` so runtime serialization metadata is emitted.
    pub told: Vec<Type>,
    pub checks: Vec<Check>,
    pub offers: Vec<Offer>,
    /// Offers imported from other apps, ordered by internal index.
    pub from_others: Vec<(Arc<str>, Offer)>,
    /// Record IDs of shared kinds declared or extended by this app.
    pub brings: Vec<u16>,
    pub lenses: Vec<crate::lens::Lens>,
}

#[derive(Clone, Copy, Default)]
pub struct Inputs<'a> {
    pub app: &'a str,
    /// Separate check source concatenated after app code so checks can reference app symbols.
    pub checks: &'a str,
    pub others: &'a [Interface],
    /// True when running ad-hoc `act` steps, which do not require an `expect` statement.
    pub trying: bool,
}

struct Sig {
    sort: Sort,
    params: Vec<(Arc<str>, Type, Option<Expr>)>,
    result: Type,
    /// The record or enum it belongs to.
    owner: Option<Type>,
    /// True for static/type-associated functions such as `Game.new()`.
    fixed: bool,
}

#[derive(Clone)]
struct Var {
    /// Captures keep their original source binding when copying a slot.
    symbol: Option<usize>,
    /// Explicit function parameters belong to the call boundary.
    declared: Option<Span>,
    name: Arc<str>,
    slot: u16,
    ty: Type,
    var: bool,
    /// True for variables captured by value into an inner lambda.
    copy: bool,
    /// For view-local state, the global map slot holding per-instance values; `slot` holds the
    /// instance key.
    own: Option<u16>,
}

/// Per-function type-checking context.
struct Cx {
    sort: Sort,
    locals: Vec<Local>,
    scopes: Vec<Vec<Var>>,
    captured: Vec<(u16, u16)>,
    result: Type,
    loops: usize,
    uses: Uses,
    /// True while checking `given` setup statements in a check.
    given: bool,
    /// True inside an inline lambda within a check (allowed to inspect state, not trigger actions).
    small: bool,
    /// True immediately after `start`, where calling a `task` is permitted.
    starting: bool,
    /// A direct Field or Editor can use its parent's label as its name.
    labeled: bool,
}

/// Expected type context for checking an expression.
#[derive(Clone, Copy)]
enum Want<'a> {
    /// Its value isn't used.
    Ignore,
    Any,
    Is(&'a Type),
}

struct Checker<'a> {
    source: &'a str,
    lib: &'static Library,
    out: Checked,
    sigs: Vec<Sig>,
    /// The defaults being expanded, identified by their declaration spans.
    defaults: Vec<Span>,
    expanded: usize,
    /// Standard library defaults have no location in an app file.
    synthetic: bool,
    /// An event guard and its body can bind the same source parameter.
    bindings: HashMap<Span, usize>,
    /// Check helper function IDs that contain at least one `expect`.
    expects: HashSet<u32>,
    /// Check helper function IDs that inspect screen or app state.
    looks: HashSet<u32>,
    /// Byte offset in combined source where check code starts.
    checks_from: usize,
    by_name: HashMap<Arc<str>, u32>,
    /// Shared helper functions declared in check files (separate namespace from app functions).
    for_checks: HashMap<Arc<str>, u32>,
    methods: HashMap<(Type, Arc<str>), u32>,
    globals: HashMap<Arc<str>, u16>,
    cx: Vec<Cx>,
    problems: Vec<Problem>,
    /// First span where a check omitted code due to a prior error, asserting a diagnostic was
    /// recorded.
    left_out: std::cell::Cell<Option<Span>>,
    others: &'a [Interface],
    /// Mapping from another app's type IDs to this app's local type table.
    imported: HashMap<Arc<str>, Vec<(Type, Type)>>,
    /// True inside a sort-key lambda where heterogeneous tuple key elements are permitted.
    mixed: bool,
    /// True after an optional-chain guard (`?.`) verified the receiver is present for an
    /// assignment.
    through: bool,
    /// True while checking a sort-key expression.
    keys: bool,
    trying: bool,
    /// Mutating record methods called inside a pure context; valid only on locally constructed
    /// values.
    quiet: Vec<(u32, Span, Arc<str>)>,
    /// True when the next call is a locally scoped mutating method inside a pure context.
    is_quiet: bool,
}

/// Type-checks the code, returning partial results even on error for static inspection.
pub fn check(inputs: Inputs<'_>) -> (Checked, Vec<Problem>, usize) {
    let source = crate::program::whole(&inputs);
    let (file, problems) = crate::parse::parse_files(&source, crate::files::beside(inputs.app));
    check_file(inputs, &source, &file, problems)
}

pub(crate) fn check_file(inputs: Inputs<'_>, source: &str, file: &File, problems: Vec<Problem>) -> (Checked, Vec<Problem>, usize) {
    let mut names = BTreeSet::new();
    let mut records = library().types.records.len() + file.records.len() + file.kinds.len();
    let mut enums = library().types.enums.len() + file.enums.len();
    for other in inputs.others {
        records += other.types.records.len();
        enums += other.types.enums.len();
        if let Err(p) = other.validate() {
            return (Checked::default(), vec![p], inputs.app.len());
        }
        if !names.insert(other.app.clone()) || records > u16::MAX as usize || enums > u16::MAX as usize {
            return (Checked::default(), vec![Problem::new(Span::default(), "Remove duplicate dependencies or reduce the number of imported types.")], inputs.app.len());
        }
    }
    let from_app = problems.len();
    let mut c = Checker {
        source,
        lib: library(),
        out: Checked { types: library().types.clone(), ..Default::default() },
        sigs: Vec::new(),
        defaults: Vec::new(),
        expanded: 0,
        synthetic: false,
        bindings: HashMap::new(),
        expects: HashSet::new(),
        looks: HashSet::new(),
        checks_from: if inputs.checks.is_empty() { usize::MAX } else { inputs.app.len() },
        by_name: HashMap::new(),
        for_checks: HashMap::new(),
        methods: HashMap::new(),
        globals: HashMap::new(),
        cx: Vec::new(),
        problems,
        left_out: Default::default(),
        others: inputs.others,
        imported: HashMap::new(),
        mixed: false,
        through: false,
        keys: false,
        trying: inputs.trying,
        quiet: Vec::new(),
        is_quiet: false,
    };
    // Skip missing-symbol follow-up errors when syntax errors already broke declarations.
    let broken = !c.problems.is_empty();
    c.file(file);
    if let Some(at) = c.left_out.get().filter(|_| c.problems.is_empty()) {
        c.say(at, "Olo can't compile this and can't say why. Write it differently.");
    }
    let quiet = std::mem::take(&mut c.quiet);
    let (mut out, mut problems) = (c.out, c.problems);
    for (id, at, name) in quiet {
        let more = |f: &u32| {
            let u = &out.uses[*f as usize];
            u.acts || !u.writes.is_empty() || !u.access.is_empty()
        };
        if crate::facts::reach(&out, [id]).iter().any(more) {
            let say = format!("`{name}` changes more than the record it is called on, so it can only be used in an `action`.");
            problems.push(Problem::new(at, say));
        }
    }
    if problems.is_empty()
        && let Err(g) = crate::facts::order(&out)
    {
        let g = &out.globals[g as usize];
        let say = format!("The starting value of `{}` can't be computed, because it depends on `{}` itself.", g.name, g.name);
        problems.push(Problem::new(g.at, say));
    }
    if problems.is_empty() {
        out.declarations = crate::index::declarations(&out, file, source, &mut problems);
    }
    if broken {
        problems.truncate(from_app.max(1));
    }
    problems.sort_by_key(|p| p.at.start);
    problems.dedup();
    (out, problems, inputs.app.len())
}

fn names(n: &[ast::Name]) -> Vec<Arc<str>> {
    n.iter().map(|n| n.text.clone()).collect()
}

impl<'a> Checker<'a> {
    fn problem(&mut self, p: Problem) {
        self.problems.push(p);
    }
    fn say(&mut self, at: Span, say: impl Into<String>) {
        self.problems.push(Problem::new(at, say));
    }
    fn show(&self, t: &Type) -> String {
        self.out.types.show(t)
    }
    fn src(&self, at: Span) -> &'a str {
        at.of(self.source)
    }
    fn bad(&self, at: Span) -> E {
        self.left_out.set(self.left_out.get().or(Some(at)));
        E { ty: Type::Unknown, at, k: K::Nothing }
    }
    fn cx(&mut self) -> &mut Cx {
        self.cx.last_mut().expect("inside a function")
    }
    fn sort(&self) -> Sort {
        self.cx.last().expect("inside a function").sort
    }

    /// Registers tuple types like `(Int, Text)` on first use.
    fn know_pairs(&mut self, t: &ast::TypeExpr) {
        match &t.kind {
            ast::TypeKind::Pair(all) => {
                all.iter().for_each(|t| self.know_pairs(t));
                let types: Result<Vec<Type>, _> = all.iter().map(|t| resolve(&self.out.types, t)).collect();
                if let Ok(types) = types {
                    self.out.types.pair(&types);
                }
            }
            ast::TypeKind::Named(_, all) => all.iter().for_each(|t| self.know_pairs(t)),
            ast::TypeKind::Option(t) => self.know_pairs(t),
            ast::TypeKind::Fn(all, r) => {
                all.iter().for_each(|t| self.know_pairs(t));
                self.know_pairs(r);
            }
        }
    }

    fn ty(&mut self, t: &ast::TypeExpr) -> Type {
        self.know_pairs(t);
        match resolve(&self.out.types, t) {
            Ok(Type::Var(c)) => {
                self.say(t.at, format!("There is no type called `{c}`."));
                Type::Unknown
            }
            Ok(t) => t,
            Err(say) => {
                let mut p = Problem::new(t.at, say);
                let word = self.src(t.at).trim_end_matches('?').split('<').next().unwrap_or_default().to_string();
                let known: Vec<Arc<str>> = self.out.types.records.iter().map(|r| r.name.clone()).chain(self.out.types.enums.iter().map(|e| e.name.clone())).collect();
                let meant = match word.as_str() {
                    "Float" | "Double" | "Number" | "f64" | "f32" | "float" | "number" => Some("Num"),
                    "String" | "str" | "string" | "Str" => Some("Text"),
                    "Integer" | "i64" | "i32" | "int" | "u32" | "usize" => Some("Int"),
                    "Boolean" | "bool" => Some("Bool"),
                    "Array" | "Vec" => Some("List"),
                    "Dict" | "Dictionary" | "HashMap" => Some("Map"),
                    "DateTime" | "Instant" | "Moment" => Some("Time"),
                    "TimeInterval" | "TimeSpan" => Some("Duration"),
                    "Void" | "Unit" | "void" => Some("Nothing"),
                    "Image" | "Sprite" => Some("Picture"),
                    w => closest(w, known.iter().map(|n| &**n).chain(TYPE_NAMES.iter().copied())),
                };
                if let Some(m) = meant {
                    let at = Span::new(t.at.start as usize, t.at.start as usize + word.len());
                    p = p.fix(format!("did you mean `{m}`"), at, m);
                }
                self.problem(p);
                Type::Unknown
            }
        }
    }

    // ---- the whole file ----

    fn file(&mut self, file: &File) {
        self.import_types(file);
        self.declare_types(file);
        self.default_functions(file);
        let empty = ast::App::default();
        let app = file.app.as_ref().unwrap_or(&empty);
        if file.app.is_none() && self.problems.is_empty() {
            self.say(Span::default(), "There is no app here. Start with `app Name { … }`.");
        }
        self.out.name = app.name.text.clone();
        self.needs(app);
        self.about(app);
        let bodies = self.declare_functions(file);
        self.declare_globals(file, app);
        self.effects(app);
        for (f, id) in bodies {
            self.function(f, id);
        }
        self.members(app);
        self.lenses(file);
        self.checks(file);
        self.unused_needs();
    }

    fn import_types(&mut self, file: &File) {
        let mut origins = BTreeMap::<u16, Arc<str>>::new();
        for other in self.others {
            let mut map: Vec<(Type, Type)> = Vec::new();
            // Register record names first so mutually recursive types resolve cleanly.
            for (i, r) in other.types.records.iter().enumerate() {
                // Built-in Olo records share fixed IDs across all apps.
                let here = if r.own && i < self.lib.types.records.len() {
                    i as u16
                } else {
                    let name: Arc<str> = if r.name.contains('.') || r.shared { r.name.clone() } else { format!("{}.{}", other.app, r.name).into() };
                    // A shared kind keeps its short name, even if a later
                    // Olo release added a record with that name. The default
                    // functions still refer to Olo's original field indices.
                    if r.shared
                        && let Some(index) = self.out.types.record(&name)
                    {
                        let existing = &mut self.out.types.records[index as usize];
                        if existing.own && !existing.shared {
                            existing.name = format!("Olo.{name}").into();
                        }
                    }
                    match self.out.types.record(&name).filter(|&i| !self.out.types.records[i as usize].own) {
                        Some(i) => i,
                        None => {
                            self.out.types.records.push(Record { name, shared: r.shared, ..Default::default() });
                            self.out.types.records.len() as u16 - 1
                        }
                    }
                };
                map.push((Type::Record(i as u16), Type::Record(here)));
                map.push((Type::Id(i as u16), Type::Id(here)));
            }
            for (i, e) in other.types.enums.iter().enumerate() {
                let here = if e.own {
                    i as u16
                } else {
                    let name = format!("{}.{}", other.app, e.name).into();
                    self.out.types.enums.push(Enum { name, ..Default::default() });
                    self.out.types.enums.len() as u16 - 1
                };
                map.push((Type::Enum(i as u16), Type::Enum(here)));
            }
            // A default function number belongs to the exporting program.
            // The caller must supply values when constructing a foreign type.
            let fields = |f: &[Field]| -> Vec<Field> { f.iter().map(|f| Field { ty: translate(&f.ty, &map), default: None, ..f.clone() }).collect() };
            for (a, b) in &map {
                match (a, b) {
                    (Type::Record(a), Type::Record(b)) if !other.types.records[*a as usize].own || *a as usize >= self.lib.types.records.len() => {
                        let incoming = &other.types.records[*a as usize];
                        let record = &mut self.out.types.records[*b as usize];
                        let translated = fields(&incoming.fields);
                        if let Some(previous) = origins.get(b) {
                            // A shared kind occupies one slot across all imports. Comparing
                            // after translation also checks nested field types and Id targets.
                            let same =
                                record.shared == incoming.shared && record.fields.len() == translated.len() && record.fields.iter().zip(&translated).all(|(a, b)| a.name == b.name && a.ty == b.ty);
                            if !same {
                                let at = file
                                    .app
                                    .iter()
                                    .flat_map(|app| &app.needs)
                                    .find_map(|need| match &need.what {
                                        NeedWhat::App(name, _) if name.text == other.app => Some(name.at),
                                        _ => None,
                                    })
                                    .unwrap_or_default();
                                let message = format!("`{previous}` and `{}` declare incompatible fields for `{}`.", other.app, record.name);
                                self.problem(Problem::new(at, message).help("Use the same field names, order and types, or give each kind a distinct name."));
                            }
                        } else {
                            origins.insert(*b, other.app.clone());
                            record.fields = translated;
                        }
                    }
                    (Type::Enum(a), Type::Enum(b)) if !other.types.enums[*a as usize].own => {
                        let cases = &other.types.enums[*a as usize].cases;
                        self.out.types.enums[*b as usize].cases = cases.iter().map(|(n, f)| (n.clone(), fields(f))).collect();
                    }
                    _ => {}
                }
            }
            self.imported.insert(other.app.clone(), map);
        }
    }

    fn declare_types(&mut self, file: &File) {
        let mut taken: Vec<(Arc<str>, Span)> = Vec::new();
        let types = file.records.iter().chain(&file.kinds).map(|r| &r.name).chain(file.enums.iter().map(|e| &e.name));
        for name in types {
            let record = self.out.types.record(name).filter(|i| self.out.types.records[*i as usize].own);
            let of_enum = self.out.types.enumeration(name).filter(|i| self.out.types.enums[*i as usize].own);
            if record.is_some_and(|i| self.out.types.records[i as usize].shared) {
                self.problem(
                    Problem::new(name.at, format!("Olo already has a type called `{}`.", &**name))
                        .help(format!("`{0}` is a kind in your data. Use it as it is, or add fields with `extend {0} {{ … }}`.", &**name)),
                );
            } else if let Some(i) = record {
                // Prefix shadowed built-in record names with `Olo.` so user records keep the short
                // name.
                self.out.types.records[i as usize].name = format!("Olo.{}", &**name).into();
            } else if let Some(i) = of_enum {
                self.out.types.enums[i as usize].name = format!("Olo.{}", &**name).into();
            }
            if TYPE_NAMES.contains(&&**name) || taken.iter().any(|(n, _)| *n == name.text) {
                self.say(name.at, format!("There is already a type called `{}`.", &**name));
            } else if !name.starts_with(|c: char| c.is_uppercase()) {
                self.say(name.at, "Type names start with a capital letter.");
            }
            taken.push((name.text.clone(), name.at));
        }
        let first = self.out.types.records.len();
        for (r, shared) in file.records.iter().map(|r| (r, false)).chain(file.kinds.iter().map(|r| (r, true))) {
            self.out.types.records.push(Record { name: r.name.text.clone(), shared, ..Default::default() });
        }
        let first_enum = self.out.types.enums.len();
        for e in &file.enums {
            self.out.types.enums.push(Enum { name: e.name.text.clone(), ..Default::default() });
        }
        for (i, r) in file.records.iter().chain(&file.kinds).enumerate() {
            let mut fields = self.fields(&r.fields, false);
            let index = (first + i) as u16;
            if self.out.types.records[first + i].shared {
                for field in &r.fields {
                    if crate::types::HIDDEN.contains(&&*field.name) {
                        self.say(field.name.at, format!("The store supplies `{}`. Choose a different field name.", &*field.name));
                    }
                }
                fields.extend(hidden_fields(index));
                self.out.brings.push(index);
            }
            self.out.types.records[first + i].fields = fields;
        }
        for (i, e) in file.enums.iter().enumerate() {
            let mut cases = Vec::new();
            for (name, fields) in &e.cases {
                if cases.iter().any(|(n, _): &(Arc<str>, _)| *n == name.text) {
                    self.say(name.at, format!("There are two cases called `{}`.", &**name));
                }
                cases.push((name.text.clone(), self.fields(fields, false)));
            }
            self.out.types.enums[first_enum + i].cases = cases;
        }
        for r in &file.extends {
            let Some(i) = self.out.types.record(&r.name).filter(|i| self.out.types.records[*i as usize].shared) else {
                self.problem(Problem::new(r.name.at, format!("There is no kind called `{}`.", &*r.name)).help("Fields can be added to a kind in your data, such as Event, Task, Note or Person."));
                continue;
            };
            for f in &r.fields {
                if f.default.is_none() && !matches!(f.ty.kind, ast::TypeKind::Option(_)) {
                    self.problem(
                        Problem::new(f.name.at, format!("`{}` needs a default value.", &*f.name))
                            .help(format!("Data created by other apps doesn't have it. Write `{}: …? = none`, or give another value after `=`.", &*f.name)),
                    );
                }
                if f.about.is_none() {
                    self.problem(
                        Problem::new(f.name.at, format!("Describe `{}` in a sentence.", &*f.name)).help(format!("For example: `{}: Duration? = none \"How long it takes to get there\"`", &*f.name)),
                    );
                }
            }
            let fields = self.fields(&r.fields, true);
            let kind = &mut self.out.types.records[i as usize];
            let at = kind.fields.len() - crate::types::HIDDEN.len();
            for (n, f) in fields.into_iter().enumerate() {
                kind.fields.insert(at + n, f);
            }
            if !self.out.brings.contains(&i) {
                self.out.brings.push(i);
            }
        }
        for r in file.kinds.iter().chain(&file.extends) {
            let Some(i) = self.out.types.record(&r.name) else { continue };
            let adds = file.extends.iter().any(|e| std::ptr::eq(e, r));
            for rule in &r.rules {
                let kind = &self.out.types.records[i as usize];
                match crate::rules::check(rule, &self.out.types, kind, self.source) {
                    // Apps cannot add stricter invariants to fields owned by Olo or another app.
                    Ok(found) if adds && !found.must.fields().iter().any(|f| r.fields.iter().any(|d| d.name.text == *f)) => {
                        self.problem(Problem::new(rule.at, format!("This rule doesn't use any of the fields you add to {}.", &*r.name)).help(
                            "Other apps store this data too and don't know your rule. A rule in `extend` must use at least \
                                 one field that it adds.",
                        ));
                    }
                    Ok(found) => self.out.types.records[i as usize].rules.push(found),
                    Err(p) => self.problem(p),
                }
            }
        }
        // Peel records with no remaining mandatory record fields. A cycle
        // left over cannot have a finite value. List and optional links can.
        let records = &self.out.types.records;
        let mut parents = vec![Vec::new(); records.len()];
        let mut required = vec![0; records.len()];
        for (i, r) in records.iter().enumerate() {
            for field in &r.fields {
                if let Type::Record(child) = field.ty {
                    parents[child as usize].push(i);
                    required[i] += 1;
                }
            }
        }
        let mut free = (0..required.len()).filter(|i| required[*i] == 0).collect::<Vec<_>>();
        while let Some(child) = free.pop() {
            for &i in &parents[child] {
                required[i] -= 1;
                if required[i] == 0 {
                    free.push(i);
                }
            }
        }
        for (i, r) in file.records.iter().chain(&file.kinds).enumerate() {
            if required[first + i] > 0 {
                self.say(r.name.at, "Required fields form a cycle. Make one of them a list or give it a `?`.");
            }
        }
    }

    fn fields(&mut self, defs: &[ast::FieldDef], extra: bool) -> Vec<Field> {
        let mut out: Vec<Field> = Vec::new();
        for f in defs {
            if out.iter().any(|o| o.name == f.name.text) {
                self.say(f.name.at, format!("There are two fields called `{}`.", &*f.name));
            }
            let ty = self.ty(&f.ty);
            out.push(Field { name: f.name.text.clone(), ty, default: f.default.as_ref().map(|_| u32::MAX), about: f.about.clone(), extra });
        }
        out
    }

    /// Generates default-value functions for fields, also used when stored records lack a field.
    fn default_functions(&mut self, file: &File) {
        let lib = self.lib;
        let mut todo: Vec<(u16, u16, &Expr)> = lib.defaults.iter().map(|(r, f, e)| (*r, *f, e)).collect();
        for r in file.records.iter().chain(&file.kinds).chain(&file.extends) {
            let Some(i) = self.out.types.record(&r.name) else { continue };
            for f in &r.fields {
                if let (Some(d), Some(n)) = (&f.default, self.out.types.records[i as usize].field(&f.name)) {
                    todo.push((i, n, d));
                }
            }
        }
        // Default expressions may construct records declared later in the file and invoke their
        // defaults.
        let mut ids = Vec::new();
        for (r, f, _) in &todo {
            let id = self.reserve("usual value", Sort::Fn);
            self.out.types.records[*r as usize].fields[*f as usize].default = Some(id);
            ids.push(id);
        }
        for (n, ((r, f, e), id)) in todo.into_iter().zip(ids).enumerate() {
            let before = self.out.funcs.len();
            let ty = self.out.types.records[r as usize].fields[f as usize].ty.clone();
            self.synthetic = n < lib.defaults.len();
            self.whole_in(id, Sort::Fn, e, Some(&ty), &[]);
            self.synthetic = false;
            if n < lib.defaults.len() {
                // A library default does not occupy space in the app's source.
                for i in std::iter::once(id as usize).chain(before..self.out.funcs.len()) {
                    let f = &mut self.out.funcs[i];
                    f.at = Span::default();
                    f.body.spans(&mut |at| *at = Span::default());
                }
            }
        }
        for i in 0..self.out.types.records.len() {
            if self.out.types.records[i].shared {
                // Unsaved shared records default to `id = none` and `waiting = false`.
                for (f, k, ty) in [(2, K::None, Type::Id(i as u16)), (1, K::Bool(false), Type::Bool)] {
                    let e = E { ty: ty.clone(), at: Span::default(), k };
                    let id = self.reserve("usual value", Sort::Fn);
                    self.finish(id, ty, e, Vec::new(), None, Span::default());
                    let n = self.out.types.records[i].fields.len() - f;
                    self.out.types.records[i].fields[n].default = Some(id);
                }
            }
        }
    }

    // ---- functions ----

    fn reserve(&mut self, name: &str, sort: Sort) -> u32 {
        self.out.funcs.push(Func {
            name: name.into(),
            sort,
            params: 0,
            locals: Vec::new(),
            body: E { ty: Type::Nothing, at: Span::default(), k: K::Nothing },
            result: Type::Nothing,
            gives_back: None,
            captured: Vec::new(),
            at: Span::default(),
        });
        self.out.uses.push(Uses::default());
        self.out.lines.push(Vec::new());
        self.sigs.push(Sig { sort, params: Vec::new(), result: Type::Nothing, owner: None, fixed: false });
        self.out.funcs.len() as u32 - 1
    }

    fn finish(&mut self, id: u32, result: Type, body: E, params: Vec<Local>, back: Option<u16>, at: Span) {
        let f = &mut self.out.funcs[id as usize];
        f.params = params.len() as u16;
        f.locals = params;
        f.result = result;
        f.gives_back = back;
        f.body = body;
        f.at = at;
    }

    fn open(&mut self, sort: Sort, result: Type) {
        self.cx.push(Cx {
            sort,
            locals: Vec::new(),
            scopes: vec![Vec::new()],
            captured: Vec::new(),
            result,
            loops: 0,
            uses: Uses::default(),
            given: false,
            small: false,
            starting: false,
            labeled: false,
        });
    }

    fn local(&mut self, name: &ast::Name, ty: Type, var: bool) -> u16 {
        self.local_after(name, ty, var, name.at.end)
    }

    fn local_after(&mut self, name: &ast::Name, ty: Type, var: bool, start: u32) -> u16 {
        self.local_named(name.text.clone(), ty, var, Some((name.at, start)))
    }

    fn symbol(&mut self, name: &Arc<str>, ty: &Type, kind: &'static str, at: Span, start: u32) -> Option<usize> {
        if self.synthetic || name.is_empty() || &**name == "_" || name.as_ref() != self.src(at) {
            return None;
        }
        if let Some(id) = self.bindings.get(&at) {
            return Some(*id);
        }
        let symbols = &mut self.out.symbols.locals;
        let id = symbols.len();
        self.bindings.insert(at, id);
        symbols.push(crate::symbols::Local { at, scope: Span { start, end: start }, name: name.clone(), ty: ty.clone(), kind, uses: Vec::new() });
        Some(id)
    }

    fn reference(&mut self, v: &Var, at: Span) {
        if !self.synthetic
            && let Some(i) = v.symbol
        {
            self.out.symbols.locals[i].uses.push(at);
        }
        if let Some(declared) = v.declared {
            self.cx().uses.locals.push((at, declared));
        }
    }

    fn end_scope(&mut self, end: u32) {
        for v in self.cx().scopes.pop().expect("open scope") {
            if !v.copy
                && let Some(i) = v.symbol
            {
                let scope = &mut self.out.symbols.locals[i].scope;
                scope.end = scope.end.max(end);
            }
        }
    }

    fn local_named(&mut self, name: Arc<str>, ty: Type, var: bool, site: Option<(Span, u32)>) -> u16 {
        let slot = self.cx().locals.len() as u16;
        if slot == u16::MAX {
            self.say(site.map(|(at, _)| at).unwrap_or_default(), "This function has too many names in it. Split it up.");
            return 0;
        }
        self.cx().locals.push(Local { name: name.clone(), ty: ty.clone() });
        let param = self.cx().scopes.len() == 1;
        let declared = if param { None } else { site.map(|(at, _)| at) };
        let kind = if param {
            "parameter"
        } else if var {
            "var"
        } else {
            "let"
        };
        let symbol = site.and_then(|(at, start)| self.symbol(&name, &ty, kind, at, start));
        let v = Var { symbol, declared, name, slot, ty, var, copy: false, own: None };
        self.cx().scopes.last_mut().expect("a scope").push(v);
        slot
    }

    /// Compiles a single-expression synthetic function (such as a field default or condition).
    fn whole(&mut self, name: &str, sort: Sort, e: &Expr, want: Option<&Type>, params: &[(&str, Type)]) -> u32 {
        let id = self.reserve(name, sort);
        self.whole_in(id, sort, e, want, params);
        id
    }

    /// Compiles a block-bodied synthetic function that may declare local bindings.
    fn whole_block(&mut self, name: &str, b: &Block, want: Option<&Type>) -> u32 {
        let id = self.reserve(name, Sort::Fn);
        let ty = want.cloned().unwrap_or(Type::Nothing);
        self.open(Sort::Fn, ty.clone());
        let body = self.body(b, &ty);
        self.close(id, 0, body, None, b.at);
        id
    }

    fn whole_in(&mut self, id: u32, sort: Sort, e: &Expr, want: Option<&Type>, params: &[(&str, Type)]) {
        self.open(sort, want.cloned().unwrap_or(Type::Nothing));
        for (n, t) in params {
            self.local_named((*n).into(), t.clone(), false, None);
        }
        let mut body = self.expr(e, want.map_or(Want::Any, Want::Is));
        if let Some(w) = want {
            body = self.coerce(body, w);
        }
        self.close(id, params.len(), body, None, e.at);
    }

    fn close(&mut self, id: u32, params: usize, body: E, back: Option<u16>, at: Span) -> Vec<(u16, u16)> {
        self.end_scope(at.end);
        let cx = self.cx.pop().expect("inside a function");
        if cx.uses.looks {
            self.looks.insert(id);
            if let Some(outer) = self.cx.last_mut() {
                outer.uses.looks = true;
            }
        }
        let result = match &body.ty {
            _ if cx.result != Type::Nothing => cx.result,
            t => t.clone(),
        };
        self.sigs[id as usize].result = result.clone();
        let f = &mut self.out.funcs[id as usize];
        f.params = params as u16;
        f.locals = cx.locals;
        f.result = result;
        f.gives_back = back;
        f.captured = cx.captured.iter().map(|(_, inner)| *inner).collect();
        f.body = body;
        f.at = at;
        self.out.uses[id as usize] = cx.uses;
        if let Some(outer) = self.cx.last_mut() {
            outer.uses.calls.insert(id);
        }
        cx.captured
    }

    /// Pair each body with the exact signature it declared. Never look up a
    /// body by name again after rejecting a duplicate declaration.
    fn declare_functions<'f>(&mut self, file: &'f File) -> Vec<(&'f ast::Fn, u32)> {
        use std::collections::hash_map::Entry;
        let mut bodies = Vec::new();
        for f in &file.fns {
            let id = self.declare(f, None);
            // Check helper functions live in their own namespace so they cannot collide with app
            // functions.
            if self.sigs[id as usize].sort == Sort::Check {
                if let Entry::Vacant(slot) = self.for_checks.entry(f.name.text.clone()) {
                    slot.insert(id);
                    bodies.push((f, id));
                } else {
                    self.say(f.name.at, format!("There are two functions called `{}` in the checks.", &*f.name));
                }
                continue;
            }
            if self.globals.contains_key(&f.name.text) || self.by_name.contains_key(&f.name.text) {
                self.say(f.name.at, format!("There are two things called `{}`.", &*f.name));
                // Keep the first overload's name when parameters differ.
                continue;
            }
            self.by_name.insert(f.name.text.clone(), id);
            bodies.push((f, id));
            if let Some(about) = &f.offer {
                self.offer(f, id, about);
            }
        }
        let mut owners: Vec<(Type, &[ast::Fn])> = Vec::new();
        for r in file.records.iter().chain(&file.kinds).chain(&file.extends) {
            if let Some(i) = self.out.types.record(&r.name) {
                owners.push((Type::Record(i), &r.fns));
            }
        }
        for e in &file.enums {
            if let Some(i) = self.out.types.enumeration(&e.name) {
                owners.push((Type::Enum(i), &e.fns));
            }
        }
        for (owner, fns) in owners {
            for f in fns {
                if f.sort == Sort::Task {
                    self.problem(
                        Problem::new(f.at, "A task belongs to the app, not to a record.").help("While a task waits, the record it was called on may have changed. Give it what it needs as arguments."),
                    );
                }
                if f.offer.is_some() {
                    self.say(f.at, "Only functions of the app itself can be offered to other apps.");
                }
                let id = self.declare(f, Some(owner.clone()));
                if let Type::Record(r) = owner
                    && self.out.types.records[r as usize].field(&f.name).is_some()
                {
                    self.say(f.name.at, format!("There is already a field called `{}`.", &*f.name));
                }
                if let Entry::Vacant(slot) = self.methods.entry((owner.clone(), f.name.text.clone())) {
                    slot.insert(id);
                    bodies.push((f, id));
                } else {
                    self.say(f.name.at, format!("There are two functions called `{}`.", &*f.name));
                }
            }
        }
        bodies
    }

    fn declare(&mut self, f: &ast::Fn, owner: Option<Type>) -> u32 {
        let sort = self.sort_of(f);
        if sort == Sort::Check {
            // Assume a check helper both inspects and asserts until its body is checked.
            self.expects.insert(self.sigs.len() as u32);
            self.looks.insert(self.sigs.len() as u32);
        }
        let id = self.reserve(&f.name, sort);
        let mut params: Vec<(Arc<str>, Type, Option<Expr>)> = Vec::new();
        for p in &f.params {
            if params.iter().any(|(n, ..)| *n == p.name.text) {
                self.say(p.name.at, format!("There are two parameters called `{}`.", &*p.name));
            }
            let ty = self.ty(&p.ty);
            params.push((p.name.text.clone(), ty, p.default.clone()));
        }
        let result = match (&f.result, f.sort) {
            (Some(t), Sort::View) => {
                self.say(t.at, format!("A `{}` has no result.", f.sort.word()));
                Type::Nothing
            }
            (None, Sort::View) => Type::View,
            (Some(t), _) => self.ty(t),
            (None, _) => Type::Nothing,
        };
        let sig = &mut self.sigs[id as usize];
        (sig.params, sig.result, sig.owner, sig.fixed) = (params, result, owner, f.fixed);
        self.out.lines[id as usize] = names(&f.lines);
        id
    }

    /// Functions declared in check files inherit `Sort::Check` capabilities.
    fn sort_of(&self, f: &ast::Fn) -> Sort {
        match f.sort {
            Sort::Fn | Sort::Action | Sort::Task if (f.at.start as usize) > self.checks_from => Sort::Check,
            s => s,
        }
    }

    fn offer(&mut self, f: &ast::Fn, id: u32, about: &Arc<str>) {
        if about.is_empty() {
            self.problem(Problem::new(f.name.at, "Describe in a few words what is offered.").help("For example: `offer fn characters() -> List<Character> \"The characters you drew\" { … }`"));
        }
        if !matches!(f.sort, Sort::Fn | Sort::Action) {
            self.say(f.at, "Only a `fn` or an `action` can be offered to other apps.");
        }
        let sig = &self.sigs[id as usize];
        let (params, result): (Vec<(Arc<str>, Type)>, Type) = (sig.params.iter().map(|(n, t, _)| (n.clone(), t.clone())).collect(), sig.result.clone());
        let mut bad = None;
        for (p, (_, t)) in f.params.iter().zip(&params) {
            if !self.out.types.can_be_kept(t) {
                bad = Some(p.ty.at);
            }
        }
        if let Some(r) = &f.result {
            if f.sort == Sort::Action {
                self.problem(Problem::new(r.at, "An `action` offered to other apps gives nothing back.").help("The other app doesn't wait for it. Offer a `fn` for anything it should read."));
            } else if !self.out.types.can_be_kept(&result) {
                bad = Some(r.at);
            }
        } else if f.sort == Sort::Fn {
            bad = Some(f.name.at);
        }
        let offer = Offer { name: f.name.text.clone(), about: about.clone(), params, result, acts: f.sort == Sort::Action, func: id };
        if let Some(at) = bad {
            self.say(at, "This can't be passed to another app. Only plain values, lists and records can.");
        }
        self.out.offers.push(offer);
    }

    fn function(&mut self, f: &ast::Fn, id: u32) {
        let (result, owner) = (self.sigs[id as usize].result.clone(), self.sigs[id as usize].owner.clone());
        let sort = self.sort_of(f);
        self.open(sort, result.clone());
        for (i, p) in f.params.iter().enumerate() {
            let ty = self.sigs[id as usize].params[i].1.clone();
            self.local(&p.name, ty, false);
        }
        let mut back = None;
        let mut count = f.params.len();
        if let Some(owner) = owner.filter(|_| !f.fixed) {
            let changes = f.sort == Sort::Action;
            let slot = self.local_named("self".into(), owner, changes, None);
            back = changes.then_some(slot);
            count += 1;
        }
        let body = self.body(&f.body, &result);
        if sort == Sort::Check {
            if !expects(&body, &self.expects) {
                self.expects.remove(&id);
            }
            if !self.cx().uses.looks {
                self.looks.remove(&id);
            }
        }
        if f.result.is_none() && sort == Sort::Fn {
            let found = body.ty.clone();
            let mut p = Problem::new(f.name.at, format!("Say what `{}` returns.", &*f.name));
            p = match &found {
                Type::Nothing | Type::Unknown | Type::Never => p.help(
                    "A `fn` computes and returns a value, as in `fn total() -> Int { … }`. To change something, make \
                 it an `action`.",
                ),
                t => {
                    // Anchor diagnostics on the opening brace of the body (or the token immediately
                    // before it).
                    let at = f.body.at.before();
                    p.fix("add its type", at, format!("-> {} ", self.show(t)))
                }
            };
            self.problem(p);
        }
        self.close(id, count, body, back, f.at);
    }

    /// Type-checks a function body, treating the final expression as its return value.
    fn body(&mut self, b: &Block, result: &Type) -> E {
        match result {
            Type::Nothing | Type::View => {
                // Propagate the final expression's value inside pure `fn` bodies to infer/check the
                // return type.
                let want = if self.sort() == Sort::Fn { Want::Any } else { Want::Ignore };
                self.block(b, want)
            }
            t => {
                let e = self.block(b, Want::Is(t));
                match e.ty {
                    Type::Never | Type::Unknown => e,
                    Type::Nothing => {
                        let end = Span::new(b.at.end.saturating_sub(1) as usize, b.at.end as usize);
                        self.problem(Problem::new(end, format!("This must end with a value of type {}.", self.show(t))).help("The last line of a function is its result, or use `return`."));
                        e
                    }
                    _ => self.coerce(e, t),
                }
            }
        }
    }

    // ---- the parts of an app ----

    fn needs(&mut self, app: &ast::App) {
        for n in &app.needs {
            let because = match &n.because {
                None => {
                    self.problem(Problem::new(n.at, NO_REASON).help(
                        "Add `because \"…\"`: one sentence in plain English that says what the user gets from it, such \
                             as `because \"To show the weather for each hour of the walk\"`.",
                    ));
                    Arc::from("")
                }
                Some((r, at)) => {
                    if r.trim().is_empty() || r.split_whitespace().count() < 3 {
                        self.problem(Problem::new(*at, "This isn't a reason.").help("Say in one sentence what the user gets from it, such as \"To show the weather for each hour of the walk\"."));
                    } else if r.chars().count() > 120 {
                        self.say(*at, "A reason is one sentence of up to 120 characters.");
                    }
                    r.clone()
                }
            };
            let mut list: Vec<(Access, Option<Vec<Arc<str>>>)> = Vec::new();
            match &n.what {
                NeedWhat::Plain(name) => {
                    let word = match &**name {
                        "notifications" | "notification" | "notify" => "notices",
                        w => w,
                    };
                    if PLAIN.iter().any(|(p, _)| *p == word) {
                        list.push((Access::Plain(word.into()), None));
                    } else {
                        let all: Vec<&str> = PLAIN.iter().map(|(p, _)| *p).collect();
                        let mut p = Problem::new(name.at, format!("There is no permission called `{}`.", &**name))
                            .help(format!("There is {}, a shared kind such as `Event read` or an offer such as `Hours.openEntry`.", all.join(", ")));
                        if let Some(m) = closest(name, all) {
                            p = p.fix(format!("did you mean `{m}`"), name.at, m);
                        }
                        self.problem(p);
                    }
                }
                NeedWhat::App(app, offer) => {
                    self.need_from_app(app, offer);
                    list.push((Access::App(app.text.clone(), offer.text.clone()), None));
                }
                NeedWhat::Data { kind, fields, verbs } => {
                    let Some(k) = self.out.types.record(kind).filter(|i| self.out.types.records[*i as usize].shared) else {
                        let known: Vec<Arc<str>> = self.out.types.records.iter().filter(|r| r.shared).map(|r| r.name.clone()).collect();
                        let mut p = Problem::new(kind.at, format!("There is no kind of shared data called `{}`.", &**kind))
                            .help(format!("The kinds are {}. For what only this app needs, use `keep`.", known.join(", ")));
                        if let Some(m) = closest(kind, known.iter().map(|n| &**n)) {
                            p = p.fix(format!("did you mean `{m}`"), kind.at, m);
                        }
                        self.problem(p);
                        continue;
                    };
                    let mut only = Vec::new();
                    for f in fields {
                        if self.out.types.records[k as usize].field(f).is_none() {
                            self.no_field(f, &Type::Record(k));
                        }
                        only.push(f.text.clone());
                    }
                    let only = (!only.is_empty()).then_some(only);
                    if verbs.is_empty() {
                        self.problem(Problem::new(n.at, "Say what the app does with this data: read, add, change or delete."));
                    }
                    for v in verbs {
                        let k = kind.text.clone();
                        let a = match &**v {
                            "read" => Access::Read(k),
                            "add" | "create" | "write" => Access::Add(k),
                            "change" | "edit" | "update" => Access::Change(k),
                            "delete" | "remove" => Access::Delete(k),
                            _ => {
                                self.say(v.at, "An app can read, add, change or delete data.");
                                continue;
                            }
                        };
                        list.push((a, only.clone()));
                    }
                }
            }
            for (access, fields) in list {
                if self.out.needs.iter().any(|o| o.access == access) {
                    self.say(n.at, "This permission is listed twice.");
                    continue;
                }
                self.out.needs.push(Need { access, fields, because: because.clone(), at: n.at });
            }
        }
    }

    fn need_from_app(&mut self, app: &ast::Name, offer: &ast::Name) {
        let Some(other) = self.others.iter().find(|o| o.app == app.text) else {
            self.problem(Problem::new(app.at, format!("There is no app called `{}`.", &**app)).help("Add the app to the package dependencies and check its exported offers."));
            return;
        };
        if !other.offers.iter().any(|o| o.name == offer.text) {
            let all: Vec<&str> = other.offers.iter().map(|o| &*o.name).collect();
            let help = if all.is_empty() { format!("{} offers nothing to other apps.", &**app) } else { format!("{} offers {}.", &**app, all.join(", ")) };
            self.problem(Problem::new(offer.at, format!("{} doesn't offer `{}`.", &**app, &**offer)).help(help));
        }
    }

    fn about(&mut self, app: &ast::App) {
        self.out.about = About {
            title: access::spaced(&app.name).into(),
            icon: "app-window".into(),
            width: 480.0,
            height: 480.0,
            width_given: false,
            height_given: false,
            min_width: 240.0,
            min_height: 120.0,
            category: "".into(),
        };
        for (name, e) in &app.about {
            let number = match e.kind {
                ExprKind::Int(v) => Some(v as f64),
                ExprKind::Num(v) => Some(v),
                _ => None,
            };
            let text = match &e.kind {
                ExprKind::Text(p) => match p.as_slice() {
                    [ast::Part::Plain(s)] => Some(Arc::from(s.as_str())),
                    _ => None,
                },
                _ => None,
            };
            let a = &mut self.out.about;
            let ok = match (&**name, number, text) {
                ("title", _, Some(t)) => {
                    a.title = t;
                    true
                }
                ("icon", _, Some(t)) => {
                    a.icon = t;
                    true
                }
                ("category", _, Some(t)) => {
                    a.category = t;
                    true
                }
                ("width", Some(v), _) if (120.0..=4000.0).contains(&v) => {
                    a.width = v;
                    a.width_given = true;
                    true
                }
                ("height", Some(v), _) if (80.0..=4000.0).contains(&v) => {
                    a.height = v;
                    a.height_given = true;
                    true
                }
                ("min_width", Some(v), _) if (120.0..=4000.0).contains(&v) => {
                    a.min_width = v;
                    true
                }
                ("min_height", Some(v), _) if (80.0..=4000.0).contains(&v) => {
                    a.min_height = v;
                    true
                }
                _ => false,
            };
            if !ok {
                let say = match &**name {
                    "title" | "icon" | "category" => format!("`{}` is a text in quotes.", &**name),
                    _ => format!("`{}` is a size in pixels that fits on a screen, such as 480.", &**name),
                };
                self.say(e.at, say);
            }
        }
    }

    fn global(&mut self, name: &ast::Name, ty: Type, kind: GlobalKind, init: Option<u32>, lines: &[ast::Name], at: Span) -> u16 {
        if self.globals.contains_key(&name.text) || self.by_name.contains_key(&name.text) {
            self.say(name.at, format!("There are two things called `{}`.", &**name));
        }
        let id = self.out.globals.len() as u16;
        self.out.globals.push(Global { name: name.text.clone(), ty, kind, init, lines: names(lines), at, own: false });
        self.globals.insert(name.text.clone(), id);
        id
    }

    fn declare_globals(&mut self, file: &File, app: &ast::App) {
        for (name, ty, value) in &file.lets {
            let ty = ty.as_ref().map(|t| self.ty(t));
            let init = self.whole(name, Sort::Fn, value, ty.as_ref(), &[]);
            let ty = ty.unwrap_or_else(|| self.settled(init, value.at));
            self.global(name, ty, GlobalKind::Let, Some(init), &[], name.at.to(value.at));
        }
        for s in &app.settings {
            self.setting(s);
        }
        for k in &app.keeps {
            let mut made = None;
            let (ty, at) = match (&k.ty, &k.default) {
                (Some(t), _) => (self.ty(t), t.at),
                (None, Some(d)) => {
                    let init = self.whole(&k.name, Sort::Fn, d, None, &[]);
                    made = Some(init);
                    (self.settled(init, d.at), d.at)
                }
                (None, None) => (Type::Unknown, k.at),
            };
            if !self.out.types.can_be_kept(&ty) {
                self.say(at, "This can't be stored. Only plain values, lists, maps and records can.");
            }
            if let Type::Record(i) = &ty
                && self.out.types.records[*i as usize].shared
            {
                self.problem(Problem::new(at, "Shared data isn't stored a second time.").help(format!("Store its id as `Id<{0}>`, and look it up with `{0}.get(id)`.", self.show(&ty))));
            }
            let about = match &k.about {
                Some((a, at)) => {
                    if a.split_whitespace().count() < 2 {
                        self.say(*at, "Describe what this app saves between launches.");
                    }
                    a.clone()
                }
                None => {
                    self.problem(
                        Problem::new(k.at.after(), format!("Describe `{}` in a sentence.", &*k.name))
                            .help("Add a short description after the type, as in `keep notes: List<Text> limit 10 \"The last ten notes\"`."),
                    );
                    "".into()
                }
            };
            let init = match (made, &k.default) {
                (Some(init), _) => init,
                (None, Some(d)) => self.whole(&k.name, Sort::Fn, d, Some(&ty), &[]),
                (None, None) => {
                    let empty = match &ty {
                        Type::List(_) => K::List(Vec::new()),
                        Type::Map(..) => K::Map(Vec::new()),
                        Type::Option(_) => K::None,
                        Type::Unknown => K::Nothing,
                        _ => {
                            self.problem(
                                Problem::new(at.after(), format!("`{}` needs a starting value.", &*k.name))
                                    .help("Only lists, maps and types with a `?` start empty by default. For others, add `= …` after the type."),
                            );
                            K::Nothing
                        }
                    };
                    let id = self.reserve(&k.name, Sort::Fn);
                    self.finish(id, ty.clone(), E { ty: ty.clone(), at: k.at, k: empty }, vec![], None, k.at);
                    id
                }
            };
            let limit = k.limit.as_ref().map(|l| {
                if !matches!(ty, Type::List(_) | Type::Map(..) | Type::Unknown) {
                    self.say(l.at, "Only a list or a map can have a limit.");
                }
                self.whole("limit", Sort::Fn, l, Some(&Type::Int), &[])
            });
            let global = self.global(&k.name, ty, GlobalKind::Keep, Some(init), &[], k.at);
            self.out.keeps.push(Keep { global, about, limit, convert: None });
        }
        for s in &app.states {
            let ty = s.ty.as_ref().map(|t| self.ty(t));
            // Allow randomness during state initialization so games can vary each launch.
            let init = self.whole(&s.name, Sort::Action, &s.value, ty.as_ref(), &[]);
            let ty = ty.unwrap_or_else(|| self.settled(init, s.value.at));
            self.global(&s.name, ty, GlobalKind::State, Some(init), &s.lines, s.at);
        }
        for c in &app.converts {
            let keep = self.out.keeps.iter().position(|k| self.out.globals[k.global as usize].name == c.name.text);
            let Some(keep) = keep else {
                self.say(c.name.at, format!("There is no `keep {}` to convert to.", &*c.name));
                continue;
            };
            let to = self.out.globals[self.out.keeps[keep].global as usize].ty.clone();
            let from = self.ty(&c.param.ty);
            let id = self.reserve("convert", Sort::Fn);
            self.open(Sort::Fn, to.clone());
            self.local(&c.param.name, from.clone(), false);
            let body = self.body(&c.body, &to);
            self.close(id, 1, body, None, c.at);
            self.out.keeps[keep].convert = Some((from, id));
        }
    }

    /// Returns the inferred type of an unannotated initializer, reporting an error if still
    /// unknown.
    fn settled(&mut self, init: u32, at: Span) -> Type {
        fn open(t: &Type) -> bool {
            match t {
                Type::Missing | Type::Unknown => true,
                Type::List(t) | Type::Option(t) => open(t),
                Type::Map(k, v) => open(k) || open(v),
                _ => false,
            }
        }
        let t = self.out.funcs[init as usize].body.ty.clone();
        let had_problem = self.problems.iter().any(|p| p.at.start >= at.start && p.at.end <= at.end);
        if open(&t) && !had_problem {
            let help = match t {
                Type::Missing => "For example: `state chosen: Text? = none`",
                Type::Map(..) => "For example: `state counts: Map<Text, Int> = [:]`",
                _ => "For example: `state names: List<Text> = []`",
            };
            self.problem(Problem::new(at, "The type can't be inferred from this value. Write it out.").help(help));
        }
        t
    }

    /// Checks setting `effect` expressions after all settings are registered so they can reference
    /// each other.
    fn effects(&mut self, app: &ast::App) {
        for s in &app.settings {
            let Some(e) = &s.effect else { continue };
            let is = |g: &Global| g.kind == GlobalKind::Setting && g.name == s.name.text;
            let Some(ty) = self.out.globals.iter().find(|g| is(g)).map(|g| g.ty.clone()) else { continue };
            let effect = self.whole("effect", Sort::Fn, e, Some(&Type::Text), &[("n", ty)]);
            let is = |x: &Setting| self.out.globals.get(x.global as usize).is_some_and(is);
            if let Some(at) = self.out.settings.iter().position(is) {
                self.out.settings[at].effect = Some(effect);
            }
        }
    }

    fn setting(&mut self, s: &ast::Setting) {
        let ty = self.ty(&s.ty);
        if s.lines.is_empty() {
            self.problem(Problem::new(s.name.at, "A setting belongs to a line of the spec.").help(format!("Say which one: `setting {}: … = … {{ for line w1 }}`.", &*s.name)));
        }
        let fits = matches!(ty, Type::Int | Type::Num | Type::Text | Type::Bool | Type::Duration | Type::Color | Type::Enum(_) | Type::Unknown);
        if !fits {
            self.say(s.ty.at, "A setting is a number, a text, yes or no, a length of time, a color or one of an enum's cases.");
        }
        let default = self.whole(&s.name, Sort::Fn, &s.default, Some(&ty), &[]);
        let choices = match (&s.choices, &ty) {
            (None, Type::Bool | Type::Enum(_) | Type::Color | Type::Unknown) => Choices::Any,
            (None, _) => {
                self.problem(
                    Problem::new(s.ty.at.after(), "A setting needs a range or a list of choices.")
                        .help("For example: `setting lives: Int in 1...9 = 3` or `setting mood: Text in [\"calm\", \"loud\"] = \"calm\"`"),
                );
                Choices::Any
            }
            (Some(c), _) => match &c.kind {
                ExprKind::Range { from, to, closed } => {
                    let a = self.whole("from", Sort::Fn, from, Some(&ty), &[]);
                    let b = self.whole("to", Sort::Fn, to, Some(&ty), &[]);
                    let (a, b) = (&self.out.funcs[a as usize].body.k, &self.out.funcs[b as usize].body.k);
                    let d = &self.out.funcs[default as usize].body.k;
                    let (range, inside) = match (a, b, d) {
                        (K::Int(a), K::Int(b), d) => {
                            let b = if *closed { *b } else { b - 1 };
                            (Choices::Ints(*a, b), !matches!(d, K::Int(d) if d < a || *d > b) && *a <= b)
                        }
                        (K::Num(a), K::Num(b), d) => (Choices::Nums(*a, *b), !matches!(d, K::Num(d) if d < a || d > b) && a <= b),
                        (K::Duration(a), K::Duration(b), d) => (Choices::Durations(*a, *b), !matches!(d, K::Duration(d) if d < a || d > b) && a <= b),
                        _ => {
                            if ty != Type::Unknown {
                                self.say(c.at, "The range of a setting has fixed ends, as in `3...8`.");
                            }
                            (Choices::Any, true)
                        }
                    };
                    if !inside {
                        self.say(s.default.at, "The starting value is outside the range.");
                    }
                    range
                }
                _ => Choices::List(self.whole("choices", Sort::Fn, c, Some(&Type::list(ty.clone())), &[])),
            },
        };
        let global = self.global(&s.name, ty.clone(), GlobalKind::Setting, Some(default), &s.lines, s.at);
        let given = [("n", ty.clone())];
        let reads = s.reads.as_ref().map(|e| self.whole("reads", Sort::Fn, e, Some(&Type::Text), &given));
        let step = s.step.as_ref().and_then(|e| match e.kind {
            ExprKind::Int(v) if v > 0 => Some(v as f64),
            ExprKind::Num(v) if v > 0.0 => Some(v),
            ExprKind::Time(v) if v > 0 => Some(v as f64),
            _ => {
                self.say(e.at, "A step is a fixed number above zero.");
                None
            }
        });
        self.out.settings.push(Setting { global, choices, step, effect: None, reads });
    }

    fn members(&mut self, app: &ast::App) {
        for o in &app.ons {
            self.on(o);
        }
        if let Some(b) = &app.busy {
            self.out.busy = Some(self.whole("busy", Sort::Fn, b, Some(&Type::Bool), &[]));
        }
        self.out.opens = app.opens.iter().map(|o| o.0.clone()).collect();
        self.out.also = app.also.clone();
        let hears = |event: &str| app.ons.iter().any(|o| &*o.event == event);
        let address = |o: &str| matches!(o, "http" | "https" | "mailto" | "tel");
        if let Some((_, at)) = app.opens.iter().find(|o| !address(&o.0)).filter(|_| !hears("open_file")) {
            self.problem(Problem::new(*at, "The app says that it opens files, but never does.").help("Add `on open_file(file) { … }`, which gets the file to open."));
        }
        if let Some((_, at)) = app.opens.iter().find(|o| address(&o.0)).filter(|_| !hears("open_address")) {
            self.problem(Problem::new(*at, "The app says that it opens addresses, but never does.").help("Add `on open_address(address) { … }`, which gets the address to open."));
        }
        if let Some((e, lines, _)) = &app.menus {
            let builtin = |n: &str| self.out.types.record(&format!("Olo.{n}")).or(self.out.types.record(n));
            let ty = builtin("Menu").map(|r| Type::list(Type::Record(r)));
            let id = self.whole_block("menus", e, ty.as_ref());
            self.out.lines[id as usize] = names(lines);
            self.out.menus = Some(id);
        }
        match &app.view {
            Some((b, lines)) => {
                let id = self.reserve("view", Sort::View);
                self.out.lines[id as usize] = names(lines);
                self.open(Sort::View, Type::View);
                let body = self.body(b, &Type::View);
                self.close(id, 0, body, None, b.at);
                self.out.view = Some(id);
            }
            None if !app.name.is_empty() => {
                self.problem(Problem::new(app.name.at, "This app shows nothing. Add `view { … }`."));
            }
            None => {}
        }
    }

    fn on(&mut self, o: &ast::On) {
        let lib = self.lib;
        let Some(info) = lib.events.iter().find(|e| e.name == &*o.event) else {
            let all: Vec<&str> = lib.events.iter().map(|e| e.name).collect();
            let mut p = Problem::new(o.event.at, format!("There is no event called `{}`.", &*o.event)).help(format!("There is {}.", all.join(", ")));
            let meant = match &*o.event {
                "tick" | "update" | "timer" | "interval" => Some("every"),
                "start" | "load" | "init" | "launch" => Some("open"),
                "keydown" | "key_down" | "keypress" => Some("key"),
                "change" | "added" => Some("changed"),
                w => closest(w, all),
            };
            if let Some(m) = meant {
                p = p.fix(format!("did you mean `{m}`"), o.event.at, m);
            }
            self.problem(p);
            return;
        };
        for (keys, at) in &o.hotkeys {
            let (mods, key) = keys.rsplit_once('+').unwrap_or(("", keys));
            let mods: Vec<&str> = mods.split('+').filter(|m| !m.is_empty()).collect();
            let alone = matches!(key, "Print" | "Play" | "Next" | "Previous") || key.starts_with(['V', 'B', 'F']) && key.len() > 1;
            if key.len() > 1 && crate::library::key_name(key).is_none() {
                self.say(*at, format!("There is no key called “{key}”."));
            } else if !alone && !mods.contains(&"Super") && mods.len() < 2 {
                let help = "Use one with Super, with two of Ctrl, Alt and Shift, or one such as Print or F9.";
                self.problem(Problem::new(*at, "These keys would conflict with other apps.").help(help));
            }
        }
        if info.name == "hotkey" && o.hotkeys.is_empty() {
            self.say(o.event.at, "Say which keys, as in `on hotkey \"Print\" { … }`.");
        }
        let every = o.every.as_ref().map(|e| self.whole("every", Sort::Fn, e, Some(&Type::Duration), &[]));
        let mut kind = None;
        let mut reads = None;
        let mut params = info.params.clone();
        if info.reads_kind {
            match &o.of {
                Some(k) => {
                    kind = self.out.types.record(k).filter(|i| self.out.types.records[*i as usize].shared);
                    match kind {
                        Some(i) => {
                            params = vec![Type::Record(i)];
                            reads = Some((Access::Read(k.text.clone()), k.at));
                        }
                        None => self.say(k.at, format!("There is no kind of shared data called `{}`.", &**k)),
                    }
                }
                None => self.problem(Problem::new(o.event.at, format!("Say which kind, as in `on {} Event(e) {{ … }}`.", info.name))),
            }
        }
        if o.params.len() > params.len() {
            self.say(o.params[params.len()].at, format!("`on {}` receives only {} argument.", info.name, params.len()));
        }
        let bind = |c: &mut Self| {
            for (i, t) in params.iter().enumerate() {
                match o.params.get(i) {
                    Some(n) => c.local(n, t.clone(), false),
                    None => c.local_named("".into(), t.clone(), false, None),
                };
            }
        };
        let when = o.when.as_ref().map(|e| {
            let id = self.reserve("when", Sort::Fn);
            self.open(Sort::Fn, Type::Bool);
            bind(self);
            let guard = self.expr(e, Want::Is(&Type::Bool));
            let guard = self.coerce(guard, &Type::Bool);
            self.close(id, params.len(), guard, None, e.at);
            id
        });
        let id = self.reserve(&format!("on {}", info.name), Sort::Action);
        self.open(Sort::Action, Type::Nothing);
        // Subscribing to change events counts as read access on the event's kind.
        if let Some((access, at)) = reads {
            self.need(access, at, false);
        }
        bind(self);
        let body = self.block(&o.body, Want::Ignore);
        self.close(id, params.len(), body, None, o.at);
        self.out.lines[id as usize] = names(&o.lines);
        self.out.ons.push(On { hotkeys: o.hotkeys.iter().map(|k| k.0.clone()).collect(), event: o.event.text.clone(), kind, every, when, body: id, lines: names(&o.lines) });
    }

    fn checks(&mut self, file: &File) {
        for c in &file.checks {
            let id = self.reserve("check", Sort::Check);
            self.open(Sort::Check, Type::Nothing);
            let mut body = self.block(&c.body, Want::Ignore);
            if body.ty == Type::Never {
                body.ty = Type::Nothing;
            }
            if !self.trying && !expects(&body, &self.expects) && self.problems.is_empty() {
                self.problem(Problem::new(c.at, "This check has no `expect`, so it can't fail.").help("Say what should appear: `expect screen.has(\"Game over\")`."));
            }
            self.close(id, 0, body, None, c.at);
            self.out.checks.push(Check { line: c.line.text.clone(), how: c.how.clone(), body: id, at: c.at });
        }
    }

    fn lenses(&mut self, file: &File) {
        for l in &file.lenses {
            let adds = self.out.needs.iter().any(|n| matches!(&n.access, Access::Add(k) if *k == l.name.text));
            match crate::lens::check(l, &self.out.types, self.source, adds) {
                Ok(mut lens) => {
                    lens.check_defaults(&self.out.types, &self.out.funcs);
                    self.out.lenses.push(lens);
                }
                Err(p) => self.problems.extend(p),
            }
        }
    }

    // ---- access ----

    fn need(&mut self, access: Access, at: Span, gives_reason: bool) {
        if !self.out.needs.iter().any(|n| n.access == access) {
            let line = match &access {
                Access::Read(k) => format!("needs {k} read"),
                Access::Add(k) => format!("needs {k} add"),
                Access::Change(k) => format!("needs {k} change"),
                Access::Delete(k) => format!("needs {k} delete"),
                Access::App(a, o) => format!("needs {a}.{o}"),
                Access::Plain(p) => format!("needs {p}"),
            };
            // Report each undeclared access only once.
            let say = format!("The app doesn't declare this. List it at the top of the app: `{line} because \"…\"`.");
            if !self.problems.iter().any(|p| p.say == say) {
                self.problem(Problem::new(at, say).help("Describe what the app does with this access. The host still checks the grant at runtime."));
            }
        }
        if let Some(cx) = self.cx.last_mut() {
            cx.uses.access.push(Use { access, at, gives_reason });
        }
    }

    fn unused_needs(&mut self) {
        if !self.problems.is_empty() {
            return;
        }
        let used: BTreeSet<&Access> = self.out.uses.iter().flat_map(|u| &u.access).map(|u| &u.access).collect();
        // Group unused accesses by `needs` line so multi-access declarations report cleanly.
        let mut unused: Vec<(Span, Vec<&Access>)> = Vec::new();
        for n in &self.out.needs {
            if !used.contains(&n.access) {
                match unused.iter_mut().find(|(at, _)| *at == n.at) {
                    Some((_, all)) => all.push(&n.access),
                    None => unused.push((n.at, vec![&n.access])),
                }
            }
        }
        let verb = |a: &Access| match a {
            Access::Read(_) => Some("read"),
            Access::Add(_) => Some("add"),
            Access::Change(_) => Some("change"),
            Access::Delete(_) => Some("delete"),
            _ => None,
        };
        let mut found = Vec::new();
        for (at, all) in unused {
            let verbs: Vec<&str> = all.iter().filter_map(|a| verb(a)).collect();
            let left: Vec<&str> = self.out.needs.iter().filter(|n| n.at == at && !all.contains(&&n.access)).filter_map(|n| verb(&n.access)).collect();
            let src = self.src(at);
            let because = src.find(" because").unwrap_or(src.len());
            let first = ["read", "add", "change", "delete"].iter().filter_map(|v| src[..because].find(&format!(" {v}"))).min();
            let p = match first {
                Some(from) if !left.is_empty() => {
                    let (kind, rest) = (&src[..from], &src[because..]);
                    Problem::new(at, format!("The app asks to {} here, but never does.", verbs.join(" and "))).fix("ask only for what it uses", at, format!("{kind} {}{rest}", left.join(", ")))
                }
                _ => Problem::new(at, "The app asks for this but never uses it.").fix("take it out", at, ""),
            };
            found.push(p);
        }
        self.problems.extend(found);
    }

    // ---- names ----

    /// Looks up a local variable, capturing it through enclosing lambdas if needed.
    fn find(&mut self, name: &str) -> Option<Var> {
        let top = self.cx.len() - 1;
        let found = (0..=top).rev().find_map(|i| self.cx[i].scopes.iter().rev().flat_map(|s| s.iter().rev()).find(|v| &*v.name == name).map(|v| (i, v.clone())));
        let (at, mut v) = found?;
        for cx in &mut self.cx[at + 1..=top] {
            let slot = cx.locals.len() as u16;
            cx.locals.push(Local { name: v.name.clone(), ty: v.ty.clone() });
            cx.captured.push((v.slot, slot));
            v = Var { slot, var: false, copy: true, ..v };
            cx.scopes[0].push(v.clone());
        }
        Some(v)
    }

    fn known_names(&self) -> Vec<Arc<str>> {
        let mut out: Vec<Arc<str>> = Vec::new();
        for cx in &self.cx {
            for v in cx.scopes.iter().flatten() {
                if &*v.name == "self"
                    && let Type::Record(r) = &v.ty
                {
                    out.extend(self.out.types.records[*r as usize].fields.iter().map(|f| f.name.clone()));
                }
                out.push(v.name.clone());
            }
        }
        out.extend(self.globals.keys().cloned());
        out.extend(self.by_name.keys().cloned());
        out.extend(self.for_checks.keys().cloned());
        out.extend(self.lib.free.keys().cloned());
        out
    }

    fn no_name(&mut self, n: &ast::Name) {
        let known = self.known_names();
        let mut p = Problem::new(n.at, format!("There is nothing called `{}` here.", &**n));
        if self.lib.modules.contains_key(&n.text) {
            let mut all: Vec<&str> = self.lib.modules[&n.text].keys().map(|k| &**k).collect();
            all.sort();
            p = Problem::new(n.at, format!("`{}` is a group of functions, not a value.", &**n)).help(format!("It has {}.", all.join(", ")));
        } else if let Some(m) = closest(n, known.iter().map(|k| &**k)) {
            p = p.fix(format!("did you mean `{m}`"), n.at, m);
        } else if self.has_case(n) {
            p = p.fix("a case begins with a dot", n.at, format!(".{}", &**n));
        }
        self.problem(p);
    }

    fn has_case(&self, n: &str) -> bool {
        self.out.types.enums.iter().any(|e| e.cases.iter().any(|(c, _)| &**c == n))
    }

    fn no_field(&mut self, n: &ast::Name, on: &Type) {
        let mut known: Vec<Arc<str>> = Vec::new();
        if let Type::Record(r) = on {
            known.extend(self.out.types.records[*r as usize].fields.iter().map(|f| f.name.clone()));
        }
        known.extend(self.methods.keys().filter(|(t, _)| t == on).map(|(_, n)| n.clone()));
        let mut lib: BTreeMap<Arc<str>, ()> = BTreeMap::new();
        for e in &self.lib.entries {
            if e.on.as_ref().is_some_and(|t| calls::receives(t, on)) {
                lib.insert(e.name.clone(), ());
            }
        }
        known.extend(lib.into_keys());
        let what = self.show(on);
        let mut p = Problem::new(n.at, format!("{what} has nothing called `{}`.", &**n));
        let meant = crate::library::alias(n).filter(|a| known.iter().any(|k| &**k == *a)).or_else(|| closest(n, known.iter().map(|k| &**k)));
        match meant {
            Some(m) => p = p.fix(format!("did you mean `{m}`"), n.at, m),
            None if known.is_empty() => {}
            None => {
                known.truncate(60);
                p = p.help(format!("It has {}.", known.join(", ")));
            }
        }
        self.problem(p);
    }
}

/// Translates an imported type from another app into this app's type IDs.
fn translate(t: &Type, map: &[(Type, Type)]) -> Type {
    if let Some((_, to)) = map.iter().find(|(from, _)| from == t) {
        return to.clone();
    }
    match t {
        Type::List(t) => Type::list(translate(t, map)),
        Type::Option(t) => Type::option(translate(t, map)),
        Type::Map(k, v) => Type::Map(Arc::new(translate(k, map)), Arc::new(translate(v, map))),
        Type::Fn(args, result) => Type::Fn(args.iter().map(|arg| translate(arg, map)).collect(), Arc::new(translate(result, map))),
        t => t.clone(),
    }
}

/// Returns true if `e` or any check helper it calls contains an `expect` assertion.
fn expects(e: &E, own: &HashSet<u32>) -> bool {
    let some = |e: &Option<Box<E>>| e.as_ref().is_some_and(|e| expects(e, own));
    match &e.k {
        K::Call(f, _) => own.contains(f),
        K::Block(s, last) => s.iter().any(|s| step_expects(s, own)) || some(last),
        K::If(_, a, b) => expects(a, own) || some(b),
        K::IfLet { then, other, .. } => expects(then, own) || some(other),
        K::Match(_, _, arms) => arms.iter().any(|a| expects(&a.body, own)),
        _ => false,
    }
}

fn step_expects(s: &S, own: &HashSet<u32>) -> bool {
    match s {
        S::Expect(..) => true,
        S::For { body, .. } | S::While(_, body) => body.iter().any(|s| step_expects(s, own)),
        S::Expr(e) => expects(e, own),
        _ => false,
    }
}
