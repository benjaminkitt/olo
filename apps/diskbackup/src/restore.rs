//! Restore (File ▸ Restore…, Browse Backups…): desktop wrapper around the
//! shared [`olo_diskbackup_ui::restore`] layout.

use std::{
    collections::HashSet,
    os::unix::ffi::OsStrExt as _,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
};

use olo_diskbackup::{
    Id, Kind, Node, Progress, Repo, Snapshot,
    restore::{Destination, FolderId, RestoreMode, find},
};
use olo_diskbackup_ui::{
    RestoreEntry,
    restore::{RestoreSnapshot, RestoreUiAct, render_restore},
};
use olo_kit::{
    Cx, Element, View,
    file_panel::{self, FilePanel, PanelResult},
    widgets::{ListModel, open_alert},
};
use olo_protocol::diskbackup::Settings;

use crate::target;

pub(crate) use olo_diskbackup_ui::words::{beside, restore_size as size, when, when_said};

/// The backup open, for the window and its workers.
type Shared = Arc<RwLock<Repo>>;

/// The tree and paths the person selected, kept through the folder
/// picker, destination check and confirmation.
#[derive(Clone)]
pub struct Plan {
    id: u64,
    destination: Destination,
    tree: Id,
    time: i64,
    pairs: Vec<(PathBuf, PathBuf)>,
    existing: HashSet<PathBuf>,
}

/// Only a missing entry is free. A dangling link also needs an answer.
pub(crate) fn occupied(path: &Path) -> Result<bool, String> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => {
            let why = olo_diskbackup_ui::words::service_error(&e.to_string());
            Err(olo_kit::tr!("Couldn’t restore: {}.", format!("{} ({why})", path.display())))
        }
    }
}

/// What a worker tells the Restore window.
pub enum Done {
    Opened(Result<(Shared, Vec<(Id, Snapshot)>), String>),
    Listed(u64, Result<(PathBuf, Vec<Node>), String>),
    Progress(u64, u64, String),
    Restored(Result<String, String>),
    Check(Plan),
    Checked(Result<Plan, String>),
    Run(RestoreMode, Plan),
    Ui(RestoreUiAct),
}

pub struct RestoreWindow {
    repo: Option<Arc<RwLock<Repo>>>,
    snapshots: Vec<(Id, Snapshot)>,
    snap: Option<usize>,
    dir: PathBuf,
    nodes: Vec<Node>,
    listing: u64,
    request: u64,
    snaps: ListModel,
    files: ListModel,
    status: (String, bool),
    restoring: Option<Arc<AtomicBool>>,
}

fn name_of(n: &Node) -> String {
    n.name_str().into_owned()
}

impl RestoreWindow {
    pub fn new(cx: &mut Cx<Self>) -> RestoreWindow {
        cx.work(
            || -> Result<_, String> {
                let s = Settings::load();
                let limits = target::Limits::new();
                limits.follow(&s);
                let store = target::store(&s.target, &limits)?;
                let repo = Repo::open(store, target::key()?, Some(target::cache())).map_err(|e| e.to_string())?;
                let mut snaps = repo.snapshots().map_err(|e| e.to_string())?;
                snaps.reverse();
                Ok((Arc::new(RwLock::new(repo)), snaps))
            },
            Done::Opened,
        );
        Self::opening()
    }

    fn opening() -> Self {
        RestoreWindow {
            repo: None,
            snapshots: Vec::new(),
            snap: None,
            dir: target::home(),
            nodes: Vec::new(),
            listing: 0,
            request: 0,
            snaps: ListModel::new(false),
            files: ListModel::new(true),
            status: (olo_kit::words::tr("Opening the backup…").into(), false),
            restoring: None,
        }
    }

    fn choose_snapshot(&mut self, i: usize, cx: &mut Cx<Self>) {
        self.snap = Some(i);
        {
            let mut state = self.snaps.state_mut();
            state.selected = [i].into();
            state.cursor = Some(i);
        }
        let dir = self.dir.clone();
        self.show(dir, cx);
    }

