//! A checked answer to a question from App Update. No installation,
//! live records or authoring edits are available through this path.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use otalk_check::Fixture;
use otalk_lang::SourceIndex;
use otalk_package::{Choice, Conflict, Draft, Package, Proposal, Registry};
use serde_json::{Value, json};

use crate::{
    Edit, UpdateChoice, UpdateSide, changes, inspect, requests,
    trial::Trial,
    validation::{self, Imports},
};

/// Compare the published archive, since the active copy can contain
/// personal edits. Neither side of the comparison comes from the caller.
pub(crate) fn release(registry: &Registry, app: &str, base: &str, target: u32) -> Result<(Draft, Package, u64)> {
    let current = registry.status(app)?;
    ensure!(current.installed && current.enabled && current.revision == base && current.version < target, "This app or its update changed. Reopen App Update.");
    let original = registry.base(app)?;
    ensure!(original.expected.as_deref() == Some(base), "The installed revision changed.");
    let incoming = if otalk_examples::DEMOS.contains(&app) {
        ensure!(otalk_examples::matches_demo_base(app, &original.base)?, "This app did not start from a known release.");
        otalk_examples::demo(app)?
    } else {
        ensure!(app == "hours" && (1..=4).contains(&current.version) && original.base == otalk_examples::hours_release(current.version)?, "This app did not start from a known release.");
        otalk_examples::embedded()?.into_iter().find(|p| p.manifest.id == app).context("This app has no bundled release.")?
    };
    ensure!(
        incoming.manifest.version == target && incoming.manifest.publisher == current.publisher && original.base.manifest.version == current.version,
        "This request belongs to another bundled release. Reopen App Update."
    );
    Ok((original, incoming, current.generation))
}

struct Update<'a> {
    app: &'a str,
    base: &'a str,
    original: Draft,
    incoming: Package,
    conflicts: Vec<Conflict>,
}

impl<'a> Update<'a> {
    fn open(trial: &Trial<'_>, live: &'a Draft, request: &str) -> Result<Self> {
        trial.running()?;
        let app = live.base.manifest.id.as_str();
        let base = live.expected.as_deref().context("Install the app before asking about an update.")?;
        let (original, incoming) = requests::pending_release(trial.registry, app, request, base)?;
        let comparison = trial.registry.compare(incoming.clone(), &BTreeMap::new())?;
        ensure!(comparison.revision == base, "This app changed. Reopen App Update.");
        Ok(Self { app, base, original, incoming, conflicts: comparison.conflicts })
    }

    fn result(&self, request: &str) -> Value {
        json!({"request":request, "base":self.base, "from":self.original.base.manifest.version, "to":self.incoming.manifest.version})
    }

    fn sources(&self, live: &Draft, path: &str) -> Result<[Option<String>; 3]> {
        if path == "manifest.json" {
            // The typed package manifest declares requested access. The
            // profile's grants and settings have separate storage.
            let text = |package: &Package| serde_json::to_string_pretty(&package.manifest).map(Some);
            return Ok([text(&self.original.base)?, text(&live.base)?, text(&self.incoming)?]);
        }
        if path.contains(':') {
            let conflict = self.conflicts.iter().find(|c| c.key == path).context("Choose a layer conflict from this update.")?;
            return Ok([conflict.previous.clone(), conflict.local.clone(), conflict.incoming.clone()]);
        }
        if let Some(id) = changes::update_path(path)? {
            let layer = live.layers.iter().find(|l| l.info().id == id).context("Choose an installed layer.")?;
            return Ok([None, Some(layer.with_settings(BTreeMap::new())?.source().to_owned()), None]);
        }
        let text = |package: &Package| package.files.get(path).map(|b| String::from_utf8(b.clone())).transpose();
        let files = [text(&self.original.base)?, text(&live.base)?, text(&self.incoming)?];
        ensure!(files.iter().any(Option::is_some), "Choose a source file in this update.");
        Ok(files)
    }

