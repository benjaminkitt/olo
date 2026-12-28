use std::{collections::BTreeMap, fs, path::Path};

use anyhow::Result;
use otalk_package::{Choice, Effective, Layer, LayerAction, Package, Phase, Proof, Proposal, Registry};
use serde_json::json;

fn checked(e: &Effective) -> Result<Proof> {
    Ok(Proof::new(&e.compile(&[])?))
}

fn release(version: u32) -> Result<Package> {
    let mut package = Package::create("counter", "Counter", "publisher")?;
    package.manifest.version = version;
    let mut text = String::from_utf8(package.files["app.otalk"].clone())?
        .replace("action increment() for line countUp { count += 1 }", "fn increment(n: Int) -> Int for line countUp { n + 1 }")
        .replace("press: () => increment()", "press: () => { count = increment(count) }");
    if version >= 2 {
        text = text.replace("Panel()", "Panel(density: .relaxed)");
    }
    if version >= 3 {
        text = text
            .replace("increment(", "increase(")
            .replace("state count = 0", "state count = 0\n    keep label = \"\" \"Current caption\"\n    needs notices because \"Show the active counter.\"\n    on open { notify(\"Counter\") }");
    }
    package.files.insert("app.otalk".into(), text.into_bytes());
    Ok(package)
}

fn layer(id: &str, extra: &str, body: &str) -> Result<Layer> {
    Layer::parse(&format!(
        r#"// @layer {{"app":"counter","id":"{id}","name":"Counter","version":1,"origin":"local","host":[1,1],"base":[1,3]{extra}}}
{body}
"#
    ))
}

fn badge() -> Result<Layer> {
    layer("badge", "", "// @after buttons\nText(\"Total\")")
}

