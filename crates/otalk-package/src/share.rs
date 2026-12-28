//! A preview contains the exact distributable source. Neither the local
//! history nor a record store participates in packing.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use otalk_lang::{Program, SourceIndex, SourceMap};
use serde::{Deserialize, Serialize};

use crate::{Draft, Files, HOST, Inspection, Layer, LayerInfo, Package, archive, layer::Edit};

#[derive(Debug, Clone, Serialize)]
pub struct Preview {
    pub inspection: Inspection,
    pub source: BTreeMap<String, String>,
    pub review: Vec<Review>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Review {
    pub file: String,
    pub line: usize,
    pub reason: &'static str,
}

fn credential(line: &str) -> bool {
    if line.contains("bearer ") || line.contains("private key-----") {
        return true;
    }
    ["password", "api_key", "apikey", "api-key", "secret", "access_token", "refresh_token", "client_secret"].iter().any(|key| {
        line.match_indices(*key).any(|(offset, name)| {
            let rest = line[offset + name.len()..].trim_start();
            rest.starts_with('=') || rest.strip_prefix('"').is_some_and(|tail| tail.trim_start().starts_with(':'))
        })
    })
}

impl Preview {
    fn new(inspection: Inspection, files: Files) -> Result<Self> {
        let mut source = BTreeMap::new();
        let mut review = Vec::new();
        for (file, body) in files {
            if file.starts_with("assets/") && str::from_utf8(&body).is_err() {
                review.push(Review { file, line: 0, reason: "Inspect this binary asset for private content." });
                continue;
            }
            let text = String::from_utf8(body)?;
            for (i, line) in text.lines().enumerate() {
                let lower = line.to_ascii_lowercase();
                let reason = if ["/home/", "/users/", "~/", "file:///", "/var/tmp/"].iter().any(|needle| lower.contains(needle)) {
                    "The line may contain a personal path."
                } else if credential(&lower) {
                    "The line may contain a credential."
                } else if line.split_whitespace().any(|word| word.split_once('@').is_some_and(|(name, host)| !name.is_empty() && host.contains('.'))) {
                    "The line may contain a personal address."
                } else {
                    continue;
                };
                review.push(Review { file: file.clone(), line: i + 1, reason });
                if review.len() >= 128 {
                    break;
                }
            }
            source.insert(file, text);
        }
        Ok(Self { inspection, source, review })
    }

    fn write(self, path: &Path, files: &Files) -> Result<Inspection> {
        if let Some(warning) = self.review.iter().find(|w| w.line > 0) {
            anyhow::bail!("{} Review line {} in {} before sharing.", warning.reason, warning.line, warning.file);
        }
        let bytes = archive::encode(files)?;
        ensure!(archive::digest(&bytes) == self.inspection.sha256, "The package changed after inspection.");
        archive::write_new(path, &bytes)?;
        Ok(self.inspection)
    }
}

impl Package {
    pub fn preview(&self) -> Result<Preview> {
        Preview::new(self.inspect()?, self.all_files()?)
    }

    pub fn pack(&self, path: impl AsRef<Path>) -> Result<Inspection> {
        self.preview()?.write(path.as_ref(), &self.all_files()?)
    }
}

impl Layer {
    pub fn preview(&self) -> Result<Preview> {
        Preview::new(self.inspect()?, self.all_files()?)
    }

