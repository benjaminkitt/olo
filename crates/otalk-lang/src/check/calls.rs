//! Call resolution for app functions, stdlib methods, cross-app offers, and data queries.

use std::sync::Arc;

use super::exprs::{a, bare, capital_a, fits};
use super::{Checker, Want, translate};
use crate::access::Access;
use crate::ast::{Arg, BinOp, Block, Expr, ExprKind, Name, Sort};
use crate::hir::{Data, E, K};
use crate::problem::{Problem, Span, closest};
use crate::types::Type;

/// Type-variable substitutions collected while matching a generic library signature.
type Binds = Vec<(char, Type)>;

/// Returns true if a receiver of type `on` matches a library method declared for `entry`.
pub(super) fn receives(entry: &Type, on: &Type) -> bool {
    match (entry, on) {
        (Type::Var('N'), t) => t.adds_up() || t.is_unknown(),
        (Type::Var('K'), t) => t.has_order(),
        (Type::Var(_), _) => true,
        // `Int` accepts every method defined on `Num`.
        (Type::Num, Type::Int) => true,
        (Type::List(a), Type::List(b)) => **b == Type::Missing || receives(a, b),
        (Type::Map(..), Type::Map(..)) => true,
        (a, b) => a == b,
    }
}

fn fill(t: &Type, binds: &Binds) -> Type {
    match t {
        Type::Var(c) => binds.iter().find(|(b, _)| b == c).map_or(Type::Var(*c), |(_, t)| t.clone()),
        Type::List(t) => Type::list(fill(t, binds)),
        Type::Option(t) => Type::option(fill(t, binds)),
        Type::Map(k, v) => Type::Map(Arc::new(fill(k, binds)), Arc::new(fill(v, binds))),
        Type::Fn(p, r) => Type::Fn(p.iter().map(|t| fill(t, binds)).collect(), Arc::new(fill(r, binds))),
        t => t.clone(),
    }
}

pub(super) fn has_var(t: &Type) -> bool {
    match t {
        Type::Var(_) => true,
        Type::List(t) | Type::Option(t) => has_var(t),
        Type::Map(k, v) => has_var(k) || has_var(v),
        Type::Fn(p, r) => p.iter().any(has_var) || has_var(r),
        _ => false,
    }
}

type Params = Vec<(Arc<str>, Type, Option<Expr>)>;

