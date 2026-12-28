//! A plan describes an edit before a caller chooses to save or check it.
//! All changes stay in memory until the registry accepts a candidate.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{Draft, Effective, Layer};
use otalk_lang::Program;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "edit", rename_all = "snake_case", deny_unknown_fields)]
pub enum LayerAction {
    Toggle { layer: String, enabled: bool },
    Remove { layer: String },
    Reorder { layers: Vec<String> },
    Rename { layer: String, name: String },
    Duplicate { layer: String, id: String, name: String },
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct LayerConflict {
    pub layer: String,
    pub target: String,
    pub reason: String,
}

impl std::fmt::Display for LayerConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for LayerConflict {}

impl LayerConflict {
    pub(crate) fn new(layer: &str, target: &str, reason: String) -> Self {
        Self { layer: layer.into(), target: target.into(), reason }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct LayerPlan {
    /// The complete list includes disabled layers. Before and after show
    /// only the layers that actually run, in dependency order.
    pub old_order: Vec<String>,
    pub new_order: Vec<String>,
    pub before: Vec<String>,
    pub after: Vec<String>,
    pub disabled: BTreeSet<String>,
    pub dependents: Vec<String>,
    pub added_access: Vec<String>,
    pub removed_access: Vec<String>,
    pub conflicts: Vec<LayerConflict>,
    /// A clean plan can be submitted to the host's normal check pipeline.
    #[serde(skip)]
    pub candidate: Option<Draft>,
}

fn order(draft: &Draft) -> Vec<String> {
    draft.layers.iter().map(|l| l.info.id.clone()).collect()
}

fn access(draft: &Draft) -> BTreeSet<String> {
    draft.layers.iter().filter(|l| !draft.disabled.contains(&l.info.id)).flat_map(|l| l.info.access.iter().map(|op| format!("{}: {op}", l.info.id))).collect()
}

impl Effective {
    /// A call inserted into a publisher's view belongs to its layer. Follow
    /// only the targets of those calls, including omitted arguments. Other
    /// expressions in the same view keep their original owner.
    pub fn layer_uses<'a>(&'a self, program: &'a Program) -> BTreeSet<(&'a str, &'a otalk_lang::access::Access)> {
        use otalk_lang::{check::GlobalKind, index::Target};
        let mut used = BTreeSet::new();
        if self.layer_access.is_empty() || program.needs.is_empty() {
            return used;
        }
        let mut roots: BTreeMap<&str, Vec<Target>> = BTreeMap::new();
        for (id, uses) in program.uses.iter().enumerate() {
            if let Some(layer) = self.layer_at(program.funcs[id].at.start as usize) {
                roots.entry(layer).or_default().push(Target::Function(id as u32));
            }
            for site in &uses.access {
                if let Some(layer) = self.layer_at(site.at.start as usize) {
                    used.insert((layer, &site.access));
                }
            }
            for &(target, at) in uses.references.iter().chain(&uses.implicit) {
                if let Some(layer) = self.layer_at(at.start as usize) {
                    roots.entry(layer).or_default().push(target);
                }
            }
        }
        for (layer, mut pending) in roots {
            let mut seen = BTreeSet::new();
            while let Some(target) = pending.pop() {
                if !seen.insert(target) {
                    continue;
                }
                match target {
                    Target::Function(f) => {
                        let uses = &program.uses[f as usize];
                        used.extend(uses.access.iter().map(|site| (layer, &site.access)));
                        pending.extend(uses.calls.iter().copied().map(Target::Function));
                        pending.extend(uses.reads.iter().copied().map(Target::Global));
                    }
                    Target::Global(g) => {
                        let global = &program.globals[g as usize];
                        if global.kind == GlobalKind::Let {
                            pending.extend(global.init.map(Target::Function));
                        }
                    }
                    _ => {}
                }
            }
        }
        used
    }
}

impl Draft {
    fn find_layer(&self, id: &str) -> Result<&Layer> {
        self.layers.iter().find(|l| l.info.id == id).with_context(|| format!("No layer has the ID {id}."))
    }

    pub fn rename_layer(&mut self, id: &str, name: &str) -> Result<()> {
        self.put(self.find_layer(id)?.rename(name)?)
    }

    /// A copy is independent. Its ID must never have held another copy's
    /// private values, even when the older layer has since been removed.
    pub fn duplicate_layer(&mut self, layer: &str, id: &str, name: &str) -> Result<()> {
        ensure!(!self.layers.iter().any(|l| l.info.id == id) && !self.layer_origins.contains_key(id), "The layer ID {id} is already in use or was used before. Choose a new ID.");
        let copy = self.find_layer(layer)?.duplicate(id, name)?;
        self.put(copy)?;
        self.disabled.insert(id.into());
        Ok(())
    }

