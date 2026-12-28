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
}

impl Applied {
    /// "Today, “Present as Hands-Free”. Undo: writing /etc/… and
    /// restarting bluetooth.service.", and what of it can't be undone.
    pub fn line(&self) -> String {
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

fn read(path: &Path) -> io::Result<Vec<Applied>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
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
    let lock = std::fs::File::options().write(true).create(true).truncate(false).mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path.with_added_extension("lock"))?;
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

struct Fixing;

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
    pub(crate) fn dispatch(&mut self, id: &str) -> bool {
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
        self.fixes.insert(id.to_owned(), Fixing);
        true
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
pub fn add(entry: Applied) -> io::Result<()> {
    if entry.undo.is_empty() && entry.kept.is_empty() {
        return Ok(());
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

pub fn remove(id: &str) -> io::Result<()> {
    forget(|a| a.id == id)
}

/// The finding an undo's `id` is for, if it's one of these.
pub fn of(id: &str) -> Option<&str> {
    id.strip_prefix(PREFIX)
}

/// Into `report`: each applied fix that can be undone, as an undo
/// (`applied:ID`). Those whose finding is found again, or that a
/// suggestion has an undo of its own for, are dropped (and forgotten).
pub fn into_report(report: &mut Report) {
    let stale = |a: &Applied| report.findings.iter().chain(&report.ignored).any(|f| f.id == a.id) || report.undo.iter().any(|u| u.id.contains(&a.id));
    let (gone, kept): (Vec<Applied>, Vec<Applied>) = all().into_iter().partition(|a| stale(a));
    if !gone.is_empty() {
        // A fix applied since the report read the list still needs its undo.
        let _ = forget(|entry| gone.contains(entry));
    }
    for a in kept {
        if a.undo.is_empty() {
            continue;
        }
        report.undo.push(Undo { id: format!("{PREFIX}{}", a.id), title: a.title.clone(), fix: Fix { label: "Undo".into(), root: a.root, steps: a.undo.clone() } });
    }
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
            child.env("OLO_DOCTOR_APPLIED", dir.path().join("applied.json"));
        })
        .is_none()
    }

    fn fix(id: &str) -> Applied {
        Applied { id: id.into(), title: id.into(), label: "Fix".into(), at: 1, root: false, undo: vec![], kept: vec!["Kept".into()] }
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
        };
        assert!(all().is_empty());
        add(entry("a", "old")).unwrap();
        add(entry("b", "old")).unwrap();
        add(entry("a", "older")).unwrap();
        assert_eq!(all().iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), ["b", "a"]);
        // Nothing to undo and nothing to say: not kept.
        add(Applied { undo: Vec::new(), ..entry("c", "") }).unwrap();
        assert_eq!(all().len(), 2);
        let mut report = Report::default();
        into_report(&mut report);
        assert_eq!(report.undo.iter().map(|u| u.id.as_str()).collect::<Vec<_>>(), ["applied:b", "applied:a"]);
        assert!(report.undo[1].fix.root && matches!(&report.undo[1].fix.steps[..], [Step::WriteFile { content, .. }] if content == "older"));
        assert_eq!(of("applied:b"), Some("b"));
        // b's finding is found again: its fix isn't in force, and its
        // undo is dropped and forgotten.
        let mut report = Report::default();
        report.findings.push(crate::checks::Finding { id: "b".into(), severity: crate::checks::Severity::Problem, title: "b is wrong".into(), detail: String::new(), fix: None });
        into_report(&mut report);
        assert_eq!(report.undo.iter().map(|u| u.id.as_str()).collect::<Vec<_>>(), ["applied:a"]);
        assert_eq!(all().len(), 1);
        remove("a").unwrap();
        assert!(all().is_empty() && !path().exists());
    }
}
