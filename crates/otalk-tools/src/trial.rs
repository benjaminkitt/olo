//! Compile the proposed source, explain its impact and check both versions
//! without granting either one access to live records.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, atomic::Ordering};

use anyhow::{Result, bail, ensure};
use otalk_check::{Expectation, Fixture, Options, Preview, Report, Runner, Status, StopFlag, affected, compare_reports};
use otalk_lang::{Inputs, Problem, Program, SourceIndex, Span};
use otalk_package::{Draft, Effective, LiveInputs, Registry};
use serde_json::{Value, json};

use crate::{
    Event,
    changes::predecessor,
    inspect::{Inspection, map, migrations},
    mapping::Catalog,
    reviews::Reviews,
    validation::{Imports, access_digest, new_access, options},
};

thread_local! {
    static COMPILER: RefCell<otalk_lang::Compiler>=RefCell::default();
}

/// What the host knows about the app's own window. The call takes the program
/// and a way to draw the screen in question.
pub(crate) type Window = dyn Fn(&Program, &dyn Fn() -> Result<Preview>) -> Result<()> + Send + Sync;

/// The runtime draws a screen that a native control can still refuse. Find
/// that before the draft reaches the person.
pub(crate) fn require_window(window: Option<&Window>, program: &Program, screen: &dyn Fn() -> Result<Preview>) -> Result<()> {
    let Some(accepts) = window else { return Ok(()) };
    accepts(program, screen).map_err(|error| anyhow::anyhow!("The app’s window cannot show this draft. {error}"))
}

pub(crate) struct Trial<'a> {
    pub id: &'a str,
    pub registry: &'a Registry,
    pub catalog: &'a Catalog,
    pub window: Option<&'a Window>,
    pub cancel: StopFlag,
    pub notify: &'a dyn Fn(Event),
}

pub(crate) struct ResultSet {
    pub result: Value,
    pub verified: Option<(Arc<Program>, otalk_check::Inputs)>,
    pub access: BTreeSet<String>,
}

impl ResultSet {
    fn invalid(issues: Value) -> Self {
        Self { result: json!({"valid":false,"diagnostics":issues}), verified: None, access: BTreeSet::new() }
    }
}