impl Checker<'_> {
    /// Runs `f` in `start` context where launching a `task` is allowed.
    pub(super) fn starting<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        self.cx().starting = true;
        let out = f(self);
        self.cx().starting = false;
        out
    }

    // ---- arguments ----

    /// Matches call arguments to function parameters by name or position.
    pub(super) fn bind<'x>(&mut self, names: &[(Arc<str>, bool)], args: &'x [Arg], at: Span, what: &str) -> Option<Vec<Option<&'x Expr>>> {
        let mut out: Vec<Option<&Expr>> = vec![None; names.len()];
        let mut ok = true;
        for arg in args {
            let i = match &arg.name {
                Some(n) => match names.iter().position(|(p, _)| *p == n.text) {
                    Some(i) => i,
                    None => {
                        let all: Vec<&str> = names.iter().map(|(n, _)| &**n).collect();
                        let mut p = Problem::new(n.at, format!("`{what}` has no argument called `{}`.", &**n));
                        p = match closest(n, all.iter().copied()) {
                            Some(m) => p.fix(format!("did you mean `{m}`"), n.at, m),
                            None if all.is_empty() => p.help("It takes no arguments."),
                            None => p.help(format!("It takes {}.", all.join(", "))),
                        };
                        self.problem(p);
                        ok = false;
                        continue;
                    }
                },
                None => match out.iter().position(|a| a.is_none()) {
                    Some(i) => i,
                    None => {
                        self.say(arg.value.at, format!("`{what}` takes only {}.", crate::parse_count(names.len())));
                        ok = false;
                        continue;
                    }
                },
            };
            if out[i].is_some() {
                self.say(arg.value.at, format!("`{}` is given twice.", names[i].0));
                ok = false;
            }
            out[i] = Some(&arg.value);
        }
        let missing: Vec<&str> = names.iter().zip(&out).filter(|((_, d), a)| !d && a.is_none()).map(|((n, _), _)| &**n).collect();
        if !missing.is_empty() && ok {
            let list = missing.iter().map(|m| format!("`{m}`")).collect::<Vec<_>>().join(", ");
            self.problem(Problem::new(at, format!("`{what}` also needs {list}.")));
            ok = false;
        }
        ok.then_some(out)
    }

    /// Evaluates a parameter's default expression in a fresh scope with no local variables.
    fn usual(&mut self, e: &Expr, ty: &Type) -> E {
        let scopes = std::mem::replace(&mut self.cx().scopes, vec![Vec::new()]);
        let e = self.expr(e, Want::Is(ty));
        self.cx().scopes = scopes;
        self.coerce(e, ty)
    }

    fn default_argument(&mut self, name: &str, expr: &Expr, ty: &Type, at: Span) -> E {
        use crate::index::Target;
        if self.defaults.contains(&expr.at) {
            self.problem(Problem::new(at, format!("Parameter `{name}` depends on its own default.")).help(format!("Give `{name}` an explicit value in this call.")));
            return self.bad(at);
        }
        // Bound long chains and branching expansions such as f() + f().
        if self.defaults.len() >= 32 || self.expanded >= 65_536 {
            self.say(at, "These defaults expand into too many calls. Pass an explicit value.");
            return self.bad(at);
        }
        self.expanded += 1;
        self.defaults.push(expr.at);
        let outer = std::mem::take(&mut self.cx().uses);
        let value = self.usual(expr, ty);
        self.defaults.pop();

        // Keep the original references for navigation. The layer that
        // omitted the argument must also be allowed to evaluate its default.
        let uses = &mut self.cx().uses;
        let mut inner = std::mem::replace(uses, outer);
        uses.implicit.extend(inner.calls.iter().map(|&f| (Target::Function(f), at)));
        uses.implicit.extend(inner.reads.iter().chain(&inner.writes).map(|&g| (Target::Global(g), at)));
        uses.implicit.append(&mut inner.implicit);
        uses.calls.append(&mut inner.calls);
        uses.reads.append(&mut inner.reads);
        uses.writes.append(&mut inner.writes);
        uses.locals.append(&mut inner.locals);
        uses.references.append(&mut inner.references);
        // A query in a default has no helper call to follow. Attribute each
        // distinct operation once per enclosing call, including nested defaults.
        let mut seen = std::collections::BTreeSet::new();
        for site in &inner.access {
            if seen.insert((&site.access, site.gives_reason)) {
                uses.access.push(super::Use { at, ..site.clone() });
            }
        }
        uses.access.append(&mut inner.access);
        uses.looks |= inner.looks;
        uses.acts |= inner.acts;
        value
    }

    pub(super) fn arguments(&mut self, params: &Params, args: &[Arg], at: Span, what: &str) -> Vec<E> {
        let names: Vec<_> = params.iter().map(|(n, _, d)| (n.clone(), d.is_some())).collect();
        let Some(bound) = self.bind(&names, args, at, what) else {
            // Still type-check remaining arguments so their own diagnostics are reported.
            for a in args {
                if !matches!(a.value.kind, ExprKind::Lambda(..) | ExprKind::Dot(_)) {
                    self.expr(&a.value, Want::Any);
                }
            }
            return Vec::new();
        };
        params
            .iter()
            .zip(bound)
            .map(|((name, ty, usual), given)| match (given, usual) {
                (Some(e), _) => {
                    let e = self.expr(e, Want::Is(ty));
                    self.coerce(e, ty)
                }
                (None, Some(d)) => self.default_argument(name, d, ty, at),
                (None, None) => self.bad(at),
            })
            .collect()
    }

    // ---- calls ----

    pub(super) fn call(&mut self, f: &Expr, args: &[Arg], block: Option<&Block>, at: Span, want: Want) -> E {
        let wanted = match want {
            Want::Is(t) => Some(t),
            _ => None,
        };
        match &f.kind {
            ExprKind::Name(n) => self.call_name(n, args, block, at, want),
            ExprKind::Dot(n) => self.dot(n, args, at, wanted),
            ExprKind::Field(base, n) => self.call_field(base, n, args, at, wanted),
            ExprKind::Maybe(base, n) => self.maybe(base, n, Some(args), at),
            _ => {
                let f = self.expr(f, Want::Any);
                self.call_value(f, args, at)
            }
        }
    }

    fn call_value(&mut self, f: E, args: &[Arg], at: Span) -> E {
        let Type::Fn(params, result) = f.ty.clone() else {
            if !f.ty.is_unknown() {
                let t = self.show(&f.ty);
                self.say(at, format!("{} can't be called.", capital_a(&t)));
            }
            return self.bad(at);
        };
        if *result == Type::Nothing && matches!(self.sort(), Sort::Fn | Sort::View) {
            self.must_change(at, "do this");
        }
        let params: Params = params.iter().enumerate().map(|(i, t)| (format!("value {}", i + 1).into(), t.clone(), None)).collect();
        let args = self.arguments(&params, args, at, "this function");
        E { ty: (*result).clone(), at, k: K::CallValue(Box::new(f), args) }
    }

    fn call_name(&mut self, n: &Name, args: &[Arg], block: Option<&Block>, at: Span, want: Want) -> E {
        if let Some(v) = self.find(n) {
            let f = self.var_value(v, n.at);
            return self.call_value(f, args, at);
        }
        // Inside a record method, sibling methods can be called without an explicit `self.` prefix.
        if let Some(me) = self.find("self") {
            if let Some(id) = self.methods.get(&(me.ty.clone(), n.text.clone())).copied() {
                let base = Expr { at: n.at, kind: ExprKind::Name(Name { text: "self".into(), at: n.at }) };
                return self.call_method(id, &base, None, n, args, at);
            }
            if let Some(f) = self.own_field(n).filter(|f| matches!(f.ty, Type::Fn(..))) {
                return self.call_value(f, args, at);
            }
        }
        if self.sort() == Sort::Check
            && let Some(id) = self.for_checks.get(&n.text).copied()
        {
            return self.call_function(id, n, args, at, None);
        }
        // Inside checks, built-in steps like `click` take precedence over app functions with the
        // same name.
        let step = self.sort() == Sort::Check && self.lib.free.get(&n.text).is_some_and(|all| self.lib.entries[all[0]].sort == Sort::Check);
        let of_app = |s: &Self, id: &u32| s.sigs[*id as usize].sort != Sort::Check;
        if let Some(id) = self.by_name.get(&n.text).copied().filter(|id| !step || !of_app(self, id)) {
            if block.is_some() {
                self.say(at, format!("`{}` takes no block in braces.", &**n));
            }
            return self.call_function(id, n, args, at, None);
        }
        if let Some(id) = self.globals.get(&n.text).copied()
            && matches!(self.out.globals[id as usize].ty, Type::Fn(..))
        {
            let f = self.expr(&Expr { at: n.at, kind: ExprKind::Name(n.clone()) }, Want::Any);
            return self.call_value(f, args, at);
        }
        if n.starts_with(|c: char| c.is_uppercase()) {
            let own = self.out.types.record(n).filter(|r| !self.out.types.records[*r as usize].own);
            let element = self.lib.elements.iter().position(|e| e.name == n.text);
            // When an app defines a type named `Line`, brace syntax disambiguates the UI `Line`
            // element.
            if let Some(el) = element
                && (own.is_none() || block.is_some())
            {
                return self.element(el, n, args, block, at);
            }
            if let Some(r) = self.out.types.record(n) {
                return self.make(r, n, args, block, at);
            }
        }
        // Desugar multi-argument `min`/`max` into nested binary calls.
        if matches!(&*n.text, "min" | "max") && args.len() > 2 && args.iter().all(|a| a.name.is_none()) {
            let rest = Expr { at, kind: ExprKind::Call(Box::new(Expr { at: n.at, kind: ExprKind::Name(n.clone()) }), args[1..].to_vec(), None) };
            let two = [args[0].clone(), Arg { value: rest, ..args[1].clone() }];
            return self.call_name(n, &two, block, at, want);
        }
        if self.lib.free.contains_key(&n.text) {
            let found = self.lib.free[&n.text].clone();
            return self.call_library(&found, None, n, args, at, want);
        }
        self.no_function(n, args, at);
        self.bad(at)
    }

    fn no_function(&mut self, n: &Name, args: &[Arg], at: Span) {
        for a in args {
            if !matches!(a.value.kind, ExprKind::Lambda(..) | ExprKind::Dot(_)) {
                self.expr(&a.value, Want::Any);
            }
        }
        let mut p = Problem::new(n.at, format!("There is no function called `{}`.", &**n));
        let upper = n.starts_with(|c: char| c.is_uppercase());
        let mut known: Vec<Arc<str>> = Vec::new();
        if upper {
            known.extend(self.lib.elements.iter().map(|e| e.name.clone()));
            known.extend(self.out.types.records.iter().map(|r| r.name.clone()));
            known.extend(self.by_name.keys().cloned());
        } else {
            known.extend(self.by_name.keys().cloned());
            known.extend(self.for_checks.keys().cloned());
            known.extend(self.lib.free.keys().cloned());
            if let Some(me) = self.find("self") {
                known.extend(self.methods.keys().filter(|(t, _)| *t == me.ty).map(|(_, n)| n.clone()));
            }
        }
        let meant = match &**n {
            "VStack" | "Box" | "Col" | "Div" | "View" | "Container" | "VBox" => Some("Column"),
            "HStack" | "HBox" | "Flex" => Some("Row"),
            "Label" => Some("Text"),
            "TextField" | "Input" | "TextInput" => Some("Field"),
            "TextArea" | "TextEditor" => Some("Editor"),
            "Toggle" => Some("Switch"),
            "Checkbox" | "CheckBox" => Some("Check"),
            "Spacer" => Some("Space"),
            "Divider" | "Separator" => Some("Line"),
            "Segmented" | "Tabs" | "Picker" => Some("Choices"),
            "ProgressBar" | "Progress" => Some("Bar"),
            "hover" | "move_to" => Some("point_at"),
            "random" | "rand" => {
                p = p.help("For random values use `random.int(1, 6)`, `random.num(0, 1)`, `random.chance(0.5)` or `random.pick(list)`.");
                None
            }
            "print" | "log" | "console" => {
                p = p.help("Use a check with `expect screen.has(…)` to inspect the result.");
                None
            }
            "sleep" | "delay" => Some("wait"),
            "len" | "length" | "count" | "size" => {
                p = p.help("Write `list.count` or `text.count`.");
                None
            }
            "int" | "Int" => {
                p = p.help("Write `x.round()`, `x.floor()`, or `text.int` to parse a number from text.");
                None
            }
            "str" | "string" | "String" => {
                p = p.help("Write `\"{x}\"`.");
                None
            }
            w => closest(w, known.iter().map(|k| &**k)),
        };
        if let Some(m) = meant {
            p = p.fix(format!("did you mean `{m}`"), n.at, m);
        } else if p.help.is_none() && upper {
            let mut all: Vec<&str> = self.lib.elements.iter().map(|e| &*e.name).collect();
            all.sort();
            p = p.help(format!("The elements are {}. For your own, write `view name(…) {{ … }}`.", all.join(", ")));
        }
        let _ = at;
        self.problem(p);
    }

    /// Checks whether a function of `sort` is callable in the current context, reporting an error
    /// if not.
    fn may_call(&mut self, sort: Sort, name: &str, own: bool, at: Span) -> bool {
        if std::mem::take(&mut self.is_quiet) {
            return true;
        }
        let here = self.sort();
        let ok = crate::library::contexts(sort).contains(&here) || (sort == Sort::Task && here == Sort::Action && self.cx().starting);
        if ok {
            self.cx().uses.acts |= !own && matches!(sort, Sort::Action | Sort::Task);
            return true;
        }
        let p = match (sort, here) {
            (Sort::Task, Sort::Action) if own => Problem::new(at, format!("`{name}` takes time, so it can't finish here.")).fix("start it and continue", at.before(), "start "),
            (Sort::Task, _) => Problem::new(at, format!("`{name}` waits, which a `{}` can't do.", here.word())).help(
                "Only a `task` can wait. Put this in a `task`, and start it from an `on` handler or a press with \
                 `start name()`.",
            ),
            (Sort::Action, _) => {
                self.must_change(at, &format!("do `{name}`, which changes something"));
                return false;
            }
            (Sort::View, _) => Problem::new(at, format!("Only a `view` can build the control `{name}`.")).help("Write the function as `view name(…) { … }`."),
            (Sort::Check, _) => Problem::new(at, format!("`{name}` is only for checks.")),
            _ => Problem::new(at, format!("`{name}` can't be used here.")),
        };
        self.problem(p);
        false
    }

    fn call_function(&mut self, id: u32, n: &Name, args: &[Arg], at: Span, me: Option<E>) -> E {
        let sig = &self.sigs[id as usize];
        let (params, result, sort) = (sig.params.clone(), sig.result.clone(), sig.sort);
        if self.sort() == Sort::Check && sort != Sort::Check && !self.cx().given {
            self.problem(
                Problem::new(at, format!("A check can't use the app's own `{}` to decide what is right.", &**n))
                    .help("If that function is wrong, the check would be wrong in the same way. Write out the expected result."),
            );
        }
        let ok = self.may_call(sort, n, true, at);
        if self.looks.contains(&id) {
            self.cx().uses.looks = true;
        }
        self.cx().uses.calls.insert(id);
        self.cx().uses.references.push((crate::index::Target::Function(id), n.at));
        let mut args = self.arguments(&params, args, at, n);
        args.extend(me);
        if !ok {
            return self.bad(at);
        }
        E { ty: result, at, k: K::Call(id, args) }
    }

    /// Type-checks a record or shared-kind constructor call.
    fn make(&mut self, r: u16, n: &Name, args: &[Arg], block: Option<&Block>, at: Span) -> E {
        if block.is_some() {
            self.problem(Problem::new(at, format!("`{}` is made with parentheses.", &**n)).help(format!("For example: `{}(name: value)`", &**n)));
            return self.bad(at);
        }
        self.cx().uses.references.push((crate::index::Target::Record(r), n.at));
        let rec = self.out.types.records[r as usize].clone();
        let shown: Vec<_> = rec.fields[..rec.declared()].iter().map(|f| (f.name.clone(), f.default.is_some())).collect();
        let Some(bound) = self.bind(&shown, args, at, n) else {
            for a in args {
                if !matches!(a.value.kind, ExprKind::Lambda(..) | ExprKind::Dot(_)) {
                    self.expr(&a.value, Want::Any);
                }
            }
            return E { ty: Type::Record(r), ..self.bad(at) };
        };
        let mut values = Vec::new();
        for (i, f) in rec.fields[..rec.declared()].iter().enumerate() {
            values.push(match (bound.get(i).copied().flatten(), f.default) {
                (Some(e), _) => {
                    let e = self.expr(e, Want::Is(&f.ty));
                    self.coerce(e, &f.ty)
                }
                (None, Some(d)) if d != u32::MAX => {
                    self.cx().uses.calls.insert(d);
                    self.cx().uses.implicit.push((crate::index::Target::Function(d), at));
                    E { ty: f.ty.clone(), at, k: K::Call(d, Vec::new()) }
                }
                _ => self.bad(at),
            });
        }
        E { ty: Type::Record(r), at, k: K::Record(r, values) }
    }

    /// Returns true if `n` refers to a value binding rather than a type or module.
    fn is_value(&mut self, n: &str) -> bool {
        self.find(n).is_some()
            // Checks cannot access app internals, so names like `screen` resolve to check globals
            // even if shadowed.
            || (self.globals.contains_key(n)
                && (self.sort() != Sort::Check || self.cx().given || !self.lib.modules.contains_key(n)))
            || self.find("self").is_some_and(
                |me| matches!(me.ty, Type::Record(r) if self.out.types.records[r as usize].field(n).is_some()),
            )
    }

    /// Handles optional-chained mutating calls like `draft?.lines.add(x)`; returns `None`
    /// otherwise.
    fn changes_part(&mut self, base: &Expr, n: &Name, args: &[Arg], at: Span) -> Option<E> {
        let problems = self.problems.len();
        let place = self.place(base);
        self.problems.truncate(problems);
        let place = place?;
        let own = self.methods.get(&(place.ty.clone(), n.text.clone())).copied();
        if let Some(id) = own.filter(|id| self.sigs[*id as usize].sort == Sort::Action) {
            return Some(self.call_method(id, base, None, n, args, at));
        }
        let on = E { ty: place.ty, at: base.at, k: K::Nothing };
        let mut lib = self.lib.methods.get(&n.text).into_iter().flatten().map(|i| &self.lib.entries[*i]);
        let changes = lib.any(|e| e.changes && e.on.as_ref().is_some_and(|t| receives(t, &on.ty)));
        changes.then(|| self.call_on(on, Some(base), n, args, at, Want::Ignore))
    }

    fn call_field(&mut self, base: &Expr, n: &Name, args: &[Arg], at: Span, want: Option<&Type>) -> E {
        // Short-circuit the rest of a chained call (`a?.b.c()`) after an optional chain.
        if asks_already(base) {
            if self.through
                && let Some(e) = self.changes_part(base, n, args, at)
            {
                return e;
            }
            return self.maybe(base, n, Some(args), at);
        }
        if let ExprKind::Name(b) = &base.kind
            && !self.is_value(b)
        {
            if let Some(entries) = self.lib.modules.get(&b.text) {
                if let Some(found) = entries.get(&n.text).cloned() {
                    return self.call_library(&found, None, n, args, at, want.map_or(Want::Any, Want::Is));
                }
                self.no_module_entry(b, n);
                return self.bad(at);
            }
            // New library types must not take calls away from apps the
            // author already named in a needs declaration.
            let offer = || self.out.needs.iter().any(|need| matches!(&need.access, Access::App(app, name) if app == &b.text && name == &n.text));
            if let Some(r) = self.out.types.record(b) {
                let ty = Type::Record(r);
                if let Some(id) = self.methods.get(&(ty.clone(), n.text.clone())).copied()
                    && self.sigs[id as usize].fixed
                {
                    return self.call_function(id, n, args, at, None);
                }
                if self.out.types.records[r as usize].shared {
                    return self.data(r, n, args, at);
                }
                if self.out.types.records[r as usize].own && offer() {
                    return self.offered(b, n, args, at);
                }
                self.no_static(b, n, &ty);
                return self.bad(at);
            }
            if let Some(e) = self.out.types.enumeration(b) {
                if let Some(id) = self.methods.get(&(Type::Enum(e), n.text.clone())).copied()
                    && self.sigs[id as usize].fixed
                {
                    return self.call_function(id, n, args, at, None);
                }
                if self.out.types.enums[e as usize].own && offer() {
                    return self.offered(b, n, args, at);
                }
                return self.case(e, n, args, at);
            }
            if &**b == "Olo"
                && !offer()
                && let Some(r) = self.out.types.record(&format!("Olo.{}", &**n))
                && self.out.types.records[r as usize].own
            {
                return self.make(r, n, args, None, at);
            }
            if self.others.iter().any(|o| o.app == b.text) || self.needs_app(b) {
                return self.offered(b, n, args, at);
            }
        }
        // Method defined directly on the record or enum.
        let before = self.problems.len();
        let b = self.expr(base, Want::Any);
        if b.ty.is_unknown() {
            if self.problems.len() == before {
                for a in args {
                    if !matches!(a.value.kind, ExprKind::Lambda(..) | ExprKind::Dot(_)) {
                        self.expr(&a.value, Want::Any);
                    }
                }
            }
            return self.bad(at);
        }
        if let Some(id) = self.methods.get(&(b.ty.clone(), n.text.clone())).copied() {
            return self.call_method(id, base, Some(b), n, args, at);
        }
        if let Type::Record(r) = b.ty
            && let Some(f) = self.out.types.records[r as usize].field(n)
        {
            let ty = self.out.types.records[r as usize].fields[f as usize].ty.clone();
            if matches!(ty, Type::Fn(..)) {
                return self.call_value(E { ty, at, k: K::Field(Box::new(b), f) }, args, at);
            }
            self.problem(Problem::new(at, format!("`{}` is a value, not a function.", &**n)).fix("take out the parentheses", Span::new(n.at.end as usize, at.end as usize), ""));
            return self.bad(at);
        }
        self.call_on(b, Some(base), n, args, at, want.map_or(Want::Any, Want::Is))
    }

    fn needs_app(&self, n: &str) -> bool {
        self.out.needs.iter().any(|x| matches!(&x.access, Access::App(a, _) if &**a == n))
    }

    /// Resolves a standard library method call on a receiver value.
    fn call_on(&mut self, b: E, base: Option<&Expr>, n: &Name, args: &[Arg], at: Span, want: Want) -> E {
        let found: Vec<usize> = self.lib.methods.get(&n.text).into_iter().flatten().copied().filter(|i| self.lib.entries[*i].on.as_ref().is_some_and(|t| receives(t, &b.ty))).collect();
        if found.is_empty() {
            if let Type::Option(t) = &b.ty {
                let src = self.src(b.at);
                let t = self.show(t);
                self.problem(
                    Problem::new(n.at, format!("This may be missing, so you can't use its fields directly. If present, it is {}.", a(&t)))
                        .help(format!("Write `{src}?.{}`, which gives `none` if it's missing, or use `if let`.", &**n)),
                );
            } else {
                self.no_field(n, &b.ty.clone());
            }
            return self.bad(at);
        }
        if let [one] = found.as_slice()
            && self.lib.entries[*one].property
        {
            self.problem(Problem::new(at, format!("`{}` is a value, not a function.", &**n)).fix("take out the parentheses", Span::new(n.at.end as usize, at.end as usize), ""));
            return self.bad(at);
        }
        let place = if self.lib.entries[found[0]].changes {
            let p = match base {
                Some(base) => self.place(base),
                None => {
                    self.say(at, "This changes the value it is called on, so it needs a variable.");
                    None
                }
            };
            match p {
                Some(p) => Some(p),
                None => return self.bad(at),
            }
        } else {
            None
        };
        let e = self.call_library(&found, Some(b), n, args, at, want);
        match (place, e.k) {
            (Some(p), K::Lib(id, mut args)) => {
                args.remove(0);
                E { ty: e.ty, at, k: K::LibOn(p, id, args) }
            }
            (_, k) => E { k, ..e },
        }
    }

    fn call_method(&mut self, id: u32, base: &Expr, b: Option<E>, n: &Name, args: &[Arg], at: Span) -> E {
        let sig = &self.sigs[id as usize];
        if sig.fixed {
            let owner = sig.owner.clone().unwrap_or(Type::Unknown);
            let owner = self.show(&owner);
            self.problem(Problem::new(at, format!("`{}` belongs to the type itself.", &**n)).help(format!("Write `{owner}.{}(…)`.", &**n)));
            return self.bad(at);
        }
        if sig.sort != Sort::Action {
            let b = match b {
                Some(b) => b,
                None => self.expr(base, Want::Any),
            };
            return self.call_function(id, n, args, at, Some(b));
        }
        let place = self.place(base);
        let here = matches!(&place, Some(p) if matches!(p.root, crate::hir::Root::Local(_)));
        if here && matches!(self.sort(), Sort::Fn | Sort::View) {
            self.quiet.push((id, at, n.text.clone()));
            self.is_quiet = true;
        }
        let e = self.call_function(id, n, args, at, None);
        match (place, e.k) {
            (Some(p), K::Call(id, args)) => E { ty: e.ty, at, k: K::CallOn(p, id, args) },
            _ => self.bad(at),
        }
    }

    // ---- the library ----

    pub(super) fn call_library(&mut self, found: &[usize], on: Option<E>, n: &Name, args: &[Arg], at: Span, want: Want) -> E {
        let lib = self.lib;
        // Pick the overload whose parameter signature matches the call arguments.
        let fits_args = |i: usize| {
            let e = &lib.entries[i];
            let named = args.iter().filter_map(|a| a.name.as_ref()).all(|a| e.params.iter().any(|p| p.name == a.text));
            let least = e.params.iter().filter(|p| p.default.is_none()).count();
            named && args.len() >= least && args.len() <= e.params.len() && !e.property
        };
        let here = self.sort();
        let in_sort = |i: usize| lib.entries[i].sort == Sort::Fn || lib.entries[i].sort == here;
        let id = found.iter().copied().find(|i| fits_args(*i) && in_sort(*i)).or_else(|| found.iter().copied().find(|i| fits_args(*i))).unwrap_or(found[0]);
        let e = &lib.entries[id];
        if e.property {
            self.problem(Problem::new(at, format!("`{}` is a value, not a function.", &**n)).fix("take out the parentheses", Span::new(n.at.end as usize, at.end as usize), ""));
            return self.bad(at);
        }
        let ok = self.may_call(e.sort, n, false, at);
        if e.sort == Sort::Check {
            self.cx().uses.looks = true;
            if self.cx().small && e.module.is_none() {
                self.problem(
                    Problem::new(at, format!("`{}` can't be used in the middle of something else.", &**n))
                        .help("A lambda here can only read from the app. To do something for each item, use `for x in list { … }`."),
                );
            }
        }
        let mut binds: Binds = Vec::new();
        if let (Some(pattern), Some(v)) = (&e.on, &on) {
            self.bind_types(pattern, &v.ty, &mut binds);
        }
        let names: Vec<_> = e.params.iter().map(|p| (p.name.clone(), p.default.is_some())).collect();
        let Some(bound) = self.bind(&names, args, at, n) else { return self.bad(at) };
        // Promote integer literals/results to `Num` when the expected type is `Num`.
        if let (Type::Var('N'), Want::Is(t)) = (&e.result, want)
            && *bare(t) == Type::Num
            && on.is_none()
        {
            binds.push(('N', Type::Num));
        }
        let mut values: Vec<(Type, E)> = Vec::new();
        let mixed = std::mem::replace(&mut self.mixed, matches!(&*e.name, "sorted" | "min" | "max"));
        for (p, given) in e.params.iter().zip(bound) {
            let ty = fill(&p.ty, &binds);
            let v = match given {
                None => {
                    // Library defaults originate in the signature table. Attribute each
                    // generated instruction to the caller that omitted the argument.
                    let outer = std::mem::replace(&mut self.synthetic, true);
                    let mut value = self.usual(p.default.as_ref().expect("checked"), &ty);
                    self.synthetic = outer;
                    value.spans(&mut |v| *v = at);
                    value
                }
                Some(Expr { kind: ExprKind::Lambda(names, body), at: la }) if matches!(ty, Type::Fn(..)) => {
                    let Type::Fn(params, result) = &ty else { unreachable!() };
                    let v = self.lambda(names, body, params, result, *la);
                    if let Type::Fn(_, found) = &v.ty
                        && has_var(result)
                    {
                        self.lambda_result(result, found, &mut binds, *la);
                    }
                    v
                }
                Some(e) => {
                    // In mixed calls like `max(0, 2.5)`, do not lock `N` to `Int` from the first
                    // argument alone.
                    let open = matches!(p.ty, Type::Var('N')) && ty == Type::Int;
                    let v = self.expr(e, if open { Want::Any } else { Want::Is(&ty) });
                    if open && !v.ty.is_number() && !v.ty.is_unknown() {
                        self.coerce(v.clone(), &ty);
                    }
                    self.bind_types(&p.ty, &v.ty, &mut binds);
                    v
                }
            };
            values.push((p.ty.clone(), v));
        }
        self.mixed = mixed;
        // Widen `Int` arguments to `Num` once the final numeric type `N` is resolved.
        let mut out: Vec<E> = Vec::new();
        if let Some(v) = on {
            let ty = fill(e.on.as_ref().expect("called on something"), &binds);
            out.push(if fits(&v.ty, &ty) { self.coerce(v, &ty) } else { v });
        }
        for (ty, v) in values {
            let ty = fill(&ty, &binds);
            out.push(if has_var(&ty) { v } else { self.coerce(v, &ty) });
        }
        let names_key = matches!(e.key.as_str(), "keys.down" | "check press" | "check hold");
        if names_key && let Some(E { k: K::Text(t), at, .. }) = out.first() {
            let (t, at) = (t.clone(), *at);
            self.key(&t, at);
        }
        if e.key == "icon" || e.key == "draw icon" {
            self.icon_name(&out[0]);
        }
        let mut result = fill(&e.result, &binds);
        if has_var(&result) {
            // Element type remains unknown for untyped empty lists like `[].map(...)`.
            result = Type::Unknown;
        }
        if !ok {
            return self.bad(at);
        }
        if e.key == "List.join"
            && let Type::List(t) = &out[0].ty
            && !super::exprs::can_show(t)
            && **t != Type::Missing
            && !t.is_unknown()
        {
            let t = self.show(t);
            self.problem(Problem::new(at, format!("{} can't be used in text.", capital_a(&t))).help("First choose what to show for each item: `list.map(x => x.name).join(\", \")`."));
        }
        if let Some(permission) = e.permission {
            self.need(Access::Plain(permission.into()), at, args.iter().any(|a| a.name.as_deref() == Some("because")));
        }
        // Record concrete types passed to `to_text`/`from_text` for serialization metadata.
        if matches!(&*e.key, "to_text" | "from_text") {
            let ty = if e.key == "to_text" {
                out[0].ty.clone()
            } else {
                match want {
                    Want::Is(t) => bare(t).clone(),
                    _ => Type::Unknown,
                }
            };
            if ty.is_unknown() && e.key == "from_text" {
                self.problem(
                    Problem::new(at, "Which type should this text become?").help("Give the type where you use it, as in `let d: Letter? = from_text(t)` or `letter = from_text(t) ?? letter`."),
                );
                return self.bad(at);
            }
            if !ty.is_unknown() && !self.out.types.can_be_kept(&ty) {
                let t = self.show(&ty);
                self.say(at, format!("{} can't be converted to text.", capital_a(&t)));
            }
            result = if e.key == "to_text" { Type::Text } else { Type::option(ty.clone()) };
            out.push(E { ty: Type::Int, at, k: K::Int(self.out.told.len() as i64) });
            self.out.told.push(ty);
        }
        if result == Type::Duration && matches!(&*e.key, "List.sum" | "List.sum of") {
            // Summing an empty `List<Duration>` produces a zero `Duration`.
            let sum = E { ty: Type::Duration, at, k: K::Lib(id as u16, out) };
            let none = E { ty: Type::Duration, at, k: K::Duration(0) };
            return E { ty: Type::Duration, at, k: K::Binary(BinOp::Add, Box::new(none), Box::new(sum)) };
        }
        E { ty: result, at, k: K::Lib(id as u16, out) }
    }

    /// Unifies a library signature pattern against an actual argument type to bind type variables.
    fn bind_types(&mut self, pattern: &Type, found: &Type, binds: &mut Binds) {
        match (pattern, found) {
            (Type::Var(c), t) => match binds.iter().position(|(b, _)| b == c) {
                None if !matches!(t, Type::Missing | Type::Unknown) => binds.push((*c, t.clone())),
                None => {}
                Some(i) => {
                    if let Some(both) = self.both(&binds[i].1, t) {
                        binds[i].1 = both;
                    }
                }
            },
            (Type::List(a), Type::List(b)) => self.bind_types(a, b, binds),
            (Type::Option(a), Type::Option(b)) => self.bind_types(a, b, binds),
            (Type::Option(a), b) => self.bind_types(a, b, binds),
            (Type::Map(a, b), Type::Map(c, d)) => {
                self.bind_types(a, c, binds);
                self.bind_types(b, d, binds);
            }
            (Type::Fn(_, r), Type::Fn(_, f)) => self.bind_types(r, f, binds),
            _ => {}
        }
    }

    fn lambda_result(&mut self, wanted: &Type, found: &Type, binds: &mut Binds, at: Span) {
        match (wanted, found) {
            (Type::Var('N'), t) if !t.adds_up() && !t.is_unknown() => {
                let t = self.show(t);
                self.say(at, format!("This must return a number, but returns {}.", a(&t)));
            }
            (Type::Var('K'), t) if !t.has_order() => {
                let t = self.show(t);
                self.say(at, format!("{} can't be sorted. Return a number, a text, a time or a date.", capital_a(&t)));
            }
            (Type::Var(_), Type::Nothing) => {
                self.problem(Problem::new(at, "This function returns nothing.").help("The last line of its body is its result. To do something for every item, use a `for` loop."));
            }
            (Type::List(_), t) if !matches!(t, Type::List(_) | Type::Unknown) => {
                let t = self.show(t);
                self.say(at, format!("This must return a list, but returns {}.", a(&t)));
            }
            _ => {}
        }
        self.bind_types(wanted, found, binds);
    }

    fn no_module_entry(&mut self, m: &Name, n: &Name) {
        let mut all: Vec<Arc<str>> = self.lib.modules[&m.text].keys().cloned().collect();
        all.sort();
        let mut p = Problem::new(n.at, format!("`{}` has nothing called `{}`.", &**m, &**n));
        let meant = match (&**m, &**n) {
            ("web", "fetch" | "request" | "load") => Some("get"),
            ("web", "post" | "put") => Some("send"),
            ("random", "range" | "integer" | "randint" | "between") => Some("int"),
            ("random", "float" | "random" | "uniform" | "value") => Some("num"),
            ("random", "choice" | "choose" | "element" | "one") => Some("pick"),
            ("random", "shuffle") => Some("shuffled"),
            ("random", "bool") => Some("chance"),
            ("theme", "background" | "bg" | "surface") => Some("pane"),
            ("theme", "foreground" | "fg" | "primary_text") => Some("text"),
            ("theme", "secondary" | "muted" | "text_secondary") => Some("text2"),
            ("theme", "border" | "separator") => Some("line"),
            ("theme", "primary") => Some("accent"),
            ("theme", "danger" | "error" | "red") => Some("bad"),
            ("theme", "success" | "green") => Some("good"),
            ("theme", "is_dark") => Some("dark"),
            (_, w) => closest(w, all.iter().map(|k| &**k)),
        };
        p = match meant {
            Some(m) => p.fix(format!("did you mean `{m}`"), n.at, m),
            None => p.help(format!("It has {}.", all.join(", "))),
        };
        self.problem(p);
    }

    // ---- fields ----

    pub(super) fn field(&mut self, base: &Expr, n: &Name, at: Span) -> E {
        if asks_already(base) {
            return self.maybe(base, n, None, at);
        }
        if let ExprKind::Name(b) = &base.kind
            && !self.is_value(b)
        {
            if let Some(entries) = self.lib.modules.get(&b.text) {
                let found = entries.get(&n.text).and_then(|f| f.iter().find(|i| self.lib.entries[**i].property)).copied();
                if let Some(id) = found {
                    let ty = self.lib.entries[id].result.clone();
                    return E { ty, at, k: K::Lib(id as u16, Vec::new()) };
                }
                if entries.contains_key(&n.text) {
                    self.problem(Problem::new(at, format!("`{}` has to be called.", self.src(at))).fix("call it", at.after(), "()"));
                } else {
                    self.no_module_entry(b, n);
                }
                return self.bad(at);
            }
            if let Some(e) = self.out.types.enumeration(b) {
                if &**n == "all" && self.out.types.enums[e as usize].cases.iter().all(|(c, _)| &**c != "all") {
                    self.enum_reference(e, b.at.to(n.at));
                    let count = self.out.types.enums[e as usize].cases.len();
                    let items = (0..count as u16).filter(|c| self.out.types.enums[e as usize].cases[*c as usize].1.is_empty());
                    let items = items.map(|c| E { ty: Type::Enum(e), at, k: K::Case(e, c, Vec::new()) }).collect();
                    return E { ty: Type::list(Type::Enum(e)), at, k: K::List(items) };
                }
                return self.case(e, n, &[], at);
            }
            if let Some(r) = self.out.types.record(b) {
                if self.out.types.records[r as usize].shared {
                    return self.data(r, n, &[], at);
                }
                self.no_static(b, n, &Type::Record(r));
                return self.bad(at);
            }
            if self.others.iter().any(|o| o.app == b.text) || self.needs_app(b) {
                self.problem(Problem::new(at, format!("`{}` has to be called.", self.src(at))).fix("call it", at.after(), "()"));
                return self.bad(at);
            }
        }
        let b = self.expr(base, Want::Any);
        self.field_of(b, n, at)
    }

    fn no_static(&mut self, b: &Name, n: &Name, ty: &Type) {
        let mut all: Vec<&str> = self.methods.iter().filter(|((t, _), id)| t == ty && self.sigs[**id as usize].fixed).map(|((_, n), _)| &**n).collect();
        all.sort();
        let help = if self.methods.contains_key(&(ty.clone(), n.text.clone())) {
            format!("Its `{}` is called on a value. To call it on the type, write `static` before `fn`.", &**n)
        } else if all.is_empty() {
            format!("Make one with `{}(field: value)`.", &**b)
        } else {
            format!("It has {}. Or make one with `{}(field: value)`.", all.join(", "), &**b)
        };
        self.problem(Problem::new(n.at, format!("The type `{}` has nothing called `{}`.", &**b, &**n)).help(help));
    }

    fn field_of(&mut self, b: E, n: &Name, at: Span) -> E {
        match &b.ty {
            Type::Unknown => return self.bad(at),
            Type::Record(r) => {
                let r = *r;
                if let Some(f) = self.out.types.records[r as usize].field(n) {
                    let ty = self.out.types.records[r as usize].fields[f as usize].ty.clone();
                    self.may_see(r, n);
                    return E { ty, at, k: K::Field(Box::new(b), f) };
                }
            }
            Type::Option(t) => {
                let (src, t) = (self.src(b.at), self.show(t));
                self.problem(
                    Problem::new(n.at, format!("This may be missing, so you can't use its fields directly. If present, it is {}.", a(&t)))
                        .fix("ask only if it's there", Span::new(b.at.end as usize, n.at.end as usize), format!("?.{}", &**n))
                        .help(format!("`{src}?.{0}` is none if it's missing. Or use `if let v = {src} {{ v.{0} }}`.", &**n)),
                );
                return self.bad(at);
            }
            _ => {}
        }
        if self.methods.contains_key(&(b.ty.clone(), n.text.clone())) {
            self.problem(Problem::new(at, format!("`{}` is a function.", &**n)).fix("call it", n.at.after(), "()"));
            return self.bad(at);
        }
        let on_it = |i: &usize| self.lib.entries[*i].on.as_ref().is_some_and(|t| receives(t, &b.ty));
        let found: Vec<usize> = self.lib.methods.get(&n.text).into_iter().flatten().copied().filter(on_it).collect();
        if let Some(id) = found.iter().copied().find(|i| self.lib.entries[*i].property) {
            let e = &self.lib.entries[id];
            let mut binds = Vec::new();
            self.bind_types(e.on.as_ref().expect("a type"), &b.ty, &mut binds);
            let ty = fill(&e.result, &binds);
            let ty = if has_var(&ty) { Type::Unknown } else { ty };
            return E { ty, at, k: K::Lib(id as u16, vec![b]) };
        }
        if !found.is_empty() {
            self.problem(Problem::new(at, format!("`{}` is a function.", &**n)).fix("call it", n.at.after(), "()"));
            return self.bad(at);
        }
        self.no_field(n, &b.ty.clone());
        self.bad(at)
    }

    /// Checks that the app declared read access to field `n` on shared kind `r`.
    pub(super) fn may_see(&mut self, r: u16, n: &Name) {
        let kind = &self.out.types.records[r as usize];
        if !kind.shared || crate::types::HIDDEN.contains(&&**n) {
            return;
        }
        let limited = self.out.needs.iter().find_map(|x| match (&x.access, &x.fields) {
            (Access::Read(k), Some(f)) if *k == kind.name => Some(f.clone()),
            _ => None,
        });
        if let Some(only) = limited
            && !only.contains(&n.text)
        {
            self.problem(Problem::new(n.at, format!("The app only asked for {} of {}.", only.join(" and "), crate::access::many(&kind.name))).help(format!(
                "To use `{}`, list it: `needs {}({}, {}) read …`.",
                &**n,
                kind.name,
                only.join(", "),
                &**n
            )));
        }
    }

    /// Optional-chained field access or method call (`a?.b`), yielding `none` if `a` is `none`.
    pub(super) fn maybe(&mut self, base: &Expr, n: &Name, args: Option<&[Arg]>, at: Span) -> E {
        let b = self.expr(base, Want::Any);
        let inner = match &b.ty {
            Type::Option(t) => (**t).clone(),
            Type::Unknown | Type::Missing => return self.bad(at),
            _ => {
                let src = self.src(Span::new(b.at.end as usize, n.at.start as usize)).to_string();
                self.problem(Problem::new(at, "This is never missing, so a plain dot is enough.").fix("use a dot", Span::new(b.at.end as usize, b.at.end as usize + src.len()), "."));
                b.ty.clone()
            }
        };
        if let Some(id) = args.and_then(|_| self.methods.get(&(inner.clone(), n.text.clone())).copied())
            && self.sigs[id as usize].sort == Sort::Action
        {
            if self.through {
                return self.call_method(id, base, None, n, args.unwrap_or_default(), at);
            }
            self.problem(
                Problem::new(at, format!("`{}` changes the value it is called on, which may be missing.", &**n))
                    .help("Write it on its own line, or unwrap it with `if let`, change it, and store it again."),
            );
            return self.bad(at);
        }
        self.made_if_there(b, inner.clone(), at, |me, it| match args {
            None => me.field_of(it, n, at),
            Some(args) => match me.methods.get(&(inner, n.text.clone())).copied() {
                Some(id) => me.call_function(id, n, args, at, Some(it)),
                None => me.call_on(it, None, n, args, at, Want::Any),
            },
        })
    }

    /// Unwraps an `Option` expression and runs `make` only when present, returning `none`
    /// otherwise.
    pub(super) fn made_if_there(&mut self, b: E, inner: Type, at: Span, make: impl FnOnce(&mut Self, E) -> E) -> E {
        self.cx().scopes.push(Vec::new());
        let slot = self.local_named("".into(), inner.clone(), false, None);
        let it = E { ty: inner, at: b.at, k: K::Local(slot) };
        let then = make(self, it);
        self.cx().scopes.pop();
        let ty = if then.ty == Type::Nothing { Type::Nothing } else { Type::option(then.ty.clone()) };
        let other = E { ty: ty.clone(), at, k: if ty == Type::Nothing { K::Nothing } else { K::None } };
        E { ty, at, k: K::IfLet { slot, value: Box::new(b), more: None, then: Box::new(then), other: Some(Box::new(other)) } }
    }

    // ---- other apps ----

    fn offered(&mut self, app: &Name, n: &Name, args: &[Arg], at: Span) -> E {
        let Some(other) = self.others.iter().find(|o| o.app == app.text) else {
            return self.bad(at);
        };
        let Some(o) = other.offers.iter().find(|o| o.name == n.text).cloned() else {
            let (app, n) = (app.clone(), n.clone());
            self.need_from_app(&app, &n);
            return self.bad(at);
        };
        let map = self.imported.get(&app.text).cloned().unwrap_or_default();
        let params: Params = o.params.iter().map(|(n, t)| (n.clone(), translate(t, &map), None)).collect();
        let result = translate(&o.result, &map);
        if o.acts && !matches!(self.sort(), Sort::Action | Sort::Task) {
            self.must_change(at, &format!("ask {} to do something", &**app));
        }
        let args = self.arguments(&params, args, at, n);
        self.need(Access::App(app.text.clone(), n.text.clone()), at, false);
        let key = (app.text.clone(), n.text.clone());
        let id = match self.out.from_others.iter().position(|(a, o)| *a == key.0 && o.name == key.1) {
            Some(i) => i,
            None => {
                let sig = super::Offer { params: params.iter().map(|(n, t, _)| (n.clone(), t.clone())).collect(), result: result.clone(), ..o.clone() };
                self.out.from_others.push((app.text.clone(), sig));
                self.out.from_others.len() - 1
            }
        };
        self.cx().uses.references.push((crate::index::Target::Import(id as u16), app.at.to(n.at)));
        // Cross-app offers return `Option` because the target app may be missing or denied.
        let ty = if o.acts { Type::Nothing } else { Type::option(result) };
        E { ty, at, k: K::Offer(id as u16, args) }
    }

    // ---- your data ----

    fn data(&mut self, r: u16, n: &Name, args: &[Arg], at: Span) -> E {
        let kind = self.out.types.records[r as usize].clone();
        use crate::bindings::ProviderMethod;
        let time = kind.field("start").is_some_and(|f| kind.fields[f as usize].ty == Type::Time);
        let Some(method) = ProviderMethod::lookup(n).filter(|m| m.available(time)) else {
            let all = self.lib.queries.iter().filter(|m| m.available(time)).map(|m| m.name).collect::<Vec<_>>();
            let mut p = Problem::new(n.at, format!("`{}` has nothing called `{}`.", kind.name, &**n));
            let meant = match &**n {
                "query" | "select" | "matching" => Some("where"),
                "list" | "items" | "fetch" | "every" => Some("all"),
                "by_id" | "with_id" => Some("get"),
                "in_range" | "during" => Some("between"),
                "series" | "original" | "master" => Some("whole"),
                w => closest(w, all.iter().copied()),
            };
            p = match meant {
                Some(m) if all.contains(&m) => p.fix(format!("did you mean `{m}`"), n.at, m),
                _ => p.help(format!("It has {}.", all.join(", "))),
            };
            self.problem(p);
            return self.bad(at);
        };
        let params = method.arguments(r);
        let names = params.iter().map(|(name, _, optional)| (Arc::from(*name), *optional)).collect::<Vec<_>>();
        let Some(bound) = self.bind(&names, args, at, n) else { return self.bad(at) };
        self.cx().uses.references.push((crate::index::Target::Record(r), Span::new(at.start as usize, at.start as usize + kind.name.len())));
        self.need(Access::Read(kind.name.clone()), at, false);
        let mut values: Vec<Option<E>> = Vec::new();
        for ((_, ty, _), given) in params.iter().zip(bound) {
            values.push(given.map(|e| {
                let e = self.expr(e, Want::Is(ty));
                self.coerce(e, ty)
            }));
        }
        let ty = method.result(r);
        let (what, test) = method.lower(values);
        if test.as_ref().is_some_and(|t| t.ty.is_unknown()) {
            return self.bad(at);
        }
        let filters = test.as_ref().map(|t| self.filters(t)).unwrap_or_default();
        E { ty, at, k: K::Data(Box::new(Data { kind: r, what, filters, test })) }
    }

    /// Extracts indexable filter predicates that the store can evaluate directly.
    fn filters(&self, test: &E) -> Vec<(u16, BinOp, E)> {
        let K::Lambda(id, outer) = &test.k else { return Vec::new() };
        let f = &self.out.funcs[*id as usize];
        let mut out = Vec::new();
        let mut todo = vec![&f.body];
        while let Some(e) = todo.pop() {
            match &e.k {
                K::Block(s, Some(e)) if s.is_empty() => todo.push(e),
                K::Binary(BinOp::And, a, b) => todo.extend([&**a, &**b]),
                K::Binary(op @ (BinOp::Eq | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge), a, b) => {
                    let field = |e: &E| match &e.k {
                        K::Field(b, f) if matches!(b.k, K::Local(0)) => Some(*f),
                        _ => None,
                    };
                    let outside = |e: &E| outside(e, &f.captured, outer);
                    if let (Some(f), Some(v)) = (field(a), outside(b)) {
                        out.push((f, *op, v));
                    } else if let (Some(f), Some(v)) = (field(b), outside(a)) {
                        let op = match op {
                            BinOp::Lt => BinOp::Gt,
                            BinOp::Le => BinOp::Ge,
                            BinOp::Gt => BinOp::Lt,
                            BinOp::Ge => BinOp::Le,
                            op => *op,
                        };
                        out.push((f, op, v));
                    }
                }
                // Bare boolean field (`done`) or its negation (`!done`).
                K::Field(b, f) if matches!(b.k, K::Local(0)) && e.ty == Type::Bool => {
                    out.push((*f, BinOp::Eq, E { ty: Type::Bool, at: e.at, k: K::Bool(true) }));
                }
                K::Not(n) => {
                    if let K::Field(b, f) = &n.k
                        && matches!(b.k, K::Local(0))
                    {
                        out.push((*f, BinOp::Eq, E { ty: Type::Bool, at: e.at, k: K::Bool(false) }));
                    }
                }
                _ => {}
            }
        }
        out
    }
}

