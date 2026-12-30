//! The UI can exit while its engine is shutting down. The adapter receives
//! the same locked directory over the launch socket. Either process can
//! clean up after the other. A new launch removes abandoned directories
//! only after both owners have lost their copies of the lock.

use rustix::fs::{CWD, Mode, OFlags, RenameFlags, open, renameat_with};
use std::{
    fs::{self, DirBuilder, File},
    io,
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        unix::fs::{DirBuilderExt, MetadataExt},
    },
    path::{Path, PathBuf},
};

pub(crate) struct Private {
    path: PathBuf,
    lock: File,
}

fn root() -> PathBuf {
    olo_xdg::runtime_dir().join(format!("olo-browser-private-{}", rustix::process::getuid().as_raw()))
}

fn directory(path: &Path) -> io::Result<File> {
    let file = File::from(open(path, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())?);
    let info = file.metadata()?;
    if info.uid() != rustix::process::getuid().as_raw() || info.mode() & 0o077 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(file)
}

fn session(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()).is_some_and(|name| name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn session_name() -> io::Result<String> {
    let mut id = [0; 16];
    getrandom::fill(&mut id).map_err(|_| io::Error::other("Cannot create a private profile"))?;
    Ok(hex::encode(id))
}

impl Private {
    pub fn prepare(private: bool) -> io::Result<Option<Self>> {
        let root = root();
        if private {
            match DirBuilder::new().mode(0o700).create(&root) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                result => result?,
            }
        }
        let root_lock = match directory(&root) {
            Err(_) if !private => return Ok(None),
            result => result?,
        };
        // Serialize mkdir and lock acquisition with a competing sweep.
        root_lock.lock()?;
        // Removal changes the name. A failed removal gets one turn per launch.
        let sessions: Vec<_> = fs::read_dir(&root)?.flatten().map(|entry| entry.path()).filter(|path| session(path)).collect();
        for path in sessions {
            if let Ok(lock) = directory(&path)
                && lock.try_lock().is_ok()
            {
                drop(Self { path, lock });
            }
        }
        if !private {
            return Ok(None);
        }
        let path = root.join(session_name()?);
        DirBuilder::new().mode(0o700).create(&path)?;
        let lock = directory(&path)?;
        lock.lock()?;
        Ok(Some(Self { path, lock }))
    }

    pub fn receive(profile: &Path, fd: OwnedFd) -> io::Result<Self> {
        let path = profile.parent().ok_or(io::ErrorKind::InvalidInput)?;
        if !session(path) || path.parent() != Some(root().as_path()) || profile != path.join("Profile") {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let lock = File::from(fd);
        if !matches_dir(&lock, path) || lock.try_lock().is_err() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(Self { path: path.to_owned(), lock })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn lease(&self) -> BorrowedFd<'_> {
        self.lock.as_fd()
    }

    fn remove_with(&self, remove_tree: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
        if !matches_dir(&self.lock, &self.path) {
            return Ok(());
        }
        // Hub can outlive the adapter and create runtime/startup.lock as
        // it quits. Move the whole session out of its reach before walking
        // the tree. A later launch can still sweep an interrupted removal.
        let retired = self.path.with_file_name(session_name()?);
        renameat_with(CWD, &self.path, CWD, &retired, RenameFlags::NOREPLACE)?;
        if !matches_dir(&self.lock, &retired) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        remove_tree(&retired)
    }
}

fn matches_dir(lock: &File, path: &Path) -> bool {
    let (Ok(a), Ok(b)) = (lock.metadata(), path.symlink_metadata()) else { return false };
    a.is_dir() && b.is_dir() && a.uid() == rustix::process::getuid().as_raw() && a.mode() & 0o077 == 0 && a.dev() == b.dev() && a.ino() == b.ino()
}

impl Drop for Private {
    fn drop(&mut self) {
        let _ = self.remove_with(|path| fs::remove_dir_all(path));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hub_stopping_after_its_worker_cannot_leave_a_private_folder_behind() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("1234567890abcdef1234567890abcdef");
        DirBuilder::new().mode(0o700).create(&path).unwrap();
        let lock = directory(&path).unwrap();
        lock.lock().unwrap();
        let private = Private { path, lock };
        let runtime = Path::new("Profile/runtime");
        let startup = private.path().join(runtime).join("startup.lock");
        fs::create_dir_all(private.path().join(runtime)).unwrap();
        File::create(&startup).unwrap();
        private
            .remove_with(|tree| {
                let folder = tree.join(runtime);
                fs::remove_file(folder.join("startup.lock"))?;
                // Hub opens its original lock path with O_CREAT as it exits.
                // The worker has died, so Browser is already removing the tree.
                if let Err(error) = File::options().read(true).write(true).create(true).truncate(false).open(&startup) {
                    assert_eq!(error.kind(), io::ErrorKind::NotFound);
                }
                fs::remove_dir(folder)?;
                fs::remove_dir_all(tree)
            })
            .unwrap();
        assert!(fs::read_dir(root.path()).unwrap().next().is_none());
    }
}