    fn show(&mut self, dir: PathBuf, cx: &mut Cx<Self>) {
        let (Some(repo), Some((_, snap))) = (self.repo.clone(), self.snap.and_then(|i| self.snapshots.get(i)).cloned()) else { return };
        self.listing += 1;
        let n = self.listing;
        self.dir = dir.clone();
        self.nodes.clear();
        self.files.state_mut().selected.clear();
        if self.restoring.is_none() {
            self.status = (olo_kit::words::tr("Reading…").into(), false);
        }
        cx.invalidate();
        let proxy = cx.messenger();
        std::thread::spawn(move || {
            let r = target::retrying(&repo, |repo| {
                let mut at = dir.clone();
                let node = loop {
                    match find(repo, &snap.tree, &at)? {
                        Some(n) if n.kind == Kind::Dir => break n,
                        _ if at.parent().is_some() => at = at.parent().map(Path::to_path_buf).unwrap_or_default(),
                        _ => return Ok((at, Vec::new())),
                    }
                };
                let mut nodes = match node.subtree {
                    Some(id) => repo.tree(&id)?.nodes,
                    None => Vec::new(),
                };
                nodes.sort_by(|a, b| (a.kind != Kind::Dir).cmp(&(b.kind != Kind::Dir)).then_with(|| name_of(a).to_lowercase().cmp(&name_of(b).to_lowercase())));
                Ok((at, nodes))
            });
            proxy.send(Done::Listed(n, r));
        });
    }

    fn open_row(&mut self, row: usize, cx: &mut Cx<Self>) {
        if let Some(n) = self.nodes.get(row).filter(|n| n.kind == Kind::Dir) {
            let dir = self.dir.join(std::ffi::OsStr::from_bytes(&n.name));
            self.show(dir, cx);
        }
    }

    fn up(&mut self, cx: &mut Cx<Self>) {
        if let Some(parent) = self.dir.parent().map(Path::to_path_buf) {
            self.show(parent, cx);
        }
    }

    fn selection(&mut self, here: bool) -> Option<Plan> {
        if self.restoring.is_some() {
            return None;
        }
        let (_, snapshot) = self.snapshots.get(self.snap?)?;
        let pairs: Vec<_> = self
            .files
            .state()
            .selected
            .iter()
            .filter_map(|&i| self.nodes.get(i))
            .map(|node| {
                let path = self.dir.join(std::ffi::OsStr::from_bytes(&node.name));
                (path.clone(), path)
            })
            .collect();
        if pairs.is_empty() {
            return None;
        }
        self.request += 1;
        Some(Plan { id: self.request, destination: Destination { here, parent: None }, tree: snapshot.tree, time: snapshot.time, pairs, existing: HashSet::new() })
    }

    fn restore_here(&mut self, cx: &mut Cx<Self>) {
        if let Some(plan) = self.selection(true) {
            self.check(plan, cx);
        }
    }

    fn restore_to(&mut self, cx: &mut Cx<Self>) {
        let Some(mut plan) = self.selection(false) else { return };
        let tell = cx.messenger();
        file_panel::show("Restore To", FilePanel::folder(target::home()), move |a| {
            if let PanelResult::Chosen(folder) = a.result {
                for (source, to) in &mut plan.pairs {
                    let Some(name) = source.file_name() else { return };
                    *to = folder.join(name);
                }
                tell.send(Done::Check(plan));
            }
        });
    }

