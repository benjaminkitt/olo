//! Statement type checking.

use std::collections::HashSet;

use super::exprs::can_show;
use super::{Checker, Global, GlobalKind, Var, Want};
use crate::ast::{BinOp, Block, Expr, ExprKind, Sort, Stmt, StmtKind};
use crate::hir::{E, K, S};
use crate::problem::Problem;
use crate::types::Type;

impl Checker<'_> {
    /// Type-checks a block, returning its final expression's value when requested.
    pub(super) fn block(&mut self, b: &Block, want: Want) -> E {
        // Scope `through` (verified `?.` chain) to the current statement, not nested functions.
        let through = std::mem::replace(&mut self.through, false);
        let e = self.block_itself(b, want);
        self.through = through;
        e
    }

    fn block_itself(&mut self, b: &Block, want: Want) -> E {
        self.cx().scopes.push(Vec::new());
        let mut out = Vec::new();
        let mut last = None;
        let mut never = false;
        for (i, s) in b.body.iter().enumerate() {
            let end = i + 1 == b.body.len();
            if never {
                self.say(s.at, "This is never reached.");
                never = false;
            }
            if end
                && !matches!(want, Want::Ignore)
                && let StmtKind::Expr(e) = &s.kind
            {
                last = Some(self.expr(e, want));
                break;
            }
            match self.stmt(s) {
                Some(s) => {
                    never = ends(&s);
                    out.push(s);
                }
                None => continue,
            }
        }
        self.end_scope(b.at.end);
        let ty = match &last {
            Some(e) => e.ty.clone(),
            None if never => Type::Never,
            None => Type::Nothing,
        };
        match last {
            Some(e) if out.is_empty() => E { at: e.at, ..e },
            last => E { ty, at: b.at, k: K::Block(out, last.map(Box::new)) },
        }
    }

    /// Guards optional-chained assignments (`draft?.name = t`) so they run only when present.
    fn if_there(&mut self, parts: &[&Expr], s: &Stmt) -> Option<S> {
        let mut there: Option<E> = None;
        for p in parts {
            let none = Expr { kind: ExprKind::None, at: p.at };
            let is = ExprKind::Binary(BinOp::Ne, Box::new((*p).clone()), Box::new(none));
            let is = self.expr(&Expr { kind: is, at: p.at }, Want::Is(&Type::Bool));
            there = Some(match there {
                Some(a) => E { ty: Type::Bool, at: s.at, k: K::Binary(BinOp::And, Box::new(a), Box::new(is)) },
                None => is,
            });
        }
        self.through = true;
        let does = self.stmt(s);
        self.through = false;
        let body = E { ty: Type::Nothing, at: s.at, k: K::Block(vec![does?], None) };
        let k = K::If(Box::new(there?), Box::new(body), None);
        Some(S::Expr(E { ty: Type::Nothing, at: s.at, k }))
    }

    pub(super) fn stmts(&mut self, b: &Block) -> Vec<S> {
        match self.block(b, Want::Ignore).k {
            K::Block(s, None) => s,
            _ => Vec::new(),
        }
    }

    fn stmt(&mut self, s: &Stmt) -> Option<S> {
        let at = s.at;
        match &s.kind {
            StmtKind::Let { name, ty, value, var } => {
                let ty = ty.as_ref().map(|t| self.ty(t));
                let mut e = self.expr(value, ty.as_ref().map_or(Want::Any, Want::Is));
                if let Some(t) = &ty {
                    e = self.coerce(e, t);
                }
                let ty = ty.unwrap_or_else(|| e.ty.clone());
                match &ty {
                    Type::Nothing => self.say(value.at, "This returns nothing, so there is nothing to name."),
                    Type::View => self.say(value.at, "Parts of a window can't be named. Make a `view` function for them."),
                    Type::Missing => self.problem(Problem::new(value.at, "The type can't be inferred from `none`.").help(format!("Write it out: `var {}: Text? = none`", &**name))),
                    Type::List(t) if **t == Type::Missing => {
                        self.problem(Problem::new(value.at, "The type can't be inferred from an empty list.").help(format!("Write it out: `var {}: List<Text> = []`", &**name)))
                    }
                    Type::Map(t, _) if **t == Type::Missing => {
                        self.problem(Problem::new(value.at, "The type can't be inferred from an empty map.").help(format!("Write it out: `var {}: Map<Text, Int> = [:]`", &**name)))
                    }
                    _ => {}
                }
                let ty = if matches!(ty, Type::Nothing | Type::View | Type::Missing) { Type::Unknown } else { ty };
                let slot = self.local_after(name, ty, *var, value.at.end);
                Some(S::Let(slot, e))
            }
            StmtKind::State { name, ty, value } => {
                if self.sort() != Sort::View {
                    self.problem(Problem::new(at, "Only an app and a `view` can have a `state`.").help("Here, `let` names a value and `var` one that changes until the function ends."));
                }
                let ty = ty.as_ref().map(|t| self.ty(t));
                let mut e = self.expr(value, ty.as_ref().map_or(Want::Any, Want::Is));
                if let Some(t) = &ty {
                    e = self.coerce(e, t);
                }
                let ty = ty.unwrap_or_else(|| e.ty.clone());
                let unclear = matches!(&ty, Type::Missing | Type::Nothing | Type::View) || matches!(&ty, Type::List(t) | Type::Map(t, _) if **t == Type::Missing);
                if unclear {
                    self.problem(Problem::new(value.at, "The type can't be inferred from this value.").help(format!("Write it out: `state {}: Text? = none`", &**name)));
                    return None;
                }
                let own = self.out.globals.len() as u16;
                self.out.globals.push(Global {
                    name: format!("{} of a part, {own}", &**name).into(),
                    ty: Type::Map(Type::Int.into(), ty.clone().into()),
                    kind: GlobalKind::State,
                    init: None,
                    lines: Vec::new(),
                    at,
                    own: true,
                });
                let slot = self.local_named("".into(), Type::Int, false, None);
                let symbol = self.symbol(&name.text, &ty, "state", name.at, value.at.end);
                let v = Var { symbol, declared: Some(name.at), name: name.text.clone(), slot, ty, var: true, copy: false, own: Some(own) };
                self.cx().scopes.last_mut().expect("a scope").push(v);
                Some(S::Let(slot, E { ty: Type::Int, at, k: K::Begin(own, Box::new(e)) }))
            }
            StmtKind::LetElse { name, value, other } => {
                let v = self.expr(value, Want::Any);
                let inner = self.inside_option(&v);
                let o = self.block(other, Want::Ignore);
                if o.ty != Type::Never && !self.sort_shows() {
                    self.problem(Problem::new(other.at, "The `else` block must leave the function or loop.").help("End it with `return`, `break` or `continue`."));
                }
                let slot = self.local_after(name, inner.clone(), false, other.at.end);
                let k = K::Binary(crate::ast::BinOp::Else, Box::new(v), Box::new(E { ty: Type::Never, ..o }));
                Some(S::Let(slot, E { ty: inner, at, k }))
            }
            StmtKind::Set { to, .. } if !self.through && !may_be_missing(to).is_empty() => self.if_there(&may_be_missing(to), s),
            StmtKind::Set { to, op, value } => {
                let place = self.place(to);
                let Some(place) = place else {
                    self.expr(value, Want::Any);
                    return None;
                };
                let mut e = self.expr(value, Want::Is(&place.ty.clone()));
                if let Some(op) = op {
                    // Type-check compound assignment using the underlying binary operator before
                    // lowering.
                    let old = E { ty: place.ty.clone(), at: to.at, k: K::Nothing };
                    let sum = self.arithmetic(*op, old, e.clone(), at, place.ty == Type::Num);
                    if sum.ty.is_unknown() {
                        return None;
                    }
                    if let K::Binary(_, _, b) = &sum.k {
                        e = (**b).clone();
                    }
                    self.coerce(sum, &place.ty);
                } else {
                    e = self.coerce(e, &place.ty);
                }
                Some(S::Set(place, *op, e))
            }
            StmtKind::For { names, apart, var, over, body } => {
                let list = self.expr(over, Want::Any);
                let (item, key) = match &list.ty {
                    Type::List(t) => ((**t).clone(), Type::Int),
                    Type::Map(k, v) => ((**v).clone(), (**k).clone()),
                    Type::Unknown => (Type::Unknown, Type::Unknown),
                    t => {
                        let t = self.show(t);
                        let mut p = Problem::new(over.at, format!("You can't loop over {t}."));
                        if list.ty == Type::Int {
                            p = p.fix("count up to it", over.at, format!("0..<{}", self.src(over.at)));
                        } else if list.ty == Type::Text {
                            p = p.help("Use `text.chars` or `text.lines`.");
                        } else if matches!(list.ty, Type::Option(_)) {
                            p = p.help("It may be missing. Use `x ?? []`.");
                        }
                        self.problem(p);
                        (Type::Unknown, Type::Unknown)
                    }
                };
                let is_map = matches!(list.ty, Type::Map(..));
                // Destructure tuple elements in `for (a, b) in ...`, or fall back to `(item,
                // index)` for non-tuples.
                let (mut names, mut body) = (names.clone(), body.clone());
                if !apart.is_empty() {
                    let together = self.out.types.in_pair(&item).map(|p| p.len());
                    if together == Some(apart.len()) && !(is_map && names.is_empty()) {
                        if *var {
                            let help = "Change it in the list: `list[i] = (…)`.";
                            self.problem(Problem::new(apart[0].at, "These are copies of the items in the list.").help(help));
                        }
                        let whole = crate::ast::Name { text: format!("({})", apart[0].at.start).into(), at: apart[0].at };
                        let mut all: Vec<_> = crate::parse::each_apart(&whole, apart.clone(), false).collect();
                        all.append(&mut body.body);
                        body.body = all;
                        names.push(whole);
                    } else if names.is_empty() && together.is_none() {
                        names = apart.clone();
                    } else {
                        let has = together.map_or("one value".to_string(), crate::parse_count);
                        self.say(apart[0].at, format!("Each item holds {has}, and here are {}.", apart.len()));
                        names.push(apart[0].clone());
                    }
                }
                let body = &body;
                if names.len() > 2 || (is_map && names.len() != 2) {
                    self.problem(Problem::new(names[0].at, "This doesn't match what the loop provides.").help("Write `for item in list`, `for i, item in list` or `for key, value in map`."));
                }
                let back = if *var {
                    let p = self.place(over);
                    if is_map {
                        self.say(over.at, "Entries of a map are changed with `map[key] = …`.");
                    }
                    Some(p?)
                } else {
                    None
                };
                self.cx().scopes.push(Vec::new());
                let index = (names.len() == 2).then(|| self.local_after(&names[0], key, false, body.at.start));
                let item = self.local_after(names.last().expect("a name"), item, *var, body.at.start);
                self.cx().loops += 1;
                let body = self.stmts(body);
                self.cx().loops -= 1;
                self.end_scope(at.end);
                Some(S::For { item, index, over: list, back, body })
            }
            StmtKind::While(test, body) => {
                self.cx().scopes.push(Vec::new());
                let t = self.test(test);
                self.cx().loops += 1;
                let body = self.stmts(body);
                self.cx().loops -= 1;
                self.end_scope(at.end);
                Some(S::While(t, body))
            }
            StmtKind::Return(e) => {
                let result = self.cx().result.clone();
                let e = match (e, &result) {
                    (None, Type::Nothing | Type::View) => None,
                    (None, t) => {
                        let t = self.show(t);
                        self.say(at, format!("This must return {}.", super::exprs::a(&t)));
                        None
                    }
                    (Some(e), Type::Nothing | Type::View) => {
                        let v = self.expr(e, Want::Any);
                        if !matches!(v.ty, Type::Nothing | Type::Unknown) {
                            self.problem(
                                Problem::new(e.at, "This function returns nothing.").help("Write its result after the parentheses: `fn name() -> Int { … }`. The result of a lambda is its last line."),
                            );
                        }
                        Some(v)
                    }
                    (Some(e), t) => {
                        let v = self.expr(e, Want::Is(t));
                        Some(self.coerce(v, t))
                    }
                };
                Some(S::Return(e))
            }
            StmtKind::Break | StmtKind::Continue => {
                if self.cx().loops == 0 {
                    self.say(at, "This only makes sense inside a loop.");
                }
                Some(if matches!(s.kind, StmtKind::Break) { S::Break } else { S::Continue })
            }
            StmtKind::Expr(Expr { kind: ExprKind::Call(f, ..), .. }) if !self.through && !may_be_missing(f).is_empty() => self.if_there(&may_be_missing(f), s),
            StmtKind::Expr(e) => {
                let v = self.expr(e, Want::Ignore);
                self.unused(&v);
                Some(S::Expr(v))
            }
            StmtKind::Change { thing, set, because } => {
                self.must_change(at, "change your data");
                let t = self.expr(thing, Want::Any);
                let Type::Record(r) = t.ty else {
                    match &t.ty {
                        Type::Unknown => {}
                        Type::Option(_) => self.problem(Problem::new(thing.at, "This may be missing.").help("Use `if let e = … { change e { … } }`.")),
                        _ => self.problem(Problem::new(thing.at, "`change` is for shared data.").help("Change the app's own values with `x.field = value`.")),
                    }
                    return None;
                };
                let kind = self.out.types.records[r as usize].clone();
                if !kind.shared {
                    self.problem(Problem::new(thing.at, format!("`{}` isn't a kind of shared data.", kind.name)).help("Change the app's own values with `x.field = value`."));
                    return None;
                }
                let mut out = Vec::new();
                for (name, op, value) in set {
                    let Some(f) = kind.field(name).filter(|f| (*f as usize) < kind.declared()) else {
                        self.no_field(name, &t.ty);
                        continue;
                    };
                    self.may_see(r, name);
                    let ty = kind.fields[f as usize].ty.clone();
                    let mut v = self.expr(value, Want::Is(&ty));
                    if let Some(op) = op {
                        let old = E { ty: ty.clone(), at: name.at, k: K::Nothing };
                        let sum = self.arithmetic(*op, old, v.clone(), value.at, ty == Type::Num);
                        if let K::Binary(_, _, b) = &sum.k {
                            v = (**b).clone();
                        }
                        self.coerce(sum, &ty);
                    } else {
                        v = self.coerce(v, &ty);
                    }
                    out.push((f, *op, v));
                }
                if set.is_empty() {
                    self.say(at, "This changes nothing.");
                }
                let because = because.as_ref().map(|b| self.reason(b));
                self.need(crate::access::Access::Change(kind.name.clone()), at, because.is_some());
                Some(S::Change { thing: t, set: out, because })
            }
            StmtKind::Delete { for_good, thing, because } => {
                self.must_change(at, "delete from your data");
                let t = self.expr(thing, Want::Any);
                let because = because.as_ref().map(|b| self.reason(b));
                match t.ty {
                    Type::Record(r) if self.out.types.records[r as usize].shared => {
                        let name = self.out.types.records[r as usize].name.clone();
                        self.need(crate::access::Access::Delete(name), at, because.is_some());
                        Some(S::Delete(t, because, *for_good))
                    }
                    Type::Unknown => None,
                    _ => {
                        self.problem(Problem::new(thing.at, "`delete` is for one item of shared data.").help("To take something out of a list, use `list.remove(i)` or `list.remove_all(x => …)`."));
                        None
                    }
                }
            }
            StmtKind::Start(e) => {
                if !matches!(self.sort(), Sort::Action | Sort::Task) {
                    self.must_change(at, "start a task");
                }
                let v = self.starting(|c| c.expr(e, Want::Ignore));
                match v.k {
                    K::Call(f, args) if self.sigs[f as usize].sort == Sort::Task => Some(S::Start(f, args)),
                    _ => {
                        if !v.ty.is_unknown() {
                            self.problem(Problem::new(e.at, "Only a `task` can be started.").help("For example: `start load_weather()`"));
                        }
                        None
                    }
                }
            }
            StmtKind::Given(name, e) => {
                if self.sort() != Sort::Check {
                    self.say(at, "`given` belongs in a check.");
                }
                let Some(id) = self.globals.get(&name.text).copied() else {
                    self.no_name(name);
                    return None;
                };
                if self.out.globals[id as usize].kind == GlobalKind::Let {
                    self.say(name.at, "This never changes.");
                }
                let ty = self.out.globals[id as usize].ty.clone();
                self.cx().given = true;
                let v = self.expr(e, Want::Is(&ty));
                let v = self.coerce(v, &ty);
                self.cx().given = false;
                Some(S::Given(id, v))
            }
            StmtKind::GivenThing(e) => {
                if self.sort() != Sort::Check {
                    self.say(at, "`given` belongs in a check.");
                }
                self.cx().given = true;
                let v = self.expr(e, Want::Any);
                self.cx().given = false;
                match v.ty {
                    Type::Record(r) if self.out.types.records[r as usize].shared => Some(S::GivenThing(v)),
                    Type::Unknown => None,
                    _ => {
                        self.problem(Problem::new(e.at, "This isn't shared data.").help(
                            "Write `given Event(title: \"Dentist\", start: s, end: s + 1h)` for shared data, or `given name \
                             = value` for the app's own values.",
                        ));
                        None
                    }
                }
            }
            StmtKind::Expect(e, say) => {
                if self.sort() != Sort::Check {
                    self.say(at, "`expect` belongs in a check.");
                }
                let before = self.problems.len();
                let v = self.expr(e, Want::Is(&Type::Bool));
                let v = self.condition(v);
                // Skip unused-value warnings when prior errors left the expression's type unknown.
                let fine = self.problems.len() == before && !v.ty.is_unknown();
                if fine && !looks_at_something(&v, &self.looks) {
                    self.problem(Problem::new(e.at, "This doesn't look at the app, so it tests nothing.").help(
                        "Compare a result the player can see or hear with `screen.count(\"enemy\")`, `screen.has(\"Game over\")` or \
                         `sounds.count()`.",
                    ));
                }
                let say = say.as_ref().map(|s| self.reason(s));
                Some(S::Expect(v, say))
            }
        }
    }

    fn sort_shows(&self) -> bool {
        matches!(self.sort(), Sort::View)
    }

    /// Warns/errors on an expression statement whose computed value is discarded.
    fn unused(&mut self, v: &E) {
        if matches!(v.ty, Type::Nothing | Type::Never | Type::View | Type::Unknown) {
            return;
        }
        let does = match &v.k {
            K::LibOn(..) | K::CallOn(..) | K::Add(..) | K::CallValue(..) => true,
            K::Call(f, _) => self.sigs[*f as usize].sort != Sort::Fn,
            K::Lib(l, _) => !matches!(self.lib.entries[*l as usize].sort, Sort::Fn),
            K::Match(..) | K::If(..) | K::IfLet { .. } => true,
            _ => false,
        };
        if does {
            return;
        }
        let src = self.src(v.at);
        let p = if self.sort() == Sort::View && can_show(&v.ty) {
            let content = if v.ty == Type::Text { src.to_string() } else { format!("\"{{{src}}}\"") };
            Problem::new(v.at, "This value isn't shown.").fix("show it as text", v.at, format!("Text({content})"))
        } else if self.sort() == Sort::Check && v.ty == Type::Bool {
            Problem::new(v.at, "This value isn't used.").fix("expect it", v.at.before(), "expect ")
        } else {
            Problem::new(v.at, "This computes a value that isn't used.").help("Give it a name with `let`, or take it out.")
        };
        self.problem(p);
    }
}

