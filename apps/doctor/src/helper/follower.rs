//! Keep the running power follower's files until its replacement starts.
//! All other steps retain Doctor's normal partial Undo behavior.

use crate::fix::{Inverse, Step, UnitAction};
use olo_system::gpu_tuning::{FOLLOWER_PROGRAM, FOLLOWER_SERVICE, FOLLOWER_UNIT_PATH};
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy)]
pub(super) enum Action {
    Active,
    Restart,
    AfterRestart,
    Reload,
    Start,
}

pub(super) fn manage(action: Action) -> Result<bool, String> {
    use olo_system::systemd;
    let name = FOLLOWER_SERVICE;
    match action {
        Action::Active | Action::AfterRestart => {}
        Action::Restart => systemd::restart(name).map_err(|e| e.to_string())?,
        Action::Reload => return systemd::reload().map(|_| true).map_err(|e| e.to_string()),
        Action::Start => systemd::start_stop(name, true).map_err(|e| e.to_string())?,
    }
    let (state, sub) = systemd::active_and_sub_state(name).map_err(|e| e.to_string())?;
    activity(action, &state, &sub)
}

fn activity(action: Action, state: &str, sub: &str) -> Result<bool, String> {
    match state {
        "active" | "reloading" => Ok(true),
        "inactive" | "failed" => Ok(false),
        // Only a retry of this replacement proves that its start failed.
        "activating" if matches!(action, Action::Restart | Action::AfterRestart) && sub == "auto-restart" => Ok(false),
        state => Err(format!("{FOLLOWER_SERVICE} is {state} ({sub})")),
    }
}

fn restart(s: &Step) -> bool {
    matches!(s, Step::Unit { name, action: UnitAction::Restart } if name == FOLLOWER_SERVICE)
}

fn target(s: &Step) -> Option<&Path> {
    match s {
        Step::CopyFile { to, .. } => Some(to),
        Step::WriteFile { path, .. } => Some(path),
        _ => None,
    }
}

type Version = (u64, u64, i64, i64);

