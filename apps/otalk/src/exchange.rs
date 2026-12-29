//! Inspect a packed file without opening a profile. Trials and feature
//! adoptions require the digest the recipient saw at inspection time.

use std::collections::BTreeSet;
use std::fs::File;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::Ordering};

use anyhow::{Context, Result, bail, ensure};
use otalk_check::{Fixture, Options, Report, Runner, StopFlag};
use otalk_package::{Draft, Layer, Package, Preview, Proof, Registry};
use serde_json::{Value, json};

use crate::{
    output,
    profile::{self, Profile},
};

enum Payload {
    App(Package),
    Feature(Layer),
}

struct Packed {
    payload: Payload,
    preview: Preview,
    bytes: u64,
    format: u32,
}

fn read(path: &str, expected: Option<&str>) -> Result<Packed> {
    let offer = crate::sharing::selected(path, expected)?;
    let (payload, preview) = match offer.inspection.kind.as_str() {
        "app" => {
            let package = Package::open(path)?;
            let preview = package.preview()?;
            (Payload::App(package), preview)
        }
        "layer" => {
            let layer = Layer::open(path)?;
            let preview = layer.preview()?;
            (Payload::Feature(layer), preview)
        }
        _ => bail!("Choose a packed otalk app, layer or rule."),
    };
    // The file may have been replaced since the first read. Use this
    // verified in-memory copy for the entire operation.
    ensure!(preview.inspection == offer.inspection, "The package changed while it was being opened. Inspect it again.");
    Ok(Packed { payload, preview, bytes: offer.bytes, format: offer.format })
}

pub fn inspect(path: &str) -> Result<Preview> {
    Ok(read(path, None)?.preview)
}

/// Extract the app's source declarations independently of the sender's
/// manifest. A layer declares access in its own header.
pub fn declarations(preview: &Preview) -> Result<Vec<String>> {
    use otalk_lang::files;

    let Some(main) = preview.source.get(files::APP) else { return Ok(Vec::new()) };
    let mut modules = vec![(files::APP, main)];
    for (name, body) in &preview.source {
        if files::is_name(name) && !files::is_checks(name) {
            modules.push((name, body));
        }
    }
    let source = files::join(&modules);
    let (file, errors) = otalk_lang::parse::parse(&source);
    ensure!(errors.is_empty(), "Cannot read the app’s access declarations. Check the source before sharing.");
    let app = file.app.context("The source has no app declaration. Its access requests are unknown.")?;
    Ok(app.needs.iter().map(|n| n.at.of(&source).to_owned()).collect())
}

fn example(app: &str) -> Result<Fixture> {
    let mut fixture = Fixture::default();
    if matches!(app, "hours" | "billing") {
        fixture.rows = otalk_examples::Profile::Rae.rows()?;
    } else {
        fixture.files.insert("Example.txt".into(), "A tide pool at low water.".into());
    }
    Ok(fixture)
}

pub fn preview(path: &str) -> Result<()> {
    let Packed { payload, preview, bytes, format } = read(path, None)?;
    let (app, files) = match &payload {
        Payload::App(p) => (&p.manifest.id, &p.files),
        Payload::Feature(l) => (&l.info().app, &l.assets),
    };
    let assets =
        files.iter().filter(|(name, _)| name.starts_with("assets/")).map(|(name, bytes)| json!({"path":name,"bytes":bytes.len(),"blake3":blake3::hash(bytes).to_hex().as_str()})).collect::<Vec<_>>();
    let (requests, caution) = match declarations(&preview) {
        Ok(declarations) => (Some(declarations), None),
        Err(e) => (None, Some(e.to_string())),
    };
    output(&json!({"format":format, "bytes":bytes, "inspection":preview.inspection, "source":preview.source,
        "assets":assets, "review":preview.review, "declared_needs":requests,
        "example":{"synthetic":true,"included":false,"fixture":example(app)?},
        "caution":caution, "executed":false, "grants":[]}))
}

fn running(cancel: &StopFlag) -> Result<()> {
    ensure!(!cancel.load(Ordering::Acquire), "The package review was cancelled.");
    Ok(())
}

struct Checked {
    program: Arc<otalk_lang::Program>,
    options: Options,
    fixture: Fixture,
    report: Report,
}

impl Checked {
    fn render(&self) -> Result<otalk_check::Preview> {
        otalk_check::preview_with(self.program.clone(), &self.fixture, &[], &self.options.dependencies, self.options.cancel.clone())
    }
}

