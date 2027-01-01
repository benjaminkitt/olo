//! Keep the proposed text even when a module or a layer header is incomplete.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail, ensure};
use otalk_check::Expectation;
use otalk_lang::{
    Location, Program, SourceMap, Span, files,
    lex::{Tok, lex},
    parse::parse,
};
use otalk_package::{Draft, Layer, LayerAction};
use serde::{Deserialize, Serialize};

use crate::Edit;

#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Changes {
    pub base: String,
    pub expect: Vec<Expectation>,
    #[serde(default)]
    pub mapping: bool,
    pub(super) files: BTreeMap<String, String>,
    pub(super) operations: Vec<Edit>,
}

fn layer_name(path: &str) -> Option<&str> {
    path.strip_prefix("layers/")?.strip_suffix(".otalk")
}

fn check_path(path: &str) -> Result<()> {
    ensure!(
        path.len() <= 240 && path.split('/').all(|part| !part.is_empty() && !part.starts_with('.') && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))),
        "Choose a package-relative source path."
    );
    ensure!(
        matches!(path, files::APP | files::CHECKS | "spec.md")
            || files::is_name(path)
            || layer_name(path).is_some_and(|id| !id.contains('/'))
            || (path.starts_with("catalogs/") || path.starts_with("fixtures/")) && path.ends_with(".json"),
        "Choose an otalk module, layer, catalog, fixture or spec.md."
    );
    Ok(())
}

pub(crate) fn update_path(path: &str) -> Result<Option<&str>> {
    check_path(path)?;
    ensure!(!path.starts_with("fixtures/"), "Choose a script, layer, catalog or spec.md for this update.");
    Ok(layer_name(path))
}

/// Run repairs against a copy with no personal values. Keep the merged
/// headers and assets, changing only the requested layer bodies.
pub(crate) fn repair_update(live: &Draft, mut draft: Draft, edits: &[Edit]) -> Result<Draft> {
    if edits.is_empty() {
        return Ok(draft);
    }
    for edit in edits {
        match edit {
            Edit::Write { path, .. } | Edit::Replace { path, .. } => {
                if let Some(id) = update_path(path)? {
                    ensure!(!draft.disabled.contains(id) && draft.layers.iter().any(|l| l.info().id == id), "Choose an enabled, installed layer.");
                } else {
                    ensure!(draft.base.files.contains_key(path), "Choose a source file in this update.");
                }
            }
            Edit::Check { .. } => {}
            _ => bail!("An update can only write or replace source and edit checks."),
        }
    }
    let mut isolated = draft.clone();
    isolated.settings.clear();
    for layer in &mut isolated.layers {
        if !layer.info().settings.is_empty() {
            *layer = layer.with_settings(BTreeMap::new())?;
        }
    }
    let mut changes = Changes { base: draft.expected.clone().context("Install the app first.")?, ..Default::default() };
    changes.extend(&isolated, edits)?;
    let repaired = changes.apply(isolated)?;
    ensure!(draft.layers.len() == repaired.layers.len(), "Keep the installed layers.");
    for (layer, changed) in draft.layers.iter_mut().zip(repaired.layers) {
        let mut header = layer.info().clone();
        header.settings.clear();
        // A full write can repeat the header returned by update_info,
        // before test/ID widened its range. Keep the merger's range.
        if changed.info().base != header.base {
            let installed = live.layers.iter().find(|l| l.info().id == header.id).context("Choose an installed layer.")?;
            header.base = installed.info().base;
        }
        ensure!(changed.info() == &header, "Keep the layer header. Use a test choice for an older layer.");
        let (original, body) = layer.source().split_once('\n').context("Missing layer body.")?;
        let (_, next) = changed.source().split_once('\n').context("Missing layer body.")?;
        if next != body {
            let mut replacement = Layer::parse(&format!("{original}\n{next}"))?;
            replacement.assets.clone_from(&layer.assets);
            *layer = replacement;
        }
    }
    draft.base.files = repaired.base.files;
    Ok(draft)
}

