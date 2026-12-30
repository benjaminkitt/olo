//! Socket files we made, removed on exit only while they're still ours.
//! Removing by name alone is dangerous: if the runtime directory was
//! cleared (the user logged out) and a new session took the same name, a
//! leftover app_server exiting would delete the live session's sockets.

use std::{
    os::unix::{fs::MetadataExt, net::UnixListener},
    path::{Path, PathBuf},
};

/// A file in the file system, by identity.
#[derive(Debug, Default)]
pub struct Owned {
    path: PathBuf,
    id: Option<(u64, u64)>,
}

impl Owned {
    /// Remember what's at `path` now (just made by us).
    pub fn new(path: &Path) -> Owned {
        Owned { path: path.to_owned(), id: identity(path) }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Is the file at our path still the one we made?
    pub fn still_ours(&self) -> bool {
        self.id.is_some() && identity(&self.path) == self.id
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        if self.still_ours() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn identity(path: &Path) -> Option<(u64, u64)> {
    std::fs::symlink_metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

/// Whether `lock`, a file we hold open and have locked, is still the
/// file at `path`. Between opening a lock file and locking it, whoever
/// held it can unlink it (a session ending, `tsession`'s clean-up) and
/// another session make a new one of that name: the lock we then get is
/// on a file with no name, and says nothing of the name. Taken for the
/// name's, it had one session delete the sockets of another that was
/// alive (a layout lint's app_server gone from under it: "[Errno 2] No
/// such file or directory", 2026-11-22; found by replaying the two in a
/// private runtime directory).
fn still_named(lock: &std::fs::File, path: &Path) -> bool {
    let held = lock.metadata().ok().map(|m| (m.dev(), m.ino()));
    held.is_some() && held == identity(path)
}

/// Our own `wayland-N`: the first name whose lock we can take (as
/// libwayland does), listening, with its files.
pub struct Wayland {
    pub name: String,
    pub listener: UnixListener,
    /// Held while we live: the name is ours.
    pub _lock: std::fs::File,
    pub _files: [Owned; 2],
}

/// How many `wayland-N` names are tried (libwayland's own clients stop at
/// 32): a fuzzer's sweep runs 50 sessions in one runtime directory, and
/// the 33rd found none.
const DISPLAY_NAMES: u32 = 256;

pub fn bind_wayland() -> std::io::Result<Wayland> {
    use std::os::fd::AsRawFd;
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).ok_or_else(|| std::io::Error::other("XDG_RUNTIME_DIR is not set"))?;
    for n in 1..=DISPLAY_NAMES {
        let name = format!("wayland-{n}");
        let lock_path = dir.join(format!("{name}.lock"));
        let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&lock_path)?;
        // SAFETY: flock on an fd we own.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            continue;
        }
        if !still_named(&lock, &lock_path) {
            continue;
        }
        let path = dir.join(&name);
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        return Ok(Wayland { name, listener, _lock: lock, _files: [Owned::new(&path), Owned::new(&lock_path)] });
    }
    Err(std::io::Error::other("no free wayland-N socket name"))
}

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

#[cfg(test)]
mod tests {
    use super::*;

    /// A lock is the name's only while the file locked is the one at the
    /// name: not once it was unlinked, nor when another was made there.
    #[test]
    fn a_lock_on_an_unlinked_file_isnt_the_names() {
        let scratch = super::test_dir::new("olo-sockfile-lock-");
        let dir = scratch.path();
        let path = dir.join("wayland-7.lock");
        let open = || std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path).unwrap();
        let first = open();
        assert!(still_named(&first, &path));
        // Unlinked by a cleaner while we were between open and lock.
        std::fs::remove_file(&path).unwrap();
        assert!(!still_named(&first, &path));
        // And another session's, made there since.
        let second = open();
        assert!(!still_named(&first, &path));
        assert!(still_named(&second, &path));
    }

    #[test]
    fn leaves_a_replaced_file_alone() {
        let scratch = super::test_dir::with_limit("olo-sockfile-", 107 - "/s.sock".len());
        let dir = scratch.path();
        let path = dir.join("s.sock");
        let first = UnixListener::bind(&path).unwrap();
        let owned = Owned::new(&path);
        assert!(owned.still_ours());
        // Someone else's now (the directory was emptied, a new session bound it).
        std::fs::remove_file(&path).unwrap();
        drop(first);
        let _theirs = UnixListener::bind(&path).unwrap();
        assert!(!owned.still_ours());
        drop(owned);
        assert!(path.exists(), "removed a socket that wasn't ours");
        let mine = Owned::new(&path);
        drop(mine);
        assert!(!path.exists());
    }
}
