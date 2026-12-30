//! A file's versions (`olo-diskbackup --versions-window PATH`; Tracker's
//! Older Versions…): each content the backups kept of it, newest first
//! (when it was modified, its size, when it was backed up), the one there
//! now said; Restore puts the chosen one back, beside what's there (Keep
//! Both: named with its time) or in its place (Replace).

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
};

use olo_diskbackup::{Progress, Repo, restore::RestoreMode};
use olo_kit::{
    ClickEvent, Cx, Element, ParentElement as _, Styled as _, View, div, metrics as m, px, style, theme,
    widgets::{Button, Column, ColumnListView, ListModel, StringView, open_alert},
};
use olo_protocol::diskbackup::{Reply, Request, Settings, Version};

use crate::target;

/// What a Versions window is told: by its workers, its alert, and the app.
pub enum Done {
    Listed(Result<Vec<Version>, String>),
    Progress(u64),
    Restored(Result<String, String>),
    /// A backup finished: its versions are read again.
    Reload,
    /// This version put back as that: the person said which.
    Checked(Version, Result<bool, String>),
    Run(RestoreMode, Version, PathBuf),
}

pub struct VersionsWindow {
    path: PathBuf,
    versions: Vec<Version>,
    list: ListModel,
    status: (String, bool),
    restoring: Option<Arc<AtomicBool>>,
}

/// The versions of `path`: the service's answer (its trees are at hand),
/// else from the backup opened here.
fn load(path: &std::path::Path) -> Result<Vec<Version>, String> {
    let at = path.display().to_string();
    match olo_protocol::diskbackup::call(&Request::Versions { path: at }) {
        Ok(Reply::Versions { versions }) => return Ok(versions),
        Ok(r) => return Err(olo_kit::tr!("the service answered {}", format!("{:?}", r))),
        Err(e) if !e.contains("isn't running") => return Err(e),
        Err(_) => {}
    }
    let (_, repo) = open()?;
    let host = crate::service::host();
    let mine: Vec<_> = repo.snapshots().map_err(|e| e.to_string())?.into_iter().filter(|(_, s)| s.host == host).collect();
    let vs = olo_diskbackup::versions(&repo, &mine, path).map_err(|e| e.to_string())?;
    Ok(vs
        .into_iter()
        .map(|v| Version { snapshot: v.snapshot.hex(), time: v.time, first: v.first, size: v.node.size, mtime: v.node.mtime, current: olo_diskbackup::backup::unchanged_since(&v.node, path) })
        .collect())
}

fn open() -> Result<(Settings, Repo), String> {
    let s = Settings::load();
    let limits = target::Limits::new();
    limits.follow(&s);
    let store = target::store(&s.target, &limits)?;
    let repo = Repo::open(store, target::key()?, Some(target::cache())).map_err(|e| e.to_string())?;
    Ok((s, repo))
}

impl VersionsWindow {
    pub fn new(path: PathBuf, cx: &mut Cx<Self>) -> VersionsWindow {
        let w = Self::opening(path);
        w.reload(cx);
        w
    }

    fn opening(path: PathBuf) -> Self {
        VersionsWindow { path, versions: Vec::new(), list: ListModel::new(false), status: (olo_kit::words::tr("Looking…").into(), false), restoring: None }
    }

    /// Its versions read again, on a worker.
    fn reload(&self, cx: &mut Cx<Self>) {
        let at = self.path.clone();
        cx.work(move || load(&at), Done::Listed);
    }

    fn chosen(&self) -> Option<Version> {
        let at = self.list.state().cursor;
        at.and_then(|i| self.versions.get(i)).cloned()
    }

    /// The chosen version back: asked Keep Both (beside, named with when it
    /// was modified) or Replace, if something's there now.
    fn restore(&mut self, cx: &mut Cx<Self>) {
        let Some(v) = self.chosen() else { return };
        if v.current || self.restoring.is_some() {
            return;
        }
        let path = self.path.clone();
        self.restoring = Some(Arc::new(AtomicBool::new(false)));
        self.status = (olo_kit::words::tr("Checking selected files…").into(), false);
        cx.invalidate();
        cx.work(move || crate::restore::occupied(&path), move |result| Done::Checked(v, result));
    }