pub(crate) fn read(draft: &Draft, path: &str) -> Result<String> {
    if path == "manifest.json" {
        return Ok(serde_json::to_string_pretty(&draft.base.manifest)?);
    }
    check_path(path)?;
    if let Some(id) = layer_name(path) {
        let layer = draft.layers.iter().find(|layer| layer.info().id == id).context("No layer has this ID.")?;
        return Ok(layer.source().into());
    }
    let bytes = draft.base.files.get(path).context("This module is missing.")?;
    Ok(str::from_utf8(bytes)?.to_owned())
}

pub(crate) fn layer_action(edit: &Edit) -> Result<LayerAction> {
    match edit {
        Edit::Toggle { layer, enabled } => Ok(LayerAction::Toggle { layer: layer.clone(), enabled: *enabled }),
        Edit::Remove { layer } => Ok(LayerAction::Remove { layer: layer.clone() }),
        Edit::Reorder { layers } => Ok(LayerAction::Reorder { layers: layers.clone() }),
        Edit::Rename { layer, name } => Ok(LayerAction::Rename { layer: layer.clone(), name: name.clone() }),
        Edit::Duplicate { layer, id, name } => Ok(LayerAction::Duplicate { layer: layer.clone(), id: id.clone(), name: name.clone() }),
        _ => bail!("Choose toggle, remove, reorder, rename or duplicate to plan a layer edit."),
    }
}

fn put_layer(draft: &mut Draft, path: &str, text: &str) -> Result<()> {
    check_path(path)?;
    let id = layer_name(path).context("Use a layer path.")?;
    let mut layer = Layer::parse(text)?;
    ensure!(layer.info().id == id, "Use the layer ID in the file name.");
    if let Some(old) = draft.layers.iter().find(|l| l.info().id == id) {
        layer.assets.clone_from(&old.assets);
    }
    draft.put(layer)
}

// Older editors stored layers in the files map. Replay those files
// first, then each operation in the order requested.
enum Slot {
    File(String),
    Operation(usize),
}

enum Target {
    Current,
    Rejected(Slot),
    Pending,
}

fn edits_source(edit: &Edit, path: &str) -> bool {
    matches!(edit, Edit::Write { path: target, .. } | Edit::Replace { path: target, .. } if path == target)
}

fn replace_once(text: &mut String, old: &str, new: &str) -> Option<()> {
    // `match_indices` skips overlapping matches.
    let at = text.find(old).filter(|&start| !old.is_empty() && text.rfind(old) == Some(start))?;
    text.replace_range(at..at + old.len(), new);
    Some(())
}

impl Changes {
    fn rejected(&self, slot: &Slot, path: &str) -> bool {
        match slot {
            Slot::File(name) => name == path,
            Slot::Operation(i) => edits_source(&self.operations[*i], path),
        }
    }

    fn write(&mut self, path: String, text: String, slot: Option<Slot>) -> Result<()> {
        if layer_name(&path).is_none() || matches!(slot, Some(Slot::File(_))) {
            self.files.insert(path, text);
            return Ok(());
        }
        if let Some(Slot::Operation(i)) = slot {
            self.operations[i] = Edit::Write { path, text };
        } else if let Some(Edit::Write { path: name, text: last }) = self.operations.last_mut()
            && *name == path
        {
            *last = text;
        } else {
            self.operations.push(Edit::Write { path, text });
        }
        // A short replacement can generate another full copy of the layer.
        let bytes = self.operations.iter().filter_map(|edit| if let Edit::Write { text, .. } = edit { Some(text.len()) } else { None }).sum::<usize>();
        ensure!(bytes <= crate::client::MAX_REQUEST, "The draft exceeds 4 MiB.");
        Ok(())
    }