fn check(registry: &Registry, draft: &Draft, cancel: &StopFlag) -> Result<Checked> {
    running(cancel)?;
    let mut fixture = example(&draft.base.manifest.id)?;
    let (program, dependencies) = otalk_tools::prepare_trial(registry, draft, &mut fixture)?;
    running(cancel)?;
    let options = Options { settings: fixture.settings.clone(), dependencies, cancel: cancel.clone(), kit_api: otalk_package::HOST, ..Default::default() };
    let report = Runner::default().run(program.clone(), &options);
    running(cancel)?;
    ensure!(report.passed(), "The package failed its checks. The active app is unchanged.");
    Ok(Checked { program, options, fixture, report })
}

/// Compare only declared kinds. Checks and previews still run on the
/// isolated fixture. Each operation keeps its number from `otalk access`.
fn preflight(profile: &Profile, draft: &Draft, program: Arc<otalk_lang::Program>, feature: bool) -> Result<Value> {
    let id = &draft.base.manifest.id;
    let folder = profile.root.join(".records");
    if folder.try_exists()? {
        profile::private(&folder)?;
    }
    let plan = otalk_store::Store::match_kinds(&folder, id, feature, program.clone())?;
    let effective = draft.effective()?;
    let uses = effective.layer_uses(&program);
    let mut permissions = Vec::new();
    for (i, (need, (source, fields))) in program.needs.iter().zip(plan.permissions).enumerate() {
        let declared = effective.layer_at(need.at.start as usize).unwrap_or_default();
        let mut owners = BTreeSet::from([declared]);
        owners.extend(uses.iter().filter_map(|(layer, access)| (*access == &need.access).then_some(*layer)));
        for layer in owners {
            permissions.push(json!({"number":i+1,"operation":need.access.to_string(),"source":source,"fields":fields,"layer":layer}));
        }
    }
    Ok(json!({"kinds":plan.kinds,"permissions":permissions}))
}

/// A trial uses published dependency sources only. Personal edits,
/// settings, drafts, records and permission decisions stay in their profile.
fn install_dependencies(source: &Registry, trial: &Registry, package: &Package, active: &mut BTreeSet<String>, done: &mut BTreeSet<String>, cancel: &StopFlag) -> Result<()> {
    let id = &package.manifest.id;
    ensure!(active.len() < 32 && active.insert(id.clone()), "A dependency cycle or a long dependency chain leads back to {id}.");
    for (dep, min) in &package.manifest.dependencies {
        running(cancel)?;
        if done.contains(dep) {
            continue;
        }
        let receipt = source.status(dep).with_context(|| format!("Install {dep} version {min} or later to try {id}."))?;
        ensure!(receipt.enabled && receipt.installed && receipt.version >= *min, "Enable {dep} version {min} or later before trying {id}.");
        let prior = source.base(dep)?;
        ensure!(prior.expected.as_ref() == Some(&receipt.revision), "{dep} changed. Try the package again.");
        install_dependencies(source, trial, &prior.base, active, done, cancel)?;
        ensure!(done.len() < 128, "The trial requires more than 128 dependencies.");
        running(cancel)?;
        let draft = trial.propose(prior.base)?;
        let checked = check(trial, &draft, cancel)?;
        running(cancel)?;
        trial.activate(&draft, "trial dependency", |_| Ok(Proof::new(&checked.program)))?;
        done.insert(dep.clone());
    }
    active.remove(id);
    Ok(())
}

fn publish(temp: tempfile::TempDir, target: &Path) -> Result<()> {
    let old = std::ffi::CString::new(temp.path().as_os_str().as_encoded_bytes())?;
    let new = std::ffi::CString::new(target.as_os_str().as_encoded_bytes())?;
    // SAFETY: both paths are absolute. The two strings remain alive
    // until renameat2 has finished copying their contents.
    if unsafe { libc::renameat2(libc::AT_FDCWD, old.as_ptr(), libc::AT_FDCWD, new.as_ptr(), libc::RENAME_NOREPLACE) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let _ = temp.keep();
    File::open(target.parent().context("Missing trials directory.")?)?.sync_all()?;
    Ok(())
}

pub fn trial_path(profile: &Profile, digest: &str) -> Result<PathBuf> {
    ensure!(digest.len() == 64 && digest.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)), "Use the SHA-256 displayed in the package preview.");
    Ok(profile.root.join(".trials").join(digest))
}

