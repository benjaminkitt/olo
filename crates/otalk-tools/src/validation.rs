use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail, ensure};
use otalk_check::{Inputs, Options, Report, Runner};
use otalk_lang::{Interface, Program, SourceIndex};
use otalk_package::{Draft, Effective, LiveInputs, Proof, Receipt, Registry};
use sha2::{Digest, Sha256};

/// Elapsed wall time in microseconds. Compilation includes dependency
/// resolution. Activation counts time outside compilation and checks.
/// The overlap is already part of check time. The host separately records
/// the first frame.
#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct Measurements {
    pub compile_us: u64,
    pub check_us: u64,
    pub activation_us: u64,
    pub save_overlap_us: u64,
}

#[derive(Default)]
struct Elapsed {
    compile: Duration,
    checks: Duration,
    save_overlap: Duration,
}

pub struct Validation {
    pub program: Arc<Program>,
    pub dependencies: Vec<Arc<Program>>,
    pub report: Report,
}

/// Resolve imports in dependency order. Only direct imports supply typed
/// offers. Their dependencies still supply schemas to the isolated store.
pub(crate) struct Imports {
    pub programs: Vec<Arc<Program>>,
    pub interfaces: Vec<Interface>,
    revisions: BTreeMap<String, String>,
}

impl Imports {
    pub fn resolve(registry: &Registry, draft: &Draft) -> Result<Self> {
        let mut resolver = Resolver { registry, visiting: BTreeSet::new(), resolved: BTreeMap::new(), revisions: BTreeMap::new(), programs: vec![] };
        let interfaces = resolver.direct(draft)?;
        Ok(Self { programs: resolver.programs, interfaces, revisions: resolver.revisions })
    }
}

struct Resolver<'a> {
    registry: &'a Registry,
    visiting: BTreeSet<String>,
    resolved: BTreeMap<String, (u32, Arc<Program>)>,
    revisions: BTreeMap<String, String>,
    programs: Vec<Arc<Program>>,
}

impl Resolver<'_> {
    fn direct(&mut self, draft: &Draft) -> Result<Vec<Interface>> {
        let manifest = &draft.base.manifest;
        ensure!(self.visiting.len() < 32, "The dependency chain exceeds 32 apps.");
        ensure!(self.visiting.insert(manifest.id.clone()), "The dependencies lead back to {}.", manifest.id);
        let mut out = vec![];
        for (id, minimum) in &manifest.dependencies {
            if !self.resolved.contains_key(id) {
                let receipt = self.registry.status(id)?;
                ensure!(receipt.installed && receipt.enabled, "Enable {id} before using {}.", manifest.name);
                let dep = self.registry.edit(id)?;
                ensure!(dep.expected.as_ref() == Some(&receipt.revision), "The installed {id} changed. Try again.");
                let interfaces = self.direct(&dep)?;
                let program = Arc::new(dep.effective()?.compile(&interfaces)?);
                ensure!(self.programs.len() < 128, "This app needs more than 128 other apps.");
                ensure!(!self.programs.iter().any(|p| p.name == program.name), "Two dependencies publish the name {}.", program.name);
                self.programs.push(program.clone());
                self.revisions.insert(id.clone(), receipt.revision);
                self.resolved.insert(id.clone(), (receipt.version, program));
            }
            let (version, program) = &self.resolved[id];
            ensure!(version >= minimum, "Install {id} version {minimum} or later.");
            out.push(program.interface());
        }
        self.visiting.remove(&manifest.id);
        Ok(out)
    }
}

pub fn dependencies(registry: &Registry, draft: &Draft) -> Result<Vec<Arc<Program>>> {
    Ok(Imports::resolve(registry, draft)?.programs)
}

pub fn interfaces(registry: &Registry, draft: &Draft) -> Result<Vec<Interface>> {
    Ok(Imports::resolve(registry, draft)?.interfaces)
}

pub fn compile_with_imports(registry: &Registry, draft: &Draft) -> Result<(Arc<Program>, Vec<Interface>)> {
    let interfaces = interfaces(registry, draft)?;
    let program = Arc::new(draft.effective()?.compile(&interfaces)?);
    Ok((program, interfaces))
}

/// Window startup uses the installed revision without running regression checks.
pub fn compile(registry: &Registry, draft: &Draft) -> Result<Arc<Program>> {
    Ok(compile_with_imports(registry, draft)?.0)
}

/// Compile the source, pictures and layer ranges together. A comparison
/// may need all three, including when the app changes during the review.
pub struct PreparedPreview {
    pub program: Arc<Program>,
    pub dependencies: Vec<Arc<Program>>,
    pub effective: Effective,
}

