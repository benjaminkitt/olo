//! Bytecode emitter lowering typed HIR into stack-VM instructions.

use std::collections::HashMap;
use std::sync::Arc;

use crate::ast::BinOp;
use crate::check::Checked;
use crate::hir::{DataWhat, E, Func, K, Pat, Place, Root, S, Step};
use crate::library::library;
use crate::problem::Span;
use crate::types::Type;

/// Typed binary operator selected from operand types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bin {
    AddI,
    SubI,
    MulI,
    DivI,
    RemI,
    LtI,
    LeI,
    GtI,
    GeI,
    AddN,
    SubN,
    MulN,
    DivN,
    RemN,
    LtN,
    LeN,
    GtN,
    GeN,
    Eq,
    Ne,
    /// Generic fallback operators dispatched dynamically by runtime value types.
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Lt,
    Le,
    Gt,
    Ge,
    In,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Op {
    Int(i32),
    Const(u32),
    Bool(bool),
    None,
    Pop,
    Load(u16),
    Store(u16),
    Global(u16),
    /// Read, write, update, or pop through a variable/field/index path.
    Get(u32),
    Set(u32),
    Update(u32, Bin),
    Take(u32),
    /// Pushes the length of the list at a path.
    Count(u32),
    Field(u16),
    Index,
    ToNum,
    Join(u16),
    Not,
    Minus,
    Bin(Bin),
    InRange(bool),
    Jump(u32),
    /// Pops the top `Bool` and jumps if false.
    JumpFalse(u32),
    /// Short-circuit `&&`: jumps if top is false (leaving it), otherwise pops it.
    AndFalse(u32),
    OrTrue(u32),
    /// Pops `none` and jumps; leaves `Some` unwrapped on the stack.
    JumpNone(u32),
    /// Jumps if top is `Some` (leaving it); otherwise pops `none`.
    JumpSome(u32),
    Call(u32),
    CallValue(u8),
    Lib(u16, u8),
    LibOn(u16, u8, u32),
    Offer(u16, u8),
    Record(u16),
    Case(u16, u16),
    /// Jumps if the enum value in local is not the given variant tag.
    NotCase(u16, u32),
    CaseField(u16, u16),
    List(u32),
    Map(u32),
    Range(bool),
    Closure(u32),
    /// Advances an indexed loop using two adjacent locals (collection and index), jumping when
    /// done.
    NextInt(u16, u32),
    NextItem(u16, u32),
    NextEntry(u16, u32),
    Element(u32),
    Close,
    /// Initializes view-local state for the current view instance on first render.
    Begin(u16),
    Query(u32),
    /// Adds a shared record of kind `u16`; bool indicates whether a `because` reason is on the
    /// stack.
    Add(u16, bool),
    Change(u32),
    Delete(u16, bool, bool),
    Start(u32),
    Given(u16),
    /// Seeds a shared record of kind `u16` into store state at the start of a check.
    Give(u16),
    Expect(bool),
    /// Asserts a binary comparison in a check, capturing both operand values for failure
    /// diagnostics.
    ExpectBin(Bin, bool),
    Return,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Const {
    Int(i64),
    Num(f64),
    Text(Arc<str>),
    Color(u32),
    Duration(i64),
    /// Constant pool holds only immutable scalars; empty lists and maps are allocated fresh each
    /// time.
    Nothing,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Path {
    pub root: PathRoot,
    pub steps: Vec<PathStep>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PathRoot {
    Local(u16),
    Global(u16),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PathStep {
    Field(u16),
    /// List index path step using the integer index stored in a local.
    Index(u16),
    /// Map lookup path step using the key stored in a local.
    Key(u16),
}

#[derive(Clone, Debug, PartialEq)]
pub struct ElementUse {
    pub element: u16,
    pub args: Vec<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueryWhat {
    List,
    First,
    Count,
    Get,
    Whole,
    Between,
}

#[derive(Clone, Debug, PartialEq)]
pub struct QueryUse {
    pub kind: u16,
    pub what: QueryWhat,
    pub filters: Vec<(u16, BinOp)>,
    pub test: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChangeUse {
    pub kind: u16,
    pub fields: Vec<(u16, Option<Bin>)>,
    pub because: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Code {
    /// The interpreter checks the argument and result types at a call boundary.
    pub inputs: Vec<Type>,
    pub result: Option<Type>,
    pub sort: Option<crate::ast::Sort>,
    pub name: Arc<str>,
    pub params: u16,
    pub locals: u16,
    pub captured: Vec<u16>,
    pub gives_back: Option<u16>,
    pub gives: bool,
    pub ops: Vec<Op>,
    pub spans: Vec<Span>,
    /// Source byte span for diagnostics and stack traces.
    pub at: Span,
}

impl Code {
    /// Source offsets can move when another module changes.
    pub fn does_the_same(&self, o: &Code) -> bool {
        let is = |c: &Code| (c.name.clone(), c.params, c.locals, c.gives_back, c.gives);
        is(self) == is(o) && self.inputs == o.inputs && self.result == o.result && self.sort == o.sort && self.captured == o.captured && self.ops == o.ops
    }
}

/// Shared metadata and constant pools emitted alongside all compiled functions.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tables {
    pub consts: Vec<Const>,
    pub paths: Vec<Path>,
    pub elements: Vec<ElementUse>,
    pub queries: Vec<QueryUse>,
    pub changes: Vec<ChangeUse>,
    /// Set of stdlib function IDs referenced anywhere in the compiled app.
    pub used: std::collections::BTreeSet<u16>,
}

pub fn emit(c: &Checked) -> (Vec<Code>, Tables) {
    let mut tables = Tables::default();
    let mut texts = HashMap::new();
    let funcs = c.funcs.iter().map(|f| Emitter::function(f, &mut tables, &mut texts, c)).collect();
    (funcs, tables)
}

pub(crate) fn emit_unit(c: &Checked, body: &Func) -> (Code, Tables) {
    let mut tables = Tables::default();
    let code = Emitter::function(body, &mut tables, &mut HashMap::new(), c);
    (code, tables)
}

pub fn has_value(t: &Type) -> bool {
    !matches!(t, Type::Nothing | Type::View | Type::Never)
}

struct Loop {
    start: u32,
    /// Jump indices awaiting patching to the loop exit.
    breaks: Vec<usize>,
    /// Jump indices awaiting patching to the loop continuation.
    continues: Vec<usize>,
    /// Write-back target `(local, path)` for mutable `for var` loops.
    back: Option<(u16, u32)>,
}

struct Emitter<'a> {
    ops: Vec<Op>,
    spans: Vec<Span>,
    locals: u16,
    loops: Vec<Loop>,
    tables: &'a mut Tables,
    texts: &'a mut HashMap<Arc<str>, u32>,
    checked: &'a Checked,
    gives: bool,
    at: Span,
}

impl<'a> Emitter<'a> {
    fn function(f: &Func, tables: &'a mut Tables, texts: &'a mut HashMap<Arc<str>, u32>, checked: &'a Checked) -> Code {
        let gives = has_value(&f.result);
        let mut e = Emitter { ops: Vec::new(), spans: Vec::new(), locals: f.locals.len() as u16, loops: Vec::new(), tables, texts, checked, gives, at: f.at };
        e.expr(&f.body);
        if has_value(&f.body.ty) && !gives {
            e.op(Op::Pop, f.at);
        }
        e.op(Op::Return, Span::new(f.at.end as usize, f.at.end as usize));
        Code {
            inputs: f.locals.iter().take(f.params as usize).map(|l| l.ty.clone()).collect(),
            result: Some(f.result.clone()),
            sort: Some(f.sort),
            at: f.at,
            name: f.name.clone(),
            params: f.params,
            locals: e.locals,
            captured: f.captured.clone(),
            gives_back: f.gives_back,
            gives,
            ops: e.ops,
            spans: e.spans,
        }
    }

    fn op(&mut self, op: Op, at: Span) -> usize {
        self.ops.push(op);
        self.spans.push(at);
        self.ops.len() - 1
    }
    fn here(&self) -> u32 {
        self.ops.len() as u32
    }
    /// Patches an earlier jump instruction to target the current offset.
    fn land(&mut self, jump: usize) {
        let to = self.here();
        self.aim(jump, to);
    }
    fn aim(&mut self, jump: usize, to: u32) {
        match &mut self.ops[jump] {
            Op::Jump(t) | Op::JumpFalse(t) | Op::AndFalse(t) | Op::OrTrue(t) | Op::JumpNone(t) | Op::JumpSome(t) | Op::NotCase(_, t) | Op::NextInt(_, t) | Op::NextItem(_, t) | Op::NextEntry(_, t) => {
                *t = to
            }
            op => unreachable!("{op:?} doesn't jump"),
        }
    }
    fn temp(&mut self) -> u16 {
        self.locals += 1;
        self.locals - 1
    }

    fn constant(&mut self, c: Const) -> u32 {
        if let Const::Text(t) = &c {
            if let Some(i) = self.texts.get(t) {
                return *i;
            }
            self.texts.insert(t.clone(), self.tables.consts.len() as u32);
        }
        self.tables.consts.push(c);
        self.tables.consts.len() as u32 - 1
    }

    fn path(&mut self, p: Path) -> u32 {
        if let Some(i) = self.tables.paths.iter().rposition(|o| *o == p) {
            return i as u32;
        }
        self.tables.paths.push(p);
        self.tables.paths.len() as u32 - 1
    }

    /// Evaluates dynamic indices in a place (such as `items[i + 1]`) into locals and builds its
    /// `Path`.
    fn place(&mut self, p: &Place) -> Path {
        let root = match p.root {
            Root::Local(s) => PathRoot::Local(s),
            Root::Global(g) => PathRoot::Global(g),
        };
        let steps = p
            .steps
            .iter()
            .map(|s| match s {
                Step::Field(f) => PathStep::Field(*f),
                Step::Index(e) => PathStep::Index(self.in_local(e, true)),
                Step::Key(e) => PathStep::Key(self.in_local(e, true)),
            })
            .collect();
        Path { root, steps }
    }

    /// Returns the local holding `e`, spilling into a temporary local if needed.
    fn in_local(&mut self, e: &E, may_change: bool) -> u16 {
        if let K::Local(s) = e.k
            && !may_change
        {
            return s;
        }
        self.expr(e);
        let t = self.temp();
        self.op(Op::Store(t), e.at);
        t
    }

    /// Folds chained field and index reads from a variable into a single `Path` load.
    fn read_path(&mut self, e: &E) -> Option<Path> {
        match &e.k {
            K::Local(s) => Some(Path { root: PathRoot::Local(*s), steps: Vec::new() }),
            K::Global(g) => Some(Path { root: PathRoot::Global(*g), steps: Vec::new() }),
            K::Field(b, f) => {
                let mut p = self.read_path(b)?;
                p.steps.push(PathStep::Field(*f));
                Some(p)
            }
            K::Index(b, i) if matches!(b.ty, Type::List(_)) && is_path(b) => {
                let i = self.in_local(i, false);
                let mut p = self.read_path(b)?;
                p.steps.push(PathStep::Index(i));
                Some(p)
            }
            _ => None,
        }
    }

    fn all(&mut self, list: &[E]) {
        for e in list {
            self.expr(e);
        }
    }

    fn expr(&mut self, e: &E) {
        let at = e.at;
        match &e.k {
            K::Int(v) => match i32::try_from(*v) {
                Ok(v) => {
                    self.op(Op::Int(v), at);
                }
                Err(_) => {
                    let c = self.constant(Const::Int(*v));
                    self.op(Op::Const(c), at);
                }
            },
            K::Num(v) => {
                let c = self.constant(Const::Num(*v));
                self.op(Op::Const(c), at);
            }
            K::Bool(v) => {
                self.op(Op::Bool(*v), at);
            }
            K::Text(t) => {
                let c = self.constant(Const::Text(t.clone()));
                self.op(Op::Const(c), at);
            }
            K::Color(v) => {
                let c = self.constant(Const::Color(*v));
                self.op(Op::Const(c), at);
            }
            K::Duration(v) => {
                let c = self.constant(Const::Duration(*v));
                self.op(Op::Const(c), at);
            }
            K::None => {
                self.op(Op::None, at);
            }
            K::Nothing => {}
            K::Local(s) => {
                self.op(Op::Load(*s), at);
            }
            K::Global(g) => {
                self.op(Op::Global(*g), at);
            }
            K::Field(b, f) => match self.read_path(e) {
                Some(p) => {
                    let p = self.path(p);
                    self.op(Op::Get(p), at);
                }
                None => {
                    self.expr(b);
                    self.op(Op::Field(*f), at);
                }
            },
            K::Index(b, i) => match if is_path(e) { self.read_path(e) } else { None } {
                Some(p) => {
                    let p = self.path(p);
                    self.op(Op::Get(p), at);
                }
                None => {
                    self.expr(b);
                    self.expr(i);
                    self.op(Op::Index, at);
                }
            },
            K::ToNum(a) => {
                self.expr(a);
                self.op(Op::ToNum, at);
            }
            K::Join(list) => {
                self.all(list);
                self.op(Op::Join(list.len() as u16), at);
            }
            K::Begin(own, a) => {
                self.expr(a);
                self.op(Op::Begin(*own), at);
            }
            K::Not(a) => {
                self.expr(a);
                self.op(Op::Not, at);
            }
            K::Minus(a) => {
                self.expr(a);
                self.op(Op::Minus, at);
            }
            K::Binary(op, a, b) => match op {
                BinOp::And | BinOp::Or => {
                    self.expr(a);
                    let j = self.op(if *op == BinOp::And { Op::AndFalse(0) } else { Op::OrTrue(0) }, at);
                    self.expr(b);
                    self.land(j);
                }
                BinOp::Else => {
                    self.expr(a);
                    let j = self.op(Op::JumpSome(0), at);
                    self.expr(b);
                    self.land(j);
                }
                _ => {
                    self.expr(a);
                    self.expr(b);
                    self.op(Op::Bin(bin(*op, &a.ty, &b.ty)), at);
                }
            },
            K::InRange(x, a, b, closed) => {
                self.expr(x);
                self.expr(a);
                self.expr(b);
                self.op(Op::InRange(*closed), at);
            }
            K::Call(f, args) => {
                self.all(args);
                self.op(Op::Call(*f), at);
            }
            K::CallOn(place, f, args) => {
                let p = self.place(place);
                self.all(args);
                let p = self.path(p);
                self.op(Op::Take(p), at);
                self.op(Op::Call(*f), at);
                // Mutating method calls return the updated receiver on top of the return value.
                self.op(Op::Set(p), at);
            }
            K::CallValue(f, args) => {
                self.all(args);
                self.expr(f);
                self.op(Op::CallValue(args.len() as u8), at);
            }
            K::Lib(id, args) => {
                self.tables.used.insert(*id);
                self.all(args);
                self.op(Op::Lib(*id, args.len() as u8), at);
            }
            K::LibOn(place, id, args) => {
                self.tables.used.insert(*id);
                let p = self.place(place);
                self.all(args);
                let p = self.path(p);
                self.op(Op::LibOn(*id, args.len() as u8, p), at);
            }
            K::Offer(id, args) => {
                self.all(args);
                self.op(Op::Offer(*id, args.len() as u8), at);
            }
            K::Record(r, fields) => {
                self.all(fields);
                self.op(Op::Record(*r), at);
            }
            K::Case(n, c, fields) => {
                self.all(fields);
                self.op(Op::Case(*n, *c), at);
            }
            K::List(items) => {
                self.all(items);
                self.op(Op::List(items.len() as u32), at);
            }
            K::Map(pairs) => {
                for (k, v) in pairs {
                    self.expr(k);
                    self.expr(v);
                }
                self.op(Op::Map(pairs.len() as u32), at);
            }
            K::Range(a, b, closed) => {
                self.expr(a);
                self.expr(b);
                self.op(Op::Range(*closed), at);
            }
            K::Lambda(f, captured) => {
                for c in captured {
                    self.op(Op::Load(*c), at);
                }
                self.op(Op::Closure(*f), at);
            }
            K::If(test, then, other) => {
                self.expr(test);
                let no = self.op(Op::JumpFalse(0), at);
                self.branch(then, &e.ty);
                match other {
                    Some(o) => {
                        let end = self.op(Op::Jump(0), at);
                        self.land(no);
                        self.branch(o, &e.ty);
                        self.land(end);
                    }
                    None => self.land(no),
                }
            }
            K::Is(slot, value) => {
                let is = |b| E { ty: Type::Bool, at, k: K::Bool(b) };
                self.expr(value);
                let no = self.op(Op::JumpNone(0), at);
                self.op(Op::Store(*slot), at);
                self.expr(&is(true));
                let end = self.op(Op::Jump(0), at);
                self.land(no);
                self.expr(&is(false));
                self.land(end);
            }
            K::IfLet { slot, value, more, then, other } => {
                self.expr(value);
                let no = self.op(Op::JumpNone(0), at);
                self.op(Op::Store(*slot), at);
                let more = more.as_ref().map(|m| {
                    self.expr(m);
                    self.op(Op::JumpFalse(0), m.at)
                });
                self.branch(then, &e.ty);
                let end = self.op(Op::Jump(0), at);
                self.land(no);
                if let Some(m) = more {
                    self.land(m);
                }
                if let Some(o) = other {
                    self.branch(o, &e.ty);
                }
                self.land(end);
            }
            K::Match(slot, value, arms) => {
                self.expr(value);
                self.op(Op::Store(*slot), at);
                let mut ends = Vec::new();
                for arm in arms {
                    let mut hits = Vec::new();
                    let mut miss = Vec::new();
                    for (i, p) in arm.patterns.iter().enumerate() {
                        for m in std::mem::take(&mut miss) {
                            self.land(m);
                        }
                        match p {
                            Pat::Else => {}
                            Pat::None => {
                                // Leave the unwrapped value on the stack when present.
                                self.op(Op::Load(*slot), at);
                                self.op(Op::None, at);
                                self.op(Op::Bin(Bin::Eq), at);
                                miss.push(self.op(Op::JumpFalse(0), at));
                            }
                            Pat::Case(c, binds) => {
                                let j = self.op(Op::NotCase(*c, 0), at);
                                // Insert the local load immediately before the jump target.
                                self.ops.insert(j, Op::Load(*slot));
                                self.spans.insert(j, at);
                                miss.push(j + 1);
                                for (f, to) in binds {
                                    self.op(Op::CaseField(*slot, *f), at);
                                    self.op(Op::Store(*to), at);
                                }
                            }
                            Pat::Value(v) if matches!(v.k, K::InRange(..)) => {
                                self.expr(v);
                                miss.push(self.op(Op::JumpFalse(0), v.at));
                            }
                            Pat::Value(v) => {
                                self.op(Op::Load(*slot), v.at);
                                self.expr(v);
                                self.op(Op::Bin(Bin::Eq), v.at);
                                miss.push(self.op(Op::JumpFalse(0), v.at));
                            }
                        }
                        if i + 1 < arm.patterns.len() {
                            hits.push(self.op(Op::Jump(0), at));
                        }
                    }
                    for h in hits {
                        self.land(h);
                    }
                    if let Some(w) = &arm.when {
                        self.expr(w);
                        miss.push(self.op(Op::JumpFalse(0), w.at));
                    }
                    self.branch(&arm.body, &e.ty);
                    ends.push(self.op(Op::Jump(0), at));
                    for m in miss {
                        self.land(m);
                    }
                }
                for e in ends {
                    self.land(e);
                }
            }
            K::Block(stmts, last) => {
                self.stmts(stmts);
                if let Some(l) = last {
                    self.expr(l);
                }
            }
            K::Element(id, args, children) => {
                for (_, v) in args {
                    self.expr(v);
                }
                self.tables.elements.push(ElementUse { element: *id, args: args.iter().map(|(i, _)| *i).collect() });
                let n = self.tables.elements.len() as u32 - 1;
                self.op(Op::Element(n), at);
                if let Some(c) = children {
                    self.stmts(c);
                }
                self.op(Op::Close, at);
            }
            K::Data(d) => {
                let what = match &d.what {
                    DataWhat::List => QueryWhat::List,
                    DataWhat::First => QueryWhat::First,
                    DataWhat::Count => QueryWhat::Count,
                    DataWhat::Get(id) => {
                        self.expr(id);
                        QueryWhat::Get
                    }
                    DataWhat::Whole(id) => {
                        self.expr(id);
                        QueryWhat::Whole
                    }
                    DataWhat::Between(a, b) => {
                        self.expr(a);
                        self.expr(b);
                        QueryWhat::Between
                    }
                };
                for (_, _, v) in &d.filters {
                    self.expr(v);
                }
                if let Some(t) = &d.test {
                    self.expr(t);
                }
                self.tables.queries.push(QueryUse { kind: d.kind, what, filters: d.filters.iter().map(|(f, op, _)| (*f, *op)).collect(), test: d.test.is_some() });
                let n = self.tables.queries.len() as u32 - 1;
                self.op(Op::Query(n), at);
            }
            K::Add(thing, because) => {
                self.expr(thing);
                if let Some(b) = because {
                    self.expr(b);
                }
                let Type::Record(kind) = thing.ty else { unreachable!("checked") };
                self.op(Op::Add(kind, because.is_some()), at);
            }
        }
    }

    /// Emits one branch of a conditional, maintaining balanced stack depth across branches.
    fn branch(&mut self, e: &E, ty: &Type) {
        self.expr(e);
        if has_value(&e.ty) && !has_value(ty) {
            self.op(Op::Pop, e.at);
        }
    }

    fn stmts(&mut self, list: &[S]) {
        for s in list {
            self.stmt(s);
        }
    }

    fn stmt(&mut self, s: &S) {
        match s {
            S::Let(slot, e) => {
                self.expr(e);
                self.op(Op::Store(*slot), e.at);
            }
            S::Set(place, op, e) => {
                let p = self.place(place);
                self.expr(e);
                let p = self.path(p);
                self.op(
                    match op {
                        None => Op::Set(p),
                        Some(op) => Op::Update(p, bin(*op, &place.ty, &e.ty)),
                    },
                    e.at,
                );
            }
            S::Expr(e) => {
                self.expr(e);
                if has_value(&e.ty) {
                    self.op(Op::Pop, e.at);
                }
            }
            S::For { item, index, over, back, body } => self.for_loop(*item, *index, over, back.as_ref(), body),
            S::While(test, body) => {
                let start = self.here();
                self.expr(test);
                let out = self.op(Op::JumpFalse(0), test.at);
                self.loops.push(Loop { start, breaks: vec![out], continues: Vec::new(), back: None });
                self.stmts(body);
                self.end_loop(test.at);
            }
            S::Break | S::Continue => {
                let at = self.spans.last().copied().unwrap_or(self.at);
                let back = self.loops.last().expect("checked").back;
                if let S::Break = s {
                    if let Some((item, path)) = back {
                        self.op(Op::Load(item), at);
                        self.op(Op::Set(path), at);
                    }
                    let j = self.op(Op::Jump(0), at);
                    self.loops.last_mut().expect("checked").breaks.push(j);
                } else {
                    let j = self.op(Op::Jump(0), at);
                    self.loops.last_mut().expect("checked").continues.push(j);
                }
            }
            S::Return(e) => {
                let mut at = self.spans.last().copied().unwrap_or(self.at);
                if let Some(e) = e {
                    self.expr(e);
                    at = e.at;
                    if has_value(&e.ty) && !self.gives {
                        self.op(Op::Pop, at);
                    }
                }
                // Flush mutable `for var` loop elements back to their collections before exiting
                // the loop.
                for i in (0..self.loops.len()).rev() {
                    if let Some((item, path)) = self.loops[i].back {
                        self.op(Op::Load(item), at);
                        self.op(Op::Set(path), at);
                    }
                }
                self.op(Op::Return, at);
            }
            S::Change { thing, set, because } => {
                self.expr(thing);
                let Type::Record(kind) = thing.ty else { unreachable!("checked") };
                let types = &self.checked.types.records[kind as usize].fields;
                let mut fields = Vec::new();
                for (f, op, v) in set {
                    self.expr(v);
                    fields.push((*f, op.map(|op| bin(op, &types[*f as usize].ty, &v.ty))));
                }
                if let Some(b) = because {
                    self.expr(b);
                }
                self.tables.changes.push(ChangeUse { kind, fields, because: because.is_some() });
                let n = self.tables.changes.len() as u32 - 1;
                self.op(Op::Change(n), thing.at);
            }
            S::Delete(thing, because, for_good) => {
                self.expr(thing);
                if let Some(b) = because {
                    self.expr(b);
                }
                let Type::Record(kind) = thing.ty else { unreachable!("checked") };
                self.op(Op::Delete(kind, because.is_some(), *for_good), thing.at);
            }
            S::Start(f, args) => {
                self.all(args);
                let at = args.first().map_or_else(|| self.spans.last().copied().unwrap_or(self.at), |a| a.at);
                self.op(Op::Start(*f), at);
            }
            S::Given(g, e) => {
                self.expr(e);
                self.op(Op::Given(*g), e.at);
            }
            S::GivenThing(e) => {
                self.expr(e);
                let Type::Record(kind) = e.ty else { unreachable!("checked") };
                self.op(Op::Give(kind), e.at);
            }
            S::Expect(e, say) => {
                let sides = match &e.k {
                    K::Binary(op, a, b) if !matches!(op, BinOp::And | BinOp::Or | BinOp::Else) => Some((op, a, b)),
                    _ => None,
                };
                match sides {
                    Some((_, a, b)) => {
                        self.expr(a);
                        self.expr(b);
                    }
                    None => self.expr(e),
                }
                if let Some(s) = say {
                    self.expr(s);
                }
                let op = match sides {
                    Some((op, a, b)) => Op::ExpectBin(bin(*op, &a.ty, &b.ty), say.is_some()),
                    None => Op::Expect(say.is_some()),
                };
                self.op(op, e.at);
            }
        }
    }

    fn end_loop(&mut self, at: Span) {
        let l = self.loops.pop().expect("a loop");
        for c in l.continues {
            self.aim(c, l.start);
        }
        self.op(Op::Jump(l.start), at);
        for b in l.breaks {
            self.land(b);
        }
    }

    fn for_loop(&mut self, item: u16, index: Option<u16>, over: &E, back: Option<&Place>, body: &[S]) {
        let at = over.at;
        if let Some(place) = back {
            let list = self.place(place);
            let i = self.temp();
            self.op(Op::Int(0), at);
            self.op(Op::Store(i), at);
            let mut one = list.clone();
            one.steps.push(PathStep::Index(i));
            let (list, one) = (self.path(list), self.path(one));
            let start = self.here();
            self.op(Op::Load(i), at);
            self.op(Op::Count(list), at);
            self.op(Op::Bin(Bin::LtI), at);
            let out = self.op(Op::JumpFalse(0), at);
            self.op(Op::Get(one), at);
            self.op(Op::Store(item), at);
            if let Some(n) = index {
                self.op(Op::Load(i), at);
                self.op(Op::Store(n), at);
            }
            self.loops.push(Loop { start, breaks: vec![], continues: Vec::new(), back: Some((item, one)) });
            self.stmts(body);
            // `continue` lands here to write back the current item and advance.
            let l = self.loops.pop().expect("a loop");
            for c in l.continues {
                self.land(c);
            }
            self.op(Op::Load(item), at);
            self.op(Op::Set(one), at);
            self.op(Op::Int(1), at);
            let counter = self.path(Path { root: PathRoot::Local(i), steps: Vec::new() });
            self.op(Op::Update(counter, Bin::AddI), at);
            self.op(Op::Jump(start), at);
            self.land(out);
            for b in l.breaks {
                self.land(b);
            }
            return;
        }
        // Allocate two adjacent locals: the collection being iterated and the current index.
        let a = self.temp();
        let b = self.temp();
        let range = match &over.k {
            K::Range(from, to, closed) if index.is_none() => {
                self.expr(from);
                self.op(Op::Store(a), at);
                self.expr(to);
                if *closed {
                    self.op(Op::Int(1), at);
                    self.op(Op::Bin(Bin::AddI), at);
                }
                self.op(Op::Store(b), at);
                true
            }
            _ => {
                self.expr(over);
                self.op(Op::Store(a), at);
                self.op(Op::Int(0), at);
                self.op(Op::Store(b), at);
                false
            }
        };
        let start = self.here();
        let out = if range {
            self.op(Op::NextInt(a, 0), at)
        } else if matches!(over.ty, Type::Map(..)) {
            self.op(Op::NextEntry(a, 0), at)
        } else {
            self.op(Op::NextItem(a, 0), at)
        };
        self.op(Op::Store(item), at);
        if matches!(over.ty, Type::Map(..)) {
            self.op(index.map_or(Op::Pop, Op::Store), at);
        } else if let Some(n) = index {
            // The loop counter already points to the next element.
            self.op(Op::Load(b), at);
            self.op(Op::Int(1), at);
            self.op(Op::Bin(Bin::SubI), at);
            self.op(Op::Store(n), at);
        }
        self.loops.push(Loop { start, breaks: vec![out], continues: Vec::new(), back: None });
        self.stmts(body);
        self.end_loop(at);
    }
}

fn is_path(e: &E) -> bool {
    match &e.k {
        K::Local(_) | K::Global(_) => true,
        K::Field(b, _) => is_path(b),
        K::Index(b, _) => matches!(b.ty, Type::List(_)) && is_path(b),
        _ => false,
    }
}

fn bin(op: BinOp, a: &Type, b: &Type) -> Bin {
    let ints = *a == Type::Int && *b == Type::Int;
    let nums = *a == Type::Num && *b == Type::Num;
    macro_rules! pick {
        ($i:ident, $n:ident, $o:ident) => {
            if ints {
                Bin::$i
            } else if nums {
                Bin::$n
            } else {
                Bin::$o
            }
        };
    }
    match op {
        BinOp::Add => pick!(AddI, AddN, Add),
        BinOp::Sub => pick!(SubI, SubN, Sub),
        BinOp::Mul => pick!(MulI, MulN, Mul),
        BinOp::Div => pick!(DivI, DivN, Div),
        BinOp::Rem => pick!(RemI, RemN, Rem),
        BinOp::Lt => pick!(LtI, LtN, Lt),
        BinOp::Le => pick!(LeI, LeN, Le),
        BinOp::Gt => pick!(GtI, GtN, Gt),
        BinOp::Ge => pick!(GeI, GeN, Ge),
        BinOp::Eq => Bin::Eq,
        BinOp::Ne => Bin::Ne,
        BinOp::In => Bin::In,
        BinOp::And | BinOp::Or | BinOp::Else => unreachable!("these jump"),
    }
}

/// Disassembles function bytecode into readable text for tests.
pub fn show(code: &Code) -> String {
    let lib = library();
    let mut out = format!("{} ({} locals)\n", code.name, code.locals);
    for (i, op) in code.ops.iter().enumerate() {
        let extra = match op {
            Op::Lib(id, _) | Op::LibOn(id, _, _) => format!("  {}", lib.entries[*id as usize].key),
            _ => String::new(),
        };
        out.push_str(&format!("{i:4} {op:?}{extra}\n"));
    }
    out
}