    pub fn pack(&self, path: impl AsRef<Path>) -> Result<Inspection> {
        self.preview()?.write(path.as_ref(), &self.all_files()?)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Choice {
    Take,
    Skip,
    Merge(String),
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Conflict {
    pub key: String,
    pub previous: Option<String>,
    pub local: Option<String>,
    pub incoming: Option<String>,
}

impl Edit {
    fn key(&self) -> String {
        if self.target.is_empty() { self.kind.clone() } else { format!("{}:{}", self.kind, self.target) }
    }
}

/// Compare each setting separately. A change to one setting must not
/// discard a local value for another. Dependency order stays significant.
fn header(info: &LayerInfo) -> Result<BTreeMap<String, String>> {
    let mut fields = BTreeMap::from([
        ("header:name".into(), serde_json::to_string(&info.name)?),
        ("header:requires".into(), serde_json::to_string(&info.requires)?),
        ("header:access".into(), serde_json::to_string(&info.access)?),
        ("header:host".into(), serde_json::to_string(&info.host)?),
        ("header:base".into(), serde_json::to_string(&info.base)?),
    ]);
    for (setting, value) in &info.settings {
        fields.insert(format!("header:setting:{setting}"), value.to_string());
    }
    Ok(fields)
}

fn choose<'a>(key: &str, sides: [Option<&'a String>; 3], choices: &'a BTreeMap<String, Choice>, skipped: &mut BTreeSet<String>, conflicts: &mut Vec<Conflict>) -> Option<&'a String> {
    let [old, here, there] = sides;
    match choices.get(key) {
        Some(Choice::Skip) => {
            skipped.insert(key.into());
            here
        }
        Some(Choice::Take) => {
            skipped.remove(key);
            there
        }
        Some(Choice::Merge(text)) => {
            skipped.remove(key);
            Some(text)
        }
        None if there == old || here == there => here,
        None if here == old => {
            skipped.remove(key);
            there
        }
        None => {
            conflicts.push(Conflict { key: key.into(), previous: old.cloned(), local: here.cloned(), incoming: there.cloned() });
            here
        }
    }
}

fn assets_for(edits: &[Edit], files: &Files) -> Result<Files> {
    use otalk_lang::lex::{Piece, Tok, lex};
    let mut assets = Files::new();
    for edit in edits.iter().filter(|e| e.kind != "spec") {
        for token in lex(&edit.body).map_err(|p| anyhow::anyhow!(p.say))? {
            if let Tok::Text(parts) = token.tok
                && let [Piece::Plain(path)] = parts.as_slice()
                && path.starts_with("assets/")
                && let Some(bytes) = files.get(path)
            {
                assets.entry(path.clone()).or_insert_with(|| bytes.clone());
            }
        }
    }
    Ok(assets)
}

impl Draft {
    /// Merge operations against the last delivery this person accepted.
    /// A conflict leaves the draft unchanged, so it is safe to inspect
    /// both bodies and then submit decisions by operation ID.
    pub fn adopt(&mut self, incoming: Layer, choices: &BTreeMap<String, Choice>) -> Result<Vec<Conflict>> {
        let id = incoming.info.id.clone();
        let Some(index) = self.layers.iter().position(|l| l.info.id == id) else {
            self.put(incoming)?;
            return Ok(Vec::new());
        };
        let local = &self.layers[index];
        let base = self.accepted.get(&id).unwrap_or(local);
        ensure!(incoming.info.origin == base.info.origin && incoming.info.app == base.info.app, "The app or origin of {id} changed.");
        ensure!(incoming.info.version >= base.info.version, "This delivery of {id} is older than the accepted revision.");
        if &incoming == base {
            return Ok(vec![]);
        }
        ensure!(incoming.info.version > base.info.version, "The source of {id} changed without a new version.");
        let mut conflicts = Vec::new();
        let mut edits = Vec::new();
        let mut seen = BTreeSet::new();
        let mut skipped = self.skipped.get(&id).cloned().unwrap_or_default();
        let bodies = |layer: &Layer| layer.edits.iter().map(|e| (e.key(), e.body.clone())).collect::<BTreeMap<_, _>>();
        let (prior, ours, theirs) = (bodies(base), bodies(local), bodies(&incoming));
        for source in incoming.edits.iter().chain(local.edits.iter()) {
            let key = source.key();
            if !seen.insert(key.clone()) {
                continue;
            }
            let chosen = choose(&key, [prior.get(&key), ours.get(&key), theirs.get(&key)], choices, &mut skipped, &mut conflicts);
            if let Some(body) = chosen {
                edits.push(Edit { body: body.clone(), ..source.clone() });
            }
        }
        let mut info = incoming.info.clone();
        let (before, left, right) = (header(&base.info)?, header(&local.info)?, header(&incoming.info)?);
        info.settings.clear();
        let keys = before.keys().chain(left.keys()).chain(right.keys()).collect::<BTreeSet<_>>();
        for key in keys {
            let Some(chosen) = choose(key, [before.get(key), left.get(key), right.get(key)], choices, &mut skipped, &mut conflicts) else { continue };
            match key.as_str() {
                "header:name" => info.name = serde_json::from_str(chosen)?,
                "header:requires" => info.requires = serde_json::from_str(chosen)?,
                "header:access" => info.access = serde_json::from_str(chosen)?,
                "header:host" => info.host = serde_json::from_str(chosen)?,
                "header:base" => info.base = serde_json::from_str(chosen)?,
                _ => {
                    info.settings.insert(key.trim_start_matches("header:setting:").into(), serde_json::from_str(chosen)?);
                }
            }
        }
        if conflicts.is_empty() {
            ensure!(local.assets == base.assets || incoming.assets == base.assets || local.assets == incoming.assets, "Both copies changed the layer assets. Choose the assets before adopting {id}.");
            let assets = if incoming.assets == base.assets {
                info.assets.clone_from(&local.info.assets);
                local.assets.clone()
            } else {
                incoming.assets.clone()
            };
            self.layers[index] = if edits == incoming.edits && assets == incoming.assets && info == incoming.info { incoming.clone() } else { Layer::rebuild(&info, &edits, assets)? };
            self.skipped.insert(id.clone(), skipped);
            self.accepted.insert(id, incoming);
        }
        Ok(conflicts)
    }

    pub fn skipped(&self) -> &BTreeMap<String, BTreeSet<String>> {
        &self.skipped
    }

    /// The compiler computes the transitive closure of the rule. Keep the
    /// original layer source when the complete layer implements that rule.
    /// A dependency already provided by the receiving app stays there.
    pub fn rule(&self, program: &Program, rule: &str) -> Result<Layer> {
        let effective = self.effective()?;
        effective.verify(program)?;
        let m = &self.base.manifest;
        let mut map = SourceMap::new(&m.id, self.expected.as_deref().unwrap_or_default(), &program.source, program.ends);
        for (span, layer) in effective.origins() {
            map.set_origin(span, layer);
        }
        let index = SourceIndex::new(program, &map);
        let closure = index.rules.get(rule).with_context(|| format!("No definition implements {rule}."))?;
        let spec_id = format!("{{{rule}}}");
        let owner = self.layers.iter().find(|l| !self.disabled.contains(&l.info.id) && l.edits.iter().any(|e| e.kind == "spec" && e.body.contains(&spec_id)));
        let mut definitions: BTreeSet<_> = closure.definitions.iter().map(String::as_str).collect();
        let mut owners = BTreeSet::new();
        for def in &index.definitions {
            if definitions.contains(def.id.as_str())
                && let Some(layer) = def.at.layer.as_ref()
            {
                owners.insert(layer.clone());
            }
        }
        let owner = owner.or_else(|| self.layers.iter().find(|l| owners.contains(&l.info.id)));
        if let Some(layer) = owner {
            // An action at an anchor may populate a state variable read by
            // the selected view. Keep that writer and its own helpers.
            let names = program.declarations.iter().map(|d| (d.target, d.id.as_str())).collect::<BTreeMap<_, _>>();
            let mut uses = BTreeMap::<&str, BTreeSet<&str>>::new();
            for &(target, span) in program.uses.iter().flat_map(|u| &u.references) {
                let at = span.start as usize;
                if let Some((_, (end, key))) = effective.insertions.range(..=at).next_back()
                    && at < *end
                    && effective.layer_at(at) == Some(layer.info.id.as_str())
                    && let Some(&name) = names.get(&target)
                {
                    uses.entry(key).or_default().insert(name);
                }
            }
            let mut selected_anchors = BTreeSet::new();
            loop {
                let count = definitions.len();
                for (key, refs) in &uses {
                    if !refs.is_disjoint(&definitions) {
                        selected_anchors.insert(*key);
                        definitions.extend(refs);
                    }
                }
                for d in &index.definitions {
                    if definitions.contains(d.id.as_str()) {
                        definitions.extend(d.dependencies.iter().map(String::as_str));
                    }
                }
                if definitions.len() == count {
                    break;
                }
            }
            let mut edits = Vec::new();
            for edit in &layer.edits {
                let mut selected = edit.clone();
                match edit.kind.as_str() {
                    "spec" => {
                        selected.body = edit.body.split_inclusive('\n').filter(|line| line.contains(&spec_id)).collect();
                        if selected.body.is_empty() {
                            continue;
                        }
                    }
                    "checks" => {
                        let (file, issues) = otalk_lang::parse::parse(&edit.body);
                        ensure!(issues.is_empty(), "Fix the layer checks before sharing {rule}.");
                        for case in file.checks.iter().rev().filter(|c| *c.line != *rule) {
                            selected.body.replace_range(case.at.start as usize..case.at.end as usize, "");
                        }
                        if selected.body.trim().is_empty() {
                            continue;
                        }
                    }
                    _ if definitions.contains(edit.target.as_str())
                        || selected_anchors.contains(edit.key().as_str())
                        || edit.body.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_'))).any(|token| token == rule) => {}
                    _ => continue,
                }
                edits.push(selected);
            }
            owners.remove(&layer.info.id);
            let mut info = layer.info.clone();
            for id in owners {
                if !info.requires.contains(&id) {
                    info.requires.push(id);
                }
            }
            let assets = assets_for(&edits, &layer.assets)?;
            info.assets.retain(|path| assets.contains_key(path));
            if info == layer.info && edits == layer.edits {
                return Ok(layer.clone());
            }
            return Layer::rebuild(&info, &edits, assets);
        }
        self.base_rule(program, rule, &definitions)
    }

    fn base_rule(&self, program: &Program, rule: &str, definitions: &BTreeSet<&str>) -> Result<Layer> {
        let m = &self.base.manifest;
        let signature = archive::digest(rule.as_bytes());
        let mut info = LayerInfo {
            id: format!("rule-{}", &signature[..16]),
            name: rule.into(),
            app: m.id.clone(),
            origin: m.publisher.clone(),
            version: m.version,
            host: [HOST; 2],
            base: [m.version; 2],
            requires: vec![],
            access: m.access.clone(),
            assets: vec![],
            settings: BTreeMap::new(),
        };
        let mut edits = vec![];
        for declaration in &program.declarations {
            if !definitions.contains(declaration.id.as_str()) {
                continue;
            }
            let body = declaration.at.of(&program.source);
            let shipped = self.shipped.get(&declaration.id).is_some_and(|block| block.trim() == body.trim());
            if (shipped && !body.contains(rule)) || !matches!(declaration.kind, "fn" | "view" | "action" | "task" | "setting") {
                continue;
            }
            let preceding = &program.source[..declaration.at.start as usize];
            if preceding.trim_end().lines().next_back().map(str::trim) != Some(&format!("// @id {}", declaration.id)) {
                continue;
            }
            let kind = if declaration.kind == "setting" { "setting" } else { "replace" };
            edits.push(Edit { kind: kind.into(), target: declaration.id.clone(), body: body.into() });
        }
        ensure!(!edits.is_empty(), "Give the definitions of {rule} stable IDs before exporting the rule.");
        let checks = program.checks.iter().filter(|c| *c.line == *rule).map(|c| c.at.of(&program.source)).collect::<Vec<_>>().join("\n");
        if !checks.is_empty() {
            edits.push(Edit { kind: "checks".into(), target: String::new(), body: checks });
        }
        let assets = assets_for(&edits, &self.base.files)?;
        info.assets = assets.keys().cloned().collect();
        Layer::rebuild(&info, &edits, assets)
    }
}

/// Check an offline file in memory before offering it or adding it to a
/// recipient's inbox. The offer must name precisely these bytes.
pub fn inspect_bytes(bytes: &[u8]) -> Result<Inspection> {
    let files = archive::decode(bytes)?;
    let preview = if files.contains_key("manifest.json") { Package::from_files(files)?.preview()? } else { Layer::from_files(files)?.preview()? };
    ensure!(preview.inspection.sha256 == archive::digest(bytes), "Pack this source again with the current host.");
    ensure!(!preview.review.iter().any(|w| w.line > 0), "Review the private values in this source before sending it.");
    Ok(preview.inspection)
}
