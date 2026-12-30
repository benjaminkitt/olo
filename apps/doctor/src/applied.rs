//! What Olo Doctor has done that can be undone (Ben, 2026-11-16:
//! "everything in olo doctor that it does must be reversible, e.g. for
//! any fix/suggestion applied i should be able to undo/restore to the
//! previous behavior"): for each fix or suggestion applied, the steps
//! that put back what it changed (`fix::Step::inverse`, worked out as
//! each step ran: the file as it was, the unit as it stood, the value
//! it had, the packages it added), kept with Doctor's state
//! (`~/.local/state/olo/doctor/applied.json`), and listed in the window
//! under Fixed with Undo, and by `olo-doctor --fix` as `applied:ID`.
//!
//! Undone, an entry goes. One whose finding is found again goes too
//! (the fix isn't in force: there's nothing of it to undo), as does one
//! a suggestion has its own undo for (brush, the start-up screen: theirs
//! knows more than a file put back).

use std::{
    io::{self, Write as _},
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    checks::{Fix, Report, Undo},
    fix::Step,
};

/// The id an applied fix's undo goes by: the finding's, after this.
pub const PREFIX: &str = "applied:";
const RTKIT_INSTALL: &str = "rtkit-install";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Applied {
    /// The finding it fixed.
    pub id: String,
    pub title: String,
    /// What its button said ("Present as Hands-Free").
    pub label: String,
    /// When (Unix seconds).
    pub at: u64,
    /// Its undo needs root, as it did.
    pub root: bool,
    /// What puts it back; and what of it can't be.
    pub undo: Vec<Step>,
    #[serde(default)]
    pub kept: Vec<String>,
    /// What the two interfaces were called when the person chose the
    /// repair. Only the receipt in `undo` can identify a rule to remove.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_adapters: Option<[String; 2]>,
}

impl Applied {
    /// Check Again can replace the report while a helper runs. Keep
    /// the title and action the person chose until its reply arrives.
    pub(crate) fn selected(report: &Report, id: &str) -> Option<Self> {
        if of(id).is_some() {
            return report.applied.get(id).cloned();
        }
        let finding = report.find(id)?;
        let fix = finding.fix.as_ref()?;
        let mut applied = Self::from_fix(id, &finding.title, fix);
        if let Some(problem) = crate::network::problem(report, id)
            && problem.action == Some(olo_system::network::health::Action::LimitArp)
            && let (Some(local), Some(peer)) = (&problem.local, &problem.peer)
        {
            applied.network_adapters = Some([local.interface.clone(), peer.interface.clone()]).filter(Self::valid_names);
        }
        Some(applied)
    }

    fn valid_names(names: &[String; 2]) -> bool {
        names[0] != names[1] && names.iter().all(|name| !name.is_empty() && name.len() < libc::IFNAMSIZ && !name.chars().any(char::is_control))
    }

    pub(crate) fn adapter_names(&self) -> Option<&[String; 2]> {
        self.network_adapters.as_ref().filter(|names| Self::valid_names(names))
    }

    pub(crate) fn repair_time(&self) -> String {
        olo_kit::clock::full(self.at as i64, olo_kit::clock::twenty_four_hour())
    }

    fn from_fix(id: &str, title: &str, fix: &Fix) -> Self {
        Self { id: id.into(), title: title.into(), label: fix.label.clone(), root: fix.root, at: 0, undo: vec![], kept: vec![], network_adapters: None }
    }

    /// Describe what Doctor changed. The connection may still need a
    /// separate repair. Keep the exact saved record for checked removal.
    pub(crate) fn show_in(self, report: &mut Report) {
        use crate::network::Repair;
        let title = match crate::network::step(&self.undo) {
            Some(Repair::StopManager(_)) => olo_kit::en!("Started NetworkManager").into(),
            Some(Repair::RestoreArp(_)) => match self.adapter_names() {
                Some([local, peer]) => olo_kit::en!("Updated ARP settings for {} and {}", local, peer),
                None => olo_kit::en!("Updated the adapters’ ARP settings").into(),
            },
            _ => self.title.clone(),
        };
        let id = format!("{PREFIX}{}", self.id);
        report.undo.push(Undo { id: id.clone(), title, fix: Fix { label: "Undo".into(), root: self.root, steps: self.undo.clone() } });
        report.applied.insert(id, self);
    }