    fn editable(&self, draft: &Draft, path: &str) -> Result<(String, Target)> {
        if layer_name(path).is_none() && path != "manifest.json" {
            let text = self.files.get(path).cloned().map_or_else(|| read(draft, path), Ok)?;
            return Ok((text, Target::Current));
        }
        let mut prefix = draft.clone();
        let Err((stopped, _)) = self.replay(&mut prefix) else {
            return Ok((read(&prefix, path)?, Target::Current));
        };

        // At the failed edit, show exactly what needs fixing. For other
        // layers, show their raw text until renames and copies can run.
        let rejected = self.rejected(&stopped, path);
        let mut text = read(&prefix, path);
        let edits = match &stopped {
            Slot::File(name) => {
                if path >= name.as_str()
                    && let Some(source) = self.files.get(path)
                {
                    text = Ok(source.clone());
                }
                if rejected { &[] } else { &self.operations[..] }
            }
            Slot::Operation(i) if rejected => &self.operations[*i..=*i],
            Slot::Operation(i) => &self.operations[*i + 1..],
        };
        for edit in edits {
            match edit {
                Edit::Write { path: name, text: source } if name == path => text = Ok(source.clone()),
                Edit::Replace { path: name, old, new } if name == path => {
                    if let Ok(raw) = &mut text {
                        // Keep a bad header editable. If the old text no
                        // longer matches, leave the source as it was.
                        let _ = replace_once(raw, old, new);
                    }
                }
                _ => {}
            }
        }
        Ok((text?, if rejected { Target::Rejected(stopped) } else { Target::Pending }))
    }

    pub fn read(&self, draft: &Draft, path: &str) -> Result<String> {
        self.editable(draft, path).map(|(text, _)| text)
    }

    // Only a write that actually failed can be replaced in place. The
    // rest must retain their order until the preceding edits can run.
    fn rejected_write(&self, draft: &Draft, path: &str) -> Option<Slot> {
        if !self.files.contains_key(path) && !self.operations.iter().any(|edit| edits_source(edit, path)) {
            return None;
        }
        let (stopped, _) = self.replay(&mut draft.clone()).err()?;
        self.rejected(&stopped, path).then_some(stopped)
    }

    // A repair can expose another rejected write further down the log.
    // Resolve it against the first later write to the same path. A failed
    // rename or order can only take a correction from the repair request.
    fn prepare_correction(&mut self, prefix: &Draft, slot: &Slot, previous: usize) -> Option<usize> {
        let mut replaced;
        let (start, path, source) = match slot {
            Slot::File(path) => (0, path, &self.files[path]),
            Slot::Operation(i) => match &self.operations[*i] {
                Edit::Write { path, text } => (*i + 1, path, text),
                Edit::Replace { path, old, new } => {
                    // A replacement that matched can leave an unfinished
                    // header. An unmatched one needs the author's decision.
                    replaced = read(prefix, path).ok()?;
                    replace_once(&mut replaced, old, new)?;
                    (*i + 1, path, &replaced)
                }
                failed if *i < previous => {
                    return (previous..self.operations.len()).find(|&n| match (failed, &self.operations[n]) {
                        (Edit::Rename { layer, .. }, Edit::Rename { layer: target, .. }) => layer == target,
                        (Edit::Reorder { .. }, Edit::Reorder { .. }) => true,
                        _ => false,
                    });
                }
                _ => return None,
            },
        };
        let n = (start..self.operations.len()).find(|&n| edits_source(&self.operations[n], path))?;
        if let Edit::Replace { old, new, .. } = &self.operations[n] {
            let mut text = source.clone();
            replace_once(&mut text, old, new)?;
            self.operations[n] = Edit::Write { path: path.clone(), text };
        }
        Some(n)
    }

    fn correct_actions(&mut self, draft: &Draft, previous: &mut usize) -> usize {
        let count = self.operations.len();
        let mut prefix = draft.clone();
        let mut progress = self.replay(&mut prefix);
        while let Err((slot, _)) = progress {
            let Some(n) = self.prepare_correction(&prefix, &slot, *previous) else { break };
            let next = self.operations.remove(n);
            if n < *previous {
                *previous -= 1;
            }
            progress = match slot {
                Slot::Operation(i) => {
                    self.operations[i] = next;
                    self.replay_operations(&mut prefix, i)
                }
                Slot::File(path) => {
                    let Edit::Write { text, .. } = next else { unreachable!() };
                    self.files.insert(path, text);
                    prefix = draft.clone();
                    self.replay(&mut prefix)
                }
            };
        }
        count - self.operations.len()
    }