pub fn trial_with_cancel(profile: &Profile, path: &str, digest: &str, cancel: StopFlag) -> Result<Value> {
    running(&cancel)?;
    let packed = read(path, Some(digest))?;
    running(&cancel)?;
    let destination = trial_path(profile, digest)?;
    let folder = profile.root.join(".trials");
    profile::private(&folder)?;
    ensure!(!destination.try_exists()?, "The trial already exists at {}. Open that copy instead.", destination.display());
    let source = profile.registry();
    let (package, layer) = match packed.payload {
        Payload::App(p) => (p, None),
        Payload::Feature(l) => {
            let target = &l.info().app;
            let base = source.base(target).with_context(|| format!("Install {target} to try this feature."))?;
            (base.base, Some(l))
        }
    };
    let stage = tempfile::Builder::new().permissions(std::fs::Permissions::from_mode(0o700)).prefix(".trial-").tempdir_in(&folder)?;
    let trial = Profile::new(Some(stage.path()))?;
    let registry = trial.registry();
    install_dependencies(&source, &registry, &package, &mut BTreeSet::new(), &mut BTreeSet::new(), &cancel)?;
    running(&cancel)?;
    let feature = layer.is_some();
    let mut draft = registry.propose(package)?;
    if let Some(layer) = layer {
        draft.put(layer)?;
    }
    let checked = check(&registry, &draft, &cancel)?;
    let plan = preflight(profile, &draft, checked.program.clone(), feature)?;
    running(&cancel)?;
    let preview = checked.render()?;
    running(&cancel)?;
    let receipt = registry.activate(&draft, "local trial", |_| Ok(Proof::new(&checked.program)))?;
    // Let a short-lived owner finish closing its sockets before the
    // profile moves. A trial has no windows or other clients yet.
    let owner = trial.lock("owner")?;
    owner.lock()?;
    running(&cancel)?;
    publish(stage, &destination)?;
    Ok(json!({"profile":destination,"app":receipt.id,"revision":receipt.revision,"sha256":digest,
        "preview":preview,"checks":checked.report,"synthetic":true,"grants":[],"preflight":plan,
        "access":[crate::program_name(),"--profile",destination,"access",receipt.id],
        "open":[crate::program_name(),"--profile",destination,"open",receipt.id]}))
}

pub fn trial_result(profile: &Profile, path: &str, digest: &str) -> Result<Value> {
    trial_with_cancel(profile, path, digest, StopFlag::default())
}

pub fn trial(profile: &Profile, path: &str, digest: &str) -> Result<()> {
    output(&trial_result(profile, path, digest)?)
}

fn feature(registry: &Registry, app: &str, incoming: Layer) -> Result<Draft> {
    let id = incoming.info().id.clone();
    ensure!(incoming.info().app == app, "This feature belongs to {}.", incoming.info().app);
    let current = registry.status(app)?;
    ensure!(current.installed && current.enabled, "Enable {app} before adopting a feature.");
    let mut draft = registry.edit(app)?;
    ensure!(draft.expected.as_ref() == Some(&current.revision), "{app} changed. Try the feature again.");
    ensure!(!draft.disabled.contains(&id), "The layer {id} is disabled. Review it before adopting an update.");
    let old = draft.layers.iter().find(|layer| layer.info().id == id).cloned();
    let conflicts = draft.adopt(incoming, &Default::default())?;
    ensure!(conflicts.is_empty(), "Resolve the conflicting changes to {id} first. {}", conflicts.iter().map(|c| c.key.as_str()).collect::<Vec<_>>().join(", "));
    ensure!(draft.layers.iter().find(|l| l.info().id == id) != old.as_ref(), "This copy of {id} is already installed.");
    Ok(draft)
}

// The registry validates the app and draft IDs before we use either here.
fn saved_feature(profile: &Profile, app: &str, draft: &str, plan: &Value) -> Result<PathBuf> {
    // Bind this copy to the fields and lens chain the recipient saw.
    // A changed schema needs a fresh review, even on the same app base.
    let stamp = blake3::hash(&serde_json::to_vec(plan)?).to_hex();
    Ok(profile.root.join(app).join("drafts").join(format!("{draft}.{stamp}.otpack")))
}

fn save_feature(profile: &Profile, draft: &Draft, layer: &Layer, plan: &Value, cancel: &StopFlag) -> Result<()> {
    let app = &draft.base.manifest.id;
    let registry = profile.registry();
    let path = saved_feature(profile, app, &draft.id, plan)?;
    // Pack without overwriting any earlier delivery. A visible draft
    // must always have its reviewed copy, even if the process stops here.
    running(cancel)?;
    layer.pack(&path)?;
    if let Err(error) = running(cancel).and_then(|_| registry.save(draft, "feature review")) {
        // A directory sync can fail after publication. Keep the copy if
        // the registry already shows this draft.
        if !registry.load(app, &draft.id).is_ok_and(|visible| visible == *draft) {
            std::fs::remove_file(&path).with_context(|| format!("{error}. Could not remove the unpublished feature at {}.", path.display()))?;
        }
        return Err(error);
    }
    Ok(())
}

