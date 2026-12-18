//! DiskBackup's marks (Ben, 2026-11-07: "in tracker we should show a green
//! tick next to files if the most recent version is backed up"): for each
//! folder shown, which of its files the newest snapshot holds as they are
//! now, asked of DiskBackup's service (`Request::Marks`) off the UI thread:
//! when the folder is first shown, when it changes, and when a backup
//! finishes. Its icons wear a tick (`items::paint_mark`). Nothing is asked
//! while DiskBackup isn't set up, or its service isn't running.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use olo_kit::Proxy;
use olo_protocol::diskbackup::{Reply, Request, Settings, State, Target};
use olo_sync::Mutex;

use crate::ToHub;

#[derive(Default)]
pub struct Marks {
    /// DiskBackup set up and its service running.
    on: bool,
    /// Its last whole backup (a new one: every folder asked again).
    last_ok: Option<i64>,
    /// Each folder's files backed up as they are now, by name.
    dirs: HashMap<PathBuf, HashSet<String>>,
    /// Asked, and not answered yet; and changed meanwhile (ask again).
    asking: HashSet<PathBuf>,
    again: HashSet<PathBuf>,
}

/// (Every window's: each draws its marks on its own looper; the app's
/// looper keeps them.)
static MARKS: Mutex<Option<Marks>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut Marks) -> R) -> R {
    let mut m = MARKS.lock().unwrap_or_else(|e| e.into_inner());
    f(m.get_or_insert_with(Marks::default))
}

/// DiskBackup is on (for the menus, which have no `App`).
static ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn on() -> bool {
    ON.load(std::sync::atomic::Ordering::Relaxed)
}

/// Its versions, in DiskBackup's window for them (Older Versions…).
pub fn older_versions(path: &Path) {
    let argv = ["olo-diskbackup".into(), "--versions-window".into(), path.as_os_str().to_owned()];
    if let Err(e) = olo_xdg::open::spawn(&argv) {
        tracing::warn!("tracker: olo-diskbackup --versions-window: {e}");
    }
}

/// `path`'s current version is backed up.
pub fn backed_up(path: &Path) -> bool {
    if !on() {
        return false;
    }
    let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else { return false };
    with(|m| m.dirs.get(dir).is_some_and(|names| names.contains(name)))
}

/// DiskBackup as it is now: whether it's on, its last whole backup.
pub fn state() -> (bool, Option<i64>) {
    if !set_up() {
        return (false, None);
    }
    let st = State::load();
    (st.pid != 0, st.last_ok)
}

/// Whether DiskBackup is set up (somewhere to back up to): only then does
/// its service write its state, and only then is that read (`state`).
pub fn set_up() -> bool {
    Settings::load().target != Target::None
}

/// DiskBackup's state file followed by `watch` only while it's set up
/// (`following`: whether it is now), its settings always. A path that
/// isn't there is waited for in the folder above it, and the state's is
/// the runtime folder, which every program's state goes through (Token
/// Manager's meters, rewritten as requests go by): each write there woke
/// the watch twice, for nothing (the investigation of 2026-11-29: 56
/// wakeups in 20 s with no DiskBackup, none after).
pub fn follow_state(watch: &olo_kit::watch::Watch, following: &Mutex<bool>) {
    follow(watch, following, set_up, &State::path());
}

/// `state` followed by `watch` while `wanted` says so, `following` whether
/// it is: read and changed under `following`'s lock, so the watch's own
/// call and the one made once it's kept can't leave the two disagreeing.
/// (They had been separate steps, a flag swapped, then the path added or
/// taken away: one call could read "set up", the other "not" and take the
/// path away, and the first then add it back, the flag saying "not": both
/// reviews of 2026-11-29.)
fn follow(watch: &olo_kit::watch::Watch, following: &Mutex<bool>, wanted: impl FnOnce() -> bool, state: &std::path::Path) {
    let mut is = following.lock().unwrap_or_else(|e| e.into_inner());
    let want = wanted();
    if *is != want {
        if want {
            watch.add([state.to_path_buf()])
        } else {
            watch.remove([state.to_path_buf()])
        }
        *is = want;
    }
}

/// DiskBackup went on or off, or finished a backup (or Tracker started):
/// every folder in `shown` asked again. Whether the marks changed.
pub fn followed(shown: &std::collections::BTreeSet<PathBuf>, proxy: &Proxy, on: bool, last_ok: Option<i64>) -> bool {
    let cleared = with(|m| {
        if (on, last_ok) == (m.on, m.last_ok) {
            return None;
        }
        m.on = on;
        m.last_ok = last_ok;
        ON.store(on, std::sync::atomic::Ordering::Relaxed);
        if !on {
            m.dirs.clear();
        }
        Some(!on)
    });
    match cleared {
        None => false,
        Some(true) => true,
        Some(false) => {
            for dir in shown {
                ask(dir, proxy);
            }
            false
        }
    }
}

