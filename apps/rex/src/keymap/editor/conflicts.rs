//! A second Save approves a particular set of owners. Recompute it
//! after a reload so the same keystroke cannot displace a new owner.

use super::*;
use crate::keymap::KeyChord;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Owner {
    action: String,
    keys: Vec<String>,
    args: Option<Value>,
    source: Option<String>,
    exact: bool,
    recorded: bool,
}

#[derive(PartialEq)]
pub(super) struct Approval {
    pub row: Row,
    pub input: String,
    pub args: String,
    pub owners: Vec<Owner>,
    pub adding: bool,
}

fn same(keys: &[String], expected: &[KeyChord]) -> bool {
    parse_keys(keys).is_some_and(|(parsed, _)| parsed == expected)
}

pub(super) fn same_path(old: &str, new: &str) -> bool {
    let (old_mode, old) = split(old.trim());
    let (new_mode, new) = split(new.trim());
    old_mode == new_mode && parse_keys(&[old.to_owned()]).is_some_and(|(keys, _)| same(&[new.to_owned()], &keys))
}

// An imported profile can already have a layer with this name.
// overrides() gives the editor's private layer the next numeric suffix.
fn local(name: &str, source: &str) -> bool {
    source == name || source.strip_prefix(name).and_then(|tail| tail.strip_prefix('-')).and_then(|suffix| suffix.parse::<usize>().ok()).is_some_and(|suffix| suffix >= 2)
}

pub(super) fn recorded(layer: &KeymapLayer, row: &Row) -> bool {
    if !local(&layer.name, &row.source) {
        return false;
    }
    let (mode, keys) = split(&row.sequence);
    let Some((keys, _)) = parse_keys(&[keys.to_owned()]) else { return false };
    layer.bindings.iter().any(|other| other.action == row.action && other.args == row.args && other.mode.as_deref() == mode && same(&other.keys, &keys))
}

pub(super) fn remove(layer: &mut KeymapLayer, action: &str, keys: &[String], mode: Option<&str>) {
    if !layer.removals.iter().any(|r| r.action.as_deref() == Some(action) && r.keys == keys && r.mode.as_deref() == mode) {
        layer.removals.push(KeymapRemoval { keys: keys.to_vec(), mode: mode.map(str::to_owned), action: Some(action.to_owned()) });
    }
}

pub(super) fn move_key(engine: &KeymapEngine, layer: &mut KeymapLayer, old: &Row, mode: Option<&str>, keys: &[KeyChord]) -> Vec<Owner> {
    let mut owners = Vec::new();
    if let Some(data) = engine.modes.get(mode.unwrap_or_default()) {
        for other in &data.bindings {
            if other.block_type.is_some() || other.action == old.action && other.args == old.args && sequence(mode, &other.wire) == old.sequence {
                continue;
            }
            if other.keys.starts_with(keys) || keys.starts_with(&other.keys) {
                let recorded = other.source.as_deref().is_none_or(|source| local(&layer.name, source))
                    && layer.bindings.iter().any(|b| b.action == other.action && b.args == other.args && b.mode.as_deref() == mode && same(&b.keys, &other.keys));
                owners.push(Owner { action: other.action.clone(), keys: other.wire.clone(), args: other.args.clone(), source: other.source.clone(), exact: other.keys == keys, recorded });
            }
        }
    }
    // The user layer can contain entries the current server has not
    // published yet, for example immediately after an offline save.
    for other in &layer.bindings {
        if other.mode.as_deref() != mode {
            continue;
        }
        let Some((other_keys, _)) = parse_keys(&other.keys) else { continue };
        if !other_keys.starts_with(keys) && !keys.starts_with(&other_keys) {
            continue;
        }
        if !owners.iter().any(|o| o.recorded && o.action == other.action && o.args == other.args && same(&o.keys, &other_keys)) {
            owners.push(Owner { action: other.action.clone(), keys: other.keys.clone(), args: other.args.clone(), source: Some(layer.name.clone()), exact: other_keys == keys, recorded: true });
        }
    }
    // A shorter path competes for priority, but its continuations still
    // belong to their commands. Never erase the rest of a prefix group.
    layer.bindings.retain(|b| b.mode.as_deref() != mode || !same(&b.keys, keys));
    for owner in owners.iter().filter(|o| o.exact && !o.recorded) {
        remove(layer, &owner.action, &owner.keys, mode);
    }
    owners
}

pub(super) fn warning(owners: &[Owner]) -> Option<String> {
    let mut names = Vec::new();
    for owner in owners {
        if !names.contains(&owner.action.as_str()) {
            names.push(owner.action.as_str());
        }
    }
    (!names.is_empty()).then(|| names.join(", "))
}

pub(super) fn message(owners: &[Owner], other: &str) -> String {
    let exact = owners.iter().any(|o| o.exact);
    let prefix = owners.iter().any(|o| !o.exact);
    match (exact, prefix) {
        (true, true) => format!("Save again to replace exact matches and take priority over longer or shorter shortcuts for {other}."),
        (true, false) => format!("Save again to take this shortcut from {other}."),
        _ => format!("Save again to give this sequence priority over {other}."),
    }
}
