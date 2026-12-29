//! A layer can operate on its own state and on explicit inputs. The host
//! supplies the owner of each effective source span after it composes layers.

use crate::{Problem, Program, Span, check::GlobalKind, emit::Op, index::Target};
use std::collections::BTreeMap;
use std::collections::BTreeSet;

impl Program {
    /// A call between sources can pass plain data. A callback can carry
    /// private values even when the callee never reads a global itself.
    /// The VM applies the same rule when it resolves a function value.
    pub fn can_call_across_layers(&self, target: u32) -> bool {
        self.funcs.get(target as usize).is_some_and(|f| f.captured.is_empty() && f.inputs.iter().all(|t| self.types.can_be_kept(t)))
    }

    /// Reject reads and writes across private storage boundaries, including
    /// calls through a helper, task, closure or computed constant. Check an
    /// insertion at its actual position, even inside a publisher's function.
    /// The runtime still checks arguments and callbacks chosen at runtime.
    pub fn audit_layers(&self, owner: impl Fn(Span) -> Option<String>) -> Result<(), Problem> {
        let mut roots: BTreeMap<String, Vec<(Target, Span)>> = BTreeMap::new();
        for (f, uses) in self.uses.iter().enumerate() {
            for &(at, declared) in &uses.locals {
                if let Some(layer) = owner(at)
                    && owner(declared).as_ref() != Some(&layer)
                {
                    return Err(Problem::new(at, "The layer uses a local variable from another source.").help("Pass the value to the extension as a parameter."));
                }
            }
            for &(target, at) in uses.references.iter().chain(&uses.implicit) {
                if let Some(layer) = owner(at) {
                    roots.entry(layer).or_default().push((target, at));
                }
            }
            let at = self.funcs[f].at;
            if let Some(layer) = owner(at) {
                roots.entry(layer).or_default().push((Target::Function(f as u32), at));
            }
        }
        if roots.is_empty() {
            return Ok(());
        }
        // Use emitted spans because an insertion can belong to a
        // different source than its enclosing function. A closure takes
        // locals from the enclosing frame, so its caller is that frame.
        let origins: Vec<_> = self.funcs.iter().map(|f| owner(f.at)).collect();
        for (index, code) in self.funcs.iter().enumerate() {
            for (&op, &at) in code.ops.iter().zip(&code.spans) {
                let target = match op {
                    Op::Call(f) | Op::Start(f) if owner(at) != origins[f as usize] => f,
                    Op::Closure(f) if origins[index] != origins[f as usize] => f,
                    _ => continue,
                };
                if !self.can_call_across_layers(target) {
                    let callee = &self.funcs[target as usize];
                    if !callee.captured.is_empty() {
                        return Err(
                            Problem::new(at, "This callback captures local values across a layer boundary.").help("Put the callback and its local values in a helper defined by the same layer.")
                        );
                    }
                    return Err(Problem::new(at, format!("The call to `{}` passes a callback or view across a layer boundary.", callee.name))
                        .help("Pass data such as a record or list. Define the callback in the same source as the control that uses it."));
                }
            }
        }
        for (layer, mut todo) in roots {
            let mut seen = BTreeSet::new();
            todo.reverse();
            while let Some((target, at)) = todo.pop() {
                if !seen.insert(target) {
                    continue;
                }
                match target {
                    Target::Global(i) => {
                        let g = &self.globals[i as usize];
                        match g.kind {
                            GlobalKind::Keep | GlobalKind::State if owner(g.at).as_ref() != Some(&layer) => {
                                return Err(
                                    Problem::new(at, "The layer reaches private state owned by another source.").help("Pass the permitted values to the extension or declare storage in this layer.")
                                );
                            }
                            GlobalKind::Let => todo.extend(g.init.map(|f| (Target::Function(f), at))),
                            _ => {}
                        }
                    }
                    Target::Function(f) => {
                        let uses = &self.uses[f as usize];
                        todo.extend(uses.calls.iter().map(|&id| (Target::Function(id), at)));
                        todo.extend(uses.reads.iter().chain(&uses.writes).map(|&id| (Target::Global(id), at)));
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }
}
