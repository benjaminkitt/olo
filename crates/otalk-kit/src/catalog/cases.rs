//! A finite set of captions can depend on a selection. Check every
//! possible result against source before looking at the current value.

use super::*;

#[derive(Default)]
struct Captions {
    literals: Vec<String>,
    returns: usize,
}

impl Captions {
    fn value(&mut self, expr: &Expr) -> Option<()> {
        match &expr.kind {
            ExprKind::If(i) => {
                self.block(&i.then, true)?;
                self.block(i.other.as_ref()?, true)?;
            }
            ExprKind::Match(_, arms) => {
                for arm in arms {
                    self.block(&arm.body, true)?;
                }
            }
            _ if self.literals.len() < 64 => self.literals.push(literal(expr)?.into()),
            _ => return None,
        }
        Some(())
    }

    fn block(&mut self, block: &Block, result: bool) -> Option<()> {
        for (index, stmt) in block.body.iter().enumerate() {
            match &stmt.kind {
                StmtKind::Return(Some(value)) => {
                    self.returns += 1;
                    self.value(value)?;
                }
                StmtKind::Expr(expr) if result && index + 1 == block.body.len() => self.value(expr)?,
                StmtKind::Expr(expr) => {
                    let ExprKind::If(i) = &expr.kind else { return None };
                    self.block(&i.then, false)?;
                    if let Some(other) = &i.other {
                        self.block(other, false)?;
                    }
                }
                _ => return None,
            }
        }
        Some(())
    }
}

pub(super) fn bind(expr: &Expr, key: &str, offset: u32, program: &Program, english: &Words, language: &Words, layers: &[Span]) -> Option<Binding> {
    let (_, property) = key.rsplit_once('.')?;
    if !english.contains_key(&format!("{key}.case.0")) {
        return None;
    }
    let span = |e: &Expr| Span { start: offset + e.at.start, end: offset + e.at.end };
    let ops = || program.funcs.iter().flat_map(|f| f.spans.iter().zip(&f.ops));
    // A return from a list mapper can bypass its last expression. Implicit
    // function returns have an empty span at the end of the body.
    let area = span(expr);
    if ops().any(|(s, op)| *op == Op::Return && s.start < s.end && area.start <= s.start && s.end <= area.end) {
        return None;
    }
    let expr = if property == "options" {
        // The function is a list mapping, and its only result is the
        // caption. An ordinary list of records may contain any user text.
        let ExprKind::Call(_, args, _) = &expr.kind else { return None };
        let [arg] = args.as_slice() else { return None };
        let ExprKind::Lambda(_, body) = &arg.value.kind else { return None };
        let [stmt] = body.body.as_slice() else { return None };
        let StmtKind::Expr(result) = &stmt.kind else { return None };
        if !ops().any(|(s, op)| *s == span(expr) && matches!(op, Op::Lib(i, _) if library().entries[*i as usize].key == "List.map")) {
            return None;
        }
        result
    } else {
        expr
    };
    let mut choices = Captions::default();
    if matches!(&expr.kind, ExprKind::Call(..)) {
        let function = ops().find_map(|(s, op)| match op {
            Op::Call(i) if *s == span(expr) => program.funcs.get(*i as usize),
            _ => None,
        })?;
        let at = function.at;
        if at.end.saturating_sub(at.start) > 16_384 || layers.iter().any(|l| l.start < at.end && at.start < l.end) {
            return None;
        }
        let (file, problems) = otalk_lang::parse::parse(program.source.get(at.start as usize..at.end as usize)?);
        let [helper] = file.fns.as_slice() else { return None };
        if !problems.is_empty() || helper.sort != otalk_lang::ast::Sort::Fn {
            return None;
        }
        choices.block(&helper.body, true)?;
        // An early return hidden in a condition would bypass the caption
        // list. The compiler also emits one return for the final expression.
        if function.ops.iter().filter(|&&op| op == Op::Return).count() != choices.returns + 1 {
            return None;
        }
    } else {
        choices.value(expr)?;
    }
    let mut names = HashMap::new();
    for (i, source) in choices.literals.into_iter().enumerate() {
        let slot = format!("{key}.case.{i}");
        if english.get(&slot) != Some(&source) {
            continue;
        }
        let Some(target) = language.get(&slot).and_then(|s| caption(s)) else { continue };
        if names.insert(source, target.to_owned()).is_some_and(|previous| previous != target) {
            return None;
        }
    }
    Some(Binding::Cases { property: property.to_owned(), names })
}