#[test]
fn a_plan_keeps_names_separate_from_grants_and_private_storage() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let reg = Registry::new(tmp.path());
    let mut d = reg.propose(release(1)?)?;
    d.put(layer("steps", r#","access":["notices"]"#, "// @replace increment\nfn increment(n: Int) -> Int for line countUp { n + 5 }")?)?;
    d.put(badge()?)?;
    d.put(layer("detail", r#","requires":["steps"]"#, "// @before buttons\nText(\"Five\")")?)?;
    let installed = reg.activate(&d, "person", checked)?;
    let d = reg.edit("counter")?;
    let blocked = d.plan(&LayerAction::Toggle { layer: "steps".into(), enabled: false })?;
    assert_eq!(blocked.dependents, ["detail"]);
    assert_eq!(blocked.conflicts[0].target, "steps");
    assert!(blocked.candidate.is_none());
    let plan = d.plan(&LayerAction::Reorder { layers: ["detail", "badge", "steps"].map(String::from).to_vec() })?;
    assert_eq!(plan.old_order, ["steps", "badge", "detail"]);
    assert_eq!(plan.new_order, ["detail", "badge", "steps"]);
    assert_eq!(plan.after, ["badge", "steps", "detail"]);
    let before = d.effective()?;
    let renamed = d.plan(&LayerAction::Rename { layer: "steps".into(), name: "Count five".into() })?.candidate.unwrap();
    let after = renamed.effective()?;
    assert_eq!(before.grant_sha256, after.grant_sha256);
    assert_ne!(before.layer_sha256, after.layer_sha256);
    assert_eq!(d.layers[0].info().name, "Counter");
    let mut copy = renamed.plan(&LayerAction::Duplicate { layer: "steps".into(), id: "copy".into(), name: "Other steps".into() })?.candidate.unwrap();
    assert!(copy.disabled.contains("copy"));
    assert!(!copy.effective()?.grant_sha256.contains_key("copy"));
    let conflict = copy.plan(&LayerAction::Toggle { layer: "copy".into(), enabled: true })?;
    assert_eq!(conflict.conflicts[0].target, "increment");
    assert_eq!(conflict.added_access, ["copy: notices"]);
    assert!(conflict.candidate.is_none());
    copy.toggle("detail", false)?;
    copy.toggle("steps", false)?;
    copy.toggle("copy", true)?;
    assert_ne!(copy.effective()?.grant_sha256["copy"], after.grant_sha256["steps"]);
    assert_eq!(reg.status("counter")?, installed);
    reg.activate(&copy, "person", checked)?;
    let mut retired = reg.edit("counter")?;
    retired.remove("copy")?;
    assert!(retired.duplicate_layer("steps", "copy", "Reuse").is_err());
    Ok(())
}

#[test]
fn compare_and_then_skip_a_release_without_running_or_storing_the_proposal() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let reg = Registry::new(tmp.path());
    let mut d = reg.propose(release(1)?)?;
    d.put(layer("steps", "", "// @replace increment\nfn increment(n: Int) -> Int for line countUp { n + 2 }")?)?;
    d.put(Layer::parse(&badge()?.source().replace("\"base\":[1,3]", "\"base\":[1,2]"))?)?;
    d.put(layer("more", r#","requires":["badge"]"#, "// @before buttons\nText(\"Count\")")?)?;
    let old = reg.activate(&d, "person", checked)?;
    reg.rendered("counter", &old.revision, true)?;
    let count = || fs::read_dir(tmp.path().join("counter/objects")).unwrap().count();
    let n = count();
    let pinned = reg.history("counter")?;
    let middle = reg.compare(release(2)?, &BTreeMap::new())?;
    assert!(middle.merged.effective.unwrap().source.contains("density: .relaxed"));
    let blocked = reg.compare(release(3)?, &BTreeMap::new())?;
    assert_eq!(blocked.layers.conflicts[0].layer, "badge");
    assert_eq!(blocked.renamed["increment"], ["increment", "increase"]);
    assert!(blocked.merged.effective.is_none());
    let choices = BTreeMap::from([("disable/badge".into(), Choice::Take)]);
    let preview = reg.compare(release(3)?, &choices)?;
    assert!(preview.layers.conflicts.is_empty());
    assert_eq!(preview.layers.dependents, ["more"]);
    assert_eq!(preview.layers.after, ["steps"]);
    assert!(preview.previous.effective.unwrap().source.contains("n + 1"));
    assert!(preview.local.effective.unwrap().source.contains("n + 2"));
    assert!(preview.incoming.effective.unwrap().source.contains("increase("));
    assert!(preview.merged.failures.is_empty(), "{:?}", preview.merged.failures);
    let source = preview.merged.effective.unwrap().source;
    assert!(source.contains("fn increase(n: Int) -> Int for line countUp { n + 2 }") && source.contains("density: .relaxed"));
    assert!(preview.changed_schemas.contains(&"keep base/label".to_owned()));
    assert!(preview.added_access.contains(&"notices".to_owned()));
    assert_eq!(count(), n);
    assert_eq!(reg.history("counter")?, pinned);
    let Proposal::Ready(next) = reg.update(release(3)?, &choices)? else { panic!("Unexpected conflict") };
    assert!(next.disabled.contains("badge") && next.disabled.contains("more"));
    assert_eq!(next.layers[1], d.layers[1]);
    assert_eq!(next.effective()?.source, source);
    let current = reg.activate(&next, "person", checked)?;
    assert_eq!(current.versions, [1, 3]);
    assert_eq!(reg.rollback("counter")?.effective()?.source, d.effective()?.source);
    Ok(())
}

#[test]
fn conflicting_updates_keep_both_alternatives_until_a_choice_is_checked() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let reg = Registry::new(tmp.path());
    let mut d = reg.propose(release(1)?)?;
    d.put(layer("steps", "", "// @replace increment\nfn increment(n: Int) -> Int for line countUp { n + 2 }")?)?;
    let installed = reg.activate(&d, "person", checked)?;
    let mut upstream = release(2)?;
    let text = str::from_utf8(&upstream.files["app.otalk"])?.replace("n + 1", "n + 4");
    upstream.files.insert("app.otalk".into(), text.into_bytes());
    let pending = reg.compare(upstream.clone(), &BTreeMap::new())?;
    assert_eq!(pending.conflicts[0].key, "steps:increment");
    assert!(pending.local.effective.unwrap().source.contains("n + 2"));
    assert!(pending.incoming.effective.unwrap().source.contains("n + 4"));
    assert!(pending.merged.effective.unwrap().source.contains("n + 2"));
    let merged = Choice::Merge("fn increment(n: Int) -> Int for line countUp { n + 6 }".into());
    let resolved = reg.compare(upstream, &BTreeMap::from([("steps:increment".into(), merged)]))?;
    assert!(resolved.conflicts.is_empty());
    assert!(resolved.merged.effective.unwrap().source.contains("n + 6"));
    assert_eq!(reg.status("counter")?, installed);
    Ok(())
}

fn reopen_v1(folder: &Path) -> Result<Package> {
    let path = folder.join("old");
    release(1)?.write_dir(&path)?;
    // Optional fields were absent in the first package examples.
    let manifest = path.join("manifest.json");
    fs::write(
        &manifest,
        serde_json::to_vec(&json!({
            "format":1,"id":"counter","version":1,"publisher":"publisher","name":"Counter",
            "entry":"app.otalk","icon":"application","host":[1,1],"operations":[],"access":[]
        }))?,
    )?;
    Package::open(path)
}

#[test]
fn a_suspended_preview_and_a_partial_save_survive_repair_and_restart() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let p = tmp.path().join("profile");
    let reg = Registry::new(&p);
    let historical = reopen_v1(tmp.path())?;
    let mut first = reg.propose(historical.clone())?;
    first.put(badge()?)?;
    let receipt = reg.activate(&first, "person", checked)?;
    reg.rendered("counter", &receipt.revision, true)?;
    let mut preview = reg.propose(release(2)?)?;
    preview.remove("badge")?;
    preview.put(layer("caption", "", "// @before buttons\nText(\"Unsaved caption\")")?)?;
    let waiting = reg.prepare(&preview, "not part of the report", checked)?;
    reg.waiting(&waiting)?;
    let editor = reg.layer_path("counter", "badge")?;
    let unsaved = "// @layer {unfinished private draft";
    fs::write(&editor, unsaved)?;
    let reg = Registry::new(&p);
    let support = reg.diagnose("counter")?;
    assert_eq!(support.latest_phase, Some(Phase::Waiting));
    assert_eq!(support.latest_draft.as_deref(), Some(preview.id.as_str()));
    assert_eq!(support.failures[0].path, "layers/badge.otalk");
    let location = serde_json::to_string(&support)?;
    assert!(!location.contains("unfinished") && !location.contains("not part of"));
    assert_eq!(reg.load("counter", &preview.id)?.base.manifest.version, 2);
    let object = p.join("counter/objects").join(&receipt.layer_sha256["badge"]);
    fs::remove_file(object)?;
    assert!(reg.edit("counter").is_err());
    let immutable = p.join("counter/objects").join(&receipt.base_sha256);
    fs::write(&immutable, b"incomplete")?;
    assert!(reg.repair("counter").is_err());
    assert!(reg.restore_base(&release(2)?).is_err());
    assert_eq!(fs::read(&immutable)?, b"incomplete");
    let repair = reg.restore_base(&historical)?;
    assert_eq!(repair.base, historical);
    assert_eq!(fs::read_to_string(&editor)?, unsaved);
    assert_eq!(reg.status("counter")?.revision, receipt.revision);
    let restored = reg.activate(&repair, "person", checked)?;
    assert_ne!(restored.revision, receipt.revision);
    assert!(reg.commit(&waiting, waiting.inputs()).is_err());
    assert_eq!(reg.status("counter")?, restored);
    assert_eq!(fs::read_to_string(editor)?, unsaved);
    let resumed = reg.resume("counter", &preview.id)?;
    assert_eq!(resumed.base.manifest.version, 2);
    assert!(resumed.effective()?.source.contains("Unsaved caption"));
    assert_ne!(resumed.id, preview.id);
    Ok(())
}

#[test]
fn diagnostics_report_editor_coordinates_without_the_failed_source() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let reg = Registry::new(tmp.path());
    let d = reg.propose(release(1)?)?;
    reg.activate(&d, "person", checked)?;
    let mut invalid = reg.edit("counter")?;
    invalid.put(layer("extra", "", "// @add extra\nfn extra() -> Int { privateDraftText }")?)?;
    assert!(reg.activate(&invalid, "privateAuthor", checked).is_err());
    let report = reg.diagnose("counter")?;
    assert_eq!(report.latest_phase, Some(Phase::Rejected));
    assert_eq!(report.failures[0].path, "layers/extra.otalk");
    assert_eq!(report.failures[0].line, Some(3));
    assert!(!serde_json::to_string(&report)?.contains("private"));
    assert!(reg.load("counter", &invalid.id)?.layers[0].source().contains("privateDraftText"));
    Ok(())
}

#[test]
fn comparison_checks_the_actual_installed_offers_and_dependent_apps() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let registry = Registry::new(tmp.path());
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/otalk/apps");
    let hours = Package::open(root.join("hours"))?;
    let billing = Package::open(root.join("billing"))?;
    let provider = registry.propose(hours.clone())?;
    registry.activate(&provider, "person", checked)?;
    let interface = provider.effective()?.compile(&[])?.interface();
    registry.activate(&registry.propose(billing.clone())?, "person", |e| Ok(Proof::new(&e.compile(&[interface])?)))?;

    let mut provider = hours;
    provider.manifest.version += 1;
    provider.manifest.operations.clear();
    let changed = registry.compare(provider, &BTreeMap::new())?;
    assert_eq!(changed.changed_offers, ["openEntry"]);
    assert_eq!(changed.blocked_callers, ["billing"]);
    let mut caller = billing;
    caller.manifest.version += 1;
    assert!(registry.compare(caller.clone(), &BTreeMap::new())?.merged.failures.is_empty());
    caller.manifest.dependencies.insert("hours".into(), 99);
    let missing = registry.compare(caller, &BTreeMap::new())?;
    assert_eq!(missing.merged.failures[0].stage, "dependency");
    assert!(missing.local.failures.is_empty());
    Ok(())
}

