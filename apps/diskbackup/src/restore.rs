//! Restore (File ▸ Restore…, Browse Backups…): desktop wrapper around the
//! shared [`olo_diskbackup_ui::restore`] layout.

use std::{
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
};

use olo_diskbackup::{
    Id, Kind, Node, Progress, Repo, Snapshot,
    restore::{RestoreMode, find},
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

/// What a worker tells the Restore window.
pub enum Done {
    Opened(Result<(Shared, Vec<(Id, Snapshot)>), String>),
    Listed(u64, Result<Vec<Node>, String>),
    Progress(u64, u64, String),
    Restored(Result<String, String>),
    Run(RestoreMode, Vec<(PathBuf, PathBuf)>),
    Ui(RestoreUiAct),
}

pub struct RestoreWindow {
    repo: Option<Arc<RwLock<Repo>>>,
    snapshots: Vec<(Id, Snapshot)>,
    snap: Option<usize>,
    dir: PathBuf,
    nodes: Vec<Node>,
    listing: u64,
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
        self.status = (olo_kit::words::tr("Reading…").into(), false);
        cx.invalidate();
        let proxy = cx.messenger();
        std::thread::spawn(move || {
            let r = target::retrying(&repo, |repo| {
                let mut at = dir.clone();
                let node = loop {
                    match find(repo, &snap.tree, &at)? {
                        Some(n) if n.kind == Kind::Dir => break n,
                        _ if at.parent().is_some() => at = at.parent().map(Path::to_path_buf).unwrap_or_default(),
                        _ => return Ok(Vec::new()),
                    }
                };
                let mut nodes = match node.subtree {
                    Some(id) => repo.tree(&id)?.nodes,
                    None => Vec::new(),
                };
                nodes.sort_by(|a, b| (a.kind != Kind::Dir).cmp(&(b.kind != Kind::Dir)).then_with(|| name_of(a).to_lowercase().cmp(&name_of(b).to_lowercase())));
                Ok(nodes)
            });
            proxy.send(Done::Listed(n, r));
        });
    }

    fn open_row(&mut self, row: usize, cx: &mut Cx<Self>) {
        if let Some(n) = self.nodes.get(row).filter(|n| n.kind == Kind::Dir) {
            let dir = self.dir.join(name_of(n));
            self.show(dir, cx);
        }
    }

    fn up(&mut self, cx: &mut Cx<Self>) {
        if let Some(parent) = self.dir.parent().map(Path::to_path_buf) {
            self.show(parent, cx);
        }
    }

    fn chosen(&self) -> Vec<Node> {
        self.files.state().selected.iter().filter_map(|&i| self.nodes.get(i).cloned()).collect()
    }

    fn restore_here(&mut self, cx: &mut Cx<Self>) {
        let chosen = self.chosen();
        let Some((_, snap)) = self.snap.and_then(|i| self.snapshots.get(i)).cloned() else { return };
        if chosen.is_empty() {
            return;
        }
        let there: Vec<&Node> = chosen.iter().filter(|n| self.dir.join(name_of(n)).symlink_metadata().is_ok()).collect();
        let pairs = |both: bool| -> Vec<(PathBuf, PathBuf)> {
            chosen
                .iter()
                .map(|n| {
                    let from = self.dir.join(name_of(n));
                    let to = if both && from.symlink_metadata().is_ok() { self.dir.join(beside(&name_of(n), snap.time)) } else { from.clone() };
                    (from, to)
                })
                .collect()
        };
        if there.is_empty() {
            return self.run(RestoreMode::Replace, pairs(false), cx);
        }
        let (replace, both) = (pairs(false), pairs(true));
        let what = match there.as_slice() {
            [one] => olo_kit::tr!("“{}” is there now.", name_of(one)),
            many => olo_kit::tr!("{} of these are there now.", many.len()),
        };
        let message = olo_kit::tr!("{} Replace with the version backed up {}, or keep both (the restored one named with its time)?", what, when_said(snap.time));
        let to = cx.messenger();
        open_alert(cx, "Restore", "warning", &message, &["Cancel", "Keep Both", "Replace"], move |choice, _| {
            match choice {
                Some(1) => to.send(Done::Run(RestoreMode::KeepBoth, both.clone())),
                Some(2) => to.send(Done::Run(RestoreMode::Replace, replace.clone())),
                _ => false,
            };
        });
    }

    fn restore_to(&mut self, cx: &mut Cx<Self>) {
        let chosen = self.chosen();
        if chosen.is_empty() {
            return;
        }
        let dir = self.dir.clone();
        let tell = cx.messenger();
        file_panel::show("Restore To", FilePanel::folder(target::home()), move |a| {
            if let PanelResult::Chosen(to) = a.result {
                tell.send(Done::Run(RestoreMode::Replace, chosen.iter().map(|n| (dir.join(name_of(n)), to.join(name_of(n)))).collect()));
            }
        });
    }

    fn run(&mut self, mode: RestoreMode, mut pairs: Vec<(PathBuf, PathBuf)>, cx: &mut Cx<Self>) {
        let (Some(repo), Some((_, snap))) = (self.repo.clone(), self.snap.and_then(|i| self.snapshots.get(i)).cloned()) else { return };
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
                    let r = pairs.iter_mut().try_for_each(|(from, to)| mode.restore(&repo, &snap.tree, from, to, &cancel, &progress));
                    drop(lock);
                    r
                })();
                done.store(true, Relaxed);
                r
            });
            let out = match r {
                Ok(()) => Ok(restored(&pairs, progress.files.load(Relaxed), progress.bytes.load(Relaxed), snap.time)),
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
                Ok(nodes) => {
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
            Done::Run(mode, pairs) => return self.run(mode, pairs, cx),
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