    fn check(&mut self, mut plan: Plan, cx: &mut Cx<Self>) {
        if plan.id != self.request || self.restoring.is_some() {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.restoring = Some(cancel.clone());
        self.status = (olo_kit::words::tr("Checking selected files…").into(), false);
        cx.invalidate();
        cx.work(
            move || {
                for (_, to) in &plan.pairs {
                    if cancel.load(Relaxed) {
                        return Err(olo_kit::words::tr("Stopped.").into());
                    }
                    if !plan.destination.here && plan.destination.parent.is_none() {
                        let folder = FolderId::parent_of(to).map_err(|e| {
                            let why = olo_diskbackup_ui::words::service_error(&e.to_string());
                            olo_kit::tr!("Couldn’t restore: {}.", format!("{} ({why})", to.display()))
                        })?;
                        plan.destination.parent = Some(folder);
                    }
                    if occupied(to)? {
                        plan.existing.insert(to.clone());
                    }
                }
                Ok(plan)
            },
            Done::Checked,
        );
    }

    fn checked(&mut self, plan: Plan, cx: &mut Cx<Self>) {
        if plan.id != self.request {
            return;
        }
        if plan.existing.is_empty() {
            self.run(RestoreMode::New, plan, cx);
            return;
        }
        self.status = (String::new(), false);
        let what = if plan.existing.len() == 1 {
            let path = plan.existing.iter().next().unwrap();
            olo_kit::tr!("“{}” is there now.", path.display())
        } else {
            olo_kit::tr!("{} of these are there now.", plan.existing.len())
        };
        let message = olo_kit::tr!("{} Replace with the version backed up {}, or keep both (the restored one named with its time)?", what, when_said(plan.time));
        let to = cx.messenger();
        open_alert(cx, "Restore", "warning", &message, &["Cancel", "Keep Both", "Replace"], move |choice, _| {
            match choice {
                Some(1) => to.send(Done::Run(RestoreMode::KeepBoth, plan.clone())),
                Some(2) => to.send(Done::Run(RestoreMode::Replace, plan.clone())),
                _ => false,
            };
        });
    }

    fn run(&mut self, mode: RestoreMode, plan: Plan, cx: &mut Cx<Self>) {
        let Some(repo) = self.repo.clone() else { return };
        if plan.id != self.request || self.restoring.is_some() {
            return;
        }
        let Plan { destination, tree, time, mut pairs, existing, .. } = plan;
        let cancel = Arc::new(AtomicBool::new(false));
        self.restoring = Some(cancel.clone());
        self.status = (olo_kit::words::tr("Restoring…").into(), false);
        cx.invalidate();
        let proxy = cx.messenger();
        std::thread::spawn(move || {
            let progress = Progress::default();
            let done = AtomicBool::new(false);
            let r = std::thread::scope(|s| {
                s.spawn(|| {
                    while !done.load(Relaxed) {
                        std::thread::park_timeout(std::time::Duration::from_millis(250));
                        let current = progress.current.lock().map(|c| c.clone()).unwrap_or_default();
                        proxy.send(Done::Progress(progress.files.load(Relaxed), progress.bytes.load(Relaxed), current));
                    }
                });
                let r = (|| {
                    let lock = {
                        let repo = repo.read().map_err(|_| olo_diskbackup::Error::Cancelled)?;
                        target::lock_to_read(&repo, &cancel, |why| {
                            if let Ok(mut c) = progress.current.lock() {
                                *c = olo_kit::tr!("Waiting: {}", why);
                            }
                        })?
                    };
                    repo.write().map_err(|_| olo_diskbackup::Error::Cancelled)?.refresh()?;
                    let repo = repo.read().map_err(|_| olo_diskbackup::Error::Cancelled)?;
                    let r = pairs.iter_mut().try_for_each(|(from, to)| {
                        let how = if existing.contains(to.as_path()) { mode } else { RestoreMode::New };
                        if matches!(how, RestoreMode::KeepBoth) {
                            let name = to.file_name().unwrap_or_default().to_string_lossy();
                            *to = to.with_file_name(beside(&name, time));
                        }
                        how.restore_at(&repo, &tree, (from, to), destination, &cancel, &progress)
                    });
                    drop(lock);
                    r
                })();
                done.store(true, Relaxed);
                r
            });
            let out = match r {
                Ok(()) => Ok(restored(&pairs, progress.files.load(Relaxed), progress.bytes.load(Relaxed), time)),
                Err(olo_diskbackup::Error::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    Err(olo_kit::words::tr("An item with that name already exists in the destination folder.").into())
                }
                Err(olo_diskbackup::Error::Cancelled) => Err(olo_kit::words::tr("Stopped: what was restored so far is there.").into()),
                Err(e) => Err(olo_kit::tr!("Couldn’t restore: {}.", olo_diskbackup_ui::words::service_error(&e.to_string()))),
            };
            proxy.send(Done::Restored(out));
        });
    }
}

fn restored(pairs: &[(PathBuf, PathBuf)], n: u64, bytes: u64, time: i64) -> String {
    let destination = |p: &Path| match p.strip_prefix(target::home()) {
        Ok(rest) => Path::new("~").join(rest).display().to_string(),
        Err(_) => p.display().to_string(),
    };
    let files = olo_kit::diskbackup::files(n);
    match pairs {
        [(_, to)] => olo_kit::tr!("Restored {} ({}) from {} as {}.", files, size(bytes), when(time), destination(to)),
        _ => {
            let dir = pairs.first().and_then(|(_, t)| t.parent()).map(destination).unwrap_or_default();
            olo_kit::tr!("Restored {} ({}) from {} into {}.", files, size(bytes), when(time), dir)
        }
    }
}

impl View for RestoreWindow {
    type Message = Done;