#[test]
fn an_inserted_button_needs_its_own_access_to_a_publishers_helper() -> Result<()> {
    let mut base = release(1)?;
    let text = str::from_utf8(&base.files["app.otalk"])?.replace(
        "state count = 0",
        r#"state count = 0
    needs notices because "Show the current count."
    action announce() { notify("Counter") }
    on open { announce() }"#,
    );
    base.files.insert("app.otalk".into(), text.into_bytes());
    let button = layer(
        "show",
        "",
        r#"// @before buttons
Button("Show", press: () => announce())"#,
    )?;
    let composed = base.effective(&[button, badge()?])?;
    let p = composed.compile(&[])?;
    let uses = composed.layer_uses(&p);
    assert_eq!(uses.into_iter().map(|(id, op)| (id, op.to_string())).collect::<Vec<_>>(), [("show", "notices".into())]);
    Ok(())
}

#[test]
fn a_missing_disabled_object_leaves_its_editable_file_during_repair() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let registry = Registry::new(tmp.path());
    let mut draft = registry.propose(release(1)?)?;
    draft.put(badge()?)?;
    let inactive = layer("caption", "", "// @before buttons\nText(\"Personal reminder\")")?;
    draft.put(inactive.clone())?;
    draft.toggle("caption", false)?;
    let installed = registry.activate(&draft, "person", checked)?;
    let path = registry.layer_path("counter", "caption")?;
    assert!(!installed.layer_sha256.contains_key("caption"));
    let packed = tmp.path().join("caption.otpack");
    let hash = inactive.pack(&packed)?.sha256;
    fs::remove_file(tmp.path().join("counter/objects").join(&hash))?;
    assert!(registry.edit("counter").is_err());
    let report = registry.diagnose("counter")?;
    assert_eq!(report.enabled_layers, ["badge"]);
    assert!(report.disabled_layers.contains("caption"));
    assert!(report.failures.iter().any(|f| f.path == format!("objects/{hash}") && f.layer.as_deref() == Some("caption")));
    let repair = registry.repair("counter")?;
    assert_eq!(repair.layers, [badge()?]);
    assert!(repair.disabled.contains("badge"));
    registry.activate(&repair, "person", checked)?;
    assert_eq!(fs::read_to_string(path)?, inactive.source());
    let recovered = registry.read_layers("counter")?;
    assert!(recovered.disabled.contains("caption"));
    assert!(recovered.layers.contains(&inactive));
    registry.activate(&recovered, "person", checked)?;
    assert!(registry.edit("counter")?.disabled.contains("caption"));
    Ok(())
}