    fn choices(&self, live: &Draft, choices: &BTreeMap<String, UpdateChoice>) -> Result<(BTreeMap<String, Choice>, Vec<String>)> {
        let target = self.incoming.manifest.version;
        let mut disabled = live.disabled.clone();
        let mut picked = BTreeMap::new();
        for (key, choice) in choices {
            let selected = match choice {
                UpdateChoice::Side(UpdateSide::Mine) => Choice::Skip,
                UpdateChoice::Side(UpdateSide::Update) => Choice::Take,
                UpdateChoice::Merge { merge } => Choice::Merge(merge.clone()),
            };
            if let Some(id) = key.strip_prefix("disable/").or_else(|| key.strip_prefix("test/")) {
                let layer = live.layers.iter().find(|l| l.info().id == id).context("Choose an installed layer.")?;
                ensure!(!live.disabled.contains(id) && matches!(selected, Choice::Take), "Use update to try or disable an enabled layer.");
                if key.starts_with("disable/") {
                    disabled.insert(id.to_owned());
                    disabled.extend(live.dependents(id));
                } else {
                    ensure!(layer.info().base[1] < target, "Only older layers need a test choice.");
                }
            } else {
                ensure!(self.conflicts.iter().any(|c| c.key == *key), "Choose a conflict from this update.");
                if !key.contains(':') {
                    changes::update_path(key)?;
                }
            }
            picked.insert(key.clone(), selected);
        }
        let mut missing = Vec::new();
        for layer in &live.layers {
            let id = &layer.info().id;
            let key = format!("test/{id}");
            if disabled.contains(id) {
                ensure!(!picked.contains_key(&key) && !picked.keys().any(|k| k.split_once(':').is_some_and(|(l, _)| l == id)), "A disabled layer cannot also be tested or edited.");
            } else if layer.info().base[1] < target && !picked.contains_key(&key) {
                missing.push(key);
            }
        }
        Ok((picked, missing))
    }
}

// A renamed or moved marker may be the reason a layer needs attention.
// Locate it in the source files even when the new composition cannot compile.
fn layer_locations(layer: &otalk_package::Layer, packages: [&Package; 3], result: &mut Value) -> Result<()> {
    let targets = layer.targets().take(64).collect::<Vec<_>>();
    result["total_targets"] = json!(layer.targets().count());
    let wanted = targets.iter().map(|&(op, id)| (matches!(op, "before" | "after"), id)).collect::<BTreeSet<_>>();
    let mut points = Value::Array(targets.iter().map(|(op, id)| json!({"operation":op,"target":id})).collect());
    if !targets.is_empty() {
        for (key, package) in ["original", "current", "upstream"].into_iter().zip(packages) {
            let mut locations = BTreeMap::new();
            for (path, bytes) in &package.files {
                if !path.ends_with(".otalk") || otalk_lang::files::is_checks(path) {
                    continue;
                }
                for (line, code) in std::str::from_utf8(bytes)?.lines().enumerate() {
                    if let Some((op, id)) = inspect::extension_point(code)
                        && wanted.contains(&(op == "after", id))
                    {
                        locations.insert((op == "after", id), json!({"path":path,"line":line+1}));
                    }
                }
            }
            for (i, &(op, id)) in targets.iter().enumerate() {
                points[i][key] = locations.get(&(matches!(op, "before" | "after"), id)).cloned().unwrap_or(Value::Null);
            }
        }
    }
    result["targets"] = points;
    Ok(())
}

