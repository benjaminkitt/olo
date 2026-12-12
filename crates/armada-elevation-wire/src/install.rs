//! Installation paths shared by Armada's elevation helper and Vault provisioner.

use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::{fs, io};

/// Resolve an installed executable through directories only its owner can change.
/// For publication, create missing parents and leave the final name for rename.
// Atomic Fedora links /usr/local to ../var/usrlocal. Check the directories
// we leave through a link or .. too. canonicalize() would hide them.
pub fn trusted_path(base: &Path, executable: &Path, owner: u32, publish: bool) -> io::Result<Option<PathBuf>> {
    let Ok(relative) = executable.strip_prefix(base) else { return Ok(None) };
    let mut pending = relative.to_owned();
    let mut path = base.to_owned();
    let mut links = 0;
    let root = fs::symlink_metadata(&path)?;
    if !root.is_dir() || root.uid() != owner || root.mode() & 0o022 != 0 {
        return Ok(None);
    }
    loop {
        let mut parts = pending.components();
        match parts.next() {
            Some(Component::Normal(name)) => path.push(name),
            Some(Component::ParentDir) if path != base => {
                path.pop();
                pending = parts.as_path().to_owned();
                continue;
            }
            Some(Component::CurDir) => {
                pending = parts.as_path().to_owned();
                continue;
            }
            _ => return Ok(None),
        }
        let rest = parts.as_path();
        if publish {
            // rename replaces the leaf without following it. Only its parents need to exist.
            if rest.as_os_str().is_empty() {
                return Ok(Some(path));
            }
            match fs::DirBuilder::new().mode(0o755).create(&path) {
                // Set Up stages its executable under umask 077. The service still
                // needs to traverse the new installation directories.
                Ok(()) => fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        let info = fs::symlink_metadata(&path)?;
        if info.is_symlink() {
            links += 1;
            if links > 40 || info.uid() != owner {
                return Ok(None);
            }
            let target = fs::read_link(&path)?;
            path.pop();
            pending = if target.is_absolute() {
                let Ok(relative) = target.strip_prefix(base) else { return Ok(None) };
                path = base.to_owned();
                relative.join(rest)
            } else {
                target.join(rest)
            };
        } else if rest.as_os_str().is_empty() {
            return Ok(Some(path));
        } else {
            if !info.is_dir() || info.uid() != owner || info.mode() & 0o022 != 0 {
                return Ok(None);
            }
            pending = rest.to_owned();
        }
    }
}