    fn ask_replace(&self, v: Version, cx: &mut Cx<Self>) {
        let name = self.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let beside = self.path.with_file_name(crate::restore::beside(&name, v.mtime / 1_000_000_000));
        let message =
            olo_kit::tr!("“{}” is there now. Replace it with the version modified {}, or keep both (the restored one named with its time)?", name, crate::restore::when_said(v.mtime / 1_000_000_000));
        let (to, here) = (cx.messenger(), self.path.clone());
        open_alert(cx, "Restore", "warning", &message, &["Cancel", "Keep Both", "Replace"], move |choice, _| {
            match choice {
                Some(1) => to.send(Done::Run(RestoreMode::KeepBoth, v.clone(), beside.clone())),
                Some(2) => to.send(Done::Run(RestoreMode::Replace, v.clone(), here.clone())),
                _ => false,
            };
        });
    }

    /// `v` put back as `to`, on a worker (a shared lock held, the index read
    /// again first); its progress every quarter second.
    fn run(&mut self, mode: RestoreMode, v: Version, mut to: PathBuf, cx: &mut Cx<Self>) {
        let cancel = Arc::new(AtomicBool::new(false));
        self.restoring = Some(cancel.clone());
        self.status = (olo_kit::words::tr("Restoring…").into(), false);
        cx.invalidate();
        let (proxy, from) = (cx.messenger(), self.path.clone());
        std::thread::spawn(move || {
            let progress = Progress::default();
            let done = AtomicBool::new(false);
            let r = std::thread::scope(|s| {
                let reporter = s.spawn(|| {
                    while !done.load(Relaxed) {
                        std::thread::park_timeout(std::time::Duration::from_millis(250));
                        proxy.send(Done::Progress(progress.bytes.load(Relaxed)));
                    }
                });
                let r = (|| -> Result<(), String> {
                    let (_, mut repo) = open()?;
                    let _lock = target::lock_to_read(&repo, &cancel, |_| {}).map_err(|e| e.to_string())?;
                    repo.refresh().map_err(|e| e.to_string())?;
                    let snaps = repo.snapshots().map_err(|e| e.to_string())?;
                    let (_, snap) = snaps.iter().find(|(id, _)| id.hex() == v.snapshot).ok_or("that snapshot isn’t kept any more")?;
                    mode.restore(&repo, &snap.tree, &from, &mut to, &cancel, &progress).map_err(|e| match e {
                        olo_diskbackup::Error::Io(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                            olo_kit::words::tr("An item with that name already exists in the destination folder.").to_string()
                        }
                        other => other.to_string(),
                    })
                })();
                done.store(true, Relaxed);
                reporter.thread().unpark();
                r
            });
            let shown = to.display().to_string().replace(&target::home().display().to_string(), "~");
            let out = match r {
                Ok(()) => Ok(olo_kit::tr!("Restored as {}.", shown)),
                Err(e) if e == olo_diskbackup::Error::Cancelled.to_string() => Err(olo_kit::words::tr("Stopped.").into()),
                Err(e) => Err(olo_kit::tr!("Couldn’t restore: {}.", olo_diskbackup_ui::words::service_error(&e.to_string()))),
            };
            proxy.send(Done::Restored(out));
        });
    }
}

impl View for VersionsWindow {
    type Message = Done;

