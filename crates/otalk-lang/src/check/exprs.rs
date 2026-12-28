//! Expression type checking and coercion.

use std::sync::Arc;

use super::{Checker, GlobalKind, Var, Want};
use crate::ast::{Arg, Arm, BinOp, Block, Cond, Expr, ExprKind, If, Name, Part, Pattern, Sort, Test};
use crate::hir::{self, E, K, Pat, Place, Root, S, Step};
use crate::library::{key_name, meant_key};
use crate::problem::{Problem, Span, closest};
use crate::types::Type;

impl Checker<'_> {
    pub(super) fn expr(&mut self, e: &Expr, want: Want) -> E {
        let value = self.expr_inner(e, want);
        if !self.synthetic && !value.ty.is_unknown() {
            let ty = match (&value.ty, want) {
                (Type::Missing, Want::Is(t @ Type::Option(_))) => t,
                (t, _) => t,
            };
            if !matches!(e.kind, ExprKind::Lambda(..)) {
                self.out.symbols.expressions.push((e.at, ty.clone()));
            }
        }
        value
    }

    fn expr_inner(&mut self, e: &Expr, want: Want) -> E {
        let at = e.at;
        let wanted = match want {
            Want::Is(t) => Some(t),
            _ => None,
        };
        let is = |ty: Type, k: K| E { ty, at, k };
        match &e.kind {
            ExprKind::Int(v) => match wanted.map(bare) {
                Some(Type::Num) => is(Type::Num, K::Num(*v as f64)),
                _ => is(Type::Int, K::Int(*v)),
            },
            ExprKind::Num(v) => is(Type::Num, K::Num(*v)),
            ExprKind::Bool(v) => is(Type::Bool, K::Bool(*v)),
            ExprKind::None => is(Type::Missing, K::None),
            ExprKind::Time(v) => is(Type::Duration, K::Duration(*v)),
            ExprKind::Color(v) => is(Type::Color, K::Color(*v)),
            ExprKind::Text(parts) => self.text(parts, at),
            ExprKind::Name(n) => self.name(n),
            ExprKind::Dot(n) => self.dot(n, &[], at, wanted),
            ExprKind::Field(base, n) => self.field(base, n, at),
            ExprKind::Maybe(base, n) => self.maybe(base, n, None, at),
            ExprKind::Index(base, i) => self.index(base, i, at),
            ExprKind::Call(f, args, block) => self.call(f, args, block.as_ref(), at, want),
            ExprKind::Not(a) => {
                let a = self.expr(a, Want::Is(&Type::Bool));
                let a = self.condition(a);
                is(Type::Bool, K::Not(Box::new(a)))
            }
            ExprKind::Minus(a) => {
                let a = self.expr(a, want);
                match a.ty {
                    Type::Int | Type::Num | Type::Duration | Type::Unknown => is(a.ty.clone(), K::Minus(Box::new(a))),
                    ref t => {
                        let say = format!("{} can't be negated.", self.show(t));
                        self.say(at, say);
                        self.bad(at)
                    }
                }
            }
            ExprKind::Binary(op, a, b) => self.binary(*op, a, b, at, wanted),
            ExprKind::Range { from, to, closed } => {
                let a = self.expr(from, Want::Is(&Type::Int));
                let b = self.expr(to, Want::Is(&Type::Int));
                let (a, b) = (self.coerce(a, &Type::Int), self.coerce(b, &Type::Int));
                is(Type::list(Type::Int), K::Range(Box::new(a), Box::new(b), *closed))
            }
            ExprKind::List(items) => self.list(items, at, wanted),
            ExprKind::Pair(items) => {
                let want = wanted.and_then(|w| self.out.types.in_pair(bare(w))).filter(|w| w.len() == items.len());
                let mut out = Vec::new();
                for (i, e) in items.iter().enumerate() {
                    let want = want.as_ref().map(|w| &w[i]);
                    let e = self.expr(e, want.map_or(Want::Any, Want::Is));
                    // Coerce tuple elements like `(1, 0.5)` and `(0.5, 1)` to their common element
                    // types in a list.
                    out.push(match want {
                        Some(w) if fits(&e.ty, w) || self.both(&e.ty, w).is_none() => self.coerce(e, w),
                        _ => e,
                    });
                }
                if let Some(e) = out.iter().find(|e| matches!(e.ty, Type::Nothing | Type::View)) {
                    self.say(e.at, "This returns no value, so it can't be combined with others.");
                }
                if out.iter().any(|e| matches!(e.ty, Type::Nothing | Type::View | Type::Unknown)) {
                    return self.bad(at);
                }
                let types: Vec<Type> = out.iter().map(|e| e.ty.clone()).collect();
                let ty = self.out.types.pair(&types);
                let Type::Record(r) = ty else { return self.bad(at) };
                is(ty, K::Record(r, out))
            }
            ExprKind::Map(pairs) => self.map(pairs, at, wanted),
            ExprKind::Lambda(names, body) => match wanted.map(bare) {
                Some(Type::Fn(params, result)) => {
                    let (params, result) = (params.clone(), result.clone());
                    self.lambda(names, body, &params, &result, at)
                }
                Some(Type::Unknown) => self.bad(at),
                Some(t) => {
                    let t = self.show(t);
                    self.say(at, format!("A function was given where a value of type {t} is needed."));
                    self.bad(at)
                }
                None => {
                    self.problem(Problem::new(at, "A lambda can only be passed to something that takes a function.").help("To use the same steps in several places, write a `fn` or an `action`."));
                    self.bad(at)
                }
            },
            ExprKind::If(i) => self.if_expr(i, want, at),
            ExprKind::Match(what, arms) => self.match_expr(what, arms, want, at),
            ExprKind::Add(thing, because) => {
                self.must_change(at, "add");
                let thing = self.expr(thing, Want::Any);
                let because = because.as_ref().map(|b| Box::new(self.reason(b)));
                let Type::Record(r) = thing.ty.clone() else {
                    if !thing.ty.is_unknown() {
                        self.problem(
                            Problem::new(at, "Only shared data can be added like this.")
                                .help("For example: `add Event(title: \"Dentist\", start: s, end: s + 1h)`. To put something in a list, use `list.add(item)`."),
                        );
                    }
                    return self.bad(at);
                };
                let kind = &self.out.types.records[r as usize];
                if !kind.shared {
                    let say = format!("`{}` isn't a kind of shared data, so it can't be added there.", kind.name);
                    self.problem(Problem::new(at, say).help("Add it to a list that the app stores, with `list.add(item)`."));
                    return self.bad(at);
                }
                let name = kind.name.clone();
                self.need(crate::access::Access::Add(name), at, because.is_some());
                is(thing.ty.clone(), K::Add(Box::new(thing), because))
            }
        }
    }

    /// Type-checks a `because` reason string for a single access call.
    pub(super) fn reason(&mut self, e: &Expr) -> E {
        let r = self.expr(e, Want::Is(&Type::Text));
        self.coerce(r, &Type::Text)
    }

    /// Verifies an expression has type `Bool`.
    pub(super) fn condition(&mut self, e: E) -> E {
        if let Type::Option(t) = &e.ty
            && **t != Type::Bool
        {
            let src = self.src(e.at);
            self.problem(Problem::new(e.at, "This is a value that may be missing, not a `Bool`.").fix("ask whether it is there", e.at, format!("{src} != none")));
            return self.bad(e.at);
        }
        self.coerce(e, &Type::Bool)
    }

    pub(super) fn coerce(&mut self, e: E, want: &Type) -> E {
        // Coerce each element of a tuple literal to the expected tuple element type.
        if e.ty != *bare(want)
            && let K::Record(_, all) = &e.k
            && let (Some(x), Some(w), Type::Record(r)) = (self.out.types.in_pair(&e.ty), self.out.types.in_pair(bare(want)), bare(want))
            && x.len() == w.len()
            && x.iter().zip(&w).all(|(x, w)| fits(x, w))
        {
            let r = *r;
            let all = all.clone().into_iter().zip(&w).map(|(e, w)| self.coerce(e, w)).collect();
            return E { ty: want.clone(), at: e.at, k: K::Record(r, all) };
        }
        if e.ty != *bare(want)
            && let (Some(x), Some(w)) = (self.out.types.in_pair(&e.ty), self.out.types.in_pair(bare(want)))
            && x.len() == w.len()
            && x.iter().zip(&w).all(|(x, w)| fits(x, w))
            && let Type::Record(r) = *bare(want)
        {
            // Bind tuple elements to temporary locals so they evaluate only once.
            let at = e.at;
            self.cx().scopes.push(Vec::new());
            let slot = self.local_named("".into(), e.ty.clone(), false, None);
            self.cx().scopes.pop();
            let whole = E { ty: e.ty.clone(), at, k: K::Local(slot) };
            let part = |(i, ty)| E { ty, at, k: K::Field(Box::new(whole.clone()), i as u16) };
            let parts: Vec<E> = x.into_iter().enumerate().map(part).collect();
            let all = parts.into_iter().zip(&w).map(|(e, w)| self.coerce(e, w)).collect();
            let made = E { ty: want.clone(), at, k: K::Record(r, all) };
            return E { ty: want.clone(), at, k: K::Block(vec![S::Let(slot, e)], Some(Box::new(made))) };
        }
        if fits(&e.ty, want) {
            return match (&e.ty, want) {
                (Type::Int, t) if *bare(t) == Type::Num => {
                    let k = match e.k {
                        K::Int(v) => K::Num(v as f64),
                        _ => K::ToNum(Box::new(E { ty: Type::Int, ..e.clone() })),
                    };
                    E { ty: want.clone(), at: e.at, k }
                }
                (Type::Never | Type::Unknown, _) => e,
                _ => E { ty: want.clone(), ..e },
            };
        }
        // Widen `Option<Int>` to `Option<Num>` when `Option<Num>` is expected.
        if (&e.ty, want) == (&Type::option(Type::Int), &Type::option(Type::Num)) {
            return E { ty: want.clone(), at: e.at, k: K::ToNum(Box::new(e)) };
        }
        self.mismatch(&e, want);
        self.bad(e.at)
    }

    fn mismatch(&mut self, e: &E, want: &Type) {
        let (found, wanted) = (self.show(&e.ty), self.show(want));
        let src = self.src(e.at);
        let mut p = Problem::new(e.at, format!("This is {}, but {} is needed here.", a(&found), a(&wanted)));
        p.types = Some(Box::new((found.clone(), wanted.clone())));
        let simple = src.chars().all(|c| c.is_alphanumeric() || "_.()[]".contains(c));
        let wrapped = if simple { src.to_string() } else { format!("({src})") };
        p = match (&e.ty, bare(want)) {
            (Type::Option(t), w) if fits(t, w) => p.help("It may be missing. Handle that with `x ?? other`, `if let v = x { … }` or `let v = x else { return }`."),
            (Type::Missing, _) => p.help("`none` only fits a type with a `?`."),
            (Type::Num, Type::Int) => p.fix("round it", e.at, format!("{wrapped}.round()")),
            (t, Type::Text) if can_show(t) => p.fix("put it in a text", e.at, format!("\"{{{src}}}\"")),
            (Type::Int | Type::Num, Type::Duration) => p.help("Write a duration with its unit, such as `5s` or `200ms`, or multiply: `n * 1min`."),
            (Type::Duration, Type::Int | Type::Num) => p.help("Use its `.seconds`, `.minutes`, `.hours` or `.days`."),
            (Type::Time, Type::Date) => p.fix("take its date", e.at, format!("{wrapped}.date")),
            (Type::Date, Type::Time) => p.fix("use its start time", e.at, format!("{wrapped}.start")),
            (Type::Record(r), Type::Id(i)) if r == i => p.fix("take its id", e.at, format!("{wrapped}.id")),
            (Type::Id(_), Type::Record(_)) => {
                let k = self.show(want);
                p.help(format!("Look it up with `{k}.get(id)`, which gives `none` if it was deleted."))
            }
            (t, Type::List(w)) if fits(t, w) => p.fix("put it in a list", e.at, format!("[{src}]")),
            (t, Type::Fn(params, _)) if params.is_empty() && *t == Type::Nothing => p.fix("make it a function", e.at, format!("() => {src}")),
            (_, Type::Fn(params, _)) => {
                let names: Vec<&str> = ["a", "b", "c", "d"].into_iter().take(params.len()).collect();
                let head = if names.len() == 1 { "x".to_string() } else { format!("({})", names.join(", ")) };
                p.help(format!("Give it a function: `{head} => …`"))
            }
            (Type::Nothing, _) => p.help("This does something but returns nothing."),
            _ => p,
        };
        self.problem(p);
    }

    fn text(&mut self, parts: &[Part], at: Span) -> E {
        let mut out = Vec::new();
        for p in parts {
            match p {
                Part::Plain(s) => out.push(E { ty: Type::Text, at, k: K::Text(s.as_str().into()) }),
                Part::Code(e) => {
                    let e = self.expr(e, Want::Any);
                    if let Type::Option(_) | Type::Missing = e.ty {
                        self.problem(Problem::new(e.at, "This may be missing, so it can't be used in text directly.").help("Give a fallback: `{x ?? \"\"}`, or use `if let`."));
                    } else if !can_show(&e.ty) {
                        let t = self.show(&e.ty);
                        let help = match e.ty {
                            Type::List(_) => "Combine it with `.join(\", \")` first.",
                            _ => "Choose which of its fields to write.",
                        };
                        self.problem(Problem::new(e.at, format!("{} can't be used in text.", capital_a(&t))).help(help));
                    }
                    out.push(e);
                }
            }
        }
        if let [E { k: K::Text(_), .. }] = out.as_slice() {
            return out.pop().expect("one");
        }
        E { ty: Type::Text, at, k: K::Join(out) }
    }

    fn global_value(&mut self, id: u16, at: Span) -> E {
        let g = &self.out.globals[id as usize];
        let (ty, kind) = (g.ty.clone(), g.kind);
        let cx = self.cx();
        cx.uses.reads.insert(id);
        cx.uses.references.push((crate::index::Target::Global(id), at));
        if cx.sort == Sort::Check && !cx.given && matches!(kind, GlobalKind::State | GlobalKind::Keep) {
            let name = self.out.globals[id as usize].name.clone();
            self.problem(Problem::new(at, format!("A check can't look inside the app at `{name}`.")).help(
                "It can only see what a user sees: `screen.has(\"…\")`, `screen.number(\"Score\")`, \
                     `notices.count()` and what is in your data.",
            ));
        }
        E { ty, at, k: K::Global(id) }
    }

    /// Returns true if `n` refers to a top-level immutable `let` constant.
    fn is_fixed(&mut self, n: &Name) -> bool {
        self.find(n).is_none() && self.globals.get(&n.text).is_some_and(|id| self.out.globals[*id as usize].kind == GlobalKind::Let)
    }

    /// Builds the HIR expression for reading variable `v`.
    pub(super) fn var_value(&mut self, v: Var, at: Span) -> E {
        self.reference(&v, at);
        let which = E { ty: Type::Int, at, k: K::Local(v.slot) };
        let Some(own) = v.own else { return E { ty: v.ty, ..which } };
        self.cx().uses.reads.insert(own);
        self.cx().uses.references.push((crate::index::Target::Global(own), at));
        let all = E { ty: self.out.globals[own as usize].ty.clone(), at, k: K::Global(own) };
        E { ty: v.ty, at, k: K::Index(Box::new(all), Box::new(which)) }
    }

    fn name(&mut self, n: &Name) -> E {
        if let Some(v) = self.find(n) {
            return self.var_value(v, n.at);
        }
        if let Some(e) = self.own_field(n) {
            return e;
        }
        if let Some(id) = self.globals.get(&n.text).copied() {
            return self.global_value(id, n.at);
        }
        if let Some(id) = self.by_name.get(&n.text).copied() {
            return self.function_as_value(id, n);
        }
        if self.lib.free.contains_key(&n.text) {
            self.problem(Problem::new(n.at, format!("`{}` is a function.", &**n)).fix("call it", n.at, format!("{}()", &**n)));
            return self.bad(n.at);
        }
        self.no_name(n);
        self.bad(n.at)
    }

    /// Resolves an unqualified field name on `self` inside a record method.
    pub(super) fn own_field(&mut self, n: &Name) -> Option<E> {
        let me = self.find("self")?;
        let Type::Record(r) = me.ty else { return None };
        let f = self.out.types.records[r as usize].field(n)?;
        let ty = self.out.types.records[r as usize].fields[f as usize].ty.clone();
        let base = E { ty: me.ty, at: n.at, k: K::Local(me.slot) };
        Some(E { ty, at: n.at, k: K::Field(Box::new(base), f) })
    }

    /// Wraps a bare function reference (`press: save`) as a zero-argument lambda (`() => save()`).
    fn function_as_value(&mut self, id: u32, n: &Name) -> E {
        let sig = &self.sigs[id as usize];
        let params: Vec<Type> = sig.params.iter().map(|(_, t, _)| t.clone()).collect();
        let result = sig.result.clone();
        if (sig.sort == Sort::Action && result != Type::Nothing) || matches!(sig.sort, Sort::Task | Sort::View) || sig.params.iter().any(|(_, _, d)| d.is_some()) {
            self.problem(Problem::new(n.at, format!("`{}` has to be called.", &**n)).fix("call it", n.at, format!("{}()", &**n)));
            return self.bad(n.at);
        }
        self.cx().uses.calls.insert(id);
        self.cx().uses.references.push((crate::index::Target::Function(id), n.at));
        E { ty: Type::Fn(params.into(), Arc::new(result)), at: n.at, k: K::Lambda(id, Vec::new()) }
    }

    /// Resolves an inferred enum variant (`.playing` or `.over(3)`) from the expected type.
    pub(super) fn dot(&mut self, n: &Name, args: &[Arg], at: Span, want: Option<&Type>) -> E {
        let Some(Type::Enum(e)) = want.map(bare) else {
            if want.is_some_and(|t| t.is_unknown()) {
                return self.bad(at);
            }
            let of = self.out.types.enums.iter().find(|e| e.cases.iter().any(|(c, _)| *c == n.text));
            let mut p = match want {
                Some(t) => {
                    let t = self.show(t);
                    Problem::new(at, format!("`.{}` is a case of an enum, but {} is needed here.", &**n, a(&t)))
                }
                None => Problem::new(at, format!("It isn't clear which enum `.{}` belongs to.", &**n)),
            };
            if let (Some(e), None) = (of, want) {
                p = p.fix("name the enum", at.before(), e.name.to_string());
            }
            self.problem(p);
            return self.bad(at);
        };
        self.case(*e, n, args, at)
    }

    pub(super) fn enum_reference(&mut self, e: u16, at: Span) {
        if !self.synthetic && !self.out.types.enums[e as usize].own {
            self.cx().uses.references.push((crate::index::Target::Enum(e), at));
        }
    }

    pub(super) fn case(&mut self, e: u16, n: &Name, args: &[Arg], at: Span) -> E {
        let info = &self.out.types.enums[e as usize];
        let Some(c) = info.cases.iter().position(|(c, _)| *c == n.text) else {
            let all: Vec<Arc<str>> = info.cases.iter().map(|(c, _)| c.clone()).collect();
            let mut p = Problem::new(n.at, format!("{} has no case `{}`.", info.name, &**n)).help(format!("It has .{}.", all.join(", .")));
            if let Some(m) = closest(n, all.iter().map(|c| &**c)) {
                p = p.fix(format!("did you mean `{m}`"), n.at, m);
            }
            self.problem(p);
            return self.bad(at);
        };
        let fields = info.cases[c].1.clone();
        self.enum_reference(e, Span { start: at.start, end: n.at.end });
        let params: Vec<_> = fields.iter().map(|f| (f.name.clone(), f.ty.clone(), None)).collect();
        let values = self.arguments(&params, args, at, &format!(".{}", &**n));
        E { ty: Type::Enum(e), at, k: K::Case(e, c as u16, values) }
    }

    fn index(&mut self, base: &Expr, i: &Expr, at: Span) -> E {
        let b = self.expr(base, Want::Any);
        // Propagate `Option` through indexing after an optional chain
        // (`x.find(...)?.marks["href"]`).
        if let Type::Option(inner) = &b.ty
            && super::calls::asks_already(base)
        {
            let inner = (**inner).clone();
            return self.made_if_there(b, inner, at, |me, it| me.index_of(it, i, at));
        }
        self.index_of(b, i, at)
    }

    fn index_of(&mut self, b: E, i: &Expr, at: Span) -> E {
        let (ty, i) = match b.ty.clone() {
            Type::List(t) => {
                let i = self.expr(i, Want::Is(&Type::Int));
                ((*t).clone(), self.coerce(i, &Type::Int))
            }
            Type::Map(k, v) => {
                let i = self.expr(i, Want::Is(&k));
                (Type::option((*v).clone()), self.coerce(i, &k))
            }
            Type::Json => {
                let i = self.expr(i, Want::Any);
                if !matches!(i.ty, Type::Int | Type::Text | Type::Unknown) {
                    self.say(i.at, "Index JSON with a name or a number.");
                }
                (Type::Json, i)
            }
            Type::Text => {
                self.problem(Problem::new(at, "Text can't be indexed with `[…]`.").help("Use `text.slice(from, to)` or `text.chars[i]`."));
                return self.bad(at);
            }
            Type::Option(_) => {
                self.problem(Problem::new(b.at, "This may be missing, so it can't be indexed.").help("Give a fallback: `(x ?? [])[i]`, or use `if let`."));
                return self.bad(at);
            }
            Type::Unknown => return self.bad(at),
            t => {
                let t = self.show(&t);
                self.say(at, format!("{} can't be indexed with `[…]`.", a(&t)));
                return self.bad(at);
            }
        };
        E { ty, at, k: K::Index(Box::new(b), Box::new(i)) }
    }

    fn list(&mut self, items: &[Expr], at: Span, want: Option<&Type>) -> E {
        let mut ty = match want.map(bare) {
            Some(Type::List(t)) if !matches!(**t, Type::Var(_)) => Some((**t).clone()),
            _ => None,
        };
        let fixed = ty.is_some();
        let mut out: Vec<E> = Vec::new();
        for i in items {
            let e = self.expr(i, ty.as_ref().map_or(Want::Any, Want::Is));
            ty = Some(match ty {
                None => e.ty.clone(),
                Some(t) if fixed => t,
                Some(t) => self.both(&t, &e.ty).unwrap_or(t),
            });
            out.push(e);
        }
        // Resolve untyped empty list literal `[]` using the expected list type.
        let ty = match ty {
            Some(Type::Missing) => Type::option(Type::Never),
            ty => ty.unwrap_or(Type::Missing),
        };
        let mixed = self.keys && out.iter().any(|e| self.both(&ty, &e.ty).is_none());
        if mixed && out.iter().all(|e| e.ty.has_order()) {
            return E { ty: Type::list(Type::Unknown), at, k: K::List(out) };
        }
        let out = out.into_iter().map(|e| self.coerce(e, &ty)).collect();
        E { ty: Type::list(ty), at, k: K::List(out) }
    }

    fn map(&mut self, pairs: &[(Expr, Expr)], at: Span, want: Option<&Type>) -> E {
        let (mut key, mut value) = match want.map(bare) {
            Some(Type::Map(k, v)) => (Some((**k).clone()), Some((**v).clone())),
            _ => (None, None),
        };
        let mut out = Vec::new();
        for (k, v) in pairs {
            let k = self.expr(k, key.as_ref().map_or(Want::Any, Want::Is));
            let v = self.expr(v, value.as_ref().map_or(Want::Any, Want::Is));
            let key = key.get_or_insert(k.ty.clone()).clone();
            let old = value.clone().unwrap_or_else(|| v.ty.clone());
            let ty = self.both(&old, &v.ty).unwrap_or(old);
            value = Some(ty);
            let k = self.coerce(k, &key);
            out.push((k, v));
        }
        let (key, value) = (key.unwrap_or(Type::Missing), value.unwrap_or(Type::Missing));
        if !matches!(key, Type::Int | Type::Text | Type::Bool | Type::Date | Type::Time | Type::Enum(_) | Type::Id(_) | Type::Missing | Type::Unknown) {
            let t = self.show(&key);
            self.say(at, format!("{} can't be the key of a map. Use a text, a number, a day, a case or an id.", capital_a(&t)));
        }
        let out = out.into_iter().map(|(k, v)| (k, self.coerce(v, &value))).collect();
        E { ty: Type::Map(Arc::new(key), Arc::new(value)), at, k: K::Map(out) }
    }

    /// Computes the common supertype of `a` and `b`, if one exists.
    pub(super) fn both(&mut self, a: &Type, b: &Type) -> Option<Type> {
        match (a, b) {
            _ if a == b => Some(a.clone()),
            (Type::Never | Type::Unknown, t) | (t, Type::Never | Type::Unknown) => Some(t.clone()),
            (Type::Missing, t) | (t, Type::Missing) => Some(Type::option(t.clone())),
            (Type::Int, Type::Num) | (Type::Num, Type::Int) => Some(Type::Num),
            (Type::Option(a), Type::Option(b)) => self.both(a, b).map(Type::option),
            (Type::Option(a), b) | (b, Type::Option(a)) => self.both(a, b).map(Type::option),
            // Unify an empty list literal with a typed list.
            (Type::List(a), t @ Type::List(_)) | (t @ Type::List(_), Type::List(a)) if **a == Type::Missing => Some(t.clone()),
            (Type::List(a), Type::List(b)) => self.both(a, b).map(Type::list),
            // Unify compatible numeric tuple types such as `(1, 2)` and `(1.5, 2)`.
            (Type::Record(_), Type::Record(_)) => {
                let (x, y) = (self.out.types.in_pair(a)?, self.out.types.in_pair(b)?);
                let all: Option<Vec<Type>> = x.iter().zip(&y).map(|(x, y)| self.both(x, y)).collect();
                let all = all.filter(|_| x.len() == y.len())?;
                Some(self.out.types.pair(&all))
            }
            (Type::Map(a, b), t @ Type::Map(..)) | (t @ Type::Map(..), Type::Map(a, b)) if (&**a, &**b) == (&Type::Missing, &Type::Missing) => Some(t.clone()),
            _ => None,
        }
    }

    // ---- operators ----

    fn binary(&mut self, op: BinOp, a: &Expr, b: &Expr, at: Span, want: Option<&Type>) -> E {
        let is = |ty: Type, a: E, b: E| E { ty, at, k: K::Binary(op, Box::new(a), Box::new(b)) };
        match op {
            BinOp::And | BinOp::Or => {
                let a = self.expr(a, Want::Is(&Type::Bool));
                let b = self.expr(b, Want::Is(&Type::Bool));
                let (a, b) = (self.condition(a), self.condition(b));
                is(Type::Bool, a, b)
            }
            BinOp::Else => {
                let a = self.expr(a, want.map_or(Want::Any, Want::Is));
                let inner = match &a.ty {
                    Type::Option(t) => (**t).clone(),
                    Type::Missing | Type::Unknown => return self.expr(b, want.map_or(Want::Any, Want::Is)),
                    _ => {
                        let src = self.src(a.at);
                        self.problem(Problem::new(at, "This is never missing, so `??` does nothing.").fix("take out `??` and what follows", at, src));
                        return a;
                    }
                };
                // Keep `Option` type on `a ?? b` when the fallback `b` is itself optional.
                let b = self.expr(b, Want::Is(&inner));
                match b.ty {
                    Type::Option(_) | Type::Missing => {
                        let ty = Type::option(inner);
                        let b = self.coerce(b, &ty);
                        is(ty, a, b)
                    }
                    Type::Never => is(inner, a, b),
                    _ => {
                        let both = self.both(&inner, &b.ty).unwrap_or(inner);
                        let b = self.coerce(b, &both);
                        let a = if both == Type::Num && a.ty == Type::option(Type::Int) { E { ty: Type::option(Type::Num), at: a.at, k: K::ToNum(Box::new(a)) } } else { a };
                        is(both, a, b)
                    }
                }
            }
            BinOp::In => {
                if let ExprKind::Range { from, to, closed } = &b.kind {
                    let a = self.expr(a, Want::Any);
                    let ty = a.ty.clone();
                    let (from, to) = (self.expr(from, Want::Is(&ty)), self.expr(to, Want::Is(&ty)));
                    let more = self.both(&ty, &from.ty);
                    let ty = more.and_then(|t| self.both(&t, &to.ty)).unwrap_or(ty);
                    if !ty.has_order() {
                        self.say(at, "Only numbers, times and texts can be used in a range.");
                        return self.bad(at);
                    }
                    let (a, from, to) = (self.coerce(a, &ty), self.coerce(from, &ty), self.coerce(to, &ty));
                    return E { ty: Type::Bool, at, k: K::InRange(Box::new(a), Box::new(from), Box::new(to), *closed) };
                }
                let b = self.expr(b, Want::Any);
                let item = match &b.ty {
                    Type::List(t) => (**t).clone(),
                    Type::Map(k, _) => (**k).clone(),
                    Type::Text => Type::Text,
                    Type::Unknown => return self.bad(at),
                    t => {
                        let t = self.show(t);
                        self.say(b.at, format!("Nothing can be in {}.", self::a(&t)));
                        return self.bad(at);
                    }
                };
                let a = self.expr(a, Want::Is(&item));
                let a = self.coerce(a, &item);
                is(Type::Bool, a, b)
            }
            BinOp::Eq | BinOp::Ne => {
                let (a, b) = self.pair(a, b);
                if let (K::Text(t), other) | (other, K::Text(t)) = (&a.k, &b.k) {
                    let t = t.clone();
                    let which = if matches!(a.k, K::Text(_)) { a.at } else { b.at };
                    self.key_text(other, &t, which);
                }
                let ty = match self.both(&a.ty, &b.ty) {
                    Some(t) if !matches!(t, Type::Fn(..) | Type::View | Type::Nothing) => t,
                    _ => {
                        let (x, y) = (self.show(&a.ty), self.show(&b.ty));
                        self.say(at, format!("{} and {} can't be the same.", capital_a(&x), self::a(&y)));
                        return self.bad(at);
                    }
                };
                let (a, b) = (self.coerce(a, &ty), self.coerce(b, &ty));
                is(Type::Bool, a, b)
            }
            BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                let (a, b) = self.pair(a, b);
                if a.ty.is_unknown() || b.ty.is_unknown() {
                    return E { ty: Type::Bool, ..self.bad(at) };
                }
                let ty = match self.both(&a.ty, &b.ty) {
                    Some(Type::Option(_)) => {
                        let e = if matches!(a.ty, Type::Option(_)) { &a } else { &b };
                        self.problem(Problem::new(e.at, "This may be missing, so it can't be compared.").help("Give a fallback: `(x ?? 0) > 3`, or use `if let`."));
                        return E { ty: Type::Bool, ..self.bad(at) };
                    }
                    Some(t) if t.has_order() => t,
                    _ => {
                        let (x, y) = (self.show(&a.ty), self.show(&b.ty));
                        self.say(at, format!("{} and {} can't be compared.", capital_a(&x), self::a(&y)));
                        return E { ty: Type::Bool, ..self.bad(at) };
                    }
                };
                let (a, b) = (self.coerce(a, &ty), self.coerce(b, &ty));
                is(Type::Bool, a, b)
            }
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => {
                // `5 / 2` uses integer division (`2`), unless a `Num` context requests
                // floating-point (`2.5`).
                let w = match want.map(bare) {
                    Some(Type::Num) => Want::Is(&Type::Num),
                    Some(t @ (Type::List(_) | Type::Text)) if op == BinOp::Add => Want::Is(t),
                    _ => Want::Any,
                };
                let (a, b) = (self.expr(a, w), self.expr(b, w));
                self.arithmetic(op, a, b, at, matches!(w, Want::Is(Type::Num)))
            }
        }
    }

    pub(super) fn arithmetic(&mut self, op: BinOp, a: E, b: E, at: Span, want_num: bool) -> E {
        use BinOp::{Add, Div, Mul, Rem, Sub};
        use Type::{Date, Duration, Int, List, Num, Text, Time};
        if a.ty.is_unknown() || b.ty.is_unknown() {
            // Avoid cascading errors when one operand already failed to type-check.
            return self.bad(at);
        }
        let ty = match (op, &a.ty, &b.ty) {
            (_, Int, Int) if want_num => Num,
            (_, Int, Int) => Int,
            (_, Int | Num, Int | Num) => Num,
            (Add, Text, Text) => Text,
            (Add, List(x), List(y)) => match self.both(x, y) {
                Some(t) => Type::list(t),
                None => Type::Unknown,
            },
            (Add | Sub, Time, Duration) => Time,
            (Add, Duration, Time) => Time,
            (Sub, Time, Time) | (Sub, Date, Date) => Duration,
            (Add | Sub, Date, Duration) => Date,
            (Add | Sub | Rem, Duration, Duration) => Duration,
            (Div, Duration, Duration) => Num,
            (Mul | Div, Duration, Int | Num) => Duration,
            (Mul, Int | Num, Duration) => Duration,
            _ => Type::Unknown,
        };
        if ty.is_unknown() {
            let (x, y) = (self.show(&a.ty), self.show(&b.ty));
            let verb = match op {
                Add => "added to",
                Sub => "taken from",
                Mul => "multiplied with",
                _ => "divided by",
            };
            let (first, second) = if matches!(op, Add | Sub) { (&y, &x) } else { (&x, &y) };
            let mut p = Problem::new(at, format!("{} can't be {verb} {}.", capital_a(first), self::a(second)));
            p = if op == Add && (a.ty == Text || b.ty == Text) {
                p.help("Put values into a text with braces: `\"Wave {wave}\"`.")
            } else if matches!(a.ty, Type::Option(_)) || matches!(b.ty, Type::Option(_)) {
                p.help("One of them may be missing. Give a fallback, as in `(x ?? 0) + 1`.")
            } else if op == Add && matches!(a.ty, List(_)) {
                p.help("To add one item to a list, use `list.with(item)`, or `list.add(item)` to change the list.")
            } else {
                p
            };
            self.problem(p);
            return self.bad(at);
        }
        let (a, b) = if ty == Num && a.ty.is_number() && b.ty.is_number() {
            (self.coerce(a, &Num), self.coerce(b, &Num))
        } else if matches!(ty, List(_)) {
            (self.coerce(a, &ty), self.coerce(b, &ty))
        } else {
            (a, b)
        };
        // Reject ambiguous `Int / Int * Int` in `Num` context so integer truncation vs float
        // division is explicit.
        if ty == Num
            && op == Mul
            && let K::Binary(Div, x, y) = &a.k
            && whole(x)
            && matches!(y.k, K::Num(d) if d >= 2.0)
            && self.src(y.at).chars().all(|c| c.is_ascii_digit())
        {
            let (x, d) = (self.src(x.at), self.src(y.at));
            let help = format!("For whole steps, such as rows of a board, use `floor({x} / {d})`. To keep the fraction, write `{x} / {d}.0`.");
            self.problem(Problem::new(a.at, "It isn't clear whether this should be a whole number.").help(help));
        }
        if let (Div | Rem, K::Int(0)) = (op, &b.k) {
            self.say(b.at, "You can't divide by zero.");
        }
        E { ty, at, k: K::Binary(op, Box::new(a), Box::new(b)) }
    }

    /// Checks both comparison operands, checking the concrete side first so the other can infer
    /// `.case`.
    fn pair(&mut self, a: &Expr, b: &Expr) -> (E, E) {
        let vague =
            |e: &Expr| matches!(&e.kind, ExprKind::Dot(_)) || matches!(&e.kind, ExprKind::Call(f, ..) if matches!(f.kind, ExprKind::Dot(_))) || matches!(&e.kind, ExprKind::List(i) if i.is_empty());
        if vague(a) && !vague(b) {
            let b = self.expr(b, Want::Any);
            let a = self.expr(a, Want::Is(&b.ty.clone()));
            (a, b)
        } else {
            let a = self.expr(a, Want::Any);
            // Pass as a hint only so `Int` and `Num` can still be compared.
            let hint = a.ty.clone();
            let b = if vague(b) { self.expr(b, Want::Is(&hint)) } else { self.expr(b, Want::Any) };
            (a, b)
        }
    }

    /// Validates string literals compared against key names.
    pub(super) fn key_text(&mut self, other: &K, text: &str, at: Span) {
        let K::Field(base, 0) = other else { return };
        let Type::Record(r) = base.ty else { return };
        if &*self.out.types.records[r as usize].name == "Key" {
            self.key(text, at);
        }
    }

    pub(super) fn key(&mut self, text: &str, at: Span) {
        let name = text.rsplit('+').next().filter(|n| !n.is_empty()).unwrap_or(text);
        if key_name(name).is_some() || (name.chars().count() == 1 && name != " " && !name.contains(char::is_uppercase)) {
            return;
        }
        let single = name.chars().count() == 1 && name != " ";
        // Match the printed key label (Shift is implied for single shifted symbols, not a separate
        // modifier).
        if single && name.len() < text.len() {
            return;
        }
        let meant = if single { Some(name.to_lowercase()) } else { meant_key(name).map(Into::into) };
        let meant = meant.or_else(|| closest(name, crate::library::KEYS.iter().copied()).map(Into::into));
        let mut p = Problem::new(at, format!("No key is called \"{name}\"."))
            .help("Keys are \"a\" to \"z\", \"0\" to \"9\", \"Left\", \"Right\", \"Up\", \"Down\", \"Space\", \"Enter\", \"Escape\", \"Tab\", \"Backspace\", \"Delete\" and so on.");
        if let Some(m) = meant {
            p = p.fix("use its name", at, format!("\"{}{m}\"", &text[..text.len() - name.len()]));
        }
        self.problem(p);
    }

    // ---- lambdas ----

    /// Type-checks a lambda expression, inferring its return type when unspecified.
    pub(super) fn lambda(&mut self, names: &[Name], body: &Block, params: &[Type], result: &Type, at: Span) -> E {
        if names.len() > params.len() || (!names.is_empty() && names.len() < params.len()) {
            let n = match params.len() {
                0 => "nothing".into(),
                1 => "one value".into(),
                n => format!("{n} values"),
            };
            let mut p = Problem::new(at, format!("This function is given {n}."));
            let at = Span::new(at.start as usize, names.last().map_or(at.start, |l| l.at.end) as usize);
            if params.is_empty() && !self.src(at).starts_with('(') {
                p = p.fix("take no value", at, "()");
            }
            self.problem(p);
        }
        let sort = match result {
            Type::Nothing => Sort::Action,
            Type::View => Sort::View,
            _ if self.sort() == Sort::Check => Sort::Check,
            _ => Sort::Fn,
        };
        let (given, small) = (self.cx().given, sort == Sort::Check);
        let id = self.reserve("function", sort);
        let known = !super::calls::has_var(result) && *result != Type::Unknown;
        self.open(sort, if known { result.clone() } else { Type::Nothing });
        (self.cx().given, self.cx().small) = (given, small);
        for (i, t) in params.iter().enumerate() {
            match names.get(i) {
                Some(n) => self.local(n, t.clone(), false),
                None => self.local_named("".into(), t.clone(), false, None),
            };
        }
        // Sort-key lambdas allow mixed tuple element types for multi-key sorting.
        let mixed = self.mixed && *result == Type::Var('K');
        let mixed = std::mem::replace(&mut self.keys, mixed);
        let e = if known { self.body(body, result) } else { self.block(body, Want::Any) };
        self.keys = mixed;
        let found = if known { result.clone() } else { e.ty.clone() };
        let captured = self.close(id, params.len(), e, None, at);
        if !known {
            self.out.funcs[id as usize].result = found.clone();
        }
        let outer = captured.into_iter().map(|(outer, _)| outer).collect();
        let ty = Type::Fn(params.into(), Arc::new(found));
        if !self.synthetic {
            self.out.symbols.expressions.push((at, ty.clone()));
        }
        E { ty, at, k: K::Lambda(id, outer) }
    }

    // ---- conditionals ----

    pub(super) fn if_expr(&mut self, i: &If, want: Want, at: Span) -> E {
        // When used as a value, both branches must produce matching values.
        let value = !matches!(want, Want::Ignore) && (i.other.is_some() || matches!(want, Want::Is(_)));
        let want = if value { want } else { Want::Ignore };
        self.cx().scopes.push(Vec::new());
        // Fast path for a single `if let` binding with at most one guard condition.
        let (test, slot) = match &i.test {
            Test::All(all) if matches!(all.as_slice(), [Cond::Let(..)] | [Cond::Let(..), Cond::Is(_)]) => {
                let Cond::Let(name, e, var) = &all[0] else { unreachable!() };
                let v = self.expr(e, Want::Any);
                let inner = self.inside_option(&v);
                let slot = self.local_after(name, inner, *var, e.at.end);
                let more = all.get(1).map(|m| {
                    let Cond::Is(m) = m else { unreachable!() };
                    let m = self.expr(m, Want::Is(&Type::Bool));
                    Box::new(self.condition(m))
                });
                (v, Some((slot, more)))
            }
            t => (self.test(t), None),
        };
        let mut then = self.block(&i.then, want);
        self.end_scope(i.then.at.end);
        let mut other = i.other.as_ref().map(|b| self.block(b, want));
        let ty = match (&other, value) {
            (Some(o), true) => match self.both(&then.ty, &o.ty) {
                Some(t) => t,
                None => {
                    let (x, y) = (self.show(&then.ty), self.show(&o.ty));
                    self.say(o.at, format!("One branch gives {}, and the other gives {}.", a(&x), a(&y)));
                    Type::Unknown
                }
            },
            (None, true) => {
                self.problem(Problem::new(at, "Say what the value is otherwise.").help("Add `else { … }`, or write another line after this one that gives a value."));
                Type::Unknown
            }
            (Some(o), false) if then.ty == Type::Never && o.ty == Type::Never => Type::Never,
            _ => Type::Nothing,
        };
        if value && !ty.is_unknown() {
            then = self.coerce(then, &ty);
            other = other.map(|o| self.coerce(o, &ty));
        }
        let (then, other) = (Box::new(then), other.map(Box::new));
        let k = match slot {
            None => K::If(Box::new(test), then, other),
            Some((slot, more)) => K::IfLet { slot, value: Box::new(test), more, then, other },
        };
        E { ty, at, k }
    }

    /// Type-checks an `if` or `while` condition, binding any `let` variables in the enclosing
    /// scope.
    pub(super) fn test(&mut self, t: &Test) -> E {
        let all = match t {
            Test::Is(e) => {
                let e = self.expr(e, Want::Is(&Type::Bool));
                return self.condition(e);
            }
            Test::All(all) => all,
        };
        let mut out: Option<E> = None;
        for c in all {
            let e = match c {
                Cond::Is(e) => {
                    let e = self.expr(e, Want::Is(&Type::Bool));
                    self.condition(e)
                }
                Cond::Let(name, e, var) => {
                    let v = self.expr(e, Want::Any);
                    let inner = self.inside_option(&v);
                    let at = v.at;
                    let slot = self.local_after(name, inner, *var, e.at.end);
                    E { ty: Type::Bool, at, k: K::Is(slot, Box::new(v)) }
                }
            };
            out = Some(match out {
                None => e,
                Some(o) => E { ty: Type::Bool, at: o.at.to(e.at), k: K::Binary(BinOp::And, Box::new(o), Box::new(e)) },
            });
        }
        out.expect("at least one")
    }

    pub(super) fn inside_option(&mut self, v: &E) -> Type {
        match &v.ty {
            Type::Option(t) => (**t).clone(),
            Type::Unknown | Type::Missing => Type::Unknown,
            t => {
                let t = self.show(t);
                self.problem(Problem::new(v.at, format!("This is never missing: it is {}, not {}.", a(&t), a(&format!("{t}?")))).help("`if let` and `let … else` are for values that may be missing."));
                v.ty.clone()
            }
        }
    }

    fn match_expr(&mut self, what: &Expr, arms: &[Arm], want: Want, at: Span) -> E {
        let v = self.expr(what, Want::Any);
        let ty = v.ty.clone();
        let slot = {
            self.cx().scopes.push(Vec::new());
            self.local_named("".into(), ty.clone(), false, None)
        };
        let inner = bare(&ty).clone();
        let mut out: Vec<hir::Arm> = Vec::new();
        let mut result: Option<Type> = None;
        let (mut seen, mut rest, mut covered_none) = (Vec::new(), false, false);
        for arm in arms {
            // Alternatives share the same body. Only an earlier unguarded
            // arm can rule out `none` for a binding in this one.
            let binding = if covered_none { &inner } else { &ty };
            self.cx().scopes.push(Vec::new());
            let mut patterns = Vec::new();
            // A case field is available only after its pattern matched.
            // Check all alternatives before putting names in scope.
            let mut payloads = std::collections::BTreeMap::<Arc<str>, Vec<(usize, u16, Name, Type)>>::new();
            for p in &arm.pattern {
                // Treat top-level constant names as value patterns rather than fresh wildcard
                // bindings.
                let fixed = match p {
                    Pattern::Any(n) if self.is_fixed(n) => Some(Pattern::Value(Expr { at: n.at, kind: ExprKind::Name(n.clone()) })),
                    _ => None,
                };
                let p = fixed.as_ref().unwrap_or(p);
                if rest {
                    self.say(arm.at, "This is never reached, because the case before it matches everything.");
                }
                match p {
                    Pattern::Else(_) => {
                        rest |= arm.when.is_none();
                        patterns.push(Pat::Else);
                    }
                    Pattern::Any(n) => {
                        rest |= arm.when.is_none();
                        let ty = binding.clone();
                        let symbol = self.symbol(&n.text, &ty, "let", n.at, n.at.end);
                        let v = Var { symbol, declared: Some(n.at), name: n.text.clone(), slot, ty, var: false, copy: false, own: None };
                        self.cx().scopes.last_mut().expect("a scope").push(v);
                        patterns.push(Pat::Else);
                    }
                    Pattern::Case(n, binds, reference) => {
                        let Type::Enum(e) = inner else {
                            if !inner.is_unknown() {
                                let t = self.show(&inner);
                                self.say(n.at, format!("`.{}` is a case, but this is {}.", &**n, a(&t)));
                            }
                            continue;
                        };
                        let cases = &self.out.types.enums[e as usize].cases;
                        let Some(c) = cases.iter().position(|(c, _)| *c == n.text) else {
                            self.case(e, n, &[], n.at);
                            continue;
                        };
                        let fields = cases[c].1.clone();
                        self.enum_reference(e, *reference);
                        if !self.synthetic {
                            self.out.symbols.expressions.push((*reference, Type::Enum(e)));
                        }
                        if arm.when.is_none() {
                            seen.push(c);
                        }
                        if binds.len() > fields.len() {
                            self.say(n.at, format!("`.{}` holds {}.", &**n, crate::parse_count(fields.len())));
                        }
                        for (i, b) in binds.iter().enumerate().take(fields.len()) {
                            if &**b != "_" {
                                payloads.entry(b.text.clone()).or_default().push((patterns.len(), i as u16, b.clone(), fields[i].ty.clone()));
                            }
                        }
                        patterns.push(Pat::Case(c as u16, Vec::new()));
                    }
                    Pattern::Value(e) if matches!(e.kind, ExprKind::None) => {
                        covered_none |= arm.when.is_none();
                        patterns.push(Pat::None);
                    }
                    Pattern::Value(e) => {
                        if let ExprKind::Range { from, to, closed } = &e.kind {
                            let (f, t) = (self.expr(from, Want::Is(&inner)), self.expr(to, Want::Is(&inner)));
                            let (f, t) = (self.coerce(f, &inner), self.coerce(t, &inner));
                            let me = E { ty: inner.clone(), at: e.at, k: K::Local(slot) };
                            let test = K::InRange(Box::new(me), Box::new(f), Box::new(t), *closed);
                            // Encode a match guard condition as a `Bool` value matched against
                            // `true`.
                            patterns.push(Pat::Value(E { ty: Type::Bool, at: e.at, k: test }));
                            continue;
                        }
                        let e = self.expr(e, Want::Is(&inner));
                        let e = self.coerce(e, &inner);
                        if arm.when.is_none()
                            && let K::Bool(b) = e.k
                        {
                            seen.push(b as usize);
                        }
                        if let K::Text(t) = &e.k {
                            let t = t.clone();
                            self.key_text(&v.k, &t, e.at);
                        }
                        patterns.push(Pat::Value(e));
                    }
                }
            }
            for (name, fields) in payloads {
                let (_, _, first, ty) = &fields[0];
                if let Some(pair) = fields.windows(2).find(|pair| pair[0].0 == pair[1].0) {
                    self.say(pair[1].2.at, format!("This case binds `{name}` more than once."));
                    continue;
                }
                if fields.len() != arm.pattern.len() {
                    self.say(first.at, format!("Bind `{name}` in every alternative or give this case its own body."));
                    continue;
                }
                if let Some((_, _, other, _)) = fields.iter().find(|(_, _, _, t)| t != ty) {
                    self.say(other.at, format!("Every alternative must give `{name}` the same type."));
                    continue;
                }
                let slot = self.local(first, ty.clone(), false);
                let Some(local) = self.cx().scopes.last().and_then(|scope| scope.last()).filter(|v| v.slot == slot).cloned() else { continue };
                for (pattern, field, binding, _) in &fields {
                    if binding.at != first.at {
                        self.reference(&local, binding.at);
                    }
                    if let Pat::Case(_, writes) = &mut patterns[*pattern] {
                        writes.push((*field, slot));
                    }
                }
            }
            let when = arm.when.as_ref().map(|w| {
                let w = self.expr(w, Want::Is(&Type::Bool));
                self.condition(w)
            });
            let body = self.block(&arm.body, want);
            self.end_scope(arm.at.end);
            result = Some(match result {
                None => body.ty.clone(),
                Some(t) => match self.both(&t, &body.ty) {
                    Some(t) => t,
                    None if matches!(want, Want::Ignore) => Type::Nothing,
                    None => {
                        let (x, y) = (self.show(&t), self.show(&body.ty));
                        self.say(body.at, format!("The branches before this give {}, but this one gives {}.", a(&x), a(&y)));
                        Type::Unknown
                    }
                },
            });
            out.push(hir::Arm { patterns, when, body });
        }
        self.cx().scopes.pop();
        if !rest && !ty.is_unknown() {
            let left: Vec<String> = match &inner {
                Type::Enum(e) => {
                    let cases = &self.out.types.enums[*e as usize].cases;
                    (0..cases.len()).filter(|c| !seen.contains(c)).map(|c| format!(".{}", cases[c].0)).collect()
                }
                Type::Bool => [(0, "false"), (1, "true")].iter().filter(|(b, _)| !seen.contains(b)).map(|(_, n)| n.to_string()).collect(),
                _ => vec!["everything else, with `_ => …`".into()],
            };
            let mut left = left;
            if matches!(ty, Type::Option(_)) && !covered_none {
                left.push("none".into());
            }
            if !left.is_empty() {
                self.problem(Problem::new(at, format!("This doesn't handle {}.", left.join(", "))).help("…`. => Handle each one, or all the rest with `_ => …`. => …`."));
            }
        }
        let result = match want {
            Want::Ignore if result != Some(Type::Never) => Type::Nothing,
            _ => result.unwrap_or(Type::Nothing),
        };
        if !matches!(want, Want::Ignore) {
            for a in &mut out {
                let body = std::mem::replace(&mut a.body, E { ty: Type::Nothing, at, k: K::Nothing });
                a.body = self.coerce(body, &result);
            }
        }
        E { ty: result, at, k: K::Match(slot, Box::new(v), out) }
    }

    // ---- assignable places ----

    /// Resolves an assignable target (variable, field, or index path).
    pub(super) fn place(&mut self, e: &Expr) -> Option<Place> {
        match &e.kind {
            ExprKind::Name(n) => {
                if let Some(v) = self.find(n) {
                    self.reference(&v, n.at);
                    if let Some(own) = v.own {
                        self.must_change(n.at, &format!("change `{}`", &**n));
                        self.cx().uses.writes.insert(own);
                        self.cx().uses.references.push((crate::index::Target::Global(own), n.at));
                        let which = E { ty: Type::Int, at: n.at, k: K::Local(v.slot) };
                        return Some(Place { root: Root::Global(own), steps: vec![Step::Key(which)], ty: v.ty });
                    }
                    if v.copy {
                        self.problem(
                            Problem::new(n.at, format!("`{}` is a copy here, so changing it would do nothing.", &**n))
                                .help("A lambda gets copies. Change the app's `state` or `keep` itself, for example `items[i].done = true`."),
                        );
                        return None;
                    }
                    if !v.var {
                        let mut p = Problem::new(n.at, format!("`{}` can't be changed.", &**n));
                        if &**n == "self" || &*v.name == "self" {
                            p = p.help("Only an `action` can change the value it is called on. A `fn` only computes.");
                        } else {
                            p = p.help(format!("To change it, declare it with `var {} = …`. In a loop over a list, write `for var {} in …`.", &**n, &**n));
                        }
                        self.problem(p);
                        return None;
                    }
                    return Some(Place { root: Root::Local(v.slot), steps: Vec::new(), ty: v.ty });
                }
                if let Some(E { ty, k: K::Field(base, f), .. }) = self.own_field(n) {
                    let me = self.find("self").expect("found just now");
                    let _ = base;
                    if !me.var {
                        self.problem(if me.copy {
                            Problem::new(n.at, format!("`{}` is a copy here, so changing it would do nothing.", &**n))
                        } else {
                            Problem::new(n.at, format!("A `fn` only computes, so it can't change `{}`.", &**n)).help("Make this function an `action`.")
                        });
                        return None;
                    }
                    return Some(Place { root: Root::Local(me.slot), steps: vec![Step::Field(f)], ty });
                }
                let Some(id) = self.globals.get(&n.text).copied() else {
                    self.no_name(n);
                    return None;
                };
                let g = &self.out.globals[id as usize];
                let ty = g.ty.clone();
                match g.kind {
                    GlobalKind::State | GlobalKind::Keep => {}
                    GlobalKind::Setting => {
                        let check = self.sort() == Sort::Check;
                        let says = format!("`{}` is a setting, which only the user can change.", &**n);
                        self.problem(Problem::new(n.at, says).help(if check {
                            format!("In a check, write `given {} = …` for another value.", &**n)
                        } else {
                            "Use a `keep` or a `state` for values the app changes itself.".into()
                        }));
                        return None;
                    }
                    GlobalKind::Let => {
                        self.say(n.at, format!("`{}` never changes. Make it a `state` in the app.", &**n));
                        return None;
                    }
                }
                self.must_change(n.at, &format!("change `{}`", &**n));
                self.cx().uses.writes.insert(id);
                self.cx().uses.references.push((crate::index::Target::Global(id), n.at));
                Some(Place { root: Root::Global(id), steps: Vec::new(), ty })
            }
            ExprKind::Field(base, n) | ExprKind::Maybe(base, n) if self.through || matches!(e.kind, ExprKind::Field(..)) => {
                let mut p = self.place(base)?;
                if matches!(e.kind, ExprKind::Maybe(..)) {
                    // Unwrap optional place type already guarded by `if_there`.
                    p.ty = bare(&p.ty).clone();
                }
                match p.ty.clone() {
                    Type::Record(r) if self.out.types.records[r as usize].shared => {
                        let src = self.src(base.at);
                        self.problem(Problem::new(e.at, "Use `change` to modify shared data.").help(format!("For example: `change {src} {{ {} = … }} because \"…\"`", &**n)));
                        None
                    }
                    Type::Record(r) => match self.out.types.records[r as usize].field(n) {
                        Some(f) => {
                            p.ty = self.out.types.records[r as usize].fields[f as usize].ty.clone();
                            p.steps.push(Step::Field(f));
                            Some(p)
                        }
                        None => {
                            self.no_field(n, &p.ty);
                            None
                        }
                    },
                    Type::Option(_) => {
                        let src = self.src(base.at);
                        self.problem(Problem::new(base.at, "This may be missing.").help(format!("`{src}?.{} = …` changes it only if it exists.", &**n)));
                        None
                    }
                    Type::Unknown => None,
                    t => {
                        let t = self.show(&t);
                        self.say(e.at, format!("{} has no fields that can be changed.", capital_a(&t)));
                        None
                    }
                }
            }
            ExprKind::Index(base, i) => {
                let mut p = self.place(base)?;
                match p.ty.clone() {
                    Type::List(t) => {
                        let i = self.expr(i, Want::Is(&Type::Int));
                        p.steps.push(Step::Index(self.coerce(i, &Type::Int)));
                        p.ty = (*t).clone();
                        Some(p)
                    }
                    Type::Map(k, v) => {
                        let i = self.expr(i, Want::Is(&k));
                        p.steps.push(Step::Key(self.coerce(i, &k)));
                        p.ty = (*v).clone();
                        Some(p)
                    }
                    Type::Unknown => None,
                    t => {
                        let t = self.show(&t);
                        self.say(e.at, format!("{} can't be indexed with `[…]`.", a(&t)));
                        None
                    }
                }
            }
            _ => {
                self.problem(
                    Problem::new(e.at, "This is a value, not something that can be changed.").help("Only a variable, a `state`, a `keep`, or a part of one can be changed. Put it in a `var` first."),
                );
                None
            }
        }
    }

    /// Verifies the current function sort is allowed to mutate app state or shared data.
    pub(super) fn must_change(&mut self, at: Span, what: &str) -> bool {
        let sort = self.sort();
        match sort {
            Sort::Action | Sort::Task => true,
            Sort::Check => {
                self.problem(Problem::new(at, format!("A check can't {what}.")).help(
                    "A check does what a user could do: `click(\"Add\")`, `type(\"milk\")`, `press(\"Enter\")`. To \
                     choose a starting state, use `given name = value` first.",
                ));
                false
            }
            _ => {
                let word = sort.word();
                self.problem(Problem::new(at, format!("A `{word}` can't {what}.")).help(match sort {
                    Sort::View => "Move this change into a press handler such as `press: () => …`, or into an `on` handler.",
                    _ => "A `fn` only computes. Make this function an `action`.",
                }));
                false
            }
        }
    }
}

