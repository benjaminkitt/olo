//! Inspect revisions without launching an app. Support reports contain
//! positions and stable IDs only. Source comparisons stay with the editor.

use super::*;
use crate::{Choice, Conflict, LayerPlan, Proposal, upgrade};
use otalk_lang::{Inputs, Interface, SourceMap};

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Issue {
    pub stage: &'static str,
    pub path: String,
    pub layer: Option<String>,
    pub line: Option<usize>,
    pub column: Option<usize>,
}

impl Issue {
    fn at(stage: &'static str, path: impl Into<String>, layer: Option<&str>) -> Self {
        Self { stage, path: path.into(), layer: layer.map(str::to_owned), line: None, column: None }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Diagnosis {
    pub app: String,
    pub revision: String,
    pub generation: u64,
    pub working: Option<String>,
    pub enabled_layers: Vec<String>,
    pub disabled_layers: BTreeSet<String>,
    pub latest_draft: Option<String>,
    pub latest_phase: Option<Phase>,
    pub failures: Vec<Issue>,
}

#[derive(Clone, Debug, Serialize, Default)]
pub struct SourcePreview {
    pub source_name: String,
    pub version: u32,
    pub effective: Option<Effective>,
    pub failures: Vec<Issue>,
    pub requests: BTreeSet<String>,
    pub schemas: BTreeMap<String, String>,
    pub offers: BTreeMap<String, String>,
    pub definitions: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Comparison {
    pub id: String,
    pub revision: String,
    pub generation: u64,
    pub previous: SourcePreview,
    pub local: SourcePreview,
    pub incoming: SourcePreview,
    pub merged: SourcePreview,
    pub conflicts: Vec<Conflict>,
    pub layers: LayerPlan,
    pub renamed: BTreeMap<String, [String; 2]>,
    pub changed_schemas: Vec<String>,
    pub changed_offers: Vec<String>,
    pub added_access: Vec<String>,
    pub removed_access: Vec<String>,
    pub blocked_callers: Vec<String>,
}

type Providers = BTreeMap<String, (String, u64, Interface)>;

impl Registry {
    /// Restore only the object whose digest the installed revision pins.
    /// Preserve damaged bytes beside the object. Publishing the resulting
    /// draft still goes through the same checks as every other revision.
    pub fn restore_base(&self, package: &Package) -> Result<Draft> {
        let bytes = package.bytes()?;
        let app = &package.manifest.id;
        let _lock = self.lock(app)?;
        let live = self.status(app)?;
        ensure!(live.installed, "Install {app} before repairing it.");
        let key = self.read_revision(app, &live.revision)?.snapshot.published;
        ensure!(archive::digest(&bytes) == key, "This file differs from the installed publisher's release. Choose the original package.");
        self.store(app, &bytes)?;
        self.repair(app)
    }

    /// Start a normal draft from immutable publisher bytes. Keep readable
    /// layers disabled for repair. A damaged object stays in its revision
    /// and the registry leaves its editable copy on disk.
    pub fn repair(&self, app: &str) -> Result<Draft> {
        let live = self.status(app)?;
        ensure!(live.installed, "Install {app} before repairing it.");
        let mut draft = self.restore(&live, &live.revision, true)?;
        let snapshot = self.read_revision(app, &live.revision)?.snapshot;
        draft.safe = false;
        let read = |key: &str| Layer::from_files(self.files(app, key)?);
        for (id, key) in live.layers.iter().zip(&snapshot.layers) {
            let Ok(layer) = read(key) else { continue };
            if layer.info.id != *id || layer.info.app != app {
                continue;
            }
            draft.disabled.insert(id.clone());
            if let Some(accepted) = snapshot.accepted.get(id)
                && let Ok(copy) = read(accepted)
            {
                draft.accepted.insert(id.clone(), copy);
            }
            if let Some(skipped) = snapshot.skipped.get(id) {
                draft.skipped.insert(id.clone(), skipped.clone());
            }
            draft.layers.push(layer);
        }
        Ok(draft)
    }

    /// This report is safe to send to support. Keep compiler messages,
    /// author names, settings and snippets in the editor.
    pub fn diagnose(&self, app: &str) -> Result<Diagnosis> {
        let live = self.status(app)?;
        let mut report = Diagnosis {
            app: app.into(),
            revision: live.revision.clone(),
            generation: live.generation,
            working: live.working.clone(),
            enabled_layers: live.layers.iter().filter(|id| !live.disabled.contains(*id)).cloned().collect(),
            disabled_layers: live.disabled.clone(),
            latest_draft: None,
            latest_phase: None,
            failures: vec![],
        };
        let Ok(version) = self.read_revision(app, &live.revision) else {
            report.failures.push(Issue::at("revision", format!("revisions/{}.json", live.revision), None));
            return Ok(report);
        };
        let snapshot = version.snapshot;
        for (key, stage) in [(&snapshot.published, "publisher"), (&snapshot.base, "base")] {
            if self.published(app, key).is_err() {
                report.failures.push(Issue::at(stage, format!("objects/{key}"), None));
            }
        }
        let mut editor_changed = false;
        for (id, key) in live.layers.iter().zip(&snapshot.layers) {
            match self.files(app, key).and_then(Layer::from_files) {
                Err(_) => report.failures.push(Issue::at("layer", format!("objects/{key}"), Some(id))),
                Ok(layer) => {
                    let path = self.layer_path(app, id)?;
                    match archive::read(&path, archive::MAX_SOURCE) {
                        Ok(bytes) if bytes != layer.source().as_bytes() => {
                            editor_changed = true;
                            if str::from_utf8(&bytes).ok().and_then(|s| Layer::parse(s).ok()).is_none_or(|l| l.info.id != *id || l.info.app != app) {
                                report.failures.push(Issue::at("editor", format!("layers/{id}.otalk"), Some(id)));
                            }
                        }
                        Err(_) => report.failures.push(Issue::at("editor", format!("layers/{id}.otalk"), Some(id))),
                        _ => {}
                    }
                }
            }
        }
        if report.failures.is_empty() {
            let draft = if editor_changed { self.read_layers(app) } else { self.edit(app) };
            match draft {
                Ok(d) => report.failures.extend(self.inspect_source(&d).failures),
                Err(_) => report.failures.push(Issue::at("composition", "layers", None)),
            }
        }
        match self.history(app) {
            Ok(history) => {
                if let Some(latest) = history.last() {
                    report.latest_draft = Some(latest.draft.clone());
                    report.latest_phase = Some(latest.phase);
                    if matches!(latest.phase, Phase::Rejected | Phase::Checking | Phase::Waiting | Phase::Draft | Phase::Ready) {
                        match self.load(app, &latest.draft) {
                            Ok(d) => report.failures.extend(self.inspect_source(&d).failures),
                            Err(_) => report.failures.push(Issue::at("draft", format!("drafts/{}.json", latest.draft), None)),
                        }
                    }
                }
            }
            Err(_) => report.failures.push(Issue::at("history", "drafts", None)),
        }
        Ok(report)
    }

    fn provider_types(&self, draft: &Draft, stack: &mut BTreeSet<String>, cache: &mut Providers) -> Result<Vec<Interface>> {
        let m = &draft.base.manifest;
        ensure!(stack.len() < 32 && stack.insert(m.id.clone()), "The dependencies contain a cycle or exceed 32 apps.");
        let mut out = vec![];
        for (app, min) in &m.dependencies {
            let status = self.status(app)?;
            ensure!(status.installed && status.enabled && status.version >= *min, "Enable {app} version {min} or later.");
            if !cache.contains_key(app) {
                let dep = self.edit(app)?;
                let imports = self.provider_types(&dep, stack, cache)?;
                let program = dep.effective()?.compile(&imports)?;
                ensure!(cache.len() < 128, "There are too many dependencies.");
                let mut interface = program.interface();
                interface.offers.retain(|o| dep.base.manifest.operations.iter().any(|n| n == &*o.name));
                ensure!(dep.expected.as_ref() == Some(&status.revision), "The provider changed.");
                cache.insert(app.clone(), (status.revision.clone(), status.generation, interface));
            }
            let (revision, generation, interface) = &cache[app];
            ensure!(revision == &status.revision && *generation == status.generation, "The provider changed.");
            out.push(interface.clone());
        }
        stack.remove(&m.id);
        Ok(out)
    }

    fn inspect_source(&self, draft: &Draft) -> SourcePreview {
        self.inspect_with(draft, &mut BTreeMap::new())
    }

    fn inspect_with(&self, draft: &Draft, providers: &mut Providers) -> SourcePreview {
        let mut preview = SourcePreview { version: draft.base.manifest.version, ..Default::default() };
        // Distinguish declarations from actual operations. A new
        // operation still needs review when its name was listed earlier.
        preview.requests.extend(draft.base.manifest.access.iter().map(|op| format!("manifest: {op}")));
        let source = match draft.effective() {
            Ok(source) => source,
            Err(error) => {
                for conflict in draft.layer_conflicts(error) {
                    if conflict.layer.is_empty() {
                        preview.failures.push(Issue::at("composition", "app.otalk", None));
                    } else {
                        preview.failures.push(Issue::at("composition", format!("layers/{}.otalk", conflict.layer), Some(&conflict.layer)));
                    }
                }
                return preview;
            }
        };
        preview.effective = Some(source);
        let source = preview.effective.as_ref().unwrap();
        let Ok(interfaces) = self.provider_types(draft, &mut BTreeSet::new(), providers) else {
            preview.failures.push(Issue::at("dependency", "manifest.json", None));
            return preview;
        };
        let inputs = Inputs { app: &source.source, checks: &source.checks, others: &interfaces, ..Default::default() };
        let program = match otalk_lang::compile(inputs) {
            Ok(program) => program,
            Err(failure) => {
                let mut map = SourceMap::new(&draft.base.manifest.id, "", &failure.source, failure.checks_from);
                for (at, id, text, range) in source.editable_origins() {
                    map.set_editable(at, id, text, range);
                }
                for problem in failure.problems.iter().take(64) {
                    let at = map.locate(problem.at);
                    preview.failures.push(Issue { stage: "compile", path: at.file, layer: at.layer, line: Some(at.start.line), column: Some(at.start.column) });
                }
                return preview;
            }
        };
        if source.verify(&program).is_err() {
            preview.failures.push(Issue::at("layer validation", "app.otalk", None));
        }
        for n in &program.needs {
            let mut access = n.access.to_string();
            if let Some(fields) = &n.fields {
                access.push_str(&format!(" ({})", fields.iter().map(|f| f.as_ref()).collect::<Vec<_>>().join(", ")));
            }
            preview.requests.insert(access);
        }
        for (id, access) in source.layer_uses(&program) {
            preview.requests.insert(format!("layer {id}: {access}"));
        }
        for (id, ops) in &source.layer_access {
            preview.requests.extend(ops.iter().map(|op| format!("layer manifest {id}: {op}")));
        }
        for keep in &program.keeps {
            let global = &program.globals[keep.global as usize];
            let owner = source.layer_at(global.at.start as usize).unwrap_or("base");
            preview.schemas.insert(format!("keep {owner}/{}", global.name), program.types.shape(&global.ty));
        }
        for &index in &program.brings {
            let kind = &program.types.records[index as usize];
            preview.schemas.insert(format!("kind {}", kind.name), program.types.shape(&otalk_lang::types::Type::Record(index)));
        }
        preview.source_name = program.name.to_string();
        preview.offers = program.interface().offer_signatures();
        preview.offers.retain(|name, _| draft.base.manifest.operations.contains(name));
        preview.definitions = program.declarations.iter().filter(|d| draft.shipped.contains_key(&d.id)).map(|d| (d.id.clone(), d.name.clone())).collect();
        preview
    }

    /// Compare byte-for-byte publisher source, local edits and a possible
    /// upgrade. Unresolved choices retain local text in the proposed merge.
    /// Never write an object, load records, dispatch an effect or run a check.
    pub fn compare(&self, package: Package, choices: &BTreeMap<String, Choice>) -> Result<Comparison> {
        let m = &package.manifest;
        let live = self.status(&m.id)?;
        ensure!(live.installed && m.publisher == live.publisher && m.version > live.version, "Compare a newer version from the installed publisher.");
        let app = &live.id;
        let mut draft = self.restore(&live, &live.revision, false)?;
        let mut providers = Providers::new();
        let mut incoming_base = self.restore(&live, &live.revision, true)?;
        let previous = self.inspect_with(&incoming_base, &mut providers);
        let local = self.inspect_with(&draft, &mut providers);
        let old = incoming_base.base;
        incoming_base.published = archive::digest(&package.bytes()?);
        incoming_base.shipped = Arc::new(package.published_blocks()?);
        incoming_base.base = package.clone();
        let incoming = self.inspect_with(&incoming_base, &mut providers);
        draft.published = incoming_base.published;
        draft.shipped = incoming_base.shipped;
        let proposal = upgrade::merge(&old, draft.clone(), package.clone(), choices)?;
        let (candidate, conflicts) = match proposal {
            Proposal::Ready(d) => (*d, vec![]),
            Proposal::Conflicts(c) => {
                let mut provisional = choices.clone();
                for conflict in &c {
                    provisional.insert(conflict.key.clone(), Choice::Skip);
                }
                let Proposal::Ready(d) = upgrade::merge(&old, draft.clone(), package, &provisional)? else { bail!("Resolve the remaining package conflicts.") };
                (*d, c)
            }
        };
        let merged = self.inspect_with(&candidate, &mut providers);
        let layers = match (&local.effective, &merged.effective) {
            (Some(before), Some(after)) => draft.resolved_layer_summary(&candidate, before, after),
            _ => draft.layer_summary(&candidate),
        };
        let renamed = previous
            .definitions
            .iter()
            .filter_map(|(id, before)| {
                let after = incoming.definitions.get(id)?;
                (before != after).then(|| (id.clone(), [before.clone(), after.clone()]))
            })
            .collect();
        let mut blocked_callers = vec![];
        for caller in self.consumers(app)? {
            if caller.minimum > merged.version || caller.offers.iter().any(|op| merged.source_name != live.source_name || merged.offers.get(op) != live.offers.get(op)) {
                blocked_callers.push(caller.id);
            }
        }
        for (id, (revision, generation, _)) in providers {
            let current = self.status(&id)?;
            ensure!(revision == current.revision && generation == current.generation, "A provider changed. Compare the new revision.");
        }
        let current = self.status(app)?;
        ensure!(live.revision == current.revision && live.generation == current.generation, "The installed app changed. Compare the new revision.");
        let modified = |before: &BTreeMap<String, String>, after: &BTreeMap<String, String>| {
            before.keys().chain(after.keys()).filter(|k| before.get(*k) != after.get(*k)).cloned().collect::<BTreeSet<_>>().into_iter().collect()
        };
        Ok(Comparison {
            id: app.clone(),
            revision: live.revision,
            generation: live.generation,
            changed_schemas: modified(&local.schemas, &merged.schemas),
            changed_offers: modified(&local.offers, &merged.offers),
            added_access: merged.requests.difference(&local.requests).cloned().collect(),
            removed_access: local.requests.difference(&merged.requests).cloned().collect(),
            previous,
            local,
            incoming,
            merged,
            conflicts,
            layers,
            renamed,
            blocked_callers,
        })
    }
}
