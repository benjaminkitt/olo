//! Compare local edits with the exact base that was accepted. Matching a
//! published marker survives a module rename or a new function name.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, ensure};
use otalk_spec::Spec;

use crate::{Choice, Conflict, Draft, Layer, Package, archive, layer};

#[derive(Clone, Debug)]
pub enum Proposal {
    Ready(Box<Draft>),
    Conflicts(Vec<Conflict>),
}

fn text(bytes: Option<&Vec<u8>>) -> Option<String> {
    bytes.map(|b| str::from_utf8(b).map(str::to_owned).unwrap_or_else(|_| format!("Binary file, SHA-256 {}", archive::digest(b))))
}

fn merge_text(name: &str, before: &[u8], local: &[u8], incoming: &[u8]) -> Result<Option<Vec<u8>>> {
    if name == "spec.md" {
        let local = str::from_utf8(local)?;
        let before = str::from_utf8(before)?;
        let incoming = str::from_utf8(incoming)?;
        let parsed = Spec::read_with_ranges(local);
        let result = otalk_spec::merge(&Spec::read(before), parsed.spec(), &Spec::read(incoming));
        if result.conflicts.is_empty() {
            // Keep local spacing, line endings and untouched rules when a
            // release changes the wording of another rule. Source ranges
            // can be out of order after the reader groups related rules.
            let mut changes = Vec::new();
            for (line, range) in parsed.rules() {
                if let Some(next) = result.merged.line(&line.id)
                    && next != line
                {
                    let bullet = &local[range.bullet.clone()];
                    let prefix = &bullet[..bullet.len() - bullet.trim_start().len() + 2];
                    changes.push((range.bullet.clone(), format!("{prefix}{}", next.write())));
                }
            }
            changes.sort_unstable_by_key(|(range, _)| range.start);
            let mut text = String::with_capacity(local.len());
            let mut start = 0;
            for (range, replacement) in changes {
                text.push_str(&local[start..range.start]);
                text.push_str(&replacement);
                start = range.end;
            }
            text.push_str(&local[start..]);
            // A new heading, moved rule or changed structure can require
            // the complete writer. Always check the parsed result.
            if Spec::read(&text) != result.merged {
                // If the release added a rule, its own spacing and group
                // breaks are more faithful than the canonical writer.
                // Preserve any local blank lines around the document.
                let head = &local[..local.len() - local.trim_start().len()];
                let tail = &local[local.trim_end().len()..];
                let spaced = format!("{head}{}{tail}", incoming.trim());
                text = if Spec::read(&spaced) == result.merged { spaced } else { format!("{head}{}{tail}", result.merged.write().trim()) };
            }
            return Ok(Some(text.into_bytes()));
        }
    }
    if name.ends_with(".otalk") {
        let old = str::from_utf8(before)?;
        let here = str::from_utf8(local)?;
        let there = str::from_utf8(incoming)?;
        if let Some(source) = layer::apply_changes(old, here, there)? {
            return Ok(Some(source.into_bytes()));
        }
    }
    Ok(None)
}

pub(crate) fn merge(old: &Package, mut draft: Draft, mut incoming: Package, choices: &BTreeMap<String, Choice>) -> Result<Proposal> {
    let mut conflicts = vec![];
    // Keeping a layer out of this upgrade leaves all its source and
    // choices in the new snapshot. Disable its active dependents too.
    for (key, choice) in choices {
        if let Some(id) = key.strip_prefix("disable/")
            && matches!(choice, Choice::Take)
        {
            ensure!(draft.layers.iter().any(|layer| layer.info.id == id), "No layer has the ID {id}.");
            draft.disabled.extend(draft.dependents(id));
            draft.disabled.insert(id.to_owned());
        }
    }
    let names: BTreeSet<_> = old.files.keys().chain(draft.base.files.keys()).collect();
    for name in names {
        let before = old.files.get(name);
        let local = draft.base.files.get(name);
        let next = incoming.files.get(name);
        if local == before || local == next {
            continue;
        }
        let selected = if before == next {
            local.cloned()
        } else if let (Some(a), Some(b), Some(c)) = (before, local, next)
            && let Some(merged) = merge_text(name, a, b, c)?
        {
            Some(merged)
        } else {
            match choices.get(name) {
                Some(Choice::Take) => continue,
                Some(Choice::Skip) => local.cloned(),
                Some(Choice::Merge(text)) => Some(text.as_bytes().to_vec()),
                None => {
                    conflicts.push(Conflict { key: name.clone(), previous: text(before), local: text(local), incoming: text(next) });
                    continue;
                }
            }
        };
        if let Some(body) = selected {
            incoming.files.insert(name.clone(), body);
        } else {
            incoming.files.remove(name);
        }
    }
    for name in &draft.base.manifest.assets {
        if !old.manifest.assets.contains(name) && incoming.files.contains_key(name) && !incoming.manifest.assets.contains(name) {
            incoming.manifest.assets.push(name.clone());
        }
    }
    for operation in &draft.base.manifest.access {
        if !old.manifest.access.contains(operation) && !incoming.manifest.access.contains(operation) {
            incoming.manifest.access.push(operation.clone());
        }
    }
    for (app, min) in &draft.base.manifest.dependencies {
        if old.manifest.dependencies.get(app) != Some(min) {
            let version = incoming.manifest.dependencies.entry(app.clone()).or_default();
            *version = (*version).max(*min);
        }
    }
    let before = old.published_blocks()?;
    let after = incoming.published_blocks()?;
    for layer in &mut draft.layers {
        if draft.disabled.contains(&layer.info.id) {
            continue;
        }
        // An author can try an older layer with the incoming release.
        // Only this proposal changes. The normal checks still decide
        // whether the new combination can run.
        if matches!(choices.get(&format!("test/{}", layer.info.id)), Some(Choice::Take)) && layer.info.base[1] < incoming.manifest.version {
            let mut info = layer.info.clone();
            info.base[1] = incoming.manifest.version;
            *layer = layer.with_header(info)?;
        }
        let mut retained = vec![];
        for edit in &layer.edits {
            let mut edit = edit.clone();
            if matches!(edit.kind.as_str(), "replace" | "setting")
                && let (Some(was), Some(now)) = (before.get(&edit.target), after.get(&edit.target))
                && was != now
                && edit.body != *now
                && layer::renamed(was, was, now).is_none()
            {
                let key = format!("{}:{}", layer.info.id, edit.target);
                match choices.get(&key) {
                    Some(Choice::Take) => continue,
                    Some(Choice::Skip) => {}
                    Some(Choice::Merge(body)) => edit.body = body.clone(),
                    None => conflicts.push(Conflict { key, previous: Some(was.clone()), local: Some(edit.body.clone()), incoming: Some(now.clone()) }),
                }
            }
            retained.push(edit);
        }
        if retained.is_empty() {
            draft.disabled.insert(layer.info.id.clone());
        } else if retained != layer.edits {
            *layer = Layer::rebuild(&layer.info, &retained, layer.assets.clone())?;
        }
    }
    if !conflicts.is_empty() {
        return Ok(Proposal::Conflicts(conflicts));
    }
    ensure!(incoming.manifest.id == draft.base.manifest.id, "The update belongs to another app.");
    draft.base = incoming;
    Ok(Proposal::Ready(Box::new(draft)))
}