impl PreparedPreview {
    pub fn new(registry: &Registry, draft: &Draft, fixture: &mut otalk_check::Fixture) -> Result<Self> {
        let imports = Imports::resolve(registry, draft)?;
        let effective = draft.effective()?;
        let program = Arc::new(effective.compile(&imports.interfaces)?);
        registry.check_source_name(&draft.base.manifest.id, &program.name)?;
        fixture.settings.extend(effective.settings.clone());
        Ok(Self { program, dependencies: imports.programs, effective })
    }
}

/// Resolve the dependency graph once. Both the sandbox and the isolated
/// store must use the same versions, even during a concurrent update.
pub fn prepare_preview(registry: &Registry, draft: &Draft, fixture: &mut otalk_check::Fixture) -> Result<(Arc<Program>, Vec<Arc<Program>>)> {
    let PreparedPreview { program, dependencies, .. } = PreparedPreview::new(registry, draft, fixture)?;
    Ok((program, dependencies))
}

/// A package trial can install this source into a new profile. Require
/// the same spec as a regular installation before running any checks.
pub fn prepare_trial(registry: &Registry, draft: &Draft, fixture: &mut otalk_check::Fixture) -> Result<(Arc<Program>, Vec<Arc<Program>>)> {
    let effective = draft.effective()?;
    let (program, imports) = compile_for_checks(registry, draft, &effective)?;
    fixture.settings.extend(effective.settings);
    Ok((program, imports.programs))
}

pub(crate) fn access_digest(effective: &Effective, observed: Option<&LiveInputs>) -> Result<String> {
    // Saved checks start with empty, synthetic records. Ordinary live edits
    // do not change their inputs. Grants and schema changes do.
    // A new layer with no permissions has no effect on access. Its
    // source still contributes to the digest of the checked program.
    let requests: BTreeMap<_, _> = effective.layer_access.iter().filter(|(_, grants)| !grants.is_empty()).collect();
    let access = (&effective.access, requests, observed.map(|o| (&o.schema, &o.grants)));
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(&access)?)))
}

pub(crate) fn options(effective: &Effective, imports: &Imports, observed: Option<&LiveInputs>) -> Result<Options> {
    Ok(Options {
        access: access_digest(effective, observed)?,
        dependency_revisions: imports.revisions.clone(),
        settings: effective.settings.clone(),
        dependencies: imports.programs.clone(),
        kit_api: otalk_package::HOST,
        ..Default::default()
    })
}

// The runner can reuse a proof when only spec.md changed. Check the
// composed rules first, using the same diagnostics as the editor.
pub(crate) fn require_spec(index: &SourceIndex, effective: &Effective) -> Result<()> {
    if let Some(error) = crate::inspect::spec_diagnostics(index, effective).iter().find(|d| d.severity == "error") {
        bail!("Check {}. {}", error.at.file, error.message);
    }
    Ok(())
}

fn compile_for_checks(registry: &Registry, draft: &Draft, effective: &Effective) -> Result<(Arc<Program>, Imports)> {
    let imports = Imports::resolve(registry, draft)?;
    let program = Arc::new(effective.compile(&imports.interfaces)?);
    let locations = crate::inspect::map(&draft.base.manifest.id, &draft.id, &program.source, program.ends, effective);
    require_spec(&SourceIndex::new(&program, &locations), effective)?;
    Ok((program, imports))
}

struct Checking {
    program: Arc<Program>,
    dependencies: Vec<Arc<Program>>,
    job: otalk_check::Job,
    clock: Option<(Instant, Instant)>,
}

fn submit(registry: &Registry, draft: &Draft, effective: &Effective, observed: Option<&LiveInputs>, measure: bool) -> Result<Checking> {
    let began = measure.then(Instant::now);
    let (program, imports) = compile_for_checks(registry, draft, effective)?;
    let clock = began.map(|start| (start, Instant::now()));
    let mut opts = options(effective, &imports, observed)?;
    opts.rerun = draft.expected.is_none();
    let job = Runner::default().submit(program.clone(), opts);
    Ok(Checking { program, job, dependencies: imports.programs, clock })
}

impl Checking {
    fn finish(self, timing: Option<&mut Elapsed>, saving: Option<(Instant, Instant)>) -> Validation {
        let (report, finished) = self.job.wait_with_completion();
        if let (Some((began, compiled)), Some(elapsed)) = (self.clock, timing) {
            elapsed.compile = compiled.duration_since(began);
            elapsed.checks = finished.duration_since(compiled);
            if let Some((start, end)) = saving {
                elapsed.save_overlap = end.min(finished).saturating_duration_since(start);
            }
        }
        Validation { program: self.program, report, dependencies: self.dependencies }
    }
}