pub(super) fn bare(t: &Type) -> &Type {
    match t {
        Type::Option(t) => t,
        t => t,
    }
}

/// Returns true if a value of type `found` is assignable to `want`.
pub(super) fn fits(found: &Type, want: &Type) -> bool {
    match (found, want) {
        _ if found == want => true,
        (Type::Never | Type::Unknown, _) | (_, Type::Unknown) => true,
        (Type::Missing, Type::Option(_)) => true,
        (Type::Int, Type::Num) => true,
        (Type::Option(a), Type::Option(b)) => fits(a, b) && !(**a == Type::Int && **b == Type::Num),
        (a, Type::Option(b)) => fits(a, b),
        // An empty list fits every list.
        (Type::List(a), Type::List(b)) => **a == Type::Missing || (fits(a, b) && !(**a == Type::Int && **b == Type::Num)),
        (Type::Map(a, b), Type::Map(c, d)) => (**a == Type::Missing && **b == Type::Missing) || (a == c && fits(b, d) && !(**b == Type::Int && **d == Type::Num)),
        (Type::Fn(a, b), Type::Fn(c, d)) => a.len() == c.len() && a.iter().zip(c.iter()).all(|(x, y)| x == y) && b == d,
        _ => false,
    }
}

pub(super) fn can_show(t: &Type) -> bool {
    matches!(t, Type::Int | Type::Num | Type::Text | Type::Bool | Type::Time | Type::Date | Type::Duration | Type::Color | Type::Enum(_) | Type::Id(_) | Type::Never | Type::Unknown)
}

/// Formats a type name with its indefinite article ("a Text", "an Int").
pub(super) fn a(t: &str) -> String {
    match t {
        "none" => "`none`".into(),
        "Nothing" => "nothing".into(),
        _ if t.starts_with(['A', 'E', 'I', 'O', 'U']) => format!("an {t}"),
        _ => format!("a {t}"),
    }
}

pub(super) fn capital_a(t: &str) -> String {
    crate::access::capital(&a(t))
}

/// Returns true if `e` is an integer expression evaluated in a `Num` context.
fn whole(e: &E) -> bool {
    match &e.k {
        K::ToNum(_) => true,
        K::Num(n) => n.fract() == 0.0,
        K::Binary(BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Rem, a, b) => whole(a) && whole(b),
        _ => false,
    }
}