    fn message(&mut self, d: Done, cx: &mut Cx<Self>) {
        match d {
            Done::Listed(Ok(vs)) => {
                self.versions = vs;
                self.status = (
                    match self.versions.len() {
                        0 => olo_kit::words::tr("The backups have no version of it.").into(),
                        1 if self.versions[0].current => olo_kit::words::tr("The backups have only the version there now.").into(),
                        _ => String::new(),
                    },
                    false,
                );
                // The newest that isn't what's there now, chosen.
                if let Some(i) = self.versions.iter().position(|v| !v.current) {
                    let mut state = self.list.state_mut();
                    state.selected = [i].into();
                    state.cursor = Some(i);
                }
            }
            Done::Listed(Err(e)) => self.status = (olo_kit::tr!("Its versions can’t be read: {}.", olo_diskbackup_ui::words::service_error(&e.to_string())), true),
            Done::Progress(bytes) => {
                if self.restoring.is_some() {
                    self.status = (olo_kit::tr!("Restoring: {} so far…", crate::app::size(bytes)), false);
                }
            }
            Done::Reload => return self.reload(cx),
            Done::Checked(v, result) => {
                if self.restoring.take().is_some_and(|stop| stop.load(Relaxed)) {
                    self.status = (olo_kit::words::tr("Stopped.").into(), false);
                } else {
                    match result {
                        Ok(false) => return self.run(RestoreMode::New, v, self.path.clone(), cx),
                        Ok(true) => {
                            self.status = (String::new(), false);
                            self.ask_replace(v, cx);
                        }
                        Err(why) => self.status = (why, true),
                    }
                }
            }
            Done::Run(mode, v, to) => return self.run(mode, v, to, cx),
            Done::Restored(r) => {
                self.restoring = None;
                self.status = match r {
                    Ok(s) => (s, false),
                    Err(e) => (e, true),
                };
            }
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let when = crate::restore::when;
        let list = ColumnListView::new(
            cx,
            "versions",
            &self.list,
            vec![Column::new("Modified", 210.0), Column::new("Size", 90.0).right(), Column::new("Backed Up", 230.0)],
            self.versions.len(),
            move |w: &VersionsWindow, cell, g| {
                let Some(v) = w.versions.get(cell.row) else { return };
                match cell.column {
                    0 => cell.text(g, if v.current { olo_kit::tr!("{} (there now)", when(v.mtime / 1_000_000_000)) } else { when(v.mtime / 1_000_000_000) }),
                    1 => cell.text(g, crate::restore::size(v.size)),
                    _ => cell.text(g, if v.first == v.time { when(v.time) } else { olo_kit::tr!("{} to {}", when(v.first), when(v.time)) }),
                }
            },
        )
        .on_select(cx.listener(|_: &mut VersionsWindow, _: &(), cx| cx.invalidate()))
        .on_open(cx.listener(|w: &mut VersionsWindow, _: &usize, cx| w.restore(cx)));
        let shown = self.path.display().to_string().replace(&target::home().display().to_string(), "~");
        let (text, error) = self.status.clone();
        let status = StringView::new(if text.is_empty() { " ".to_owned() } else { text }).wrap(true).color(if error { style::failure_ink(&p, p.panel_background) } else { style::disabled_text(&p) });
        let can = self.chosen().is_some_and(|v| !v.current) && self.restoring.is_none();
        let mut buttons = div().flex().flex_row().items_center().justify_end().gap(px(m::SPACING));
        if let Some(stop) = self.restoring.clone() {
            buttons = buttons.child(Button::new("Stop").on_click(move |_: &ClickEvent, _| stop.store(true, Relaxed)));
        }
        buttons = buttons.child(Button::new("Restore").enabled(can).on_click(cx.listener(|w: &mut VersionsWindow, _: &ClickEvent, cx| w.restore(cx))));
        div().size_full().flex().flex_col().gap(px(m::SPACING)).p(px(m::WINDOW_INSET)).child(StringView::new(shown)).child(div().flex_1().min_h_0().child(list)).child(status).child(buttons)
    }
}

/// The window's options (titled with the file's name).
pub fn options(path: &std::path::Path) -> olo_kit::WindowOptions {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    olo_kit::WindowOptions::new(olo_kit::tr!("Versions of {}", name), 600.0, 340.0).min_size(480.0, 240.0).keep_size("versions")
}

#[test]
fn restore_destination_explains_a_failed_versions_check() {
    let Some(_lint) = crate::restore::private_restore_window() else { return };
    let dir = target::home().join("blocker");
    std::fs::write(&dir, "file").unwrap();
    let path = dir.join("missing.txt");
    let window = olo_kit::open_window(options(&path), move |cx| {
        let mut w = VersionsWindow::opening(path);
        w.message(Done::Listed(Ok(vec![Version { snapshot: "11".repeat(32), time: 1, first: 1, size: 2, mtime: 1, current: false }])), cx);
        w.restore(cx);
        w
    });
    olo_kit::lint::until_drawn(&window, "the failed Versions check", |w, _| w.status.1);
    let reason = olo_kit::lint::drawn(&window, |cx| cx.update_main_view(|w: &mut VersionsWindow, _| w.status.0.clone()).unwrap());
    assert!(reason.contains("missing.txt"), "the error must identify the unchecked destination: {reason}");
}

#[test]
fn the_versions_window_looks_for_copies_in_the_desktop_language() {
    crate::test_language::in_language("de", || {
        let path = PathBuf::from("/example/Open");
        let mut lint = olo_kit::lint::Lint::new();
        let nodes = lint.tree_after(&options(&path), move |_| VersionsWindow::opening(path.clone()), |_, _| {});
        assert!(nodes.iter().any(|n| n.name.as_deref() == Some("Suche …")));
    });
}