pub fn adopt_with_cancel(profile: &Profile, app: &str, path: &str, digest: &str, cancel: StopFlag) -> Result<Value> {
    running(&cancel)?;
    let Payload::Feature(layer) = read(path, Some(digest))?.payload else {
        bail!("To adopt one feature, select a packed layer or an exported rule.");
    };
    let registry = profile.registry();
    let draft = feature(&registry, app, layer.clone())?;
    let base = draft.expected.as_ref().context("Install the app before adopting a feature.")?;
    // Check a new delivery with the published setting defaults. Applying
    // the reviewed draft reruns the checks with the local settings.
    let mut sample = draft.clone();
    sample.settings.clear();
    let checked = check(&registry, &sample, &cancel)?;
    let plan = preflight(profile, &draft, checked.program.clone(), true)?;
    running(&cancel)?;
    let preview = checked.render()?;
    save_feature(profile, &draft, &layer, &plan, &cancel)?;
    Ok(json!({"app":app,"base":base,"draft":draft.id,"sha256":digest,"preview":preview,
        "checks":checked.report,"applied":false,"grants":[],"preflight":plan,
        "access_after_apply":[crate::program_name(),"--profile",profile.root,"access",app],
        "apply":[crate::program_name(),"--profile",profile.root,"apply-feature",app,draft.id,base]}))
}

pub fn adopt_result(profile: &Profile, app: &str, path: &str, digest: &str) -> Result<Value> {
    adopt_with_cancel(profile, app, path, digest, StopFlag::default())
}

pub fn adopt(profile: &Profile, app: &str, path: &str, digest: &str) -> Result<()> {
    output(&adopt_result(profile, app, path, digest)?)
}

fn verify_review(profile: &Profile, registry: &Registry, saved: &Draft) -> Result<()> {
    let app = &saved.base.manifest.id;
    let program = otalk_tools::compile(registry, saved)?;
    let plan = preflight(profile, saved, program, true)?;
    let path = saved_feature(profile, app, &saved.id, &plan)?;
    let layer = Layer::open(&path).map_err(|_| anyhow::anyhow!("This draft has no matching feature review. Run adopt-feature again to check the current mappings."))?;
    let mut reviewed = feature(registry, app, layer)?;
    reviewed.id.clone_from(&saved.id);
    ensure!(*saved == reviewed, "The feature draft changed after review. Inspect it again.");
    Ok(())
}

pub fn apply_result(profile: &Profile, app: &str, draft: &str, expected: &str) -> Result<Value> {
    let registry = profile.registry();
    let saved = otalk_tools::candidate(&registry, app, draft, expected)?;
    // Reject an unrelated draft before running its checks. Repeat the
    // comparison after preparation has pinned the live schema.
    verify_review(profile, &registry, &saved)?;
    let receipt = otalk_tools::activate_reviewed(&registry, &saved, "feature adoption", |_| verify_review(profile, &registry, &saved))?;
    Ok(serde_json::to_value(receipt)?)
}