    /// "Today, “Present as Hands-Free”. Undo: writing /etc/… and
    /// restarting bluetooth.service.", and what of it can't be undone.
    pub fn line(&self) -> String {
        if let Some(repair) = crate::network::step(&self.undo) {
            let when = if matches!(repair, crate::network::Repair::RestoreArp(_)) { self.repair_time() } else { olo_kit::when::day(self.at as i64, olo_kit::when::now()) };
            return format!("{when}  {}", olo_kit::words::tr(repair.undo_line()));
        }
        let lower = |s: String| {
            let mut c = s.chars();
            c.next().map(|f| f.to_lowercase().chain(c).collect::<String>()).unwrap_or_default()
        };
        let what: Vec<String> = self.undo.iter().map(|s| lower(s.describe())).collect();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        let mut line = format!("{}, “{}”.", olo_kit::when::day(self.at as i64, now), self.label);
        if !what.is_empty() {
            line.push_str(&format!(" Undo: {}.", crate::app::and_list(&what)));
        }
        for k in &self.kept {
            line.push(' ');
            line.push_str(k);
        }
        line
    }
}

fn path() -> PathBuf {
    match std::env::var_os("OLO_DOCTOR_APPLIED") {
        Some(p) => p.into(),
        None => olo_xdg::state_dir().join("doctor/applied.json"),
    }
}