pub(crate) fn info(trial: &Trial<'_>, live: &Draft, request: &str, path: Option<&str>) -> Result<Value> {
    let update = Update::open(trial, live, request)?;
    let mut result = update.result(request);
    if path.is_none() {
        result["upstream_notes"] = json!(update.incoming.release_notes(&update.original.base, "en"));
    }
    result["conflicts"] = json!(update.conflicts.iter().map(|c| &c.key).collect::<Vec<_>>());
    result["local_edits"] = json!(requests::changed_files(&update.original, live));
    result["layers"] = Value::Array(
        live.layers
            .iter()
            .map(|layer| {
                let header = layer.info();
                let id = &header.id;
                let enabled = !live.disabled.contains(id);
                let status = if !enabled {
                    "disabled"
                } else if header.base[1] < update.incoming.manifest.version {
                    "older"
                } else {
                    "compatible"
                };
                json!({"id":id, "name":header.name, "path":format!("layers/{id}.otalk"), "enabled":enabled, "status":status, "dependents": live.dependents(id)})
            })
            .collect(),
    );
    if let Some(path) = path {
        let [original, current, upstream] = update.sources(live, path)?;
        result["path"] = json!(path);
        let layer = path.strip_prefix("layers/").and_then(|file| file.strip_suffix(".otalk")).and_then(|id| live.layers.iter().find(|l| l.info().id == id));
        if let Some(layer) = layer {
            layer_locations(layer, [&update.original.base, &live.base, &update.incoming], &mut result)?;
        }
        result["read_only"] = json!(path == "manifest.json" || layer.is_some_and(|l| live.disabled.contains(&l.info().id)));
        result["original"] = json!(original);
        result["current"] = json!(current);
        result["upstream"] = json!(upstream);
    }
    trial.running()?;
    requests::pending_update(trial.registry, update.app, request, update.base)?;
    Ok(result)
}

/// Compile the two actual programs, then feed both sandboxes the same
/// fresh example rows. No profile setting enters checks or preview output.
fn check(trial: &Trial<'_>, live: &Draft, draft: &Draft, incoming: &Package, example: Option<&crate::ReplyExample>, result: &mut Value) -> Result<()> {
    let before = live.effective()?;
    let old_imports = Imports::resolve(trial.registry, live)?;
    let old = Arc::new(before.compile(&old_imports.interfaces)?);
    let after = draft.effective()?;
    let imports = Imports::resolve(trial.registry, draft)?;
    let program = Arc::new(after.compile(&imports.interfaces)?);
    trial.registry.check_source_name(&draft.base.manifest.id, &program.name)?;
    let locations = inspect::map(&draft.base.manifest.id, &draft.id, &program.source, program.ends, &after);
    validation::require_spec(&SourceIndex::new(&program, &locations), &after)?;
    let added = validation::new_access(&old, &before, &program, &after);
    if !added.is_empty() {
        // Only the bundled publisher can introduce an access request.
        // The review shows it and only the person can grant it. Compare
        // the actual lens definitions as well as their public names.
        let bundled = incoming.effective(&[])?;
        let publisher = bundled.compile(&imports.interfaces)?;
        let permitted = validation::new_access(&old, &before, &publisher, &bundled);
        ensure!(
            added.is_subset(&permitted) && program.lenses.iter().all(|lens| old.lenses.contains(lens) || publisher.lenses.contains(lens)),
            "This plan needs access beyond the bundled release. Keep the app’s current permissions."
        );
    }
    result["new_access"] = json!(added);
    trial.running()?;
    let mut options = validation::options(&after, &imports, None)?;
    options.settings.clear();
    options.rerun = true;
    let report = trial.checks(program.clone(), options, "checking");
    result["checks"] = json!(report.evidence.len());
    validation::require_pass(&report)?;
    let (before, after) = if let Some(example) = example {
        let fixture = example.fixture()?;
        let run = |side, program, dependencies: &[_]| {
            otalk_check::preview_example_with(program, &fixture, &example.steps, dependencies, trial.cancel.clone()).map_err(|error| {
                let Some(step) = error.downcast_ref::<otalk_check::PreviewStepError>() else { return error };
                let position = crate::PreviewPosition { side, list: crate::PreviewList::Steps, index: step.index };
                error.context(position)
            })
        };
        (run(crate::PreviewSide::Before, old, &old_imports.programs)?, run(crate::PreviewSide::After, program, &imports.programs)?)
    } else {
        let mut fixture = Fixture { clock: otalk_examples::CLOCK_MS, seed: otalk_examples::SEED, timezone: otalk_examples::ZONE.into(), ..Fixture::default() };
        if matches!(draft.base.manifest.id.as_str(), "hours" | "billing") {
            fixture.rows = otalk_examples::Profile::Atlas.rows()?;
        }
        // Without shared steps each app opens at its own declared size.
        fixture.width = old.about.width;
        fixture.height = old.about.height;
        let before = otalk_check::preview_with(old, &fixture, &[], &old_imports.programs, trial.cancel.clone())?;
        fixture.width = program.about.width;
        fixture.height = program.about.height;
        let after = otalk_check::preview_with(program, &fixture, &[], &imports.programs, trial.cancel.clone())?;
        (before, after)
    };
    result["preview"] = json!({"before":before, "after":after});
    Ok(())
}

