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
//! Doctor removes the entry after Undo. It also removes an entry when
//! the finding returns, unless a verified change is still in force.
//! When a suggestion such as the start-up screen has its own Undo,
//! Doctor uses that action in place of the saved steps.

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

    pub(crate) fn repair_time(&self, report: Option<&Report>) -> String {
        use olo_kit::clock;
        let h24 = clock::twenty_four_hour();
        let mut when = clock::full(self.at as i64, h24);
        let Some(report) = report.filter(|r| r.applied.len() > 1) else { return when };
        // Docks can reuse both interface names. Show seconds only where
        // needed, then number same-second repairs in Fixed's display order.
        let names = self.adapter_names();
        let (mut seconds, mut position, mut count) = (false, 0, 0);
        for other in report.undo.iter().filter_map(|u| report.applied.get(&u.id)) {
            if other.adapter_names() != names || !matches!(crate::network::step(&other.undo), Some(crate::network::Repair::RestoreArp(_))) {
                continue;
            }
            if other.at != self.at && clock::full(other.at as i64, h24) != when {
                continue;
            }
            if other.at % 60 != self.at % 60 && when != "—" {
                seconds = true;
            } else {
                count += 1;
                if other.id == self.id {
                    position = count;
                }
            }
        }
        if seconds {
            let t = clock::local(self.at as i64);
            let date = clock::written_date(t.year, (t.month + 1) as u8, t.day as u8, true, true);
            let time = clock::time(t.hour as u32, t.minute as u32, Some(t.second as u32), h24);
            when = clock::with_time(&date, &time);
        }
        if count > 1 && position > 0 { olo_kit::tr!("{} ({})", when, olo_kit::tr!("{} of {}", position, count)) } else { when }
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

    /// When the repair ran, what Undo changes and what stays in place.
    pub fn line(&self) -> String {
        self.line_for(&self.undo, None)
    }

    /// A saved repair can outlive the device it changed. Describe the
    /// steps Doctor can still perform, keeping the original for removal.
    pub(crate) fn line_for(&self, steps: &[Step], report: Option<&Report>) -> String {
        if let Some(repair) = crate::network::step(steps) {
            let when = if matches!(repair, crate::network::Repair::RestoreArp(_)) { self.repair_time(report) } else { olo_kit::when::day(self.at as i64, olo_kit::when::now()) };
            return format!("{when}  {}", olo_kit::words::tr(repair.undo_line()));
        }
        let when = olo_kit::when::day(self.at as i64, olo_kit::when::now());
        let mut line = olo_kit::tr!("{} · {}", when, olo_kit::words::of_said(&self.label));
        let details = steps.iter().map(undo_action).chain(self.kept.iter().map(|note| kept_note(note))).collect::<Vec<_>>();
        if !details.is_empty() {
            line.push('\n');
            line.push_str(&details.join(" "));
        }
        line
    }
}