pub fn apply_feature(profile: &Profile, app: &str, draft: &str, expected: &str) -> Result<()> {
    output(&apply_result(profile, app, draft, expected)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_trial_rejects_an_unknown_spec_section_in_the_app_or_a_dependency() -> Result<()> {
        let dir = tempfile::Builder::new().permissions(std::fs::Permissions::from_mode(0o700)).tempdir_in("/var/tmp")?;
        let profile = Profile::new(Some(dir.path()))?;
        let registry = profile.registry();
        let mut press = Package::create("press", "Press", "local")?;
        let spec = str::from_utf8(&press.files["spec.md"])?.replace("## How it works", "## Printing");
        press.files.insert("spec.md".into(), spec.into_bytes());
        let reject = |package: &Package| -> Result<()> {
            let path = dir.path().join(format!("{}.pack", package.manifest.id));
            let digest = package.pack(&path)?.sha256;
            let error = trial_result(&profile, path.to_str().unwrap(), &digest).unwrap_err();
            assert!(error.to_string().contains("Printing"), "{error}");
            assert!(!trial_path(&profile, &digest)?.try_exists()?);
            Ok(())
        };
        reject(&press)?;
        // A release installed by an older host can still be a dependency.
        let draft = registry.propose(press)?;
        let original = registry.activate(&draft, "older host", |source| Ok(Proof::new(&source.compile(&[])?)))?;
        let mut consumer = Package::create("copies", "Copies", "local")?;
        consumer.manifest.dependencies.insert("press".into(), 1);
        reject(&consumer)?;
        assert_eq!(registry.list()?, [original]);
        Ok(())
    }

    #[test]
    fn a_schema_change_during_feature_preparation_cancels_publication() -> Result<()> {
        let dir = tempfile::Builder::new().permissions(std::fs::Permissions::from_mode(0o700)).tempdir_in("/var/tmp")?;
        let profile = Profile::new(Some(dir.path()))?;
        let registry = profile.registry();
        let mut base = Package::create("counter", "Counter", "workshop")?;
        let source = str::from_utf8(&base.files["app.otalk"])?.to_owned() + "\nkind Tally { name: Text }\n";
        base.files.insert("app.otalk".into(), source.as_bytes().to_vec());
        let first = registry.propose(base)?;
        let original = otalk_tools::activate(&registry, &first, "install")?;
        let store = otalk_store::Store::open(&profile.records()?)?;
        store.bind("counter", crate::broker::parts(&first, first.effective()?), 1)?;
        let caption = Layer::parse(
            r#"// @layer {"id":"caption","app":"counter","origin":"workshop","name":"New caption","version":1,"host":[1,1],"base":[1,1]}
// @after buttons
Text("Trial")
"#,
        )?;
        let path = dir.path().join("caption.otpack");
        let package = caption.pack(&path)?;
        let trial = adopt_result(&profile, "counter", path.to_str().unwrap(), &package.sha256)?;
        let saved = registry.load("counter", trial["draft"].as_str().unwrap())?;
        verify_review(&profile, &registry, &saved)?;
        let error = otalk_tools::activate_reviewed(&registry, &saved, "feature adoption", |_| {
            let code = "app Overlay { view {} }\nkind Tally { name: Text, label: Text? }";
            store.bind("overlay", otalk_store::Parts { code: code.into(), ..Default::default() }, 2)?;
            verify_review(&profile, &registry, &saved)
        })
        .unwrap_err();
        assert!(error.to_string().contains("adopt-feature"), "{error}");
        assert_eq!(registry.status("counter")?, original);
        assert_eq!(registry.history("counter")?.last().unwrap().phase, otalk_package::Phase::Cancelled);
        Ok(())
    }

    #[test]
    fn an_interrupted_adoption_preserves_earlier_files_and_drafts() -> Result<()> {
        let dir = tempfile::Builder::new().permissions(std::fs::Permissions::from_mode(0o700)).tempdir_in("/var/tmp")?;
        let profile = Profile::new(Some(dir.path()))?;
        let registry = profile.registry();
        let mut draft = registry.propose(Package::create("counter", "Counter", "workshop")?)?;
        let layer = Layer::parse(
            r#"// @layer {"id":"caption","app":"counter","origin":"workshop","name":"New caption","version":1,"host":[1,1],"base":[1,1]}
// @after buttons
Text("Trial")
"#,
        )?;
        draft.put(layer.clone())?;
        let path = saved_feature(&profile, "counter", &draft.id, &Value::Null)?;
        let cancel = StopFlag::default();
        std::fs::write(&path, b"previous delivery")?;
        assert!(save_feature(&profile, &draft, &layer, &Value::Null, &cancel).is_err());
        assert!(registry.load("counter", &draft.id).is_err());
        assert_eq!(std::fs::read(&path)?, b"previous delivery");
        std::fs::remove_file(&path)?;

        let mut competing = draft.clone();
        competing.settings.insert("other".into(), json!(1));
        registry.save(&competing, "other editor")?;
        let error = save_feature(&profile, &draft, &layer, &Value::Null, &cancel).unwrap_err();
        assert!(error.to_string().contains("saved draft changed"), "{error}");
        assert!(!path.try_exists()?);
        assert_eq!(registry.load("counter", &draft.id)?, competing);

        cancel.store(true, Ordering::Release);
        assert!(trial_with_cancel(&profile, "missing", "unread", cancel.clone()).unwrap_err().to_string().contains("cancelled"));
        assert!(adopt_with_cancel(&profile, "counter", "missing", "unread", cancel).unwrap_err().to_string().contains("cancelled"));
        assert!(!profile.root.join(".trials").try_exists()?);
        Ok(())
    }
}