    fn message(&mut self, d: Done, cx: &mut Cx<Self>) {
        match d {
            Done::Opened(Ok((repo, snaps))) => {
                self.repo = Some(repo);
                self.snapshots = snaps;
                self.status = (if self.snapshots.is_empty() { olo_kit::words::tr("Nothing backed up yet.").into() } else { String::new() }, false);
                if !self.snapshots.is_empty() {
                    self.choose_snapshot(0, cx);
                }
            }
            Done::Opened(Err(e)) => self.status = (olo_kit::tr!("The backup can’t be opened: {}.", olo_diskbackup_ui::words::service_error(&e)), true),
            Done::Listed(n, r) if n == self.listing => match r {
                Ok((dir, nodes)) => {
                    self.dir = dir;
                    self.nodes = nodes;
                    self.files.state_mut().selected.clear();
                    if self.restoring.is_none() {
                        self.status = (String::new(), false);
                    }
                }
                Err(e) => self.status = (e, true),
            },
            Done::Listed(..) => {}
            Done::Progress(files, bytes, current) => {
                if self.restoring.is_some() {
                    let shown = current.replace(&target::home().display().to_string(), "~");
                    self.status = (olo_kit::tr!("Restoring: {}, {} so far. {}", olo_kit::words::count(files, "1 file", "{n} files"), size(bytes), shown), false);
                }
            }
            Done::Check(plan) => return self.check(plan, cx),
            Done::Checked(result) => {
                if self.restoring.take().is_some_and(|stop| stop.load(Relaxed)) {
                    self.status = (olo_kit::words::tr("Stopped.").into(), false);
                } else {
                    match result {
                        Ok(plan) => self.checked(plan, cx),
                        Err(why) => self.status = (why, true),
                    }
                }
            }
            Done::Run(mode, plan) => return self.run(mode, plan, cx),
            Done::Restored(r) => {
                self.restoring = None;
                self.status = match r {
                    Ok(s) => (s, false),
                    Err(e) => (e, true),
                };
            }
            Done::Ui(act) => match act {
                RestoreUiAct::SelectSnapshot(i) if self.snap != Some(i) => return self.choose_snapshot(i, cx),
                RestoreUiAct::SelectSnapshot(_) => {}
                RestoreUiAct::OpenDir(row) => return self.open_row(row, cx),
                RestoreUiAct::Up => return self.up(cx),
                RestoreUiAct::RestoreHere => return self.restore_here(cx),
                RestoreUiAct::RestoreTo => return self.restore_to(cx),
                RestoreUiAct::Stop => {
                    if let Some(c) = &self.restoring {
                        c.store(true, Relaxed);
                    }
                }
            },
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let snaps: Rc<Vec<RestoreSnapshot>> =
            Rc::new(self.snapshots.iter().map(|(id, s)| RestoreSnapshot { id: id.hex(), time: s.time, files: s.summary.files, new_bytes: s.summary.new_bytes }).collect());
        let entries: Rc<Vec<RestoreEntry>> = Rc::new(self.nodes.iter().map(|n| RestoreEntry { name: name_of(n), is_dir: n.kind == Kind::Dir, size: n.size, mtime: n.mtime }).collect());
        let dir = self.dir.display().to_string();
        let home = target::home().display().to_string();
        render_restore(
            cx,
            &self.snaps,
            &self.files,
            snaps,
            entries,
            &dir,
            &home,
            self.dir.parent().is_some() && self.repo.is_some(),
            &self.status,
            self.restoring.is_some(),
            None,
            cx.listener(|_: &mut RestoreWindow, _: &(), cx| cx.invalidate()),
            cx.msg_with(|act: &RestoreUiAct| Done::Ui(act.clone())),
        )
    }
}

pub fn options() -> olo_kit::WindowOptions {
    olo_diskbackup_ui::restore::options("Restore")
}

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

#[cfg(test)]
pub(crate) fn private_restore_window() -> Option<olo_kit::lint::Lint> {
    let mut profile = None;
    olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |cmd| {
        let root = profile.insert(test_dir::new("restore-choice-")).path();
        let home = root.join("destination");
        std::fs::create_dir(&home).unwrap();
        cmd.env_clear()
            .current_dir(root)
            .env("HOME", home)
            .env("OLO_SOCKET", root.join("no-display"))
            .env("OLO_DISKBACKUP_KEY", "00".repeat(32))
            .env("OLO_LANGUAGE", "en")
            .env("OLO_DATA", Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data"));
        for var in ["TMPDIR", "XDG_STATE_HOME", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME"] {
            cmd.env(var, root);
        }
    })
    .is_none()
    .then(olo_kit::lint::Lint::new)
}

#[cfg(test)]
mod destination_tests {
    use super::*;
    use olo_diskbackup::{
        Key, LocalStore, Options,
        backup::{Sources, backup},
        exclude::Excludes,
    };
    use olo_kit::{WindowHandle, lint, point, px};
    use std::{
        fs,
        time::{Duration, Instant},
    };

