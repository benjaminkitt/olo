//! Check typed entries, control flow and pool references before a program
//! reaches the VM. Bytecode stays in memory and never comes from a package.

use crate::ast::Sort;
use crate::emit::{Code, Op, PathRoot, PathStep};
use crate::library::library;
use crate::{Problem, Program, Span};

impl Program {
    pub fn validate(&self) -> Result<(), Problem> {
        let error = |what: &str| Problem::new(Span::default(), format!("Invalid otalk {what}. Recompile this revision."));
        if self.ends > self.source.len() || !self.source.is_char_boundary(self.ends) {
            return Err(error("source boundary"));
        }
        let entry = |f: u32| self.funcs.get(f as usize);
        let valid = |f: u32| entry(f).is_some();
        if self.view.is_none_or(|i| entry(i).is_none_or(|code| code.sort != Some(Sort::View) || code.params != 0))
            || !self.busy.into_iter().chain(self.menus).all(valid)
            || self.ons.iter().any(|o| !valid(o.body) || !o.when.into_iter().chain(o.every).all(valid))
            || self.checks.iter().any(|c| entry(c.body).is_none_or(|f| f.sort != Some(Sort::Check)))
            || self.offers.iter().any(|o| entry(o.func).is_none_or(|f| f.inputs.iter().ne(o.params.iter().map(|(_, t)| t))))
        {
            return Err(error("entry point"));
        }
        if self.globals.len() != self.order.len() || self.globals.iter().any(|g| !g.init.into_iter().all(valid)) {
            return Err(error("global initializer"));
        }
        let mut seen = vec![false; self.globals.len()];
        for &g in &self.order {
            let Some(slot) = seen.get_mut(g as usize) else {
                return Err(error("global slot"));
            };
            if std::mem::replace(slot, true) {
                return Err(error("initialization order"));
            }
        }
        for s in &self.settings {
            if s.global as usize >= seen.len() || !s.effect.into_iter().chain(s.reads).all(valid) || matches!(s.choices,crate::check::Choices::List(i) if !valid(i)) {
                return Err(error("setting"));
            }
        }
        for k in &self.keeps {
            if k.global as usize >= seen.len() || !k.limit.into_iter().all(valid) || k.convert.as_ref().is_some_and(|(_, i)| !valid(*i)) {
                return Err(error("stored value"));
            }
        }
        for (app, offer) in &self.from_others {
            if !self.imports.get(&**app).is_some_and(|map| map.contains_key(&*offer.name)) {
                return Err(error("imported offer"));
            }
        }
        let lib = library();
        for element in &self.tables.elements {
            if lib.elements.get(element.element as usize).is_none_or(|e| element.args.iter().any(|i| *i as usize >= e.args.len())) {
                return Err(error("element arguments"));
            }
        }
        let kind = |i: u16| self.types.records.get(i as usize).filter(|r| r.shared);
        for q in &self.tables.queries {
            if kind(q.kind).is_none_or(|r| q.filters.iter().any(|(i, _)| *i as usize >= r.fields.len())) {
                return Err(error("query"));
            }
        }
        for change in &self.tables.changes {
            if kind(change.kind).is_none_or(|r| change.fields.iter().any(|(i, _)| *i as usize >= r.declared())) {
                return Err(error("record edit"));
            }
        }
        for code in &self.funcs {
            self.validate_function(code)?;
        }
        Ok(())
    }