pub fn validate(registry: &Registry, draft: &Draft) -> Result<Validation> {
    // An unpacked source check has no installation to observe.
    let observed = if draft.expected.is_some() { registry.observe(&draft.base.manifest.id)? } else { None };
    let checking = submit(registry, draft, &draft.effective()?, observed.as_ref(), false)?;
    registry.check_source_name(&draft.base.manifest.id, &checking.program.name)?;
    Ok(checking.finish(None, None))
}

pub(crate) fn require_pass(report: &Report) -> Result<()> {
    if let Some(issue) = &report.issue {
        bail!("{issue}");
    }
    if let Some(failed) = report.evidence.iter().find(|e| e.status != otalk_check::Status::Passed) {
        let why = failed.actual.as_deref().unwrap_or("The check did not finish.");
        bail!("{} ({}) failed. {why}", failed.name, failed.rule);
    }
    ensure!(report.passed(), "Add an executable check before activating this app.");
    Ok(())
}

/// For a trusted local host. Code activation does not change any grants.
pub fn activate(registry: &Registry, draft: &Draft, actor: &str) -> Result<Receipt> {
    activate_local(registry, draft, actor, None, None, || Ok(()))
}

/// Apply a draft from Registry::read_layers. The registry compares the
/// editor files after checking the draft and again before publication.
pub fn activate_watched(registry: &Registry, draft: &Draft) -> Result<Receipt> {
    require_editor_save(draft)?;
    activate(registry, draft, "editor")
}

fn require_editor_save(draft: &Draft) -> Result<()> {
    ensure!(draft.is_editor_save(), "Read the current layer files before applying an editor save.");
    Ok(())
}

/// Time the same guarded editor save as `activate_watched`.
pub fn activate_watched_measured(registry: &Registry, draft: &Draft) -> Result<(Receipt, Measurements)> {
    require_editor_save(draft)?;
    activate_measured(registry, draft, "editor")
}

/// Check a local approval against the prepared candidate before publication.
/// The registry checks the same live inputs again when it commits.
pub fn activate_reviewed(registry: &Registry, draft: &Draft, actor: &str, review: impl Fn(&Receipt) -> Result<()>) -> Result<Receipt> {
    activate_local(registry, draft, actor, None, Some(&review), || Ok(()))
}

/// Time compilation, checks and activation for the pilot's edit measurements.
pub fn activate_measured(registry: &Registry, draft: &Draft, actor: &str) -> Result<(Receipt, Measurements)> {
    let mut elapsed = Elapsed::default();
    let start = Instant::now();
    let receipt = activate_local(registry, draft, actor, Some(&mut elapsed), None, || Ok(()))?;
    let rest = start.elapsed().saturating_sub(elapsed.compile + elapsed.checks);
    let micros = |duration: Duration| duration.as_micros().try_into().unwrap_or(u64::MAX);
    Ok((receipt, Measurements { compile_us: micros(elapsed.compile), check_us: micros(elapsed.checks), activation_us: micros(rest), save_overlap_us: micros(elapsed.save_overlap) }))
}

pub(crate) fn activate_new(registry: &Registry, draft: &Draft, reserve: &dyn Fn(&Receipt) -> Result<()>, guard: impl FnOnce() -> Result<()>) -> Result<Receipt> {
    activate_local(registry, draft, "authoring create", None, Some(reserve), guard)
}

type Reservation<'a> = &'a dyn Fn(&Receipt) -> Result<()>;

fn activate_local(registry: &Registry, draft: &Draft, actor: &str, timing: Option<&mut Elapsed>, reserve: Option<Reservation<'_>>, guard: impl FnOnce() -> Result<()>) -> Result<Receipt> {
    // These checks run on empty, isolated records. The immutable draft
    // supplies the code and spec. Only its save token changes during a save.
    // Keep failures until the registry can record them on the saved draft.
    let early = draft.can_check_during_save().then(|| -> Result<_> {
        let effective = draft.effective()?;
        let inputs = registry.observe(&draft.base.manifest.id)?;
        let checking = submit(registry, draft, &effective, inputs.as_ref(), timing.is_some())?;
        Ok((checking, inputs))
    });
    let saving = (timing.is_some() && early.is_some()).then(Instant::now);
    activate_verified(registry, draft, actor, reserve, guard, |effective, observed| {
        // The registry read back the saved bytes, compared them to the
        // draft and checked its revision and dependencies before calling us.
        // Dropping an unused job cancels its children.
        let checking = if let Some(attempt) = early {
            let (checking, inputs) = attempt?;
            ensure!(inputs.as_ref() == observed, "The records, schema or grants changed. Run the preview again.");
            checking
        } else {
            submit(registry, draft, effective, observed, timing.is_some())?
        };
        let validation = checking.finish(timing, saving.map(|start| (start, Instant::now())));
        require_pass(&validation.report)?;
        Ok((validation.program, validation.report.inputs))
    })
}