#[test]
fn a_conflict_in_a_layer_named_disable_is_not_a_control() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let registry = Registry::new(tmp.path());
    let mut draft = registry.propose(release(1)?)?;
    draft.put(layer("disable", "", "// @replace increment\nfn increment(n: Int) -> Int for line countUp { n + 2 }\n// @before buttons\nText(\"First\")")?)?;
    draft.put(layer("increment", "", "// @after buttons\nText(\"Second\")")?)?;
    registry.activate(&draft, "person", checked)?;
    let mut upstream = release(2)?;
    let text = str::from_utf8(&upstream.files["app.otalk"])?.replace("n + 1", "n + 4");
    upstream.files.insert("app.otalk".into(), text.into_bytes());
    let conflict = registry.compare(upstream.clone(), &BTreeMap::new())?;
    assert_eq!(conflict.conflicts[0].key, "disable:increment");
    let choices = serde_json::from_str(r#"{"disable:increment":"take"}"#)?;
    let resolved = registry.compare(upstream.clone(), &choices)?;
    assert!(resolved.conflicts.is_empty());
    assert!(resolved.layers.disabled.is_empty());
    let source = resolved.merged.effective.unwrap().source;
    assert!(source.contains("n + 4") && source.contains("First") && source.contains("Second"));
    let choices = serde_json::from_str(r#"{"disable:increment":"take","disable/increment":"take"}"#)?;
    let Proposal::Ready(next) = registry.update(upstream, &choices)? else { panic!("unexpected conflict") };
    assert!(next.disabled.contains("increment"));
    assert!(!next.disabled.contains("disable"));
    let source = next.effective()?.source;
    assert!(source.contains("n + 4") && source.contains("First") && !source.contains("Second"));
    Ok(())
}

#[test]
fn comparison_distinguishes_manifest_requests_from_compiled_operations() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let registry = Registry::new(tmp.path());
    let mut original = release(1)?;
    original.manifest.access.push("clipboard".into());
    registry.activate(&registry.propose(original.clone())?, "person", checked)?;
    let mut incoming = original;
    incoming.manifest.version = 2;
    incoming.manifest.access.push("notices".into());
    let preview = registry.compare(incoming.clone(), &BTreeMap::new())?;
    assert_eq!(preview.added_access, ["manifest: notices"]);
    let text = str::from_utf8(&incoming.files["app.otalk"])?.replace("state count = 0", "state count = 0\n needs clipboard because \"Copy the counter text\"\n on copy { copy(\"Counter\") }");
    incoming.files.insert("app.otalk".into(), text.into_bytes());
    let preview = registry.compare(incoming, &BTreeMap::new())?;
    assert!(preview.merged.failures.is_empty());
    assert_eq!(preview.added_access, ["clipboard", "manifest: notices"]);
    Ok(())
}