    fn picker() -> WindowHandle<RestoreWindow> {
        // The folder panel starts in HOME. The synthetic backup and
        // the store are outside it, under the same private test root.
        let root = std::env::current_dir().unwrap();
        let source = root.join("source");
        let path = source.join("notes.txt");
        fs::create_dir(&source).unwrap();
        let table = root.join("mountinfo");
        fs::write(&table, "").unwrap();
        let mut repo = Repo::init(Arc::new(LocalStore::new(root.join("store"))), Key::generate(), Some(root.join("cache"))).unwrap();
        let excludes = Excludes::new(&[], &[], &source);
        let opts = Options { sources: Sources::new(&["~".into()], |_| source.clone()).with_table(table), excludes: &excludes, host: "test".into(), one_file_system: true };
        let take = |repo: &mut Repo, words: &str| {
            fs::write(&path, words).unwrap();
            backup(repo, &opts, None, &AtomicBool::new(false), &Progress::default()).unwrap()
        };
        let a = take(&mut repo, "chosen");
        fs::create_dir(source.join("later")).unwrap();
        let b = take(&mut repo, "selected later");
        let entry = find(&repo, &a.1.tree, &path).unwrap().unwrap();
        let window = olo_kit::open_window(options(), move |_| {
            let mut w = RestoreWindow::opening();
            w.repo = Some(Arc::new(RwLock::new(repo)));
            w.snapshots = vec![a, b];
            w.snap = Some(0);
            w.snaps.state_mut().select(0);
            w.dir = source;
            w.nodes = vec![entry];
            w.files.state_mut().select(0);
            w.status = (String::new(), false);
            w
        });
        lint::settle(&window);
        window
    }