/// The folders shown now: those no longer shown forgotten, new ones asked.
pub fn shown(now: &std::collections::BTreeSet<PathBuf>, proxy: &Proxy) {
    let new: Vec<PathBuf> = with(|m| {
        m.dirs.retain(|d, _| now.contains(d));
        now.iter().filter(|d| !m.dirs.contains_key(*d) && !m.asking.contains(*d)).cloned().collect()
    });
    for dir in new {
        ask(&dir, proxy);
    }
}

/// `dir` changed: asked again.
pub fn changed(dir: &Path, proxy: &Proxy) {
    if with(|m| m.dirs.contains_key(dir) || m.asking.contains(dir)) {
        ask(dir, proxy);
    }
}

/// Ask the service about `dir`, on a thread of its own (once at a time a
/// folder: asked while it's being answered, asked again after).
fn ask(dir: &Path, proxy: &Proxy) {
    let go = with(|m| {
        if !m.on {
            return false;
        }
        if !m.asking.insert(dir.to_owned()) {
            m.again.insert(dir.to_owned());
            return false;
        }
        true
    });
    if !go {
        return;
    }
    let (dir, proxy) = (dir.to_owned(), proxy.clone());
    let _ = std::thread::Builder::new().name("tracker-marks".into()).spawn(move || {
        let names = match olo_protocol::diskbackup::call(&Request::Marks { dir: dir.display().to_string() }) {
            Ok(Reply::Marks { backed_up, .. }) => Some(backed_up.into_iter().collect()),
            _ => None,
        };
        proxy.send(ToHub::Marks(dir, names));
    });
}

/// The service answered about `dir`: whether anything shown changed.
pub fn answered(dir: PathBuf, names: Option<HashSet<String>>, proxy: &Proxy) -> bool {
    let (again, changed) = with(|m| {
        m.asking.remove(&dir);
        let again = m.again.remove(&dir);
        let names = names.unwrap_or_default();
        let changed = m.dirs.get(&dir) != Some(&names);
        m.dirs.insert(dir.clone(), names);
        (again, changed)
    });
    if again {
        ask(&dir, proxy);
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};

    /// Whether a write to `state` is heard by `heard` within `within`.
    fn heard_after_write(state: &std::path::Path, heard: &mpsc::Receiver<Vec<std::path::PathBuf>>, within: Duration) -> bool {
        while heard.try_recv().is_ok() {}
        std::fs::write(state, b"{}").unwrap();
        let until = std::time::Instant::now() + within;
        while let Some(left) = until.checked_duration_since(std::time::Instant::now()) {
            match heard.recv_timeout(left) {
                Ok(paths) if paths.iter().any(|p| p == state) => return true,
                Ok(_) => continue,
                Err(_) => return false,
            }
        }
        false
    }

    /// The state file is followed while DiskBackup is set up and not
    /// otherwise: added as it's set up, taken away as it's not, the flag
    /// saying so each time; asked again with nothing changed, left as it is.
    #[test]
    fn its_state_is_followed_only_while_its_set_up() {
        let scratch = crate::test_dir::new("follow-");
        let dir = scratch.path();
        let (settings, state) = (dir.join("settings.json"), dir.join("state.json"));
        std::fs::write(&settings, b"{}").unwrap();
        std::fs::write(&state, b"{}").unwrap();
        let (tx, heard) = mpsc::channel();
        let tx = std::sync::Mutex::new(tx);
        let watch = olo_kit::watch::watch([settings], move |paths| {
            let _ = tx.lock().unwrap().send(paths.to_vec());
        })
        .expect("a watch");
        let following = Mutex::new(false);
        assert!(!heard_after_write(&state, &heard, Duration::from_millis(400)), "followed before it was set up");
        follow(&watch, &following, || true, &state);
        assert!(*following.lock().unwrap());
        assert!(heard_after_write(&state, &heard, Duration::from_secs(5)), "not followed once set up");
        follow(&watch, &following, || true, &state);
        assert!(heard_after_write(&state, &heard, Duration::from_secs(5)), "asked again with nothing changed, no longer followed");
        follow(&watch, &following, || false, &state);
        assert!(!*following.lock().unwrap());
        assert!(!heard_after_write(&state, &heard, Duration::from_millis(400)), "still followed once it isn't set up");
        drop(watch);
    }
}