// The helper and command line use Step::describe in English. Build the
// Fixed card from the inverse steps, inserting paths and values only
// after choosing the translation.
fn undo_action(step: &Step) -> String {
    use crate::fix::UnitAction;
    use olo_kit::tr;

    let packages = |names: &[String]| match names.len() {
        0..=3 => names.join(", "),
        n => tr!("{} and {} more", names[..3].join(", "), n - 3),
    };
    match step {
        Step::RestorePowerFile { restore, .. } => undo_action(restore),
        Step::KeptCoreSettings { after: Some(_), .. } => tr!("Undo restores {}.", olo_system::cores::SYSTEM_CONF),
        Step::KeptCoreSettings { after: None, .. } => tr!("Undo removes {}.", olo_system::cores::SYSTEM_CONF),
        Step::WriteFile { path, .. } | Step::KacheSettings { path, content: Some(_), .. } | Step::CopyFile { to: path, .. } => tr!("Undo restores {}.", path.display()),
        Step::RemoveFile { path } | Step::KacheSettings { path, content: None, .. } => tr!("Undo removes {}.", path.display()),
        Step::MakeDir { path, .. } => tr!("Undo creates the folder {}.", path.display()),
        Step::RemoveEmptyDir { path } => tr!("Undo removes {} if the folder is empty.", path.display()),
        Step::WriteSysfs { path, value } | Step::UsbPower { path, value, .. } => tr!("Undo sets {} to {}.", path.display(), value),
        Step::Unit { name, action } | Step::UserUnit { name, action } => match action {
            UnitAction::Start => tr!("Undo starts {}.", name),
            UnitAction::Stop => tr!("Undo stops {}.", name),
            UnitAction::Enable => tr!("Undo enables {}.", name),
            UnitAction::Disable => tr!("Undo disables {}.", name),
            UnitAction::Restart => tr!("Undo restarts {}.", name),
            UnitAction::Reload => tr!("Undo reloads the systemd settings for {}.", name),
            UnitAction::MakeDefault => tr!("Undo makes {} the default boot target.", name),
        },
        Step::NetworkManagerReload => tr!("Undo reloads the NetworkManager settings.").into(),
        Step::SessionBusReload => tr!("Undo reloads the session bus settings.").into(),
        Step::SetSessionEnvironment { vars } => tr!("Undo restores {} for this session.", vars.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(", ")),
        Step::SetFileNoCow { path, nocow: true, .. } => tr!("Undo disables copy-on-write for {}.", path.display()),
        Step::SetFileNoCow { path, nocow: false, .. } => tr!("Undo restores copy-on-write for {}.", path.display()),
        Step::AddKernelArgument { arg, .. } => tr!("Undo adds {} to the kernel command line.", arg),
        Step::RemoveKernelArgument { key, .. } => tr!("Undo removes {} from the kernel command line.", key),
        Step::SetLoginShell { user, shell } => tr!("Undo sets the login shell for {} to {}.", user, shell.display()),
        Step::RebuildInitramfs => tr!("Undo rebuilds the startup images.").into(),
        Step::KeepOffCores { kept, on: true } => tr!("Undo moves running programs off CPUs {}.", olo_system::cores::format_list(kept)),
        Step::KeepOffCores { kept, on: false } => tr!("Undo lets programs use CPUs {} again.", olo_system::cores::format_list(kept)),
        Step::SetCryptoPolicy { policy } => tr!("Undo sets the system crypto policy to {}.", policy),
        Step::OpenSsh { server: true, .. } => tr!("Undo restores the OpenSSH server settings.").into(),
        Step::OpenSsh { server: false, .. } => tr!("Undo restores the OpenSSH client settings.").into(),
        Step::SetCompositorGrant { uid, enabled: true } => tr!("Undo lets the window server for account {} set priorities at the next sign-in.", uid),
        Step::SetCompositorGrant { uid, enabled: false } => tr!("Undo takes away the window server’s permission to set priorities for account {} at the next sign-in.", uid),
        Step::InstallPackages { names } => tr!("Undo installs {}.", packages(names)),
        Step::RemovePackages { names } => tr!("Undo removes {}.", packages(names)),
        // Preserve older steps that the current helper never records.
        _ => step.describe(),
    }
}