    fn until(label: &str, mut done: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(8);
        while !done() {
            assert!(Instant::now() < end, "timed out waiting for {label}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn button(name: &'static str) -> bool {
        olo_kit::ask_windows_with(Duration::from_secs(1), move |cx, tx| {
            cx.flush_then(move |cx| {
                let nodes = olo_kit::agent::tree(cx).nodes;
                if name != "Select" && !nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Keep Both")) {
                    return;
                }
                if let Some(b) = nodes.iter().find(|n| n.role == "Button" && n.enabled && n.name.as_deref() == Some(name)) {
                    cx.click_at(point(px(b.x + b.width / 2.0), px(b.y + b.height / 2.0)));
                    let _ = tx.send(());
                }
            });
        })
        .len()
            == 1
    }

    #[test]
    fn restore_destination_asks_before_writing_into_the_chosen_folder() {
        let Some(_lint) = private_restore_window() else { return };
        let dest = target::home().join("notes.txt");
        fs::write(&dest, "edited").unwrap();
        let window = picker();
        for answer in ["Cancel", "Keep Both", "Replace"] {
            window.messenger().send(Done::Ui(RestoreUiAct::RestoreTo));
            until("the folder picker", || button("Select"));
            until("the replacement alert", || {
                assert_eq!(fs::read_to_string(&dest).unwrap(), "edited", "Restore To wrote over the file before asking");
                button(answer)
            });
            lint::settle(&window);
            match answer {
                "Cancel" => assert_eq!(fs::read_to_string(&dest).unwrap(), "edited"),
                "Keep Both" => {
                    until("the second copy", || fs::read_dir(target::home()).unwrap().flatten().any(|e| e.path() != dest && fs::read_to_string(e.path()).is_ok_and(|s| s == "chosen")));
                    assert_eq!(fs::read_to_string(&dest).unwrap(), "edited");
                    lint::until_drawn(&window, "Restore to finish", |w, _| w.restoring.is_none());
                }
                _ => until("the replacement", || fs::read_to_string(&dest).unwrap() == "chosen"),
            }
        }
    }

    #[test]
    fn restore_destination_cannot_redirect_an_open_replace_question() {
        let Some(_lint) = private_restore_window() else { return };
        let root = std::env::current_dir().unwrap();
        let old = root.join("selected");
        let new = root.join("unrelated");
        for folder in [&old, &new] {
            fs::create_dir(folder).unwrap();
        }
        fs::write(old.join("notes.txt"), "selected").unwrap();
        fs::write(new.join("notes.txt"), "unrelated").unwrap();
        let chosen = root.join("chosen");
        std::os::unix::fs::symlink(&old, &chosen).unwrap();
        let window = picker();
        let mut plan = lint::drawn(&window, |cx| cx.update_main_view(|w: &mut RestoreWindow, _| w.selection(false).unwrap()).unwrap());
        plan.pairs[0].1 = chosen.join("notes.txt");
        window.messenger().send(Done::Check(plan));
        until("the original replacement question", || {
            !olo_kit::ask_windows_with(Duration::from_secs(1), |cx, tx| {
                cx.flush_then(move |cx| {
                    if olo_kit::agent::tree(cx).nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Keep Both")) {
                        let _ = tx.send(());
                    }
                });
            })
            .is_empty()
        });
        fs::remove_file(&chosen).unwrap();
        std::os::unix::fs::symlink(&new, &chosen).unwrap();
        until("the Replace button", || button("Replace"));
        lint::until_drawn(&window, "Restore to finish", |w: &mut RestoreWindow, _| w.restoring.is_none() && !w.status.0.is_empty());
        assert_eq!(fs::read_to_string(new.join("notes.txt")).unwrap(), "unrelated");
        assert_eq!(fs::read_to_string(old.join("notes.txt")).unwrap(), "selected");
        assert!(lint::drawn(&window, |cx| cx.update_main_view(|w: &mut RestoreWindow, _| w.status.1).unwrap()));
    }