#[test]
fn a_verified_editor_copy_recovers_a_corrupted_layer_without_erasing_the_bad_bytes() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let registry = Registry::new(tmp.path());
    let mut draft = registry.propose(release(1)?)?;
    let personal = badge()?;
    draft.put(personal.clone())?;
    draft.toggle("badge", false)?;
    registry.activate(&draft, "person", checked)?;
    let key = personal.inspect()?.sha256;
    let folder = tmp.path().join("counter/objects");
    let path = folder.join(&key);
    fs::write(&path, b"damaged")?;
    registry.activate(&registry.repair("counter")?, "person", checked)?;
    let recovered = registry.read_layers("counter")?;
    assert!(recovered.disabled.contains("badge"));
    registry.activate(&recovered, "person", checked)?;
    assert_eq!(registry.edit("counter")?.layers, [personal]);
    assert_ne!(fs::read(&path)?, b"damaged");
    let damaged = fs::read_dir(folder)?.flatten().find(|entry| entry.file_name().to_string_lossy().starts_with(&format!("{key}.damaged-"))).unwrap();
    assert_eq!(fs::read(damaged.path())?, b"damaged");
    Ok(())
}

#[test]
fn an_older_profile_keeps_undo_and_redo_across_a_skipped_release() -> Result<()> {
    for last in [None, Some("authoring undo"), Some("authoring redo")] {
        let tmp = tempfile::tempdir()?;
        let reg = Registry::new(tmp.path());
        let pristine = reg.activate(&reg.propose(release(1)?)?, "install", checked)?;
        let mut draft = reg.edit("counter")?;
        draft.put(badge()?)?;
        let edited = reg.activate(&draft, "editor", checked)?;
        let upgraded = reg.activate(&reg.propose(release(3)?)?, "install", checked)?;
        assert_eq!(upgraded.versions, [1, 3]);

        // The old client used rollback for both commands. Its second
        // Undo restored release 3, exactly as Redo did.
        let mut active = reg.activate(&reg.rollback("counter")?, "authoring undo", checked)?;
        if let Some(actor) = last {
            active = reg.activate(&reg.rollback("counter")?, actor, checked)?;
        }
        let mut original = BTreeMap::new();
        let app = tmp.path().join("counter");
        for entry in fs::read_dir(app.join("revisions"))? {
            let path = entry?.path();
            let bytes = fs::read(&path)?;
            let revision: serde_json::Value = serde_json::from_slice(&bytes)?;
            assert!(revision.get("navigation").is_none());
            original.insert(path, bytes);
        }
        // Go directly from profiles that predate draft save tokens.
        for entry in fs::read_dir(app.join("drafts"))? {
            let path = entry?.path();
            let mut draft: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
            for name in ["stamp", "attempt"] {
                draft.as_object_mut().unwrap().remove(name);
            }
            fs::write(path, serde_json::to_vec(&draft)?)?;
        }
        drop(reg);
        let reg = Registry::new(tmp.path());
        assert_eq!(reg.status("counter")?, active);
        let apply = |draft| reg.activate(&draft, "author", checked);
        if last.is_some() {
            assert!(reg.redo("counter").is_err());
            assert_eq!(apply(reg.undo("counter")?)?.layer_sha256, edited.layer_sha256);
        }
        let back = apply(reg.undo("counter")?)?;
        assert_eq!(back.layer_sha256, pristine.layer_sha256);
        assert_eq!(back.version, 1);
        assert!(reg.undo("counter").is_err());
        let forward = apply(reg.redo("counter")?)?;
        assert_eq!(forward.layer_sha256, edited.layer_sha256);
        assert_eq!(forward.version, 1);
        assert_eq!(apply(reg.redo("counter")?)?.version, 3);
        assert!(reg.redo("counter").is_err());
        for (path, bytes) in original {
            assert_eq!(fs::read(path)?, bytes);
        }
    }
    Ok(())
}

