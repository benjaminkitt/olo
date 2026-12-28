//! A layer can operate on its own state and on explicit inputs. The host
//! supplies the owner of each effective source span after it composes layers.

use crate::{Problem, Program, Span, check::GlobalKind, index::Target};
use std::collections::BTreeMap;
use std::collections::BTreeSet;

impl Program {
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