    pub fn extend(&mut self, draft: &Draft, edits: &[Edit]) -> Result<()> {
        ensure!(!self.mapping, "Send another mapping proposal to revise this lens.");
        ensure!(!edits.is_empty() && edits.len() <= 256, "Use 1 to 256 edits per draft.");
        let mut previous = self.operations.len();
        let mut count = previous + edits.len();
        let mut retry = false;
        for edit in edits {
            if retry && (matches!(edit, Edit::Check { .. }) || matches!(edit, Edit::Write { path, .. } | Edit::Replace { path, .. } if layer_name(path).is_some())) {
                count -= self.correct_actions(draft, &mut previous);
                retry = false;
            }
            match edit {
                Edit::Write { path, text } => {
                    check_path(path)?;
                    let slot = if layer_name(path).is_some() { self.rejected_write(draft, path) } else { None };
                    if slot.is_some() {
                        count -= 1;
                        retry = true;
                    }
                    self.write(path.clone(), text.clone(), slot)?;
                }
                Edit::Replace { path, old, new } => {
                    check_path(path)?;
                    let (mut text, target) = self.editable(draft, path)?;
                    replace_once(&mut text, old, new).with_context(|| format!("The old text must match exactly once in {path}."))?;
                    match target {
                        Target::Pending => self.operations.push(edit.clone()),
                        Target::Current => self.write(path.clone(), text, None)?,
                        Target::Rejected(slot) => {
                            count -= 1;
                            retry = true;
                            self.write(path.clone(), text, Some(slot))?;
                        }
                    }
                }
                Edit::Check { rule, name, steps } => {
                    let (path, text) = put_check(self, draft, rule, name, steps)?;
                    self.write(path, text, None)?;
                }
                _ => {
                    retry |= previous > 0 && matches!(edit, Edit::Rename { .. } | Edit::Reorder { .. });
                    self.operations.push(edit.clone());
                }
            }
        }
        if retry {
            count -= self.correct_actions(draft, &mut previous);
        }
        ensure!(count <= 256, "Use 1 to 256 edits per draft.");
        Ok(())
    }

    pub fn apply(&self, mut draft: Draft) -> Result<Draft> {
        ensure!(draft.expected.as_ref() == Some(&self.base), "This draft belongs to a different revision.");
        self.replay(&mut draft).map_err(|(_, error)| error)?;
        Ok(draft)
    }

    fn replay(&self, draft: &mut Draft) -> Result<(), (Slot, anyhow::Error)> {
        for (path, text) in &self.files {
            let result = if layer_name(path).is_some() {
                put_layer(draft, path, text)
            } else {
                check_path(path).map(|()| {
                    draft.base.files.insert(path.clone(), text.as_bytes().to_vec());
                })
            };
            result.map_err(|error| (Slot::File(path.clone()), error))?;
        }
        self.replay_operations(draft, 0)
    }

    fn replay_operations(&self, draft: &mut Draft, start: usize) -> Result<(), (Slot, anyhow::Error)> {
        for (i, edit) in self.operations.iter().enumerate().skip(start) {
            apply_edit(draft, edit).map_err(|error| {
                let message = match edit {
                    Edit::Replace { path, .. } => anyhow::anyhow!("Saved operation {} could not replace text in {path}. {error}", i + 1),
                    _ => error,
                };
                (Slot::Operation(i), message)
            })?;
        }
        Ok(())
    }
}