impl Trial<'_> {
    pub fn running(&self) -> Result<()> {
        ensure!(!self.cancel.load(Ordering::Relaxed), "The request was canceled.");
        Ok(())
    }

    pub fn checks(&self, program: Arc<Program>, mut opts: Options, phase: &str) -> Report {
        opts.cancel = self.cancel.clone();
        opts.schemas = self.catalog.hashes(&program);
        let job = Runner::default().submit(program, opts);
        for progress in &job.progress {
            (self.notify)(Event { request: self.id.into(), phase: phase.into(), rule: Some(progress.rule), done: progress.done, total: progress.total });
        }
        job.wait()
    }

    pub fn evaluate(&self, live: &Draft, draft: &Draft, effective: &Effective, expect: &[Expectation], observed: Option<&LiveInputs>) -> Result<ResultSet> {
        self.running()?;
        let app = &draft.base.manifest.id;
        let imports = Imports::resolve(self.registry, draft)?;
        let inputs = Inputs { app: &effective.source, checks: &effective.checks, others: &imports.interfaces, ..Default::default() };
        let (result, reuse) = COMPILER.with_borrow_mut(|compiler| {
            let result = compiler.cancellable(inputs, || self.cancel.load(Ordering::Relaxed));
            (result, compiler.stats.clone())
        });
        self.running()?;
        let program = match result {
            Ok(p) => Arc::new(p),
            Err(failed) => {
                let locations = map(app, &draft.id, &failed.source, failed.checks_from, effective);
                return Ok(ResultSet::invalid(json!(failed.diagnostics(&locations))));
            }
        };
        let locations = map(app, &draft.id, &program.source, program.ends, effective);
        if let Err(error) = effective.verify(&program) {
            let Some(issue) = error.downcast_ref::<otalk_package::LayerProblem>() else { return Err(error) };
            return Ok(ResultSet::invalid(json!([issue.problem.diagnostic(&locations)])));
        }
        self.registry.check_source_name(app, &program.name)?;
        let index = SourceIndex::new(&program, &locations);
        let mut diagnostics = crate::inspect::spec_diagnostics(&index, effective);
        if diagnostics.iter().any(|d| d.severity == "error") {
            return Ok(ResultSet::invalid(json!(diagnostics)));
        }
        self.running()?;
        let previous = Inspection::new(self.registry, app, live)?;
        let old = &previous.program;
        let access = new_access(old, &previous.effective, &program, effective);
        let breaking = if old.offers.is_empty() { vec![] } else { old.interface().breaking_changes(&program.interface()) };
        let mut affected_apps = BTreeMap::new();
        let mut issues = Vec::new();
        if !breaking.is_empty() {
            for caller in self.registry.consumers(app)? {
                let offers: Vec<_> = breaking.iter().filter(|c| caller.offers.contains(&c.name)).map(|c| c.name.as_str()).collect();
                if !offers.is_empty() {
                    issues.push(format!("{} uses {}. Keep the existing offers or update the caller first.", caller.id, offers.join(", ")));
                    affected_apps.insert(caller.id, offers);
                }
            }
        }
        let mut old_opts = options(&previous.effective, &previous.imports, observed)?;
        old_opts.revision = live.expected.clone().unwrap_or_default();
        old_opts.schemas = self.catalog.hashes(old);
        let mut new_opts = options(effective, &imports, observed)?;
        new_opts.revision = draft.id.clone();
        new_opts.schemas = self.catalog.hashes(&program);
        let changes = affected(old, &old_opts, &program, &new_opts);
        // An action can keep its name after an author replaces its ID.
        let mut prior: BTreeMap<_, _> = previous.index.definitions.iter().map(|d| (&d.id, &d.fingerprint)).collect();
        let modified: Vec<_> = index.definitions.iter().filter(|d| prior.remove(&d.id) != Some(&d.fingerprint)).map(|d| &d.id).collect();
        let removed: Vec<_> = previous.index.definitions.iter().filter(|d| prior.contains_key(&d.id)).map(|d| &d.id).collect();
        // Report the scope of the edit without inspecting anyone's grants.
        // A source edit can leave the list of requested fields unchanged
        // while still requiring a fresh review of those fields.
        let recheck = !program.needs.is_empty()
            && (previous.effective.base_sha256 != effective.base_sha256
                || (previous.effective.grant_sha256 != effective.grant_sha256
                    && effective.layer_uses(&program).iter().any(|(layer, _)| previous.effective.grant_sha256.get(*layer) != effective.grant_sha256.get(*layer))));
        // A disabled layer remains editable. Its changes are saved with
        // the draft, but its source and checks are outside the program.
        let unchecked_layers: Vec<_> = draft.layers.iter().filter(|layer| draft.disabled.contains(&layer.info().id) && !live.layers.contains(layer)).map(|layer| &layer.info().id).collect();
        let mut summary = json!({"build":reuse,"affected":changes,"affected_apps":affected_apps,"offer_changes":breaking,
            "new_access":access,"requires_approval":!access.is_empty(),"recheck_access":recheck,"migrations":migrations(old,&program),
            "modified":modified,"removed":removed,"layers":effective.order,"settings":effective.settings,
            "unchecked_layers":unchecked_layers,"layers_plan":live.resolved_layer_summary(draft,&previous.effective,effective)});
        let after = self.checks(program.clone(), new_opts, "draft");
        self.running()?;
        // A bad view can stop every check at the same control. Map
        // each distinct app error once, using the draft's source map.
        let mut seen = BTreeSet::new();
        for evidence in &after.evidence {
            let (Status::Inconclusive, Some([start, end]), Some(message)) = (evidence.status, evidence.span, evidence.actual.as_deref()) else { continue };
            if start < end && end as usize <= program.ends && seen.insert((start, end, message)) {
                diagnostics.push(Problem::new(Span { start, end }, message).diagnostic(&locations));
            }
        }
        let baseline = if effective.checks == previous.effective.checks {
            old.clone()
        } else {
            let earlier = predecessor(old, &effective.source, &effective.checks);
            let inputs = Inputs { app: &earlier.source, checks: &effective.checks, others: &previous.imports.interfaces, ..Default::default() };
            match otalk_lang::compile(inputs) {
                Ok(p) => Arc::new(p),
                Err(failed) => {
                    let base = map(app, &old_opts.revision, &old.source, old.ends, &previous.effective);
                    let locate = |at| earlier.locate(at, &base, &locations, program.ends);
                    diagnostics.extend(failed.problems.iter().map(|problem| problem.diagnostic_with(locate)));
                    let mut result = ResultSet::invalid(json!(diagnostics));
                    result.result["summary"] = summary;
                    result.result["report"] = json!(after);
                    issues.push("The new checks could not run on the previous revision. Repair their setup.".into());
                    result.result["issues"] = json!(issues);
                    return Ok(result);
                }
            }
        };
        let before = self.checks(baseline, old_opts, "base");
        let mut comparison = compare_reports(before, after, expect);
        // Manage Layers can supply the expected differences when putting
        // back an unchanged, checked layer. The ordinary batch still has
        // to name each assertion and prove that the draft reached it.
        if expect.is_empty()
            && access.is_empty()
            && issues.is_empty()
            && let Some(layer) = self.restored_layer(live, draft, effective, &program, observed, &comparison)
        {
            summary["restore_layer"] = json!(layer);
        }
        comparison.issues.extend(issues);
        if comparison.passed() {
            let opening = || {
                let fixture = Fixture { settings: effective.settings.clone(), ..Default::default() };
                otalk_check::preview_with(program.clone(), &fixture, &[], &imports.programs, self.cancel.clone())
            };
            if let Err(refused) = require_window(self.window, &program, &opening) {
                self.running()?;
                comparison.issues.push(refused.to_string());
            }
        }
        let valid = comparison.passed();
        let result = json!({"valid":valid,"diagnostics":diagnostics,"summary":summary,"report":comparison.after,
            "before":comparison.before,"issues":comparison.issues});
        Ok(ResultSet { result, verified: valid.then_some((program, comparison.after.inputs)), access })
    }

    fn restored_layer<'a>(&self, live: &'a Draft, draft: &'a Draft, effective: &Effective, program: &Program, observed: Option<&LiveInputs>, comparison: &otalk_check::Comparison) -> Option<&'a str> {
        let (before, after) = (&comparison.before, &comparison.after);
        let mut changed = live.disabled.symmetric_difference(&draft.disabled);
        let layer = changed.next()?;
        if changed.next().is_some() || !live.disabled.contains(layer) || live.base != draft.base || live.layers != draft.layers || live.settings != draft.settings {
            return None;
        }
        if !after.passed() || before.issue.is_some() || before.evidence.len() != after.evidence.len() {
            return None;
        }
        let mut failed = false;
        for (old, new) in before.evidence.iter().zip(&after.evidence) {
            if old.status == Status::Passed {
                continue;
            }
            if old.status != Status::Failed || old.assertion.is_none() || old.span.is_none() || effective.layer_at(new.starts_at as usize) != Some(layer) {
                return None;
            }
            failed = true;
        }
        if !failed {
            return None;
        }
        let app = &live.base.manifest.id;
        let (revision, prior_inputs) = self.registry.before_disabling(app, live.expected.as_deref()?, layer).ok()??;
        let mut inputs = after.inputs.clone();
        inputs.revision = revision;
        // Each live activation advances the store's schema counter, even
        // for DeskCalc. For an app with no record types or operations,
        // look up its earlier pass at that counter. Both replays above
        // and the final Apply still run against the current inputs.
        if let Some(current) = observed
            && current.grants == prior_inputs.grants
            && program.needs.is_empty()
            && program.brings.is_empty()
            && program.lenses.is_empty()
            && inputs.dependencies.is_empty()
        {
            inputs.access = access_digest(effective, Some(&prior_inputs)).ok()?;
        }
        let prior = Reviews::current(self.registry, app, &inputs).ok()?;
        after.evidence.iter().all(|e| prior.replay.get(&e.rule) == Some(&Status::Passed)).then_some(layer)
    }

    pub fn approved(&self, live: &Draft, draft: &Draft, effective: &Effective, expect: &[Expectation], observed: Option<&LiveInputs>) -> Result<(Arc<Program>, otalk_check::Inputs)> {
        let trial = self.evaluate(live, draft, effective, expect, observed)?;
        self.running()?;
        if !trial.access.is_empty() {
            bail!("The request adds access. Review it with the person who owns this profile.");
        }
        trial.verified.ok_or_else(|| anyhow::anyhow!("The draft did not pass its checks. Inspect the batch results and repair it."))
    }
}