    fn validate_function(&self, f: &Code) -> Result<(), Problem> {
        let local = |i: u16| i < f.locals;
        let global = |i: u16| self.globals.get(i as usize).is_some();
        let path = |p: u32| {
            self.tables.paths.get(p as usize).is_some_and(|p| {
                let root = match p.root {
                    PathRoot::Local(i) => local(i),
                    PathRoot::Global(i) => global(i),
                };
                root && p.steps.iter().all(|step| match *step {
                    PathStep::Index(i) | PathStep::Key(i) => local(i),
                    PathStep::Field(_) => true,
                })
            })
        };
        let fail = |at: Span, what: &str| Problem::new(at, format!("Invalid {what} in `{}`. Recompile this revision.", f.name));
        if f.inputs.len() != f.params as usize
            || f.params > f.locals
            || f.result.is_none()
            || f.sort.is_none()
            || f.gives_back.is_some_and(|slot| !local(slot))
            || !f.captured.iter().copied().all(local)
            || f.ops.len() != f.spans.len()
            || f.ops.last() != Some(&Op::Return)
        {
            return Err(fail(f.at, "function signature or source map"));
        }
        let target = |i: u32| (i as usize) < f.ops.len();
        let lib = library();
        for (&op, &at) in f.ops.iter().zip(&f.spans) {
            if self.source.get(at.start as usize..at.end as usize).is_none() {
                return Err(fail(f.at, "instruction location"));
            }
            let valid = match op {
                Op::Load(i) | Op::Store(i) | Op::CaseField(i, _) => local(i),
                Op::Global(i) | Op::Begin(i) | Op::Given(i) => global(i),
                Op::Const(i) => self.tables.consts.get(i as usize).is_some(),
                Op::Get(i) | Op::Set(i) | Op::Update(i, _) | Op::Take(i) | Op::Count(i) => path(i),
                Op::Jump(i) | Op::JumpFalse(i) | Op::AndFalse(i) | Op::OrTrue(i) | Op::JumpNone(i) | Op::JumpSome(i) | Op::NotCase(_, i) => target(i),
                Op::NextInt(s, i) | Op::NextItem(s, i) | Op::NextEntry(s, i) => s.checked_add(1).is_some_and(local) && target(i),
                Op::Call(i) | Op::Closure(i) => self.funcs.get(i as usize).is_some(),
                Op::Start(i) => self.funcs.get(i as usize).is_some_and(|callee| callee.sort == Some(Sort::Task)),
                Op::Lib(id, n) | Op::LibOn(id, n, _) => lib.entries.get(id as usize).is_some_and(|entry| {
                    let receiver = entry.on.is_some() && !entry.changes;
                    let extra = matches!(&*entry.key, "to_text" | "from_text");
                    let args = entry.params.len() + usize::from(receiver) + usize::from(extra);
                    self.tables.used.contains(&id)
                        && args == n as usize
                        && match op {
                            Op::LibOn(_, _, i) => entry.changes && path(i),
                            _ => !entry.changes,
                        }
                }),
                Op::Offer(i, n) => self.from_others.get(i as usize).is_some_and(|(_, o)| o.params.len() == n as usize),
                Op::Record(r) => self.types.records.get(r as usize).is_some(),
                Op::Case(e, c) => self.types.enums.get(e as usize).and_then(|e| e.cases.get(c as usize)).is_some(),
                Op::Element(i) => self.tables.elements.get(i as usize).is_some(),
                Op::Query(i) => self.tables.queries.get(i as usize).is_some(),
                Op::Change(i) => self.tables.changes.get(i as usize).is_some(),
                Op::Add(k, _) | Op::Delete(k, _, _) | Op::Give(k) => self.types.records.get(k as usize).is_some_and(|r| r.shared),
                _ => true,
            };
            if !valid {
                return Err(fail(at, "instruction operand"));
            }
        }
        Ok(())
    }
}

impl crate::Interface {
    /// Cross-process interfaces carry type references, never executable
    /// defaults. Check each index before remapping it into the caller.
    pub fn validate(&self) -> Result<(), Problem> {
        use crate::types::{Type, Types};
        use std::collections::BTreeSet;

        fn fits(t: &Type, types: &Types) -> bool {
            match t {
                Type::Record(i) => types.records.get(*i as usize).is_some(),
                Type::Id(i) => types.records.get(*i as usize).is_some_and(|r| r.shared),
                Type::Enum(i) => types.enums.get(*i as usize).is_some(),
                Type::List(t) | Type::Option(t) => fits(t, types),
                Type::Map(k, v) => fits(k, types) && fits(v, types),
                Type::Fn(p, r) => p.iter().all(|t| fits(t, types)) && fits(r, types),
                Type::Unknown | Type::Var(_) => false,
                _ => true,
            }
        }
        let limited = |n: usize| u16::try_from(n).is_ok();
        let invalid = || Problem::new(Span::default(), format!("The interface for `{}` contains an invalid type or operation. Rebuild its package.", self.app));
        if self.app.is_empty() || !limited(self.types.records.len()) || !limited(self.types.enums.len()) || !limited(self.offers.len()) {
            return Err(invalid());
        }
        let allowed = |t: &Type| fits(t, &self.types);
        let builtin = &library().types;
        for (id, record) in self.types.records.iter().enumerate() {
            if !limited(record.fields.len()) || record.fields.iter().any(|field| !allowed(&field.ty)) {
                return Err(invalid());
            }
            if record.shared {
                let [.., key, waiting] = record.fields.as_slice() else {
                    return Err(invalid());
                };
                if &*key.name != "id" || key.ty != Type::Id(id as u16) || &*waiting.name != "waiting" || waiting.ty != Type::Bool {
                    return Err(invalid());
                }
            }
            if record.own && id < builtin.records.len() {
                let host = &builtin.records[id];
                if host.shared != record.shared || !host.fields.iter().filter(|f| !f.extra).all(|field| record.fields.iter().any(|f| f.name == field.name && f.ty == field.ty)) {
                    return Err(invalid());
                }
            }
        }
        for (id, e) in self.types.enums.iter().enumerate() {
            if !limited(e.cases.len())
                || (e.own && builtin.enums.get(id).is_none_or(|b| b.cases != e.cases))
                || e.cases.iter().any(|(_, fields)| !limited(fields.len()) || fields.iter().any(|field| !allowed(&field.ty)))
            {
                return Err(invalid());
            }
        }
        let mut seen = BTreeSet::new();
        for offer in &self.offers {
            if offer.params.len() > u8::MAX as usize
                || !seen.insert(&offer.name)
                || !allowed(&offer.result)
                || offer.acts != (offer.result == Type::Nothing)
                || offer.params.iter().any(|(_, t)| !allowed(t))
            {
                return Err(invalid());
            }
        }
        Ok(())
    }
}