/// Rewrites a filter RHS expression into outer-scope locals if it does not depend on the lambda
/// parameter.
fn outside(e: &E, captured: &[u16], outer: &[u16]) -> Option<E> {
    let go = |e: &E| outside(e, captured, outer);
    let two = |a: &E, b: &E| Some((Box::new(go(a)?), Box::new(go(b)?)));
    let k = match &e.k {
        K::Local(s) => K::Local(outer[captured.iter().position(|c| c == s)?]),
        K::Int(_) | K::Num(_) | K::Bool(_) | K::Text(_) | K::Duration(_) | K::None | K::Global(_) => e.k.clone(),
        K::Case(_, _, args) if args.is_empty() => e.k.clone(),
        K::Field(b, f) => K::Field(Box::new(go(b)?), *f),
        K::ToNum(a) => K::ToNum(Box::new(go(a)?)),
        K::Binary(op, a, b) => {
            let (a, b) = two(a, b)?;
            K::Binary(*op, a, b)
        }
        K::Lib(id, args) if crate::library::library().entries[*id as usize].sort == Sort::Fn => K::Lib(*id, args.iter().map(go).collect::<Option<_>>()?),
        _ => return None,
    };
    Some(E { ty: e.ty.clone(), at: e.at, k })
}

/// Returns true if `e` contains an optional chain (`?.`) that makes its result optional.
pub(super) fn asks_already(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Maybe(..) => true,
        ExprKind::Field(b, _) | ExprKind::Index(b, _) => asks_already(b),
        ExprKind::Call(f, _, None) => asks_already(f),
        _ => false,
    }
}