pub(crate) fn activate_checked(
    registry: &Registry,
    draft: &Draft,
    actor: &str,
    reserve: &dyn Fn(&Receipt) -> Result<()>,
    guard: impl FnOnce() -> Result<()>,
    verify: impl FnOnce(&Effective, Option<&LiveInputs>) -> Result<(Arc<Program>, Inputs)>,
) -> Result<Receipt> {
    activate_verified(registry, draft, actor, Some(reserve), guard, verify)
}

fn activate_verified(
    registry: &Registry,
    draft: &Draft,
    actor: &str,
    reserve: Option<Reservation<'_>>,
    guard: impl FnOnce() -> Result<()>,
    verify: impl FnOnce(&Effective, Option<&LiveInputs>) -> Result<(Arc<Program>, Inputs)>,
) -> Result<Receipt> {
    let mut verified = None;
    let check = |effective: &Effective, observed: Option<&LiveInputs>| {
        let (program, inputs) = verify(effective, observed)?;
        let proof = Proof::new(&program);
        verified = Some((program, inputs));
        Ok(proof)
    };
    let candidate = if let Some(reserve) = reserve {
        let candidate = registry.prepare_with_inputs(draft, actor, check)?;
        if let Err(error) = reserve(candidate.receipt()) {
            let _ = registry.cancel(&candidate);
            return Err(error);
        }
        candidate
    } else {
        registry.prepare_for_commit(draft, actor, check)?
    };
    let receipt = registry.commit_checked(&candidate, candidate.inputs(), guard)?;
    if let Some((program, mut inputs)) = verified {
        inputs.revision.clone_from(&receipt.revision);
        // The code decision is durable. Losing this optional index cannot undo it.
        let _ = crate::reviews::Reviews::verified(registry, &receipt.id, &program, &inputs);
    }
    Ok(receipt)
}

/// Compute newly requested access from the resolved code as well as both
/// manifests. New layers cannot reuse the publisher's operations by name.
pub(crate) fn new_access(old: &Program, base: &Effective, new: &Program, candidate: &Effective) -> BTreeSet<String> {
    let mut added: BTreeSet<_> = candidate.access.difference(&base.access).cloned().collect();
    for (layer, accesses) in &candidate.layer_access {
        for access in accesses {
            if !base.layer_access.get(layer).is_some_and(|a| a.contains(access)) {
                added.insert(format!("{layer} requests {access}"));
            }
        }
    }
    for (layer, access) in candidate.layer_uses(new).difference(&base.layer_uses(old)) {
        added.insert(format!("{layer} uses {access}"));
    }
    for lens in &new.lenses {
        if !old.lenses.contains(lens) {
            added.insert(format!("Review the changed mapping for {}", lens.name));
        }
    }
    for need in &new.needs {
        use otalk_lang::access::Access;
        if let Access::Read(kind) | Access::Add(kind) | Access::Change(kind) | Access::Delete(kind) = &need.access {
            let old_lens = old.lenses.iter().find(|l| l.name == *kind);
            let new_lens = new.lenses.iter().find(|l| l.name == *kind);
            if old_lens != new_lens {
                added.insert(format!("Review the changed mapping for {kind}"));
            }
        }

        if !old.needs.iter().any(|prior| prior.access == need.access && otalk_lang::access::covers(prior.fields.as_deref(), need.fields.as_deref())) {
            let mut access = need.access.to_string();
            if let Some(fields) = &need.fields {
                access.push_str(&format!(" ({})", otalk_lang::access::listed(fields)));
            }
            added.insert(access);
        }
    }
    added
}

#[test]
fn the_watcher_refuses_reopened_drafts_and_ordinary_edits() -> Result<()> {
    let root = tempfile::tempdir()?;
    let registry = Registry::new(root.path());
    let install = registry.propose(otalk_package::Package::create("notes", "Notes", "local")?)?;
    registry.activate(&install, "install", |source| Ok(Proof::new(&source.compile(&[])?)))?;
    let watched = registry.read_layers("notes")?;
    assert!(watched.is_editor_save());
    registry.save(&watched, "editor")?;
    let history = registry.history("notes")?;
    for draft in [registry.edit("notes")?, registry.load("notes", &watched.id)?] {
        assert!(activate_watched(&registry, &draft).unwrap_err().to_string().contains("current layer files"));
        assert!(activate_watched_measured(&registry, &draft).unwrap_err().to_string().contains("current layer files"));
        assert_eq!(registry.history("notes")?, history);
    }
    Ok(())
}