#[test]
fn missing_or_mismatched_history_cannot_replace_the_active_revision() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let reg = Registry::new(tmp.path());
    let first = reg.activate(&reg.propose(release(1)?)?, "install", checked)?;
    let mut draft = reg.edit("counter")?;
    draft.put(badge()?)?;
    let saved = reg.activate(&draft, "editor", checked)?;
    let mut changed = reg.undo("counter")?;
    changed.base.manifest.name = "Different".into();
    assert!(reg.activate(&changed, "author", checked).is_err());
    assert_eq!(reg.status("counter")?, saved);

    let target = tmp.path().join("counter/revisions").join(format!("{}.json", first.revision));
    let good = fs::read(&target)?;
    fs::remove_file(&target)?;
    assert!(reg.undo("counter").is_err());
    fs::write(&target, b"unfinished")?;
    assert!(reg.undo("counter").is_err());
    assert_eq!(reg.status("counter")?, saved);
    fs::write(&target, good)?;

    let old = reg.activate(&reg.rollback("counter")?, "authoring undo", checked)?;
    let path = tmp.path().join("counter/drafts").join(format!("{}.json", old.decision.draft));
    let mut draft: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
    draft["expected"] = json!(first.revision);
    fs::write(&path, serde_json::to_vec(&draft)?)?;
    assert!(reg.redo("counter").is_err());
    fs::remove_file(path)?;
    assert!(reg.redo("counter").is_err());
    assert_eq!(reg.status("counter")?, old);
    Ok(())
}

