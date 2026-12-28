//! Keep local observations apart from executable results. The package and
//! layer exporters never see these files.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::PathBuf;

use anyhow::{Result, ensure};
use otalk_check::{Inputs, Report, Status};
use otalk_lang::Program;
use otalk_package::{Event, Phase, Registry};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    ReviewKind,
    client::{private, read, save},
};

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Reviews {
    #[serde(default)]
    inputs: Option<String>,
    pub replay: BTreeMap<String, Status>,
    // A changed dependency invalidates the current verdict. Keep the
    // historical fact that this revision passed the rule's checks.
    #[serde(default)]
    verified: BTreeSet<String>,
    pub reports: Vec<Review>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Review {
    pub rule: String,
    kind: ReviewKind,
    note: String,
}

fn path(registry: &Registry, app: &str, revision: &str) -> Result<PathBuf> {
    ensure!(revision.len() == 64 && revision.bytes().all(|b| b.is_ascii_hexdigit()), "Unknown revision.");
    let dir = registry.active_path(app)?.with_file_name("reviews");
    if dir.try_exists()? {
        ensure!(dir.symlink_metadata()?.is_dir(), "Use a real directory for check reports.");
    }
    Ok(dir.join(format!("{revision}.json")))
}

impl Reviews {
    fn load(registry: &Registry, app: &str, revision: &str) -> Result<Self> {
        let path = path(registry, app, revision)?;
        let mut reviews: Self = if path.try_exists()? { serde_json::from_slice(&read(&path)?)? } else { Self::default() };
        // Older reports only recorded the latest replay.
        reviews.remember_passes();
        Ok(reviews)
    }

    fn remember_passes(&mut self) {
        self.verified.extend(self.replay.iter().filter(|(_, status)| **status == Status::Passed).map(|(id, _)| id.clone()));
    }

    pub fn last_verified<'a>(&self, registry: &Registry, app: &str, revision: &str, rules: impl Iterator<Item = &'a str>, history: Option<&[Event]>) -> Result<BTreeMap<String, String>> {
        let mut found = BTreeMap::new();
        let mut missing = BTreeSet::new();
        for id in rules {
            if self.verified.contains(id) {
                found.insert(id.into(), revision.into());
            } else {
                missing.insert(id);
            }
        }
        if missing.is_empty() {
            return Ok(found);
        }
        let earlier;
        let events = match history {
            Some(events) => events,
            None => {
                earlier = registry.history(app)?;
                &earlier
            }
        };
        // A draft can be checked without ever being published. Only look
        // for older passes in revisions that became active.
        for event in events.iter().rev().filter(|e| e.phase == Phase::Active) {
            let Some(id) = event.revision.as_deref().filter(|id| *id != revision) else { continue };
            let Ok(older) = Self::load(registry, app, id) else { continue };
            for rule in &older.verified {
                if missing.remove(rule.as_str()) {
                    found.insert(rule.clone(), id.into());
                }
            }
            if missing.is_empty() {
                break;
            }
        }
        Ok(found)
    }

    // The revision covers this app's source. Imported implementations and
    // provider schemas can change without producing a new local revision.
    fn select(&mut self, inputs: &Inputs) -> Result<()> {
        let key = hex::encode(Sha256::digest(serde_json::to_vec(inputs)?));
        if self.inputs.as_ref() != Some(&key) {
            self.replay.clear();
            self.inputs = Some(key);
        }
        Ok(())
    }

    pub fn current(registry: &Registry, app: &str, inputs: &Inputs) -> Result<Self> {
        let mut reviews = Self::load(registry, app, &inputs.revision)?;
        reviews.select(inputs)?;
        Ok(reviews)
    }

    fn update(registry: &Registry, app: &str, revision: &str, change: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        let path = path(registry, app, revision)?;
        let parent = path.parent().expect("review path under an app");
        private(parent)?;
        let lock = File::open(parent)?;
        lock.lock()?;
        let mut reviews = Self::load(registry, app, revision)?;
        change(&mut reviews)?;
        reviews.remember_passes();
        save(&path, &serde_json::to_vec(&reviews)?)
    }

    /// Activation already required a complete passing suite. Retain a small
    /// index that a source editor can rebuild by rerunning the checks.
    pub fn verified(registry: &Registry, app: &str, program: &Program, inputs: &Inputs) -> Result<()> {
        Self::update(registry, app, &inputs.revision, |r| {
            r.select(inputs)?;
            for c in &program.checks {
                r.replay.insert(c.line.to_string(), Status::Passed);
            }
            Ok(())
        })
    }

    pub fn rerun(registry: &Registry, app: &str, report: &Report) -> Result<()> {
        // A cancelled suite can miss later checks for a rule that has
        // already passed its first assertion.
        if report.issue.is_some() || report.evidence.iter().any(|row| matches!(row.status, Status::Cancelled | Status::TimedOut)) {
            return Ok(());
        }
        let mut outcomes = BTreeMap::new();
        for row in &report.evidence {
            let status = outcomes.entry(row.rule.clone()).or_insert(Status::Passed);
            if row.status != Status::Passed {
                *status = row.status;
            }
        }
        Self::update(registry, app, &report.inputs.revision, |r| {
            r.select(&report.inputs)?;
            r.replay.extend(outcomes);
            Ok(())
        })
    }

    pub fn record(registry: &Registry, app: &str, revision: &str, kind: ReviewKind, rule: &str, note: &str) -> Result<()> {
        ensure!(!note.trim().is_empty() && note.len() <= 2048, "Describe the problem in up to 2048 bytes.");
        Self::update(registry, app, revision, |r| {
            ensure!(r.reports.len() < 256, "This revision already has 256 reports.");
            r.reports.push(Review { rule: rule.into(), kind, note: note.into() });
            Ok(())
        })
    }
}
