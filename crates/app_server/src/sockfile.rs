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
    file: Option<std::fs::File>,
}

impl Owned {
    /// Remember what's at `path` now (just made by us).
    pub fn new(path: &Path) -> Owned {
        use std::os::unix::fs::OpenOptionsExt;
        // Hold the directory entry's inode until cleanup. After unlink,
        // its number could otherwise be reused for the next session's socket.
        let file = std::fs::File::options().read(true).custom_flags(libc::O_PATH | libc::O_NOFOLLOW).open(path).ok();
        Owned { path: path.to_owned(), file }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Is the file at our path still the one we made?
    pub fn still_ours(&self) -> bool {
        self.file.as_ref().is_some_and(|file| still_named(file, &self.path))
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        if self.still_ours() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Whether the file we hold open is still the file at `path`.
/// Between opening a lock file and locking it, whoever
/// held it can unlink it (a session ending, `tsession`'s clean-up) and
/// another session make a new one of that name: the lock we then get is
/// on a file with no name, and says nothing of the name. Taken for the
/// name's, it had one session delete the sockets of another that was
/// alive (a layout lint's app_server gone from under it: "[Errno 2] No
/// such file or directory", 2026-11-22; found by replaying the two in a
/// private runtime directory).
fn still_named(file: &std::fs::File, path: &Path) -> bool {
    let Ok(held) = file.metadata() else { return false };
    !held.is_symlink() && std::fs::symlink_metadata(path).is_ok_and(|m| m.dev() == held.dev() && m.ino() == held.ino())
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
        // Keep the lock we acquired, even if its name has since changed.
        let files = [Owned::new(&path), Owned { path: lock_path, file: lock.try_clone().ok() }];
        return Ok(Wayland { name, listener, _lock: lock, _files: files });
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
    fn a_link_in_place_of_a_socket_is_left_alone() {
        let scratch = super::test_dir::new("olo-sockfile-link-");
        let path = scratch.path().join("s.sock");
        // The directory changed between binding and recording the name.
        std::os::unix::fs::symlink("another.sock", &path).unwrap();
        let guard = Owned::new(&path);
        assert!(!guard.still_ours());
        drop(guard);
        assert!(path.is_symlink());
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