    pub fn apply_layer(&mut self, action: &LayerAction) -> Result<()> {
        match action {
            LayerAction::Rename { layer, name } => self.rename_layer(layer, name),
            LayerAction::Duplicate { layer, id, name } => self.duplicate_layer(layer, id, name),
            LayerAction::Toggle { layer, enabled } => self.toggle(layer, *enabled),
            LayerAction::Remove { layer } => self.remove(layer),
            LayerAction::Reorder { layers } => self.reorder(layers),
        }
    }

    pub fn plan(&self, action: &LayerAction) -> Result<LayerPlan> {
        let mut draft = self.clone();
        if let Err(error) = draft.apply_layer(action) {
            let (layer, target) = match action {
                LayerAction::Reorder { .. } => ("", "order"),
                LayerAction::Duplicate { layer, id, .. } => (layer.as_str(), id.as_str()),
                LayerAction::Rename { layer, .. } | LayerAction::Toggle { layer, .. } | LayerAction::Remove { layer } => (layer.as_str(), layer.as_str()),
            };
            let mut plan = self.layer_summary(self);
            plan.dependents = self.dependents(layer).into_iter().collect();
            plan.conflicts.push(LayerConflict { layer: layer.into(), target: target.into(), reason: error.to_string() });
            return Ok(plan);
        }
        let mut plan = self.layer_summary(&draft);
        if plan.conflicts.is_empty() {
            plan.candidate = Some(draft);
        }
        Ok(plan)
    }

    pub fn layer_summary(&self, next: &Draft) -> LayerPlan {
        let before = self.effective().map(|e| e.order).unwrap_or_else(|_| order(self).into_iter().filter(|id| !self.disabled.contains(id)).collect());
        let (after, conflicts) = match next.effective() {
            Ok(e) => (e.order, vec![]),
            Err(e) => (vec![], next.layer_conflicts(e)),
        };
        self.summary(next, before, after, conflicts)
    }

    /// Reuse the two compositions already checked by the authoring client.
    pub fn resolved_layer_summary(&self, next: &Draft, before: &Effective, after: &Effective) -> LayerPlan {
        self.summary(next, before.order.clone(), after.order.clone(), vec![])
    }

    fn summary(&self, next: &Draft, before: Vec<String>, after: Vec<String>, conflicts: Vec<LayerConflict>) -> LayerPlan {
        let dependents = before.iter().filter(|id| next.disabled.contains(*id) || !next.layers.iter().any(|l| &l.info.id == *id)).flat_map(|id| self.dependents(id)).collect::<BTreeSet<_>>();
        let old = access(self);
        let new = access(next);
        LayerPlan {
            old_order: order(self),
            new_order: order(next),
            before,
            after,
            disabled: next.disabled.clone(),
            dependents: dependents.into_iter().collect(),
            added_access: new.difference(&old).cloned().collect(),
            removed_access: old.difference(&new).cloned().collect(),
            conflicts,
            candidate: None,
        }
    }

    pub(crate) fn layer_conflicts(&self, error: anyhow::Error) -> Vec<LayerConflict> {
        let mut out = Vec::new();
        let active = self.layers.iter().filter(|l| !self.disabled.contains(&l.info.id)).collect::<Vec<_>>();
        let mut targets = BTreeMap::new();
        for layer in &active {
            let m = &layer.info;
            let mut conflict = |target: &str, reason: String| out.push(LayerConflict { layer: m.id.clone(), target: target.into(), reason });
            if !(m.base[0]..=m.base[1]).contains(&self.base.manifest.version) {
                conflict(&m.app, format!("{} needs {} version {} through {}.", m.id, m.app, m.base[0], m.base[1]));
            }
            for required in &m.requires {
                if !active.iter().any(|l| l.info.id == *required) {
                    conflict(required, format!("Enable {required} before {}.", m.id));
                }
            }
            for edit in &layer.edits {
                let kind = match edit.kind.as_str() {
                    "add" => "add",
                    "setting" | "replace" => "replace",
                    _ => continue,
                };
                if let Some(prior) = targets.insert((kind, &edit.target), &m.id) {
                    conflict(&edit.target, format!("{prior} and {} both {kind} {}.", m.id, edit.target));
                }
            }
        }
        if out.is_empty() {
            let issue = error.downcast_ref::<LayerConflict>().cloned().unwrap_or_else(|| LayerConflict::new("", "", error.to_string()));
            out.push(issue);
        }
        out
    }
}
