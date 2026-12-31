//! Isolated regression checks and before-and-after previews for otalk.
//!
//! Use [Runner::submit] to keep a window responsive. Use [run] from a worker
//! or command-line client to wait for all the checks in source order.

#![forbid(unsafe_code)]

mod host;
mod preview;
mod runner;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, atomic::AtomicBool};
use std::time::Duration;

use otalk_lang::{Program, SourceIndex, SourceMap};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub use host::{Proposal, Recorder, edit, interactive, mutation, query, query_with};
pub use preview::{Fixture, Preview, PreviewStepError, Step, interactive_example, interactive_example_with_effects, preview, preview_example_with, preview_with, settings};
pub use runner::{Job, Progress, Runner, run};

pub type StopFlag = Arc<AtomicBool>;

/// These inputs come from the trusted host. A saved check always starts
/// without records, open documents, clipboard contents or private windows.
#[derive(Clone)]
pub struct Options {
    pub revision: String,
    pub seed: u64,
    pub clock: i64,
    pub timezone: String,
    pub settings: BTreeMap<String, Value>,
    pub dependencies: Vec<Arc<Program>>,
    pub kit_api: u32,
    pub schemas: BTreeMap<String, String>,
    /// Digest of the access the host will check for this revision.
    pub access: String,
    pub dependency_revisions: BTreeMap<String, String>,
    pub rules: Vec<String>,
    pub timeout: Duration,
    pub rerun: bool,
    pub cancel: StopFlag,
}

impl Default for Options {
    fn default() -> Self {
        let fixture = Fixture::default();
        Self {
            revision: String::new(),
            seed: fixture.seed,
            clock: fixture.clock,
            timezone: fixture.timezone,
            settings: BTreeMap::new(),
            dependencies: Vec::new(),
            kit_api: 1,
            schemas: BTreeMap::new(),
            access: String::new(),
            dependency_revisions: BTreeMap::new(),
            rules: Vec::new(),
            timeout: Duration::from_secs(30),
            rerun: false,
            cancel: StopFlag::default(),
        }
    }
}

/// The source digest also covers checks and generated code. Hash the whole
/// imported app so edits to an offered function invalidate the result.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Inputs {
    pub source: String,
    pub checks_from: usize,
    pub access: String,
    pub dependency_revisions: BTreeMap<String, String>,
    pub revision: String,
    pub seed: u64,
    pub clock: i64,
    pub timezone: String,
    pub settings: BTreeMap<String, Value>,
    pub dependencies: Vec<(String, String)>,
    pub imports: Vec<String>,
    pub kit_api: u32,
    pub schemas: BTreeMap<String, String>,
}

fn digest(p: &Program) -> String {
    hex::encode(Sha256::digest(p.source.as_bytes()))
}

impl Inputs {
    /// Resolve all inputs that can affect the result of a check.
    pub fn new(p: &Program, options: &Options) -> Self {
        let source = digest(p);
        let revision = if options.revision.is_empty() { source.clone() } else { options.revision.clone() };
        Self {
            source,
            checks_from: p.ends,
            access: options.access.clone(),
            dependency_revisions: options.dependency_revisions.clone(),
            revision,
            seed: options.seed,
            clock: options.clock,
            timezone: options.timezone.clone(),
            settings: options.settings.clone(),
            kit_api: options.kit_api,
            schemas: options.schemas.clone(),
            dependencies: options.dependencies.iter().map(|p| (p.name.to_string(), digest(p))).collect(),
            imports: p.dependencies.iter().map(ToString::to_string).collect(),
        }
    }
}

/// A narrowed set is useful for interactive feedback. Publication can still
/// run the whole suite. A missing graph edge must never skip verification.
#[derive(Debug, Clone, Serialize)]
pub struct Affected {
    pub rules: BTreeSet<String>,
    pub reason: String,
    pub all: bool,
}