    #[test]
    fn restore_destination_keeps_the_snapshot_chosen_before_the_folder_picker() {
        let Some(_lint) = private_restore_window() else { return };
        let window = picker();
        window.messenger().send(Done::Ui(RestoreUiAct::RestoreTo));
        window.messenger().send(Done::Ui(RestoreUiAct::SelectSnapshot(1)));
        lint::until_drawn(&window, "the second snapshot", |w, _| w.snap == Some(1));
        until("the folder picker", || button("Select"));
        let dest = target::home().join("notes.txt");
        until("the restored file", || dest.is_file());
        assert_eq!(fs::read_to_string(dest).unwrap(), "chosen");
    }

    #[test]
    fn restore_destination_follows_the_folder_the_older_snapshot_actually_contains() {
        let Some(_lint) = private_restore_window() else { return };
        let window = picker();
        window.messenger().send(Done::Ui(RestoreUiAct::SelectSnapshot(1)));
        lint::until_drawn(&window, "the folder in the newer snapshot", |w, _| w.snap == Some(1) && w.status.0.is_empty());
        window.messenger().send(Done::Ui(RestoreUiAct::OpenDir(0)));
        lint::until_drawn(&window, "the empty folder", |w, _| w.dir.ends_with("later") && w.status.0.is_empty());
        window.messenger().send(Done::Ui(RestoreUiAct::SelectSnapshot(0)));
        lint::until_drawn(&window, "the older snapshot", |w, _| w.snap == Some(0) && w.status.0.is_empty());
        let source = std::env::current_dir().unwrap().join("source").display().to_string();
        let nodes = lint::nodes(&window);
        assert!(nodes.iter().any(|n| n.name.as_deref() == Some(source.as_str())), "Restore still showed the missing subfolder");
        lint::drawn(&window, |cx| {
            cx.update_main_view(|w: &mut RestoreWindow, cx| {
                w.files.state_mut().select(0);
                w.message(Done::Ui(RestoreUiAct::RestoreTo), cx);
            })
            .unwrap();
        });
        until("the folder picker", || button("Select"));
        let dest = target::home().join("notes.txt");
        until("the file from the displayed folder", || dest.is_file());
        assert_eq!(fs::read_to_string(dest).unwrap(), "chosen");
    }

    #[test]
    fn restore_destination_explains_a_failed_in_place_check() {
        let Some(_lint) = private_restore_window() else { return };
        let window = picker();
        let dir = std::env::current_dir().unwrap().join("source");
        fs::rename(&dir, dir.with_file_name("old")).unwrap();
        fs::write(&dir, "a file now").unwrap();
        window.messenger().send(Done::Ui(RestoreUiAct::RestoreHere));
        lint::until_drawn(&window, "the failed check", |w, _| w.status.1);
        let reason = lint::drawn(&window, |cx| cx.update_main_view(|w: &mut RestoreWindow, _| w.status.0.clone()).unwrap());
        assert!(reason.contains("notes.txt"), "the error must identify the unchecked destination: {reason}");
        assert_eq!(fs::read_to_string(dir).unwrap(), "a file now");
    }
}

#[test]
fn the_restore_window_distinguishes_a_file_from_a_folder_and_keeps_the_path() {
    crate::test_language::in_language("de", || {
        let mut lint = olo_kit::lint::Lint::new();
        for (names, count, expected, place) in
            [(vec!["Open"], 1, "1 Datei (10 Byte)", "als /example/Save/Open wiederhergestellt."), (vec!["Open", "New"], 2, "2 Dateien (10 Byte)", "in /example/Save wiederhergestellt.")]
        {
            let nodes = lint.tree_after(
                &options(),
                |_| RestoreWindow::opening(),
                move |w, cx| {
                    let pairs = names.into_iter().map(|name| (PathBuf::from(name), Path::new("/example/Save").join(name))).collect::<Vec<_>>();
                    w.message(Done::Restored(Ok(restored(&pairs, count, 10, 0))), cx);
                },
            );
            assert!(nodes.iter().any(|n| n.name.as_deref().is_some_and(|s| s.contains(expected) && s.contains(place))), "missing {expected} and {place}");
        }
    });
}
