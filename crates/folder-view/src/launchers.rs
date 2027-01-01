//! Tracker shows a .desktop file by its filename until its main command
//! matches an installed or approved command. Only then does Tracker use
//! the declared name and icon. Edit Name follows that choice.
//! Opening one starts it, after asking first when Olo can't vouch for
//! what it runs (`olo_xdg::launcher`). A launcher whose program is gone
//! is drawn as a broken link is, and opening it names the program.
//! Everything here that reads or writes a file, or starts a program, runs
//! on a worker.

use std::{
    collections::VecDeque,
    io,
    path::Path,
    sync::{Arc, OnceLock},
};

use olo_kit::Menu;
use olo_sync::Mutex;
use olo_xdg::{desktop_entry::DesktopEntry, launcher as xl};

use crate::fs::Entry;

/// A launcher as an item shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Launcher {
    /// What its file says: its name (in the person's language where it
    /// has one), its command, its actions.
    pub entry: DesktopEntry,
    /// Its icon, as the views name icons: the one it names where Olo or
    /// an icon theme has that, else an application's.
    pub icon: Arc<str>,
    pub label: String,
    trusted: bool,
    /// The program it runs, as written, where that isn't on this computer.
    pub missing: Option<String>,
}

/// The menu commands that start a launcher's actions: this, then the
/// action's id.
pub const ACTION: &str = "launcher-action:";

/// Whether the item at `path` may be a launcher: a file on this computer
/// named `….desktop`. Only those are read as one.
pub fn may_be(path: &Path) -> bool {
    !crate::fs::is_remote(path) && path.file_name().is_some_and(|n| n.as_encoded_bytes().ends_with(b".desktop"))
}