pub fn affected(before: &Program, old: &Options, after: &Program, new: &Options) -> Affected {
    let left = Inputs::new(before, old);
    let right = Inputs::new(after, new);
    let all = |reason: &str| Affected { rules: after.checks.iter().map(|c| c.line.to_string()).collect(), reason: reason.into(), all: true };
    if left.dependency_revisions != right.dependency_revisions
        || left.dependencies != right.dependencies
        || left.imports != right.imports
        || left.kit_api != right.kit_api
        || left.schemas != right.schemas
    {
        return all("An imported app, the kit API or a provider schema changed.");
    }
    if left.access != right.access {
        return all("The requested or granted access changed.");
    }
    if left.settings != right.settings || left.seed != right.seed || left.clock != right.clock || left.timezone != right.timezone {
        return all("The settings or the fixture changed.");
    }
    let index = |p: &Program| SourceIndex::new(p, &SourceMap::new(&p.name, "", &p.source, p.ends));
    let prior = index(before);
    let current = index(after);
    if left.source != right.source && (prior.rules.is_empty() || current.rules.is_empty() || after.checks.iter().any(|c| current.rules.get(c.line.as_ref()).is_none_or(|r| r.definitions.is_empty()))) {
        return all("Some checks have no mapped definitions.");
    }
    let selected = current.affected_checks(&prior);
    if left.source != right.source && selected.is_empty() {
        return all("The dependency graph did not account for the edit.");
    }
    Affected { rules: selected.into_iter().map(|i| after.checks[i].line.to_string()).collect(), reason: "The compiler traced the change to these rules.".into(), all: false }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Passed,
    Failed,
    Inconclusive,
    Cancelled,
    TimedOut,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Evidence {
    pub rule: String,
    pub name: String,
    pub check: String,
    /// Absolute byte offset, used to compare assertion sites after the app source changes.
    pub starts_at: u32,
    pub status: Status,
    pub trace: Vec<String>,
    pub effects: Vec<Proposal>,
    /// Only a failed expect instruction supplies an assertion.
    pub assertion: Option<String>,
    pub actual: Option<String>,
    pub span: Option<[u32; 2]>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Report {
    pub inputs: Inputs,
    pub evidence: Vec<Evidence>,
    pub issue: Option<String>,
    pub cached: bool,
}

impl Report {
    pub fn passed(&self) -> bool {
        self.issue.is_none() && !self.evidence.is_empty() && self.evidence.iter().all(|e| e.status == Status::Passed)
    }
}

/// Supply the expression after `expect`, without the keyword or a custom message.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Expectation {
    pub rule: String,
    pub name: String,
    pub assertion: String,
}

#[derive(Debug, Serialize)]
pub struct Comparison {
    pub before: Report,
    pub after: Report,
    pub issues: Vec<String>,
}

impl Comparison {
    pub fn passed(&self) -> bool {
        self.issues.is_empty() && self.after.passed()
    }
}

/// Compile the same checks against each revision before calling this.
/// An empty list requires every example to pass on both versions.
pub fn compare(before: Arc<Program>, after: Arc<Program>, options: &Options, required: &[Expectation]) -> Comparison {
    let mut old = options.clone();
    old.revision.clear();
    compare_with(before, &old, after, options, required)
}

pub fn compare_with(before: Arc<Program>, old: &Options, after: Arc<Program>, new: &Options, required: &[Expectation]) -> Comparison {
    let runner = Runner::default();
    let first = runner.submit(before, old.clone());
    let second = runner.submit(after, new.clone());
    compare_reports(first.wait(), second.wait(), required)
}

pub fn compare_reports(before: Report, after: Report, required: &[Expectation]) -> Comparison {
    let mut issues = Vec::new();
    if let Some(problem) = &before.issue {
        issues.push(problem.clone());
    }
    if before.inputs.seed != after.inputs.seed || before.inputs.clock != after.inputs.clock || before.inputs.timezone != after.inputs.timezone {
        issues.push("Use the same clock and seed in both runs.".into());
    }
    let mut missing: BTreeSet<_> = required.iter().collect();
    let mut names = BTreeSet::new();
    if before.evidence.len() != after.evidence.len() {
        issues.push("The two runs have different check counts.".into());
    }
    for (a, b) in before.evidence.iter().zip(&after.evidence) {
        if a.check != b.check || a.rule != b.rule || a.name != b.name {
            issues.push(format!("Use the same check for “{}” on both revisions.", b.name));
            continue;
        }
        if !names.insert((&a.rule, &a.name)) {
            issues.push(format!("Give each check for “{}” a distinct name.", a.rule));
            continue;
        }
        match a.status {
            Status::Passed => (),
            Status::Failed if missing.remove(&Expectation { rule: a.rule.clone(), name: a.name.clone(), assertion: a.assertion.clone().unwrap_or_default() }) => {
                if let Some([from, to]) = a.span {
                    let shift = i64::from(b.starts_at) - i64::from(a.starts_at);
                    let site = format!("expect at bytes {}..{}", i64::from(from) + shift, i64::from(to) + shift);
                    if !b.trace.contains(&site) {
                        issues.push(format!("The new revision skipped the assertion in “{}”.", b.name));
                    }
                }
            }
            Status::Failed => issues.push(format!("An unexpected assertion failed in “{}” on the previous revision.", a.name)),
            _ => issues.push(format!("“{}” did not reach a verdict on the previous revision.", a.name)),
        }
    }
    for item in missing {
        issues.push(format!("“{}” must fail on the previous revision at “{}”.", item.name, item.assertion));
    }
    Comparison { before, after, issues }
}
