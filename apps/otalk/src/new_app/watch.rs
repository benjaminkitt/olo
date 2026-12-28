//! Listen to the request and its source tree. Terminal output and the
//! agent's private workspace files have no bearing on the preview.

use std::{
    fs::{self, File},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
};

use olo_watch::Watch;
use otalk_package::{MAX_DEPTH, MAX_FILES};

use super::{REQUEST, Stage, directory};

pub struct SourceWatch {
    _watch: Arc<Watch>,
}

/// Subscribe on a worker before reading the first preview. Dropping the
/// handle closes the event channel without waiting for a scan to finish.
pub fn watch_source(stage: &Stage, notify: impl Fn() + Send + Sync + 'static) -> Option<SourceWatch> {
    stage.current().ok()?;
    let root = stage.root.clone();
    let source = root.join("source");
    let ready = stage.submission();
    let request = root.join(REQUEST);
    let (tx, rx) = mpsc::sync_channel(1);
    let watch = Arc::new(olo_watch::watch([root.clone()], move |paths| {
        if paths.len() == 1 || paths.iter().any(|p| p.starts_with(&source) || p == &ready || p == &request) {
            let _ = tx.try_send(());
        }
    })?);
    if !follow(&watch, &root) {
        return None;
    }
    let weak = Arc::downgrade(&watch);
    std::thread::Builder::new()
        .name("otalk-source".into())
        .spawn(move || {
            while rx.recv().is_ok() {
                let Some(watch) = weak.upgrade() else { break };
                follow(&watch, &root);
                drop(watch);
                notify();
            }
        })
        .ok()?;
    Some(SourceWatch { _watch: watch })
}

// Subscribe before listing a folder. If a save adds several folders at
// once, the first notification covers everything already inside them.
fn follow(watch: &Watch, root: &Path) -> bool {
    let mut paths = vec![root.to_owned()];
    if let Ok(stage) = directory(root)
        && let Ok(dir) = directory(Path::new(&format!("/proc/self/fd/{}/source", stage.as_raw_fd())))
    {
        let mut left = MAX_FILES * MAX_DEPTH;
        add_folder(watch, &mut paths, &dir, &root.join("source"), 0, &mut left);
    }
    let covered = paths.iter().all(|p| watch.covers(p));
    watch.set(paths);
    covered
}

// Keep at most one folder open per level, even in an unfinished package
// that exceeds the file count limit.
fn add_folder(watch: &Watch, paths: &mut Vec<PathBuf>, dir: &File, path: &Path, depth: usize, left: &mut usize) {
    if !watch.covers(path) {
        watch.add([path.to_owned()]);
    }
    paths.push(path.to_owned());
    if depth >= MAX_DEPTH {
        return;
    }
    let Ok(children) = fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd())) else { return };
    for entry in children {
        if *left == 0 {
            break;
        }
        *left -= 1;
        let Ok(child) = entry else { continue };
        let name = child.file_name();
        if depth == 0 && !matches!(name.to_str(), Some("assets" | "catalogs" | "fixtures")) {
            continue;
        }
        if child.file_type().is_ok_and(|ty| ty.is_dir())
            && let Ok(next) = File::options().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(child.path())
        {
            add_folder(watch, paths, &next, &path.join(name), depth + 1, left);
        }
    }
}
