//! Keep one small record of an unfinished first frame. A crash can leave
//! this marker behind. Successful starts clear only their own attempt.

use crate::profile::{self, Profile};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{io::Read, path::PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attempt {
    pub revision: String,
    pub count: u32,
    serial: u64,
    #[serde(default)]
    launches: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    action: Option<Action>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    Notice,
    Clipboard,
    AppRequest,
    Records,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Action {
    operation: Operation,
    submitted: bool,
}

fn path(profile: &Profile, id: &str) -> Result<PathBuf> {
    profile.registry().active_path(id)?;
    Ok(profile.root.join(id).join("starting.json"))
}

pub fn pending(profile: &Profile, id: &str) -> Result<Option<Attempt>> {
    let file = path(profile, id)?;
    if !file.try_exists()? {
        return Ok(None);
    }
    let mark: Attempt = serde_json::from_slice(&profile::read(&file, 512)?).context("Unreadable startup marker. Check starting.json.")?;
    ensure!(mark.revision.len() == 64 && mark.revision.bytes().all(|c| c.is_ascii_hexdigit()), "Invalid revision in starting.json.");
    Ok(Some(mark))
}

impl Attempt {
    pub fn acknowledgement(&self, id: &str) -> Option<[String; 3]> {
        self.action.as_ref().map(|_| ["acknowledge-start".into(), id.into(), self.serial.to_string()])
    }

    pub fn start(profile: &Profile, id: &str, probe: bool) -> Result<Self> {
        let lock = profile.lock(&format!("starting-{id}"))?;
        lock.lock()?;
        let current = profile.registry().status(id)?;
        ensure!(current.installed && current.enabled, "{id} is disabled or no longer installed.");
        let previous = pending(profile, id)?;
        if probe && previous.is_some() {
            let host = profile.lock(&format!("host-0-{id}"))?;
            ensure!(host.try_lock().is_ok(), "Wait for the first frame of {id} before running a probe.");
        }
        if let Some(old) = previous.as_ref().filter(|p| p.action.is_some()) {
            anyhow::bail!("Check the last startup action with diagnose {id}. After checking the result, run acknowledge-start {id} {}. Safe start blocks startup writes.", old.serial);
        }
        let previous = previous.filter(|attempt| attempt.revision == current.revision);
        let count = previous.as_ref().map_or(1, |p| p.count.saturating_add(1));
        let prior_launches = previous.as_ref().map_or(0, |p| p.launches.unwrap_or(p.count));
        ensure!(probe || prior_launches < 2, "{id} failed to open twice at {}. Use open {id} --safe to skip personal layers. After repair run probe {id} to check this revision.", current.revision);
        // A late callback can outlive the removal of its marker. A counter
        // that resets on success would identify the next launch as its own.
        let mut bytes = [0; 8];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
        let attempt = Self { revision: current.revision, count, serial: u64::from_le_bytes(bytes), launches: Some(prior_launches.saturating_add(u32::from(!probe))), action: None };
        profile::replace(&path(profile, id)?, &serde_json::to_vec(&attempt)?)?;
        Ok(attempt)
    }

    /// Only the operation category crosses a crash. No arguments, record
    /// values, clipboard contents or other app names appear in diagnostics.
    pub fn dispatch(profile: &Profile, id: &str, revision: &str, operation: Operation) -> Result<Option<Self>> {
        let lock = profile.lock(&format!("starting-{id}"))?;
        lock.lock()?;
        let Some(mut attempt) = pending(profile, id)? else { return Ok(None) };
        ensure!(attempt.action.is_none(), "A startup action may already have run. Check diagnose {id} before retrying.");
        let current = profile.registry().status(id)?;
        ensure!(current.revision == revision && current.enabled && current.installed, "The app changed before its startup action could run.");
        if current.revision != attempt.revision {
            // A bad first picture may have sent this same window back to
            // its working version without a new process or launch.
            ensure!(current.decision.phase == otalk_package::Phase::Reverted && current.decision.revision.as_ref() == Some(&attempt.revision), "This launch belongs to another revision.");
            attempt.revision = current.revision;
            attempt.count = 1;
            attempt.launches = Some(1);
        }
        attempt.action = Some(Action { operation, submitted: false });
        profile::replace(&path(profile, id)?, &serde_json::to_vec(&attempt)?)?;
        Ok(Some(attempt))
    }

    pub fn submitted(mut self, profile: &Profile, id: &str) -> Result<()> {
        let lock = profile.lock(&format!("starting-{id}"))?;
        lock.lock()?;
        ensure!(pending(profile, id)?.as_ref() == Some(&self), "The startup action has no matching receipt. Check diagnose {id}.");
        self.action.as_mut().context("Missing startup action.")?.submitted = true;
        profile::replace(&path(profile, id)?, &serde_json::to_vec(&self)?)
    }

    /// Closing the access panel before the first view is a clean quit.
    /// Only a real first frame may clear a submitted action.
    pub fn cancel_idle(&self, profile: &Profile, id: &str) -> Result<()> {
        self.finish(profile, id, false)
    }

    pub fn presented(&self, profile: &Profile, id: &str) -> Result<()> {
        self.finish(profile, id, true)
    }

    fn finish(&self, profile: &Profile, id: &str, presented: bool) -> Result<()> {
        let lock = profile.lock(&format!("starting-{id}"))?;
        lock.lock()?;
        if let Some(mark) = pending(profile, id)?
            && mark.serial == self.serial
            && mark.action.is_none_or(|action| presented && action.submitted)
        {
            clear(profile, id)?;
        }
        Ok(())
    }
}

fn clear(profile: &Profile, id: &str) -> Result<()> {
    std::fs::remove_file(path(profile, id)?)?;
    std::fs::File::open(profile.root.join(id))?.sync_all()?;
    Ok(())
}

pub fn acknowledge(profile: &Profile, id: &str, serial: u64) -> Result<()> {
    profile.registry().active_path(id)?;
    let _lease = crate::desktop::lease(profile, id, true)?;
    let lock = profile.lock(&format!("starting-{id}"))?;
    lock.lock()?;
    ensure!(pending(profile, id)?.is_some_and(|a| a.serial == serial && a.action.is_some()), "The startup receipt changed. Run diagnose {id} again.");
    clear(profile, id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_frames_and_failed_probes_cannot_change_a_later_launch() -> Result<()> {
        let home = tempfile::tempdir()?;
        let profile = Profile::new(Some(&home.path().join("apps")))?;
        let reg = profile.registry();
        let draft = reg.propose(otalk_examples::hours_release(3)?)?;
        otalk_tools::activate(&reg, &draft, "test")?;
        for _ in 0..3 {
            Attempt::start(&profile, "hours", false)?.cancel_idle(&profile, "hours")?;
            assert!(pending(&profile, "hours")?.is_none());
        }
        let first = Attempt::start(&profile, "hours", false)?;
        first.presented(&profile, "hours")?;
        let second = Attempt::start(&profile, "hours", false)?;
        first.presented(&profile, "hours")?;
        first.cancel_idle(&profile, "hours")?;
        assert_eq!(pending(&profile, "hours")?, Some(second.clone()));
        second.presented(&profile, "hours")?;
        for _ in 0..3 {
            Attempt::start(&profile, "hours", true)?;
        }
        Attempt::start(&profile, "hours", false)?;
        Attempt::start(&profile, "hours", false)?;
        assert!(Attempt::start(&profile, "hours", false).is_err());
        Attempt::start(&profile, "hours", true)?.presented(&profile, "hours")?;
        assert!(pending(&profile, "hours")?.is_none());
        let launch = Attempt::start(&profile, "hours", false)?;
        let action = Attempt::dispatch(&profile, "hours", &launch.revision, Operation::Notice)?.unwrap();
        launch.presented(&profile, "hours")?;
        assert!(Attempt::start(&profile, "hours", true).is_err());
        assert!(Attempt::dispatch(&profile, "hours", &launch.revision, Operation::Notice).is_err());
        assert!(acknowledge(&profile, "hours", first.serial).is_err());
        action.submitted(&profile, "hours")?;
        launch.cancel_idle(&profile, "hours")?;
        assert!(pending(&profile, "hours")?.unwrap().action.unwrap().submitted);
        assert!(Attempt::start(&profile, "hours", false).is_err());
        acknowledge(&profile, "hours", launch.serial)?;
        let fresh = Attempt::start(&profile, "hours", false)?;
        Attempt::dispatch(&profile, "hours", &fresh.revision, Operation::Records)?.unwrap().submitted(&profile, "hours")?;
        fresh.presented(&profile, "hours")?;
        assert!(pending(&profile, "hours")?.is_none());
        Ok(())
    }

    #[test]
    fn only_the_recovered_base_can_finish_an_abandoned_launch() -> Result<()> {
        let home = tempfile::tempdir()?;
        let profile = Profile::new(Some(&home.path().join("apps")))?;
        let registry = profile.registry();
        let draft = registry.propose(otalk_package::Package::create("counter", "Counter", "test")?)?;
        let original = otalk_tools::activate(&registry, &draft, "install")?;
        registry.rendered("counter", &original.revision, true)?;
        let mut next = registry.edit("counter")?;
        next.base.files.get_mut("app.otalk").unwrap().extend_from_slice(b"\n// New build\n");
        let broken = otalk_tools::activate(&registry, &next, "edit")?;
        let launch = Attempt::start(&profile, "counter", false)?;
        registry.rendered("counter", &broken.revision, false)?;
        assert!(Attempt::dispatch(&profile, "counter", &broken.revision, Operation::Records).is_err());
        let action = Attempt::dispatch(&profile, "counter", &original.revision, Operation::Records)?.unwrap();
        assert_eq!(action.revision, original.revision);
        action.submitted(&profile, "counter")?;
        launch.presented(&profile, "counter")?;
        assert!(pending(&profile, "counter")?.is_none());
        Ok(())
    }
}