pub(crate) fn plan(
    trial: &Trial<'_>,
    live: &Draft,
    request: &str,
    choices: &BTreeMap<String, UpdateChoice>,
    edits: &[Edit],
    example: Option<&crate::ReplyExample>,
    submission: Option<&str>,
) -> Result<Value> {
    let update = Update::open(trial, live, request)?;
    if let Some(example) = example {
        requests::check_example(example)?;
    }
    if let Some(summary) = submission {
        requests::check_summary(summary)?;
    }
    let (picked, mut missing) = update.choices(live, choices)?;
    let mut result = update.result(request);
    result["submitted"] = json!(false);
    result["applied"] = json!(false);
    result["valid"] = json!(false);
    result["checks"] = json!(0);
    result["diagnostics"] = json!([]);
    result["new_access"] = json!([]);
    result["changed_files"] = json!([]);
    result["preview"] = Value::Null;
    let proposal = trial.registry.update(update.incoming.clone(), &picked)?;
    if let Proposal::Conflicts(conflicts) = &proposal {
        missing.extend(conflicts.iter().map(|c| c.key.clone()));
    }
    result["unresolved"] = json!(missing);
    if let Proposal::Ready(merged) = proposal
        && missing.is_empty()
    {
        ensure!(merged.expected == live.expected, "The installed app changed. Reopen App Update.");
        let draft = changes::repair_update(live, *merged, edits)?;
        result["changed_files"] = json!(requests::changed_files(live, &draft));
        match check(trial, live, &draft, &update.incoming, example, &mut result) {
            Ok(()) => {
                result["valid"] = json!(true);
                if let Some(summary) = submission {
                    trial.running()?;
                    requests::pending_update(trial.registry, update.app, request, update.base)?;
                    // An update has no authoring edit log. Ordinary apply,
                    // repair, preview and reply cannot replay this draft.
                    trial.registry.save(&draft, "agent update")?;
                    let answer = requests::CheckedReply { draft: draft.id.clone(), summary: Some(summary.to_owned()), example: example.cloned() };
                    requests::reply_update(trial.registry, request, &draft, &trial.cancel, answer)?;
                    result["submitted"] = json!(true);
                    result["draft"] = json!(draft.id);
                    return Ok(result);
                }
            }
            Err(error) => {
                let mut diagnostic = json!({"severity":"error", "message":error.to_string()});
                if let Some(position) = error.downcast_ref::<crate::PreviewPosition>() {
                    diagnostic["preview"] = json!(position);
                    if let Some(step) = error.downcast_ref::<otalk_check::PreviewStepError>() {
                        diagnostic["message"] = json!(format!("{position} {}", step.cause));
                    }
                }
                result["diagnostics"] = json!([diagnostic]);
            }
        }
    }
    trial.running()?;
    requests::pending_update(trial.registry, update.app, request, update.base)?;
    Ok(result)
}