/// Returns true if statement `s` diverges (always returns, breaks, or continues).
fn ends(s: &S) -> bool {
    match s {
        S::Return(_) | S::Break | S::Continue => true,
        S::Expr(e) => e.ty == Type::Never,
        _ => false,
    }
}

/// Returns true if an `expect` expression depends on live app state or screen output.
fn looks_at_something(e: &E, own: &HashSet<u32>) -> bool {
    let looks_at_something = |e: &E| looks_at_something(e, own);
    let any = |l: &[E]| l.iter().any(looks_at_something);
    match &e.k {
        K::Lib(l, args) => crate::library::library().entries[*l as usize].sort == Sort::Check || any(args),
        K::Lambda(f, _) => own.contains(f),
        K::Data(_) => true,
        K::Local(_) => true,
        K::Not(a) | K::Minus(a) | K::ToNum(a) | K::Field(a, _) => looks_at_something(a),
        K::Binary(_, a, b) | K::Index(a, b) | K::Range(a, b, _) => looks_at_something(a) || looks_at_something(b),
        K::InRange(a, b, c, _) => looks_at_something(a) || looks_at_something(b) || looks_at_something(c),
        K::Call(f, l) => own.contains(f) || any(l),
        K::Join(l) | K::List(l) => any(l),
        K::Block(..) | K::If(..) | K::IfLet { .. } | K::Match(..) => true,
        _ => false,
    }
}

/// Collects every optional-chain prefix (`?.`) in a place expression from outermost to innermost.
fn may_be_missing(e: &Expr) -> Vec<&Expr> {
    match &e.kind {
        ExprKind::Maybe(on, _) => {
            let mut all = may_be_missing(on);
            all.push(on);
            all
        }
        ExprKind::Field(on, _) | ExprKind::Index(on, _) => may_be_missing(on),
        _ => vec![],
    }
}