fn apply_edit(draft: &mut Draft, edit: &Edit) -> Result<()> {
    match edit {
        Edit::Setting { name, value } => {
            if value.is_null() {
                draft.settings.remove(name);
            } else {
                draft.settings.insert(name.clone(), value.clone());
            }
        }
        Edit::Asset { path, bytes } => {
            ensure!(path.starts_with("assets/"), "Put the asset in assets/.");
            if !draft.base.manifest.assets.contains(path) {
                draft.base.manifest.assets.push(path.clone());
            }
            draft.base.files.insert(path.clone(), bytes.clone());
        }
        Edit::Access { declaration } => {
            if !draft.base.manifest.access.contains(declaration) {
                draft.base.manifest.access.push(declaration.clone());
            }
        }
        Edit::Dependency { app, version } => {
            draft.base.manifest.dependencies.insert(app.clone(), *version);
        }
        Edit::Toggle { .. } | Edit::Remove { .. } | Edit::Reorder { .. } | Edit::Duplicate { .. } | Edit::Rename { .. } => draft.apply_layer(&layer_action(edit)?)?,
        Edit::Write { path, text } => put_layer(draft, path, text)?,
        Edit::Replace { path, old, new } => {
            let mut text = read(draft, path)?;
            replace_once(&mut text, old, new).context("The old text must match exactly once.")?;
            put_layer(draft, path, &text)?;
        }
        Edit::Check { .. } => bail!("The saved draft contains an invalid edit."),
    }
    Ok(())
}

fn check_body(source: &str, rule: &str, name: &str) -> Option<Span> {
    let (file, errors) = parse(source);
    let [check] = file.checks.as_slice() else { return None };
    (errors.is_empty() && check.at.of(source) == source && check.line.text.as_ref() == rule && check.how.as_ref() == name).then_some(check.body.at)
}