#[test]
fn published_links_survive_pruning_and_reject_a_mismatched_legacy_source() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let reg = Registry::new(tmp.path());
    reg.activate(&reg.propose(release(1)?)?, "install", checked)?;
    let mut edit = reg.edit("counter")?;
    edit.put(badge()?)?;
    let saved = reg.activate(&edit, "editor", checked)?;
    let back = reg.activate(&reg.undo("counter")?, "author", checked)?;
    let app = tmp.path().join("counter");
    let bytes = fs::read(app.join("revisions").join(format!("{}.json", back.revision)))?;
    let row: serde_json::Value = serde_json::from_slice(&bytes)?;
    assert_eq!(row["parent"], saved.revision);
    assert_eq!(row["navigation"], json!({"undo": null,"redo":saved.revision}));
    for entry in fs::read_dir(app.join("drafts"))? {
        fs::remove_file(entry?.path())?;
    }
    let reopened = Registry::new(tmp.path());
    let restored = reopened.activate(&reopened.redo("counter")?, "author", checked)?;
    assert_eq!(restored.layer_sha256, saved.layer_sha256);

    // A rollback draft with a matching author can still contain a later edit.
    let mut altered = reopened.rollback("counter")?;
    altered.base.manifest.name = "Changed".into();
    let ambiguous = reopened.activate(&altered, "authoring undo", checked)?;
    assert!(reopened.redo("counter").is_err());
    assert_eq!(reopened.status("counter")?, ambiguous);
    Ok(())
}

#[test]
fn navigation_passes_identical_source_after_reinstallation_or_an_input_change() -> Result<()> {
    for reinstall in [true, false] {
        let tmp = tempfile::tempdir()?;
        let reg = Registry::new(tmp.path());
        reg.activate(&reg.propose(release(1)?)?, "install", checked)?;
        let mut edit = reg.edit("counter")?;
        edit.put(badge()?)?;
        let saved = reg.activate(&edit, "editor", checked)?;
        let check = |app: &Effective| {
            let mut proof = checked(app)?;
            if !reinstall {
                proof.inputs.records = "2".into();
            }
            Ok(proof)
        };
        let next = if reinstall {
            reg.remove("counter")?;
            reg.propose(release(1)?)?
        } else {
            reg.edit("counter")?
        };
        let current = reg.activate(&next, "install", check)?;
        assert_ne!(current.revision, saved.revision);
        assert_eq!(current.layer_sha256, saved.layer_sha256);
        let back = reg.activate(&reg.undo("counter")?, "authoring undo", check)?;
        assert_ne!(back.revision, current.revision);
        assert_eq!(back.layer_sha256, saved.layer_sha256);
        assert!(reg.activate(&reg.undo("counter")?, "authoring undo", check)?.layers.is_empty());
        for _ in 0..2 {
            let prior = reg.status("counter")?;
            let forward = reg.activate(&reg.redo("counter")?, "authoring redo", check)?;
            assert_ne!(prior.revision, forward.revision);
            assert_eq!(forward.layer_sha256, saved.layer_sha256);
        }
        assert!(reg.redo("counter").is_err());
    }
    Ok(())
}

#[test]
fn navigation_keeps_both_directions_after_an_older_client_redoes_an_undo() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let reg = Registry::new(tmp.path());
    reg.activate(&reg.propose(release(1)?)?, "install", checked)?;
    let mut edit = reg.edit("counter")?;
    edit.put(badge()?)?;
    reg.activate(&edit, "editor", checked)?;
    let mut edit = reg.edit("counter")?;
    edit.put(layer("detail", "", "// @after buttons\nText(\"More\")")?)?;
    reg.activate(&edit, "editor", checked)?;
    let undo = || reg.activate(&reg.undo("counter")?, "authoring undo", checked);
    let redo = || reg.activate(&reg.redo("counter")?, "authoring redo", checked);
    assert_eq!(undo()?.layers, ["badge"]);
    assert!(undo()?.layers.is_empty());

    // The older client has only the previous publication to roll back to.
    let old = Registry::new(tmp.path());
    let restored = old.activate(&old.rollback("counter")?, "authoring redo", checked)?;
    assert_eq!(restored.layers, ["badge"]);
    assert!(reg.undo("counter")?.layers.is_empty());
    assert_eq!(redo()?.layers, ["badge", "detail"]);
    assert!(reg.redo("counter").is_err());
    assert_eq!(undo()?.layers, ["badge"]);
    assert!(undo()?.layers.is_empty());

    assert_eq!(redo()?.layers, ["badge"]);
    let reversed = old.activate(&old.rollback("counter")?, "authoring undo", checked)?;
    assert!(reversed.layers.is_empty());
    assert!(reg.undo("counter").is_err());
    assert_eq!(redo()?.layers, ["badge"]);
    assert_eq!(redo()?.layers, ["badge", "detail"]);
    Ok(())
}