#[cfg(test)]
thread_local! {
    pub(crate) static READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The launcher in the file at `path`, if it is one. It reads the file
/// and looks for its icon and program: for a worker, as a folder is
/// listed.
pub(crate) fn read(path: &Path, permissions: &OnceLock<xl::Permissions>) -> Option<Arc<Launcher>> {
    if !may_be(path) {
        return None;
    }
    #[cfg(test)]
    READS.set(READS.get() + 1);
    let entry = xl::read(path)?;
    let trusted = xl::Launch::of(&entry, None).is_some_and(|l| permissions.get_or_init(xl::Permissions::load).allows(&l));
    let label = if trusted { xl::shown_name(&entry.name) } else { xl::shown_name(&path.file_name()?.to_string_lossy()) };
    let icon = trusted.then(|| entry.icon.as_deref().and_then(found_icon)).flatten().unwrap_or_else(|| Arc::from("application"));
    let missing = xl::missing_program(&entry);
    Some(Arc::new(Launcher { entry, icon, label, trusted, missing }))
}

/// Cache successful icon lookups. A row owns its reference even if
/// another folder evicts the name while this window is open.
fn found_icon(name: &str) -> Option<Arc<str>> {
    const CAPACITY: usize = 256;
    static FOUND: Mutex<VecDeque<Arc<str>>> = Mutex::new(VecDeque::new());
    if name.is_empty() || name.len() > 4096 || (!name.starts_with('/') && name.contains('/')) {
        return None;
    }
    if let Some(found) = FOUND.lock().ok()?.iter().find(|s| s.as_ref() == name) {
        return Some(found.clone());
    }
    olo_xdg::find_icon(name, 64)?;
    let mut found = FOUND.lock().ok()?;
    if found.len() == CAPACITY {
        found.pop_front();
    }
    let name = Arc::<str>::from(name);
    found.push_back(name.clone());
    Some(name)
}

/// Adds an item for each action of the chosen launcher (a web app's
/// pages), to follow Open in its menu. It adds nothing unless exactly one
/// launcher is chosen and its program is there.
pub fn action_items(mut menu: Menu, chosen: &[Entry]) -> Menu {
    if let [one] = chosen
        && let Some(l) = one.active_launcher().filter(|l| l.missing.is_none())
    {
        for a in &l.entry.actions {
            menu = menu.item(xl::shown_name(&a.name), format!("{ACTION}{}", a.id));
        }
    }
    menu
}

/// Starts action `id` of the launcher at `path`, as it is on disk now
/// (off the UI thread).
pub fn run_action(path: &Path, id: &str) {
    let (path, id) = (path.to_owned(), id.to_owned());
    std::thread::spawn(move || {
        if let Some(e) = crate::fs::entry_on_worker(&path) {
            open(&e, Some(&id));
        }
    });
}

/// Opens launcher `e`, or its action `action`. What it runs starts at
/// once when Olo can vouch for it (`olo_xdg::launcher::Launch::trusted`).
/// Otherwise the person is shown exactly what runs and asked first. One
/// whose program is gone says so. It reads files and starts a program, so
/// it runs on a worker, with `e` read just before.
pub(crate) fn open(e: &Entry, action: Option<&str>) {
    let Some(l) = e.active_launcher() else { return };
    let Some(launch) = xl::Launch::of(&l.entry, action) else {
        crate::fs::cannot_open(olo_kit::tr!("“{}” can’t be opened.", e.label()));
        return;
    };
    if let Some(program) = &l.missing {
        crate::fs::cannot_open(format!("{}\n\n{}", olo_kit::tr!("“{}” can’t be opened.", e.label()), olo_kit::tr!("The program it runs isn’t on this computer: {}.", xl::shown_name(program))));
        return;
    }
    if launch.trusted() {
        said(&launch, launch.start());
    } else {
        ask(launch, e.path.clone());
    }
}

/// The question's buttons, in English as every alert gives them (the
/// alert says them in the person's language). Cancel is last, the
/// default, so Return cancels as Escape does (it takes Cancel wherever
/// it stands): only a click on Launch launches.
const BUTTONS: [&str; 2] = ["Launch", "Cancel"];
const LAUNCH: usize = 0;

/// Asks whether to start `launch`, showing what it runs.
fn ask(launch: xl::Launch, path: std::path::PathBuf) {
    let question = match &launch.action {
        Some(action) => olo_kit::tr!("Launch “{}” from “{}”?", xl::shown_name(action), xl::shown_name(&launch.launcher)),
        None => olo_kit::tr!("Launch “{}”?", xl::shown_name(&launch.launcher)),
    };
    // (The command goes on a list line of its own, so a long one wraps
    // under itself instead of running into the sentences around it. The
    // advice follows a paragraph below.)
    let text = format!(
        "{question}\n\n{}\n• {}\n\n{}",
        olo_kit::tr!("It isn’t one of your installed applications, and it runs:"),
        launch.shown(),
        olo_kit::tr!("Launch it only if you know where it came from. After that it opens without asking, until what it runs changes.")
    );
    let _ = olo_kit::widgets::open_app_alert("Tracker", "warning", &text, &BUTTONS, move |choice| {
        let path = path.clone();
        answered(choice, &launch, move |l| {
            let started = l.start_allowed();
            if started.is_ok() && l.action.is_none() {
                crate::ask(crate::FolderAsk::Reread(vec![path]));
            }
            said(&l, started);
        });
    });
}

/// What the answer `choice` to the question about `launch` does: Launch
/// has `allow` start it on a worker (which keeps it once it has started).
/// Cancel, Return, Escape and the alert closed do nothing.
fn answered(choice: Option<usize>, launch: &xl::Launch, allow: impl FnOnce(xl::Launch) + Send + 'static) {
    if choice == Some(LAUNCH) {
        let launch = launch.clone();
        std::thread::spawn(move || allow(launch));
    }
}

/// Says that `launch` didn't start, if it didn't.
fn said(launch: &xl::Launch, started: io::Result<()>) {
    if let Err(e) = started {
        let name = launch.action.as_deref().unwrap_or(&launch.launcher);
        crate::fs::cannot_open(olo_kit::tr!("Couldn’t launch “{}”: {}", xl::shown_name(name), e));
    }
}

impl Launcher {
    /// None tells Edit Name to select the file stem and keep its extension.
    pub fn application_name(&self) -> Option<&str> {
        self.trusted.then_some(self.entry.name.as_str())
    }
}

/// Read the file and its permission again on the worker before changing it.
/// A file rename returns a new path so Tracker can offer Undo.
pub fn rename(path: &Path, typed: &str) -> Option<(String, io::Result<std::path::PathBuf>, bool)> {
    rename_with(path, typed, &OnceLock::new())
}

fn rename_with(path: &Path, typed: &str, permissions: &OnceLock<xl::Permissions>) -> Option<(String, io::Result<std::path::PathBuf>, bool)> {
    match rename_label_with(path, typed, permissions) {
        RenameTarget::File => Some((xl::shown_name(&crate::fs::leaf_name(path)), crate::fs::rename(path, typed), true)),
        RenameTarget::Unchanged => None,
        RenameTarget::Label(name, result, retry) => Some((name, result, retry)),
    }
}

pub enum RenameTarget {
    /// The caller still needs to rename the file.
    File,
    Unchanged,
    /// The old label, the result of changing it and whether the field can reopen.
    Label(String, io::Result<std::path::PathBuf>, bool),
}

/// Edit an approved launcher's label on the worker. Leave filename
/// changes to the caller, even for an unapproved launcher.
pub fn rename_label(path: &Path, typed: &str, edits_label: Option<bool>) -> io::Result<RenameTarget> {
    let launcher = checked_launcher(path, edits_label)?;
    Ok(rename_entry(path, typed, launcher.as_deref()))
}

/// Consent to a file rename cannot change an application's label.
pub fn still_file(path: &Path) -> io::Result<()> {
    if may_be(path) {
        checked_launcher(path, Some(false))?;
    }
    Ok(())
}

fn checked_launcher(path: &Path, edits_label: Option<bool>) -> io::Result<Option<Arc<Launcher>>> {
    let generation = olo_xdg::experimental::generation();
    let launcher = read(path, &OnceLock::new());
    if let Some(expected) = edits_label {
        let now = launcher.as_deref().and_then(Launcher::application_name).is_some();
        if expected != now || generation != olo_xdg::experimental::generation() && launcher.as_ref().is_none_or(|l| l.entry.is_otalk()) {
            return Err(io::Error::other("The item or its folder changed. Try renaming it again."));
        }
    }
    Ok(launcher)
}

fn rename_label_with(path: &Path, typed: &str, permissions: &OnceLock<xl::Permissions>) -> RenameTarget {
    rename_entry(path, typed, read(path, permissions).as_deref())
}

fn rename_entry(path: &Path, typed: &str, launcher: Option<&Launcher>) -> RenameTarget {
    if let Some(l) = launcher
        && let Some(name) = l.application_name()
    {
        if name == typed {
            return RenameTarget::Unchanged;
        }
        let result = set_name(path, typed).map(|()| path.to_owned());
        return RenameTarget::Label(l.label.clone(), result, !path.is_symlink());
    }
    if typed == crate::fs::leaf_name(path) { RenameTarget::Unchanged } else { RenameTarget::File }
}

/// Sets the name the launcher at `path` shows (Edit Name on a launcher).
/// The file keeps its own name. A launcher that is a link isn't changed:
/// its name is the file's it leads to. It reads and writes the file: for
/// a worker.
pub fn set_name(path: &Path, name: &str) -> io::Result<()> {
    xl::set_name(path, name).map_err(|e| match e.raw_os_error() {
        Some(libc::ELOOP) => io::Error::new(io::ErrorKind::InvalidInput, olo_kit::tr!("it’s a link, and its name comes from the launcher it leads to")),
        _ => e,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launcher_edit_name_moves_the_file_until_approved() {
        let dir = crate::test_dir::new("tracker-rename");
        let file = dir.path().join("notes.desktop");
        let contents = "[Desktop Entry]\nType=Application\nName=Report.pdf\nExec=/bin/true sam\n";
        std::fs::write(&file, contents).unwrap();
        let permissions = OnceLock::from(xl::Permissions::from_entries(&[], &dir.path().join("trusted-launchers")));
        assert_eq!(read(&file, &permissions).unwrap().application_name(), None);
        assert!(matches!(rename_label_with(&file, "ideas.desktop", &permissions), RenameTarget::File));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), contents);
        assert!(!dir.path().join("ideas.desktop").exists());
        let moved = rename_with(&file, "ideas.desktop", &permissions).unwrap().1.unwrap();
        assert_eq!(moved, dir.path().join("ideas.desktop"));
        assert!(!file.exists());
        assert_eq!(std::fs::read_to_string(moved).unwrap(), contents);
    }

    #[test]
    fn launcher_edit_name_keeps_the_file_after_approval() {
        let dir = crate::test_dir::new("tracker-rename");
        let file = dir.path().join("notes.desktop");
        std::fs::write(&file, "[Desktop Entry]\nType=Application\nName=Calendar\nExec=/bin/true sam\n").unwrap();
        let kept = dir.path().join("trusted-launchers");
        let entry = xl::read(&file).unwrap();
        xl::Launch::of(&entry, None).unwrap().start_allowed_in(&kept, |_| Ok(())).unwrap();
        let permissions = OnceLock::from(xl::Permissions::from_entries(&[], &kept));
        assert_eq!(read(&file, &permissions).unwrap().application_name(), Some("Calendar"));
        assert_eq!(rename_with(&file, "Schedule", &permissions).unwrap().1.unwrap(), file);
        assert_eq!(xl::read(&file).unwrap().name, "Schedule");
        assert!(matches!(rename_label_with(&file, "Schedule", &permissions), RenameTarget::Unchanged));
        let RenameTarget::Label(_, result, _) = rename_label_with(&file, "Agenda", &permissions) else { panic!("expected a label change") };
        assert_eq!(result.unwrap(), file);
        assert_eq!(xl::read(&file).unwrap().name, "Agenda");
    }

    #[test]
    fn only_the_main_command_reveals_the_name_and_icon() {
        let dir = crate::test_dir::new("tracker-permission");
        let file = dir.path().join("notes.desktop");
        let kept = dir.path().join("trusted-launchers");
        let icon = dir.path().join("calendar.svg");
        std::fs::write(&icon, "<svg/>").unwrap();
        let text = format!(
            "[Desktop Entry]\nType=Application\nName=My\\notes\u{202e}Hidden\nIcon={}\nExec=/bin/true %k\nActions=Other;\n[Desktop Action Other]\nName=Other\nExec=/bin/true other\n",
            icon.display()
        );
        std::fs::write(&file, text).unwrap();
        let entry = xl::read(&file).unwrap();
        let listed = || read(&file, &OnceLock::from(xl::Permissions::from_entries(&[], &kept))).unwrap();
        xl::Launch::of(&entry, Some("Other")).unwrap().start_allowed_in(&kept, |_| Ok(())).unwrap();
        let hidden = listed();
        assert_eq!((hidden.label.as_str(), hidden.icon.as_ref()), ("notes.desktop", "application"));
        xl::Launch::of(&entry, None).unwrap().start_allowed_in(&kept, |_| Ok(())).unwrap();
        let allowed = listed();
        assert_eq!(allowed.label, r"My\\notes\u{202E}Hidden");
        assert_eq!(allowed.entry.name, entry.name);
        assert_eq!(allowed.icon.as_ref(), icon.to_str().unwrap());
    }

    /// A launcher Olo can't vouch for is started by a click on Launch
    /// alone: Return (the default button), Escape (Cancel) and closing the
    /// question start nothing and keep nothing.
    #[test]
    fn only_launch_starts_a_launcher_asked_about() {
        const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(75);
        let dir = crate::test_dir::new("olo-tracker-launch-asked");
        let p = dir.path().join("report.desktop");
        std::fs::write(&p, "[Desktop Entry]\nType=Application\nName=Report\nExec=/bin/sh -c \"echo hi\"\n").unwrap();
        let launch = xl::Launch::of(&xl::read(&p).unwrap(), None).unwrap();
        let kept = dir.path().join("trusted-launchers");
        let cancel = BUTTONS.iter().position(|b| *b == "Cancel");
        for choice in [Some(BUTTONS.len() - 1), cancel, None] {
            let (tx, rx) = std::sync::mpsc::channel::<()>();
            answered(choice, &launch, move |_| tx.send(()).unwrap());
            assert!(rx.recv().is_err(), "{choice:?} started it");
        }
        assert!(!kept.exists());
        // Launch starts what was shown, and keeps it.
        let (tx, rx) = std::sync::mpsc::channel();
        let to = kept.clone();
        answered(Some(LAUNCH), &launch, move |l| {
            let mut started = Vec::new();
            let r = l.start_allowed_in(&to, |argv| {
                started = argv.to_vec();
                Ok(())
            });
            tx.send(r.map(|()| started)).unwrap();
        });
        assert_eq!(xl::shown(&rx.recv_timeout(HANG_GUARD).unwrap().unwrap()), launch.shown());
        assert!(launch.trusted_among(&[], &kept));
    }
}