fn version(path: &Path) -> Result<Option<Version>, String> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => Ok(Some((m.dev(), m.ino(), m.ctime(), m.ctime_nsec()))),
        Ok(_) => Err(format!("{} is not a regular file", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

struct File {
    path: PathBuf,
    unit: bool,
    backup: Option<tempfile::TempDir>,
    original: Option<Version>,
    current: Option<Version>,
    step: Option<usize>,
}

impl File {
    fn keep(path: PathBuf, unit: bool, active: bool) -> Result<Self, String> {
        let backup = if version(&path)?.is_some() {
            let error = |e: std::io::Error| format!("could not keep {}: {e}", path.display());
            let dir = tempfile::Builder::new().prefix(".olo-follower-").tempdir_in(path.parent().unwrap()).map_err(error)?;
            fs::hard_link(&path, dir.path().join("old")).map_err(error)?;
            Some(dir)
        } else if active {
            return Err(format!("cannot restore a running {FOLLOWER_SERVICE} without {}", path.display()));
        } else {
            None
        };
        let current = version(&path)?;
        let f = Self { path, unit, backup, original: current, current, step: None };
        f.verify()?;
        Ok(f)
    }

    fn old(&self) -> Option<PathBuf> {
        self.backup.as_ref().map(|d| d.path().join("old"))
    }

    fn verify(&self) -> Result<(), String> {
        if version(&self.path)? != self.current || self.old().map(|p| version(&p)).transpose()?.flatten() != self.original {
            return Err(format!("{} changed during the update", self.path.display()));
        }
        Ok(())
    }

    fn replace(&mut self, step: &Step, index: usize) -> Result<Inverse, String> {
        self.verify()?;
        // Make a permanent copy only if this change survives the repair.
        step.run()?;
        self.current = version(&self.path)?;
        // Replacing the old name changes the linked inode's ctime.
        self.original = self.old().map(|p| version(&p)).transpose()?.flatten();
        if self.current.is_none() || self.original.is_some() != self.backup.is_some() {
            return Err(format!("could not verify the change to {}", self.path.display()));
        }
        self.step = Some(index);
        Ok(Inverse::default())
    }
}

pub(super) struct Update {
    files: Vec<File>,
    written: Vec<(PathBuf, Version)>,
    active: bool,
    receipt_dir: Option<PathBuf>,
}

impl Update {
    pub(super) fn prepare(steps: &[Step], root: &Path, service: &mut impl FnMut(Action) -> Result<bool, String>) -> Result<Option<Self>, String> {
        let Some(at) = steps.iter().position(restart) else { return Ok(None) };
        let targets = [FOLLOWER_PROGRAM, FOLLOWER_UNIT_PATH].map(|name| root.join(name.trim_start_matches('/')));
        let replaced: Vec<_> = targets.into_iter().enumerate().filter(|(_, p)| steps[..at].iter().any(|s| target(s) == Some(p.as_path()))).collect();
        if replaced.is_empty() {
            return Ok(None);
        }
        let active = service(Action::Active)?;
        // Secure both originals before replacing the first one.
        let files = replaced.into_iter().map(|(i, p)| File::keep(p, i == 1, active)).collect::<Result<_, _>>()?;
        let receipt_dir = (root != Path::new("/")).then(|| root.join("kept"));
        Ok(Some(Self { files, active, receipt_dir, written: Vec::new() }))
    }

    pub(super) fn apply(
        &mut self,
        step: &Step,
        done: &mut Vec<Inverse>,
        service: &mut impl FnMut(Action) -> Result<bool, String>,
        run: impl FnOnce() -> Result<Inverse, String>,
    ) -> Result<Inverse, String> {
        if restart(step) {
            return self.restart(step, done, service);
        }
        if let Some(f) = self.files.iter_mut().find(|f| target(step) == Some(f.path.as_path())) {
            return f.replace(step, done.len());
        }
        if let Step::SelinuxLabels { restore, .. } = step
            && let Some(f) = self.files.iter_mut().find(|s| !s.unit && restore.contains(&s.path))
        {
            // Restoring the installed program's label changes ctime.
            f.verify()?;
            let inverse = run()?;
            if let Some(new) = version(&f.path)?
                && f.current.is_some_and(|old| (old.0, old.1) == (new.0, new.1))
            {
                f.current = Some(new);
            }
            return Ok(inverse);
        }
        let mut inverse = run()?;
        // Rules, profiles and fan settings can survive a rollback.
        if !inverse.restore.is_empty()
            && let Some(path) = target(step)
        {
            if let Ok(Some(id)) = version(path) {
                self.written.push((path.to_owned(), id));
            } else {
                inverse.restore.clear();
                inverse.note = Some(format!("What {} held couldn't be kept.", path.display()));
            }
        }
        if let Step::SelinuxLabels { restore, .. } = step {
            for (path, old) in &mut self.written {
                if restore.contains(path)
                    && let Ok(Some(new)) = version(path)
                    && (old.0, old.1) == (new.0, new.1)
                {
                    *old = new;
                }
            }
        }
        Ok(inverse)
    }

    fn restart(&mut self, step: &Step, done: &mut Vec<Inverse>, service: &mut impl FnMut(Action) -> Result<bool, String>) -> Result<Inverse, String> {
        for file in &self.files {
            file.verify()?;
        }
        if service(Action::Active)? != self.active {
            return Err(format!("{FOLLOWER_SERVICE} changed state during the update"));
        }
        let unit = |action| Step::Unit { name: FOLLOWER_SERVICE.into(), action };
        let why = match service(Action::Restart) {
            Ok(true) if self.active => return Ok(Inverse { after: vec![step.clone()], ..Default::default() }),
            Ok(true) => return Ok(Inverse { restore: vec![unit(UnitAction::Stop)], ..Default::default() }),
            Ok(false) => format!("{FOLLOWER_SERVICE} did not start"),
            Err(e) => e,
        };
        if !self.active {
            return Err(why);
        }
        match service(Action::AfterRestart) {
            Ok(false) => {}
            Ok(true) => return Err(format!("{why}. {FOLLOWER_SERVICE} is running.")),
            Err(e) => return Err(format!("{why}. Could not verify the state of {FOLLOWER_SERVICE}: {e}")),
        }
        // A failed restoration keeps Start after the remaining Undo steps.
        if let Err(e) = self.restore(done, service) {
            done.push(Inverse { after: vec![unit(UnitAction::Start)], ..Default::default() });
            let mut message = format!("{why}. Could not restore the previous power mode follower: {e}");
            // A failed rename can leave the only copy in the private
            // folder. Keep it even if the caller can no longer take Undo.
            for file in &mut self.files {
                let Some(index) = file.step else { continue };
                let safe = file.verify().is_ok();
                let Some(dir) = file.backup.take() else { continue };
                let old = dir.keep().join("old");
                if !matches!(version(&old), Ok(Some(v)) if Some(v) == file.original) {
                    message.push_str(&format!(" Could not verify the backup at {}.", old.display()));
                    continue;
                }
                message.push_str(&format!(" Previous {} kept at {}.", file.path.display(), old.display()));
                if safe && let Ok(meta) = fs::symlink_metadata(&old) {
                    let copy = Step::CopyFile { from: old, to: file.path.clone(), mode: meta.mode() & 0o7777 };
                    done[index] = Inverse { restore: vec![copy], ..Default::default() };
                    if let Some(id) = file.current {
                        self.written.push((file.path.clone(), id));
                    }
                    file.step = None;
                }
            }
            tracing::warn!("doctor: {message}");
            return Err(message);
        }
        Err(format!("{why}. The previous power mode follower is running again."))
    }

    // Restore only the exact files this repair replaced. Finish this
    // even if the caller closed during the restart.
    fn restore(&mut self, done: &mut [Inverse], service: &mut impl FnMut(Action) -> Result<bool, String>) -> Result<(), String> {
        for file in &self.files {
            file.verify()?;
        }
        let mut reload = false;
        for file in self.files.iter_mut().rev() {
            let Some(index) = file.step else { continue };
            file.verify()?;
            let old = file.old().ok_or("the previous follower was not saved")?;
            fs::rename(old, &file.path).map_err(|e| format!("{}: {e}", file.path.display()))?;
            done[index] = Inverse::default();
            file.step = None;
            reload |= file.unit;
        }
        if reload {
            service(Action::Reload)?;
            for inverse in done.iter_mut() {
                inverse.after.retain(|s| !matches!(s, Step::Unit { name, action: UnitAction::Reload } if name == FOLLOWER_SERVICE));
            }
        }
        if service(Action::Start)? { Ok(()) } else { Err(format!("{FOLLOWER_SERVICE} is still stopped")) }
    }

    pub(super) fn finish(mut self, done: &mut [Inverse], closed: bool, failed: bool) {
        let mut changed = false;
        for file in &self.files {
            let Some(index) = file.step else { continue };
            if file.verify().is_err() {
                changed = true;
                continue;
            }
            if closed {
                continue;
            }
            done[index] = match file.old() {
                None => Inverse { restore: vec![Step::RemoveFile { path: file.path.clone() }], ..Default::default() },
                Some(old) => crate::fix::saved_file(&file.path, &old, self.receipt_dir.as_deref()),
            };
            if !done[index].restore.is_empty()
                && let Some(id) = file.current
            {
                self.written.push((file.path.clone(), id));
            }
        }
        if failed && !closed {
            for step in done.iter_mut().flat_map(|i| &mut i.restore) {
                let Some(path) = step.restored_file() else { continue };
                if let Some((_, expected)) = self.written.iter().find(|(p, _)| p == path) {
                    *step = Step::RestorePowerFile { expected: *expected, restore: Box::new(step.clone()) };
                }
            }
        }
        if changed {
            for inverse in done {
                let unrelated = |s: &Step| !matches!(s, Step::Unit { name, .. } if name == FOLLOWER_SERVICE);
                inverse.restore.retain(unrelated);
                inverse.after.retain(unrelated);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, os::unix::fs::PermissionsExt};

    #[test]
    fn a_failed_power_follower_update_restores_the_running_copy_even_if_the_window_closed() {
        const OLD: &[u8] = b"\x7fELF\xffprior";
        for problem in [
            "closed",
            "lost reply",
            "refused",
            "failed start",
            "unknown",
            "edited while failing",
            "edited while starting",
            "edited while refused",
            "success",
            "cancel before",
            "missing",
            "not a file",
            "new installation",
            "stopped",
            "auto-restart",
            "starting",
            "already back",
        ] {
            let scratch = crate::test_dir::new("doctor-follower-");
            let root = scratch.path();
            let program = root.join(FOLLOWER_PROGRAM.trim_start_matches('/'));
            let unit = root.join(FOLLOWER_UNIT_PATH.trim_start_matches('/'));
            let other = root.join("other");
            let next = root.join("next");
            for path in [&program, &unit] {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
            }
            if problem != "new installation" {
                fs::write(&program, OLD).unwrap();
                fs::set_permissions(&program, fs::Permissions::from_mode(0o750)).unwrap();
            }
            let old_file = fs::metadata(&program).ok().map(|m| m.ino());
            match problem {
                "missing" | "new installation" => {}
                "not a file" => fs::create_dir(&unit).unwrap(),
                _ => fs::write(&unit, "previous").unwrap(),
            }
            fs::write(&next, "candidate").unwrap();
            let action = |action| Step::Unit { name: FOLLOWER_SERVICE.into(), action };
            let steps = [
                Step::WriteFile { path: other.clone(), content: "independent".into(), mode: 0o600 },
                Step::CopyFile { from: next, to: program.clone(), mode: 0o755 },
                Step::SelinuxLabels { rules: vec![], restore: vec![program.clone()] },
                Step::WriteFile { path: unit.clone(), content: "updated".into(), mode: 0o644 },
                action(UnitAction::Reload),
                action(UnitAction::Enable),
                action(UnitAction::Restart),
            ];
            let closed = Cell::new(false);
            let enabled = Cell::new(false);
            let loaded = Cell::new(false);
            let mut running = !matches!(problem, "new installation" | "stopped");
            let mut unknown = false;
            let mut starts = 0;
            let ran = super::super::run_on(
                &steps,
                &mut |_| {},
                &|| closed.get(),
                root,
                |op| {
                    match op {
                        Action::AfterRestart if unknown => return Err("manager unavailable".into()),
                        Action::AfterRestart if problem == "auto-restart" => return activity(op, "activating", "auto-restart"),
                        Action::AfterRestart if problem == "starting" => return activity(op, "activating", "start"),
                        Action::AfterRestart if problem == "already back" => running = true,
                        Action::Active | Action::AfterRestart => {}
                        Action::Restart => {
                            assert!(loaded.get() && enabled.get());
                            if problem.starts_with("edited") {
                                fs::rename(&program, root.join("displaced")).unwrap();
                                fs::write(&program, "manual").unwrap();
                            }
                            if problem.ends_with("refused") {
                                return Err("restart refused".into());
                            }
                            running = matches!(problem, "success" | "edited while starting" | "new installation" | "unknown");
                            closed.set(problem == "closed");
                            if problem == "auto-restart" {
                                return activity(op, "activating", "auto-restart");
                            }
                            unknown = problem == "unknown";
                            if unknown || problem == "lost reply" {
                                return Err("lost reply".into());
                            }
                        }
                        Action::Reload => {
                            assert_eq!(fs::read_to_string(&unit).unwrap(), "previous");
                            loaded.set(false);
                            return Ok(true);
                        }
                        Action::Start => {
                            starts += 1;
                            assert!(!loaded.get());
                            assert_eq!(fs::read(&program).unwrap(), OLD);
                            running = problem != "failed start";
                        }
                    }
                    Ok(running)
                },
                |step, progress, canceled| match step {
                    Step::Unit { action: UnitAction::Reload, .. } => {
                        assert_eq!(fs::read_to_string(&unit).unwrap(), "updated");
                        loaded.set(true);
                        Ok(Inverse { after: vec![step.clone()], ..Default::default() })
                    }
                    Step::Unit { action: UnitAction::Enable, .. } => {
                        enabled.set(true);
                        closed.set(problem == "cancel before");
                        Ok(Inverse::default())
                    }
                    Step::SelinuxLabels { .. } => Ok(Inverse::default()),
                    Step::Unit { .. } | Step::CopyFile { .. } => panic!("unexpected service or program change"),
                    _ => step.run_recorded(progress, canceled),
                },
            );
            let copies = fs::read_dir(root.join("kept")).into_iter().flatten().count();
            let undo = ran.undo.iter().map(|step| match step {
                Step::RestorePowerFile { restore, .. } => restore.as_ref(),
                step => step,
            });
            let receipts: Vec<_> = undo
                .clone()
                .filter_map(|s| match s {
                    Step::CopyFile { from, to, .. } if to == &program => Some(from),
                    _ => None,
                })
                .collect();
            assert_eq!(copies, receipts.len(), "unreferenced copy: {problem}");
            for from in receipts {
                assert_eq!(fs::read(from).unwrap(), OLD);
            }
            if matches!(problem, "missing" | "not a file") {
                assert!(ran.results[0].is_err() && running);
                assert_eq!(fs::read(&program).unwrap(), OLD);
                assert!(!other.exists());
                continue;
            }
            assert_eq!(fs::read_to_string(&other).unwrap(), "independent");
            assert!(undo.clone().any(|step| matches!(step, Step::RemoveFile { path } if path == &other)));
            let restored = matches!(problem, "closed" | "lost reply" | "failed start" | "auto-restart");
            assert_eq!(starts, usize::from(restored), "{problem}");
            assert_eq!(running, !matches!(problem, "failed start" | "edited while failing" | "stopped" | "starting"), "{problem}");
            if problem != "cancel before" {
                assert_eq!(ran.results.last().unwrap().is_ok(), matches!(problem, "success" | "new installation" | "edited while starting"), "{problem}");
            }
            if restored {
                let meta = fs::metadata(&program).unwrap();
                assert_eq!(Some(meta.ino()), old_file);
                assert_eq!(meta.mode() & 0o777, 0o750);
                assert_eq!(copies, 0);
                assert!(!undo.clone().any(|s| matches!(s, Step::WriteFile { path, .. } if path == &unit)));
                assert_eq!(ran.undo.contains(&action(UnitAction::Start)), problem == "failed start");
            } else if problem.starts_with("edited") {
                assert_eq!(fs::read_to_string(&program).unwrap(), "manual");
                assert_eq!(copies, 0);
                assert!(!ran.undo.iter().any(|s| matches!(s, Step::Unit { name, .. } if name == FOLLOWER_SERVICE)));
                if problem == "edited while failing" {
                    let old = fs::read_dir(program.parent().unwrap()).unwrap().flatten().map(|e| e.path().join("old")).find(|p| p.is_file()).unwrap();
                    assert_eq!(fs::read(&old).unwrap(), OLD);
                    assert!(ran.results.last().unwrap().as_ref().unwrap_err().contains(old.to_str().unwrap()));
                }
            } else if problem == "new installation" {
                assert!(ran.undo.contains(&action(UnitAction::Stop)));
                assert!(ran.undo.contains(&Step::RemoveFile { path: program }));
            } else {
                assert_eq!(fs::read_to_string(&program).unwrap(), "candidate");
                assert_eq!(copies, usize::from(problem != "cancel before"));
            }
        }
    }

    #[test]
    fn a_failed_follower_start_keeps_one_checked_file_undo_across_rescans() {
        use crate::{
            applied::{self, Applied},
            checks::{Finding, Fix, Report, Severity},
        };
        let dir = crate::test_dir::new("doctor-rescan-");
        let home = dir.path();
        let name = "helper::follower::tests::a_failed_follower_start_keeps_one_checked_file_undo_across_rescans";
        if olo_kit::lint::own_program_with(name, |child| {
            child.env_clear().env("HOME", home).env("TMPDIR", home).env("XDG_RUNTIME_DIR", home).env("OLO_DOCTOR_APPLIED", home.join("applied.json")).env("OLO_DOCTOR_KEPT", home.join("undo-kept"));
        })
        .is_some()
        {
            return;
        }

        const ID: &str = "power-modes:stopped";
        const UNDO: &str = "applied:power-modes:stopped";
        let old = b"\x7fELF\xffold";
        let program = home.join(FOLLOWER_PROGRAM.trim_start_matches('/'));
        fs::create_dir_all(program.parent().unwrap()).unwrap();
        let next = home.join("candidate");
        fs::write(&next, "updated").unwrap();
        let unit = |action| Step::Unit { name: FOLLOWER_SERVICE.into(), action };
        let stopped = || {
            let mut report = Report::default();
            let fix = Fix { label: "Start It".into(), root: true, steps: vec![unit(UnitAction::Restart)] };
            report.findings.push(Finding { id: ID.into(), severity: Severity::Problem, title: "Stopped".into(), detail: String::new(), fix: Some(fix) });
            report
        };
        let rule = home.join("follower.rules");
        for edit in ["direct", "none", "before", "sibling", "during stop", "built-in undo"] {
            fs::write(&program, old).unwrap();
            fs::write(&rule, "old rule").unwrap();
            let steps =
                [Step::CopyFile { from: next.clone(), to: program.clone(), mode: 0o755 }, Step::WriteFile { path: rule.clone(), content: "new rule".into(), mode: 0o644 }, unit(UnitAction::Restart)];
            let ran = super::super::run_on(&steps, &mut |_| {}, &|| false, home, |_| Ok(false), Step::run_recorded);
            assert!(ran.results.last().unwrap().is_err());
            assert_eq!(fs::read(&program).unwrap(), b"updated");
            let mut entry = Applied::selected(&stopped(), ID).unwrap();
            entry.undo = ran.undo;
            entry.kept = ran.kept;
            applied::add(entry.clone()).unwrap();
            let report = applied::with_history(stopped);
            assert!(report.action(ID).is_some());
            assert!(report.action(UNDO).is_some(), "Check Again discarded the program that Undo would restore");
            assert_eq!(applied::all(), [entry.clone()]);
            let mut ignored = stopped();
            ignored.move_ignored(ID, true);
            assert!(applied::with_history(|| ignored).action(UNDO).is_some());

            if edit == "direct" {
                let undo = &report.action(UNDO).unwrap().steps;
                let ran = super::super::run_on(undo, &mut |_| {}, &|| false, home, |_| panic!("unexpected service operation"), Step::run_recorded);
                assert!(ran.results.iter().all(Result::is_ok));
                assert_eq!(fs::read(&program).unwrap(), old);
                assert_eq!(fs::read(&rule).unwrap(), b"old rule");
                applied::remove(&entry).unwrap();
                assert!(applied::all().is_empty());
                continue;
            }

            if edit == "built-in undo" {
                let mut native = stopped();
                native.undo.push(crate::checks::Undo { id: format!("undo:{ID}"), title: "Undo".into(), fix: report.action(UNDO).unwrap().clone() });
                let report = applied::with_history(|| native);
                assert_eq!(report.undo.len(), 1);
                assert_eq!(report.undo[0].id, format!("undo:{ID}"));
                assert!(applied::all().is_empty());
                continue;
            }

            // Starting the same follower on a retry must not lose the
            // original bytes or create a second button for this repair.
            let mut retry = Applied::selected(&report, ID).unwrap();
            retry.undo.push(unit(UnitAction::Stop));
            applied::add(retry).unwrap();
            applied::remove(&entry).unwrap();
            let after = applied::with_history(Report::default);
            assert_eq!(after.undo.len(), 1);
            let undo = &after.action(UNDO).unwrap().steps;
            if edit == "before" {
                fs::rename(&program, home.join("installed")).unwrap();
                fs::write(&program, "manual").unwrap();
                assert!(applied::with_history(stopped).action(UNDO).is_none());
            }
            if edit == "sibling" {
                fs::write(&rule, "manual").unwrap();
                assert!(applied::with_history(stopped).action(UNDO).is_none());
            }
            let mut stops = 0;
            let mut progress = Vec::new();
            let ran = super::super::run_on(
                undo,
                &mut |text| progress.push(text),
                &|| false,
                home,
                |_| panic!("unexpected service operation"),
                |step, progress, closed| {
                    if step == &unit(UnitAction::Stop) {
                        stops += 1;
                        if edit == "during stop" {
                            fs::write(&program, "manual").unwrap();
                        }
                        return Ok(Inverse::default());
                    }
                    step.run_recorded(progress, closed)
                },
            );
            if edit != "none" {
                assert_eq!(stops, usize::from(edit == "during stop"));
                assert!(ran.results.last().unwrap().is_err());
                if edit == "sibling" {
                    assert_eq!(fs::read(&program).unwrap(), b"updated");
                    assert_eq!(fs::read(&rule).unwrap(), b"manual");
                } else {
                    assert_eq!(fs::read(&program).unwrap(), b"manual");
                }
            } else {
                assert_eq!(stops, 1);
                assert_eq!(progress, [unit(UnitAction::Stop).describe(), steps[1].describe(), steps[0].describe()]);
                assert_eq!(ran.results.len(), progress.len());
                assert!(ran.results.iter().all(Result::is_ok));
                assert_eq!(fs::read(&rule).unwrap(), b"old rule");
                assert_eq!(fs::read(&program).unwrap(), old);
                applied::remove(&after.applied[UNDO]).unwrap();
                assert!(applied::all().is_empty());
            }
        }
    }

    #[test]
    fn asking_the_follower_to_try_again_does_not_start_a_recovery() {
        let scratch = crate::test_dir::new("doctor-follower-");
        let step = Step::Unit { name: FOLLOWER_SERVICE.into(), action: UnitAction::Restart };
        let ran = super::super::run_on(&[step], &mut |_| {}, &|| false, scratch.path(), |_| panic!("a plain restart tried to restore a program"), |_, _, _| Err("restart failed".into()));
        assert!(ran.results[0].is_err() && ran.undo.is_empty());
    }
}