// Existing histories store the helper's English notes, including any
// filename or account. Match only those complete messages.
fn kept_note(note: &str) -> String {
    use olo_kit::tr;

    let part = |before: &str, after: &str| note.strip_prefix(before)?.strip_suffix(after);
    if let Some(path) = part("What ", " held couldn't be kept.") {
        return tr!("Doctor couldn’t save the previous contents of {}.", path);
    }
    if let Some(path) = part("Some of what ", " held couldn't be kept.") {
        return tr!("Doctor couldn’t save all the previous contents of {}.", path);
    }
    if let Some(path) = part("What ", " was set to couldn't be read.") {
        return tr!("Doctor couldn’t read the previous value of {}.", path);
    }
    if let Some(path) = part("Whether ", " used copy-on-write before couldn't be read.") {
        return tr!("Doctor couldn’t tell whether {} used copy-on-write.", path);
    }
    if let Some(user) = part("", "'s login shell before isn't known.") {
        return tr!("The previous login shell for {} is unknown.", user);
    }
    if let Some(name) = part("The ", " repository stays added (its release package can be removed in OS Updates).") {
        return tr!("Undo keeps the {} repository. You can remove its release package in OS Updates.", name);
    }
    if let Some(name) = part("The kept build ", " is gone for good.") {
        return tr!("Undo can’t restore the saved build {}.", name);
    }
    match note {
        "What the computer started to before isn't known." => tr!("The previous boot target is unknown.").into(),
        "A variable it sets for the session stays set until you log out." => tr!("A session variable stays set until you sign out.").into(),
        "The packages stay updated: an update can't be taken back." => tr!("Undo can’t roll back package updates.").into(),
        "PackageKit and dnf's service stay installed." => tr!("PackageKit and the dnf service stay installed.").into(),
        "PackageKit stays installed." => tr!("PackageKit stays installed.").into(),
        "The Thunderbolt device stays let in (boltctl forget takes it out)." => tr!("The Thunderbolt device stays authorized. Use {} to revoke access.", "boltctl forget"),
        "The SELinux labels stay recorded." => tr!("The SELinux labels stay in place.").into(),
        "The system users it made stay." => tr!("The new system accounts remain on the computer.").into(),
        "Swap is back at the next start (or as /etc/fstab says once it's put back)." => tr!("Swap returns at startup if it’s listed in {}.", "/etc/fstab"),
        "What the system crypto policy was before couldn't be read." => tr!("Doctor couldn’t read the previous system crypto policy.").into(),
        _ => note.to_owned(),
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
pub fn add(entry: Applied) -> io::Result<()> {
    record(entry, |_| {})
}

/// A partial repair can appear under a different ID in Fixed. Return
/// the exact entry that was saved so a later rescan can match the error.
pub(crate) fn add_recorded(entry: Applied) -> io::Result<Option<Applied>> {
    let mut saved = None;
    record(entry, |a| saved = Some(a.clone()))?;
    Ok(saved)
}

fn record(mut entry: Applied, keep: impl FnOnce(&Applied)) -> io::Result<()> {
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
        // A replacement receiver can reuse a port. Different docks can
        // cause the same finding on one Wi-Fi profile. Keep the original
        // ID intact for an Undo in flight. Only replace the same receipt.
        if crate::port::power_history(&entry.id, &entry.undo) || matches!(crate::network::step(&entry.undo), Some(crate::network::Repair::RestoreArp(_))) {
            let prefix = format!("{}:saved:", entry.id);
            if let Some(previous) = entries.iter().find(|a| (a.id == entry.id || a.id.starts_with(&prefix)) && a.undo == entry.undo) {
                entry.id.clone_from(&previous.id);
            } else if entries.iter().any(|a| a.id == entry.id) {
                let mut n = 1usize;
                loop {
                    let id = format!("{prefix}{n}");
                    if entries.iter().all(|a| a.id != id) {
                        entry.id = id;
                        break;
                    }
                    n += 1;
                }
            }
        }
        // A retry can start the installed follower without writing
        // another file. Keep one Undo that stops it before restoring
        // the files the first attempt changed.
        if entry.id == "power-modes:stopped"
            && matches!(entry.undo.as_slice(), [Step::Unit { name, action: crate::fix::UnitAction::Stop }] if name == olo_system::gpu_tuning::FOLLOWER_SERVICE)
            && let Some(old) = entries.iter().find(|a| a.id == entry.id)
            && old.undo.iter().any(|s| matches!(s, Step::RestorePowerFile { .. }))
            && old.undo.iter().all(Step::power_file_current)
        {
            let stop = entry.undo.remove(0);
            entry.undo.clone_from(&old.undo);
            if !entry.undo.contains(&stop) {
                entry.undo.insert(0, stop);
            }
            entry.kept.clone_from(&old.kept);
        }
        entries.retain(|a| a.id != entry.id);
        keep(&entry);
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
                // A Kept Core warning can mean the file could not be
                // verified. Check the saved selection before offering Undo.
                if a.id == "kept-core" {
                    return false;
                }
                // A route can still be down after a successful ARP change.
                // Only the saved settings establish whether Undo applies.
                if crate::network::step(&a.undo).is_some() || crate::port::power_history(&a.id, &a.undo) {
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
                // The follower can still be stopped after its files
                // changed. A repeat finding alone cannot retire that Undo.
                let partial = a.id.starts_with("power-modes:") && a.undo.iter().any(|s| matches!(s, Step::RestorePowerFile { .. }));
                (report.find(&a.id).is_some() && !partial)
                    || report.undo.iter().any(|u| u.id.strip_prefix("undo:").or_else(|| u.id.strip_suffix(":undo")).or_else(|| u.id.strip_suffix("-undo")) == Some(a.id.as_str()))
            })
            .collect();
        if !gone.is_empty() {
            forget(|entry| gone.contains(entry))?;
        }
        read(&path())
    });
    // The shared rule follows every matching controller. If the first
    // PCI address changes, a computed Let It Sleep could still remove
    // that rule and change unrelated hubs. Only offer the saved actions.
    if current.as_ref().map_or(true, |entries| entries.iter().any(|a| crate::port::controller_history(&a.id, &a.undo))) {
        report.undo.retain(|u| !u.id.starts_with("usb2:thunderbolt5:"));
    }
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
        if a.undo.is_empty() || unverified.as_ref() == Some(&a) || !a.undo.iter().all(Step::power_file_current) || !crate::kept_core::ready(root, &a.undo) {
            continue;
        }
        if let Some(repair) = crate::network::step(&a.undo)
            && (root != Path::new("/") || report.network.is_none() || !repair.unchanged())
        {
            continue;
        }
        if crate::port::power_history(&a.id, &a.undo) {
            // A rule may apply to several controllers. Prefer the saved
            // values over a computed Undo that sets every hub to auto.
            let Some(steps) = crate::port::undo_steps(root, &a.id, &a.undo) else { continue };
            let id = format!("{PREFIX}{}", a.id);
            report.undo.push(Undo { id: id.clone(), title: a.title.clone(), fix: Fix { label: "Undo".into(), root: a.root, steps } });
            report.applied.insert(id, a);
        } else {
            a.show_in(&mut report);
        }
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

    #[test]
    fn an_unverified_service_file_hides_kept_core_undo_without_losing_it() {
        if !own_history("an_unverified_service_file_hides_kept_core_undo_without_losing_it") {
            return;
        }
        use crate::checks::{Finding, Severity};
        use olo_system::cores;
        use std::fs;

        let scratch = crate::test_dir::new("doctor-kept-history-");
        let root = scratch.path();
        let file = crate::kept_core::conf_path(root);
        let cpus = root.join(cores::CPU_DIR.trim_start_matches('/'));
        fs::create_dir_all(&cpus).unwrap();
        fs::write(cpus.join("online"), "0-9").unwrap();
        let online: Vec<_> = (0..10).collect();
        let first = cores::system_conf(&online, &[9]);
        let second = cores::system_conf(&online, &[8]);
        let legacy = Applied { root: true, undo: vec![Step::KeepOffCores { kept: vec![9], on: false }, Step::RemoveFile { path: cores::SYSTEM_CONF.into() }], ..fix("kept-core") };
        let visible = || with_history_at(root, Report::default).applied.remove("applied:kept-core");
        crate::kept_core::apply(root, None, Some(&first)).unwrap();
        add(legacy.clone()).unwrap();
        assert_eq!(visible().as_ref(), Some(&legacy));

        // The same file is hidden behind a link for one scan. Doctor
        // cannot tell whether the administrator changed the contents.
        let aside = root.join("aside");
        fs::rename(&file, &aside).unwrap();
        std::os::unix::fs::symlink(&aside, &file).unwrap();
        let blocked = with_history_at(root, || {
            let mut report = Report::default();
            report.findings.push(Finding { id: legacy.id.clone(), severity: Severity::Advice, title: "Kept Core".into(), detail: crate::kept_core::protected().into(), fix: None });
            report
        });
        assert!(blocked.action("applied:kept-core").is_none());
        assert_eq!(all(), [legacy.clone()]);
        fs::remove_file(&file).unwrap();
        fs::rename(&aside, &file).unwrap();
        assert_eq!(visible().as_ref(), Some(&legacy));

        // A later choice never borrows the old Undo. Doctor replaces
        // the record when its own change succeeds.
        let changes = crate::kept_core::steps(true, &[8], &online, root).unwrap();
        crate::kept_core::apply(root, Some(&first), Some(&second)).unwrap();
        assert!(visible().is_none());
        let (undo, _) = crate::fix::undo_of(changes.iter().map(Step::inverse).collect());
        let updated = Applied { root: true, undo, ..fix("kept-core") };
        add(updated.clone()).unwrap();
        assert_eq!(all(), [updated.clone()]);
        assert_eq!(visible().as_ref(), Some(&updated));
        crate::kept_core::apply(root, Some(&second), Some(&first)).unwrap();
        assert!(visible().is_none());
    }

    #[test]
    fn two_receivers_at_one_port_keep_independent_undo() {
        if !own_history("two_receivers_at_one_port_keep_independent_undo") {
            return;
        }
        use std::fs;
        let scratch = crate::test_dir::new("doctor-receivers-");
        let root = scratch.path();
        let device = root.join("sys/bus/usb/devices/3-2");
        let path = Path::new("/sys/bus/usb/devices/3-2/power/control");
        let plug = |serial: &str| {
            fs::create_dir_all(device.join("power")).unwrap();
            fs::write(device.join("idVendor"), "1234").unwrap();
            fs::write(device.join("idProduct"), "00aa").unwrap();
            fs::write(device.join("serial"), serial).unwrap();
            fs::write(device.join("power/control"), "on").unwrap();
            let undo = crate::port::Power::read(root, path).unwrap().step(path.to_owned(), "auto");
            Applied { title: serial.into(), undo: vec![undo], ..fix("autosuspend:3-2") }
        };
        let first = plug("one");
        add(first.clone()).unwrap();
        fs::rename(&device, root.join("away")).unwrap();
        let second = plug("two");
        add(second.clone()).unwrap();
        add(second).unwrap();
        let report = with_history_at(root, Report::default);
        assert_eq!(report.applied.len(), 1);
        let selected = report.applied.values().next().unwrap();
        assert_eq!(selected.title, "two");
        remove(selected).unwrap();
        assert_eq!(all(), [first.clone()]);
        fs::rename(&device, root.join("other")).unwrap();
        fs::rename(root.join("away"), &device).unwrap();
        let back = with_history_at(root, Report::default);
        assert_eq!(back.applied.values().collect::<Vec<_>>(), [&first]);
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

    fn installed_rule(path: &Path, contents: &str) {
        std::fs::write(path, contents).unwrap();
        std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
    }

    #[test]
    fn a_second_dock_on_the_same_profile_keeps_both_arp_undos() {
        if !own_history("a_second_dock_on_the_same_profile_keeps_both_arp_undos") {
            return;
        }
        // The finding ID and both interface names can stay the same.
        // The installed rules have different generation receipts.
        let entry = |n: u8| {
            let receipt = serde_json::from_value(serde_json::json!({"generation": vec![n; 32]})).unwrap();
            Applied {
                root: true,
                network_adapters: Some(["wifi0".into(), "dock0".into()]),
                undo: vec![Step::Network(Box::new(crate::network::Repair::RestoreArp(receipt)))],
                kept: vec![],
                ..fix("network-000000000000000000000001")
            }
        };
        let (first, second) = (entry(1), entry(2));
        add(first.clone()).unwrap();
        add(second.clone()).unwrap();
        add(second.clone()).unwrap();
        let mut report = Report::default();
        for saved in all() {
            saved.show_in(&mut report);
        }
        assert_eq!(report.undo.len(), 2);
        let old = Applied::selected(&report, &report.undo[0].id).unwrap();
        let new = Applied::selected(&report, &report.undo[1].id).unwrap();
        assert_eq!(old, first);
        assert_eq!(new.undo, second.undo);
        remove(&new).unwrap();
        assert_eq!(all(), [first]);
        remove(&old).unwrap();
        assert!(all().is_empty());
    }

    #[test]
    fn a_port_only_undo_from_an_older_doctor_cannot_touch_a_replacement() {
        if !own_history("a_port_only_undo_from_an_older_doctor_cannot_touch_a_replacement") {
            return;
        }
        let scratch = crate::test_dir::new("doctor-power-history-");
        let root = scratch.path();
        let control = root.join("sys/bus/usb/devices/3-4/power/control");
        std::fs::create_dir_all(control.parent().unwrap()).unwrap();
        std::fs::write(&control, "on").unwrap();
        let rule = root.join("etc/udev/rules.d/95-olo-input.rules");
        std::fs::create_dir_all(rule.parent().unwrap()).unwrap();
        installed_rule(&rule, crate::checks::INPUT_RULE);
        let saved = root.join("unrelated");
        std::fs::write(&saved, "leave me").unwrap();
        let data = r#"[{"id":"autosuspend:3-4","title":"Mouse","label":"Keep It Awake","at":10,"root":true,
            "undo":[{"WriteSysfs":{"path":"/sys/bus/usb/devices/3-4/power/control","value":"auto"}},
            {"RemoveFile":{"path":"/etc/udev/rules.d/95-olo-input.rules"}}]}]"#;
        std::fs::write(path(), data).unwrap();
        let before = all();
        let report = with_history_at(root, Report::default);
        let steps = &report.action("applied:autosuspend:3-4").unwrap().steps;
        assert!(matches!(&steps[..], [Step::RemoveFile { path }] if path.ends_with("95-olo-input.rules")));
        assert_eq!(report.applied["applied:autosuspend:3-4"], before[0]);
        assert_eq!(all(), before);
        std::fs::write(&rule, "administrator edit").unwrap();
        assert!(!crate::port::ready(root, &steps[0]));
        assert!(with_history_at(root, Report::default).action("applied:autosuspend:3-4").is_none());
        assert_eq!(all(), before);
        assert_eq!(std::fs::read(rule).unwrap(), b"administrator edit");
        assert_eq!(std::fs::read(control).unwrap(), b"on");
        assert_eq!(std::fs::read(saved).unwrap(), b"leave me");
    }

    #[test]
    fn an_absent_hub_keeps_its_exact_saved_power_setting() {
        if !own_history("an_absent_hub_keeps_its_exact_saved_power_setting") {
            return;
        }
        let scratch = crate::test_dir::new("doctor-hub-history-");
        let root = scratch.path();
        let slot = root.join("sys/bus/pci/devices/0000:11:00.0");
        let hub = slot.join("usb7");
        let control = hub.join("power/control");
        std::fs::create_dir_all(control.parent().unwrap()).unwrap();
        std::fs::write(slot.join("vendor"), "0x8086").unwrap();
        std::fs::write(slot.join("device"), "0x5782").unwrap();
        std::fs::write(&control, "on").unwrap();
        let id = "usb2:thunderbolt5:0000:11:00.0";
        let path = Path::new("/sys/bus/pci/devices/0000:11:00.0/usb7/power/control");
        let change = crate::port::Power::read(root, path).unwrap().step(path.to_owned(), "auto");
        let saved = Applied { undo: vec![change.clone()], ..fix(id) };
        add(saved.clone()).unwrap();
        let scan = || {
            let mut report = Report::default();
            report.undo.push(Undo { id: format!("{id}:undo"), title: "Computed".into(), fix: Fix { root: true, label: "Let It Sleep".into(), steps: vec![] } });
            report
        };
        let undo = format!("applied:{id}");
        std::fs::rename(&hub, root.join("unplugged")).unwrap();
        let report = with_history_at(root, scan);
        assert!(report.action(&undo).is_none());
        assert!(report.undo.is_empty(), "the computed action would put a replacement hub to sleep");
        assert_eq!(all(), [saved]);
        std::fs::rename(root.join("unplugged"), &hub).unwrap();
        let report = with_history_at(root, scan);
        assert_eq!(report.undo.len(), 1);
        assert_eq!(report.action(&undo).unwrap().steps, [change]);
    }

    #[test]
    fn installing_only_the_thunderbolt_rule_preserves_preexisting_power_settings() {
        if !own_history("installing_only_the_thunderbolt_rule_preserves_preexisting_power_settings") {
            return;
        }
        let scratch = crate::test_dir::new("doctor-rule-only-");
        let root = scratch.path();
        let path = Path::new("/etc/udev/rules.d/75-olo-thunderbolt-usb.rules");
        let rule = root.join(path.strip_prefix("/").unwrap());
        std::fs::create_dir_all(rule.parent().unwrap()).unwrap();
        installed_rule(&rule, crate::checks::THUNDERBOLT_USB_RULE);
        let id = "usb2:thunderbolt5:0000:11:00.0";
        // Every control was already on. Only the file needs undoing.
        let change = Step::RemoveFile { path: path.into() };
        let saved = Applied { undo: vec![change.clone()], ..fix(id) };
        add(saved.clone()).unwrap();
        let scan = |first: &str| {
            let mut report = Report::default();
            report.undo.push(Undo { id: format!("{first}:undo"), title: "Computed".into(), fix: Fix { root: true, label: "Let It Sleep".into(), steps: vec![] } });
            report
        };
        for first in [id, "usb2:thunderbolt5:0000:22:00.0"] {
            let report = with_history_at(root, || scan(first));
            assert_eq!(report.undo.len(), 1);
            assert_eq!(report.action(&format!("applied:{id}")).unwrap().steps, [change.clone()]);
            assert_eq!(all(), [saved.clone()]);
        }
        std::fs::set_permissions(&rule, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        assert!(with_history_at(root, Report::default).undo.is_empty());
        installed_rule(&rule, "administrator edit");
        assert!(with_history_at(root, Report::default).undo.is_empty());
        assert_eq!(std::fs::read(rule).unwrap(), b"administrator edit");
        assert_eq!(all(), [saved]);
    }

    #[test]
    fn reboot_keeps_the_rule_undo_without_writing_a_new_controller() {
        if !own_history("reboot_keeps_the_rule_undo_without_writing_a_new_controller") {
            return;
        }
        let scratch = crate::test_dir::new("doctor-reboot-");
        let root = scratch.path();
        let boot = root.join("proc/sys/kernel/random/boot_id");
        let rule = "/etc/udev/rules.d/75-olo-thunderbolt-usb.rules";
        let path = Path::new("/sys/bus/pci/devices/0000:11:00.0/power/control");
        let control = root.join(path.strip_prefix("/").unwrap());
        let slot = control.parent().unwrap().parent().unwrap();
        let file = root.join(&rule[1..]);
        for p in [&boot, &file, &control] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        }
        installed_rule(&file, crate::checks::THUNDERBOLT_USB_RULE);
        std::fs::write(&boot, "first").unwrap();
        std::fs::write(slot.join("vendor"), "0x8086").unwrap();
        std::fs::write(slot.join("device"), "0x5782").unwrap();
        std::fs::write(&control, "auto").unwrap();
        let change = crate::port::Power::read(root, path).unwrap().apply(root, path, "on").unwrap().unwrap();
        std::fs::write(&control, "on").unwrap();
        let remove = Step::RemoveFile { path: rule.into() };
        let id = "usb2:thunderbolt5:0000:11:00.0";
        let saved = Applied { undo: vec![change, remove.clone()], ..fix(id) };
        add(saved.clone()).unwrap();
        let undo = format!("applied:{id}");
        assert_eq!(with_history_at(root, Report::default).action(&undo).unwrap().steps, saved.undo);
        std::fs::write(&boot, "second").unwrap();
        let report = with_history_at(root, Report::default);
        assert_eq!(report.action(&undo).unwrap().steps, [remove]);
        assert_eq!(report.applied[&undo], saved);
        assert_eq!(std::fs::read(control).unwrap(), b"on");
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