/// Edit a named check in its original module. A draft can add a module
/// or replace one that already contains a check with the same name.
fn put_check(changes: &Changes, draft: &Draft, line: &str, how: &str, steps: &str) -> Result<(String, String)> {
    let mut old = None;
    let mut search = |path: &str, text: &str, start: usize| -> Result<()> {
        let (file, problems) = parse(text);
        ensure!(problems.is_empty(), "Repair {path} before editing a named check.");
        for check in file.checks.iter().filter(|f| *f.line.text == *line && *f.how == *how) {
            ensure!(old.is_none(), "Give checks for {line} distinct names.");
            let body = check.body.at;
            old = Some((path.to_owned(), start + body.start as usize..start + body.end as usize));
        }
        Ok(())
    };
    let base = draft.base.files.iter().filter(|(path, _)| !changes.files.contains_key(*path)).map(|(path, bytes)| (path.as_str(), bytes.as_slice()));
    let edited = changes.files.iter().map(|(path, text)| (path.as_str(), text.as_bytes()));
    for (path, bytes) in base.chain(edited).filter(|(path, _)| files::is_checks(path) && !path.contains('/')) {
        search(path, str::from_utf8(bytes)?, 0)?;
    }

    // A duplicate can become active earlier in this batch or in the
    // draft being repaired. Use the same layer order as preview and apply.
    let pending =
        changes.operations.iter().any(|edit| matches!(edit, Edit::Duplicate { .. } | Edit::Rename { .. } | Edit::Remove { .. } | Edit::Toggle { .. } | Edit::Write { .. } | Edit::Replace { .. }))
            || changes.files.keys().any(|path| layer_name(path).is_some());
    let projected = pending.then(|| changes.apply(draft.clone())).transpose()?;
    let active = projected.as_ref().unwrap_or(draft);
    for layer in &active.layers {
        let id = &layer.info().id;
        if !active.disabled.contains(id)
            && let Some(body) = layer.checks_range()
        {
            search(&format!("layers/{id}.otalk"), &layer.source()[body.clone()], body.start)?;
        }
    }
    let escaped = how.replace('\\', "\\\\").replace('"', "\\\"").replace('{', "\\{").replace('\r', "\\r").replace('\n', "\\n");
    let block = otalk_lang::format_source(&format!("check {line} \"{escaped}\" {{\n{}\n}}", steps.trim_matches('\n')));
    let block = block.trim_end();
    let Some(checked) = check_body(block, line, how) else {
        // Isolate the invalid field with the same parser, only on a rejected edit.
        if check_body(&format!(r#"check {line} "Example" {{}}"#), line, "Example").is_none() {
            let mut chars = line.chars().flat_map(char::escape_debug);
            let mut shown: String = chars.by_ref().take(64).collect();
            if chars.next().is_some() {
                shown.push('…');
            }
            bail!(
                "Invalid rule ID “{shown}”. Use one name or join names with dots, as in “hours.this_week”. \
                 Replace hyphens with underscores in the rule field. Control IDs can keep their hyphens."
            );
        }
        if check_body(&format!(r#"check {line} "{escaped}" {{}}"#), line, how).is_none() {
            bail!("Use plain text in the check’s name field.");
        }
        bail!("Check the syntax in the steps field. Include only the statements of one check, without its header or outer braces.");
    };
    if let Some((path, body)) = old {
        let mut text = if layer_name(&path).is_some() { read(active, &path)? } else { changes.read(draft, &path)? };
        text.replace_range(body, checked.of(block));
        return Ok((path, text));
    }
    let mut text = changes.read(draft, files::CHECKS)?;
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(block);
    text.push('\n');
    Ok((files::CHECKS.into(), text))
}

pub(crate) struct Predecessor {
    pub source: String,
    inserted: std::ops::Range<usize>,
    // Each copied fragment starts at this byte within the insertion.
    copies: Vec<(usize, Span)>,
}

impl Predecessor {
    pub fn locate(&self, span: Span, base: &SourceMap<'_>, draft: &SourceMap<'_>, draft_end: usize) -> Location {
        let start = span.start as usize;
        let end = span.end.max(span.start) as usize;
        // Checks follow the app and one newline in both compilations.
        if start > self.source.len() {
            let project = |byte| draft_end + (byte - self.source.len());
            return draft.locate(Span::new(project(start), project(end)));
        }
        if self.inserted.contains(&start) {
            let n = self.copies.partition_point(|(from, _)| *from <= start - self.inserted.start);
            let (from, original) = self.copies[n.saturating_sub(1)];
            let project = |byte: usize| {
                let offset = byte.saturating_sub(self.inserted.start + from);
                (original.start as usize + offset).min(original.end as usize)
            };
            return draft.locate(Span::new(project(start), project(end)));
        }
        // Remove the temporary settings before looking up old app code.
        let project = |byte: usize| byte - byte.saturating_sub(self.inserted.start).min(self.inserted.len());
        base.locate(Span::new(project(start), project(end)))
    }
}

/// A new check may branch on a setting the old view did not have. Add only
/// that setting's type, range and default to the isolated old compilation.
/// Keep every setup step so a broken fixture stays inconclusive.
pub(crate) fn predecessor(previous: &Program, now: &str, checks: &str) -> Predecessor {
    let earlier = &previous.source[..previous.ends];
    let mut result = Predecessor { source: earlier.to_owned(), inserted: 0..0, copies: Vec::new() };
    // A state or keep with the same name still belongs to the old app.
    // Adding the setting would declare that name twice.
    let names: BTreeSet<_> = previous.globals.iter().filter(|g| !g.own).map(|g| &g.name).collect();
    let used: BTreeSet<_> = checks.split(|c: char| !(c.is_alphanumeric() || c == '_')).collect();
    let (new, _) = parse(now);
    let mut more = String::new();
    for setting in new.app.iter().flat_map(|a| &a.settings) {
        if used.contains(setting.name.text.as_ref()) && !names.contains(&setting.name.text) {
            let copied = Span { start: setting.at.start, end: setting.default.at.end };
            more.push_str("\n    ");
            result.copies.push((more.len(), copied));
            more.push_str(copied.of(now));
            for (i, line) in setting.lines.iter().enumerate() {
                more.push_str(if i == 0 { " { for line " } else { ", " });
                result.copies.push((more.len(), line.at));
                more.push_str(&line.text);
            }
            if !setting.lines.is_empty() {
                more.push_str(" }");
            }
            more.push('\n');
        }
    }
    // A comment between the app name and its body can contain braces.
    if !more.is_empty()
        && let Ok(tokens) = lex(earlier)
        && let Some(header) = tokens.windows(3).find(|header| {
            matches!(&header[0].tok, Tok::Name(word) if word.as_ref() == "app") && matches!(&header[1].tok, Tok::Name(name) if name == &previous.name) && header[2].tok == Tok::Sign("{")
        })
    {
        let start = header[2].at.end as usize;
        result.inserted = start..start + more.len();
        result.source.insert_str(start, &more);
    }
    result
}