fn regular(file: std::fs::File) -> io::Result<std::fs::File> {
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

fn read(path: &Path) -> io::Result<Vec<Applied>> {
    match std::fs::File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY).open(path) {
        Ok(file) => serde_json::from_reader(io::BufReader::new(regular(file)?)).map_err(io::Error::other),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

pub fn all() -> Vec<Applied> {
    read(&path()).unwrap_or_default()
}

/// Lock a separate file. Replacing the list would leave a lock on its old inode.
fn update(change: impl FnOnce(&mut Vec<Applied>) -> bool) -> io::Result<()> {
    let path = path();
    let dir = path.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let lock = regular(
        std::fs::File::options().write(true).create(true).truncate(false).mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY).open(path.with_added_extension("lock"))?,
    )?;
    #[cfg(test)]
    if let Some(started) = tests::LOCKING.get() {
        let _ = started.send(std::thread::current().id());
    }
    lock.lock()?;
    let mut entries = read(&path)?;
    if !change(&mut entries) {
        return Ok(());
    }
    if entries.is_empty() {
        return std::fs::remove_file(path);
    }
    let mut draft = tempfile::NamedTempFile::new_in(dir)?;
    draft.write_all(&serde_json::to_vec_pretty(&entries)?)?;
    draft.persist(path)?;
    Ok(())
}

// Count fixes in both windows from dispatch through the history reply.
// Otherwise an upgrade can replace Doctor before it records the undo.
struct Upgrade {
    due: bool,
    active: usize,
}

static UPGRADE: std::sync::Mutex<Upgrade> = std::sync::Mutex::new(Upgrade { due: false, active: 0 });

fn upgrading(due: bool) {
    UPGRADE.lock().unwrap().due = due;
}

fn busy() -> bool {
    UPGRADE.lock().unwrap().active != 0
}

pub(crate) fn install() {
    olo_kit::menu::on_quit_shortcut(olo_kit::close_all_and_quit);
    olo_kit::on_upgrade_due(|| upgrading(true));
    olo_kit::on_upgrade_failed(|| upgrading(false));
    olo_kit::upgrade_waits_while(busy);
}

struct Fixing {
    entry: Option<Applied>,
}

impl Drop for Fixing {
    fn drop(&mut self) {
        let mut upgrade = UPGRADE.lock().unwrap();
        upgrade.active -= 1;
        if upgrade.active == 0 {
            drop(upgrade);
            olo_kit::upgrade_may_be_free();
        }
    }
}

/// A fix stays here from dispatch until its history reply, or until it
/// fails without writing history. Close and upgrade wait for the same work.
#[derive(Default)]
pub(crate) struct Pending {
    fixes: std::collections::HashMap<String, Fixing>,
    closing: bool,
}

impl Pending {
    #[cfg(test)]
    pub(crate) fn dispatch(&mut self, id: &str) -> bool {
        self.dispatch_with(id, None)
    }

    pub(crate) fn dispatch_with(&mut self, id: &str, report: Option<&Report>) -> bool {
        self.start(id, report.and_then(|r| Applied::selected(r, id)))
    }

    pub(crate) fn dispatch_fix(&mut self, id: &str, title: &str, fix: &Fix) -> bool {
        self.start(id, Some(Applied::from_fix(id, title, fix)))
    }

    fn start(&mut self, id: &str, entry: Option<Applied>) -> bool {
        if self.closing || self.fixes.contains_key(id) {
            return false;
        }
        {
            let mut upgrade = UPGRADE.lock().unwrap();
            if upgrade.due {
                return false;
            }
            upgrade.active += 1;
        }
        self.fixes.insert(id.to_owned(), Fixing { entry });
        true
    }

    pub(crate) fn take_entry(&mut self, id: &str) -> Option<Applied> {
        self.fixes.get_mut(id)?.entry.take()
    }

    pub(crate) fn close_requested(&mut self) -> bool {
        self.closing = true;
        self.fixes.is_empty()
    }

    pub(crate) fn end(&mut self, id: &str, cx: &mut olo_kit::WindowCx) {
        self.fixes.remove(id);
        if self.closing && self.fixes.is_empty() {
            cx.close_window();
        }
    }
}

/// Keep the last fix for a finding, if it has anything to undo or say.
pub fn add(mut entry: Applied) -> io::Result<()> {
    if entry.undo.is_empty() && entry.kept.is_empty() {
        return Ok(());
    }
    // Installing rtkit can succeed even if starting it fails. A later
    // Start must keep the package Undo. Only the package transaction
    // knows whether Doctor actually installed it.
    if entry.id == "rtkit" && entry.undo.iter().any(|step| matches!(step, Step::RemovePackages { names } if names == &["rtkit"])) {
        entry.id = RTKIT_INSTALL.into();
    }
    update(|entries| {
        entries.retain(|a| a.id != entry.id);
        entries.push(entry);
        true
    })
}

fn forget(remove: impl Fn(&Applied) -> bool) -> io::Result<()> {
    update(|entries| {
        let before = entries.len();
        entries.retain(|a| !remove(a));
        entries.len() != before
    })
}

pub fn remove(entry: &Applied) -> io::Result<()> {
    forget(|a| a == entry)
}

/// The finding an undo's `id` is for, if it's one of these.
pub fn of(id: &str) -> Option<&str> {
    id.strip_prefix(PREFIX)
}

fn same_rtkit(root: &Path, at: u64) -> io::Result<bool> {
    Ok(olo_system::packages::arch::installed_at(root, "rtkit")?.is_some_and(|installed| installed <= at))
}

/// The package can change while the report is open. Check the installation
/// the person chose on the worker, before requesting the administrator.
pub(crate) fn prepare(root: &Path, id: &str, applied_at: Option<u64>) -> Result<(), String> {
    if of(id) == Some(RTKIT_INSTALL) && !applied_at.is_some_and(|at| same_rtkit(root, at).unwrap_or(false)) {
        return Err(olo_kit::en!("Stopped before anything was changed.").into());
    }
    crate::checks::prepare(id)
}

pub(crate) fn with_history(scan: impl FnOnce() -> Report) -> Report {
    with_history_at(Path::new("/"), scan)
}

fn with_history_at(root: &Path, scan: impl FnOnce() -> Report) -> Report {
    // The scan can observe a problem that another Doctor fixes before
    // the last check finishes. Only the old entry can have gone stale.
    let before = read(&path());
    let mut report = scan();
    let mut unverified = None;
    let current = before.and_then(|before| {
        let gone: Vec<Applied> = before
            .into_iter()
            .filter(|a| {
                // A route can still be down after a successful ARP change.
                // Only the saved settings establish whether Undo applies.
                if crate::network::step(&a.undo).is_some() {
                    return false;
                }
                if a.id == RTKIT_INSTALL {
                    return match same_rtkit(root, a.at) {
                        Ok(same) => !same,
                        Err(_) => {
                            // Hide the action until the database can be read again.
                            unverified = Some(a.clone());
                            false
                        }
                    };
                }
                report.find(&a.id).is_some()
                    || report.undo.iter().any(|u| u.id.strip_prefix("undo:").or_else(|| u.id.strip_suffix(":undo")).or_else(|| u.id.strip_suffix("-undo")) == Some(a.id.as_str()))
            })
            .collect();
        if !gone.is_empty() {
            forget(|entry| gone.contains(entry))?;
        }
        read(&path())
    });
    let current = match current {
        Ok(entries) => entries,
        Err(why) => {
            use crate::checks::{
                Detail::{Data, Phrase},
                Finding, Severity,
            };
            let id = "doctor:undo-history";
            let detail = report.describe(id, Phrase(olo_kit::en!("Couldn’t read “{}”: {}."), vec![Data(path().display().to_string()), Data(why.to_string())]));
            report.findings.push(Finding { id: id.into(), title: olo_kit::en!("Undo").into(), severity: Severity::Problem, detail, fix: None });
            return report;
        }
    };
    for a in current {
        if a.undo.is_empty() || unverified.as_ref() == Some(&a) {
            continue;
        }
        if let Some(repair) = crate::network::step(&a.undo)
            && (root != Path::new("/") || report.network.is_none() || !repair.unchanged())
        {
            continue;
        }
        a.show_in(&mut report);
    }
    report
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::{
        sync::{OnceLock, mpsc},
        thread::ThreadId,
    };

    pub(super) static LOCKING: OnceLock<mpsc::Sender<ThreadId>> = OnceLock::new();

    /// Hold the same sibling lock as a second Doctor writing its list.
    pub(crate) struct Held {
        file: std::fs::File,
        worker: mpsc::Receiver<ThreadId>,
    }

    impl Held {
        pub(crate) fn in_child(test: &str) -> Option<Self> {
            let dir = crate::test_dir::new("doctor-locked-");
            olo_kit::lint::own_program_with(test, |child| {
                child.env_remove("OLO_DOCTOR_DEMO").env("OLO_DOCTOR_APPLIED", dir.path().join("applied.json"));
            })
            .is_none()
            .then(|| {
                let file = std::fs::File::create_new(path().with_added_extension("lock")).unwrap();
                file.lock().unwrap();
                let (started, worker) = mpsc::channel();
                LOCKING.set(started).unwrap();
                Self { file, worker }
            })
        }

        pub(crate) fn check(self, looper: ThreadId, responsive: impl FnOnce()) {
            let thread = self.worker.recv_timeout(olo_kit::lint::HANG_GUARD).expect("Doctor started the history update");
            if thread != looper {
                assert!(busy(), "an upgrade would abandon the undo");
                upgrading(true);
                assert!(!Pending::default().dispatch("another"));
                responsive();
                assert!(busy());
            }
            self.file.unlock().unwrap();
            assert_ne!(thread, looper, "the window looper waited for the history lock");
        }
    }

    pub(crate) fn request_upgrade() {
        assert!(busy());
        upgrading(true);
    }

    pub(crate) fn check_upgrade_resumes() {
        assert!(!busy(), "the last history reply should release the upgrade");
        let mut window = Pending::default();
        assert!(!window.dispatch("next"));
        upgrading(false);
        assert!(window.dispatch("next"));
        assert!(busy());
        let mut other = Pending::default();
        assert!(other.dispatch("other"));
        drop(window);
        assert!(busy(), "the second window is still working");
        drop(other);
        assert!(!busy());
    }

    fn own_history(test: &str) -> bool {
        let dir = crate::test_dir::new("doctor-history-");
        olo_kit::lint::own_program_with(&format!("applied::tests::{test}"), |child| {
            child.env_clear().env("HOME", dir.path()).env("TMPDIR", dir.path()).env("XDG_RUNTIME_DIR", dir.path()).env("OLO_DOCTOR_APPLIED", dir.path().join("applied.json"));
        })
        .is_none()
    }

    fn fix(id: &str) -> Applied {
        Applied { id: id.into(), title: id.into(), label: "Fix".into(), at: 1, root: false, undo: vec![], kept: vec!["Kept".into()], network_adapters: None }
    }

    #[test]
    fn a_failed_start_preserves_undo_for_the_rtkit_package_doctor_installed() {
        use crate::{
            checks::{Finding, Severity},
            fix::UnitAction,
        };
        use std::fs;

        if !own_history("a_failed_start_preserves_undo_for_the_rtkit_package_doctor_installed") {
            return;
        }
        let guest = crate::test_dir::new("doctor-rtkit-");
        let root = guest.path();
        let desc = root.join("var/lib/pacman/local/rtkit-1-1/desc");
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::create_dir_all(desc.parent().unwrap()).unwrap();
        fs::write(root.join("etc/pacman.conf"), "[options]\n").unwrap();
        let installed = |at: u64| fs::write(&desc, format!("%NAME%\nrtkit\n\n%VERSION%\n1-1\n\n%INSTALLDATE%\n{at}\n")).unwrap();
        let stopped =
            || Report { findings: vec![Finding { id: "rtkit".into(), title: "rtkit isn't running".into(), detail: String::new(), severity: Severity::Problem, fix: None }], ..Report::default() };
        let remove = Step::RemovePackages { names: vec!["rtkit".into()] };
        let added = Applied { undo: vec![remove.clone()], at: 15, ..fix("rtkit") };
        add(added.clone()).unwrap();
        assert!(with_history_at(root, stopped).action("applied:rtkit-install").is_none(), "the package record cannot be read");
        installed(10);
        let report = with_history_at(root, stopped);
        assert_eq!(report.action("applied:rtkit-install").expect("package undo after the failed start").steps, std::slice::from_ref(&remove));
        let stop = Step::Unit { name: "rtkit-daemon.service".into(), action: UnitAction::Stop };
        add(Applied { undo: vec![stop.clone()], ..fix("rtkit") }).unwrap();
        let report = with_history_at(root, Report::default);
        assert_eq!(report.action("applied:rtkit").unwrap().steps, [stop]);
        assert_eq!(report.action("applied:rtkit-install").unwrap().steps, [remove]);
        let undo = || prepare(root, "applied:rtkit-install", Some(report.applied["applied:rtkit-install"].at));
        assert!(undo().is_ok());
        installed(20);
        assert!(undo().is_err(), "the open report cannot uninstall the newer package");
        assert!(with_history_at(root, Report::default).action("applied:rtkit-install").is_none(), "a newer installation belongs to the user");
        add(added).unwrap();
        fs::remove_dir_all(desc.parent().unwrap()).unwrap();
        assert!(with_history_at(root, stopped).undo.is_empty(), "the package has gone");
        assert!(all().is_empty());
    }

    #[test]
    fn a_scan_keeps_the_undo_of_a_fix_applied_after_its_check() {
        if !own_history("a_scan_keeps_the_undo_of_a_fix_applied_after_its_check") {
            return;
        }
        let entry = |content: &str| Applied { undo: vec![Step::WriteFile { path: path().with_extension("conf"), content: content.into(), mode: 0o600 }], ..fix("setting") };
        add(entry("first")).unwrap();
        with_history(|| {
            let mut report = Report::default();
            report.findings.push(crate::checks::Finding { id: "setting".into(), severity: crate::checks::Severity::Problem, title: "Setting".into(), detail: String::new(), fix: None });
            add(entry("second")).unwrap();
            report
        });
        assert_eq!(all(), [entry("second")]);
        assert_eq!(with_history(Report::default).action("applied:setting").unwrap().steps, entry("second").undo);
    }

    #[test]
    fn a_damaged_or_redirected_undo_history_is_reported_and_preserved() {
        if !own_history("a_damaged_or_redirected_undo_history_is_reported_and_preserved") {
            return;
        }
        let history = path();
        std::fs::write(&history, b"[{").unwrap();
        assert!(with_history(Report::default).problems() > 0);
        assert!(add(fix("new")).is_err());
        assert_eq!(std::fs::read(&history).unwrap(), b"[{");
        std::fs::remove_file(&history).unwrap();
        let other = history.with_extension("other");
        std::fs::write(&other, b"[]").unwrap();
        std::os::unix::fs::symlink(&other, &history).unwrap();
        assert!(add(fix("new")).is_err());
        assert!(history.is_symlink());
    }

    #[test]
    fn a_pipe_cannot_serve_as_the_undo_history_lock() {
        if !own_history("a_pipe_cannot_serve_as_the_undo_history_lock") {
            return;
        }
        let lock = path().with_added_extension("lock");
        let name = std::ffi::CString::new(lock.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a terminated name in this test's private directory.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let _reader = std::fs::File::options().read(true).custom_flags(libc::O_NONBLOCK).open(lock).unwrap();
        assert!(add(fix("new")).is_err());
        assert!(!path().exists());
    }

    #[test]
    fn undo_history_keeps_simultaneous_fixes() {
        if !own_history("undo_history_keeps_simultaneous_fixes") {
            return;
        }
        // Give the writers a file long enough to overlap while reading.
        add(Applied { kept: vec!["a".repeat(512 * 1024)], ..fix("original") }).unwrap();
        let start = std::sync::Barrier::new(6);
        std::thread::scope(|scope| {
            let writers: Vec<_> = (0..6)
                .map(|n| {
                    let start = &start;
                    scope.spawn(move || {
                        start.wait();
                        add(fix(&n.to_string()))
                    })
                })
                .collect();
            let results: Vec<_> = writers.into_iter().map(|w| w.join().unwrap()).collect();
            let mut ids: Vec<_> = all().into_iter().map(|a| a.id).collect();
            ids.sort();
            assert_eq!(ids, ["0", "1", "2", "3", "4", "5", "original"], "{results:?}");
            assert!(results.into_iter().all(|r| r.is_ok()));
        });
    }

    #[test]
    fn undo_history_leaves_a_neighbouring_new_file_alone() {
        if !own_history("undo_history_leaves_a_neighbouring_new_file_alone") {
            return;
        }
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let previous = path().with_extension("new");
        let other = path().with_extension("other");
        std::fs::write(&other, "unrelated").unwrap();
        symlink(&other, &previous).unwrap();
        add(fix("one")).unwrap();
        assert_eq!(std::fs::read_to_string(other).unwrap(), "unrelated");
        assert!(previous.is_symlink() && !path().is_symlink());
        assert_eq!(path().metadata().unwrap().permissions().mode() & 0o077, 0);
        assert_eq!(all(), [fix("one")]);
    }

    /// Kept, listed as undos, replaced by a later one of the same
    /// finding, gone once undone; one whose finding is back is dropped.
    #[test]
    fn what_was_applied_is_kept_until_undone() {
        if !own_history("what_was_applied_is_kept_until_undone") {
            return;
        }
        let entry = |id: &str, content: &str| Applied {
            id: id.into(),
            title: format!("{id} was wrong"),
            label: "Fix It".into(),
            at: 1_794_900_000,
            root: true,
            undo: vec![Step::WriteFile { path: "/etc/x.conf".into(), content: content.into(), mode: 0o644 }],
            kept: Vec::new(),
            network_adapters: None,
        };
        assert!(all().is_empty());
        add(entry("a", "old")).unwrap();
        add(entry("b", "old")).unwrap();
        add(entry("a", "older")).unwrap();
        assert_eq!(all().iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), ["b", "a"]);
        // Nothing to undo and nothing to say: not kept.
        add(Applied { undo: Vec::new(), ..entry("c", "") }).unwrap();
        assert_eq!(all().len(), 2);
        let report = with_history(Report::default);
        assert_eq!(report.undo.iter().map(|u| u.id.as_str()).collect::<Vec<_>>(), ["applied:b", "applied:a"]);
        assert!(report.undo[1].fix.root && matches!(&report.undo[1].fix.steps[..], [Step::WriteFile { content, .. }] if content == "older"));
        assert_eq!(of("applied:b"), Some("b"));
        // b's finding is found again: its fix isn't in force, and its
        // undo is dropped and forgotten.
        let mut report = Report::default();
        report.findings.push(crate::checks::Finding { id: "b".into(), severity: crate::checks::Severity::Problem, title: "b is wrong".into(), detail: String::new(), fix: None });
        let report = with_history(|| report);
        assert_eq!(report.undo.iter().map(|u| u.id.as_str()).collect::<Vec<_>>(), ["applied:a"]);
        assert_eq!(all().len(), 1);
        remove(&report.applied["applied:a"]).unwrap();
        assert!(all().is_empty() && !path().exists());
    }
}
