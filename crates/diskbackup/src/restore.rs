//! Putting back: a file or folder of a snapshot, as it was (contents,
//! permissions, modified times, links), wherever asked.

use std::{
    os::unix::fs::PermissionsExt,
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering::Relaxed},
};

use crate::{
    Error, Result,
    backup::Progress,
    crypto::Id,
    repo::{Repo, Snapshot, Trees},
    tree::{Kind, Node},
};

/// The node at `path` (absolute, as it was backed up) in the snapshot whose
/// tree is `root`; `/` is the root's own.
pub fn find(repo: &impl Trees, root: &Id, path: &Path) -> Result<Option<Node>> {
    let mut node = Node { name: b"/".to_vec(), kind: Kind::Dir, mode: 0o755, mtime: 0, ctime: 0, ino: 0, size: 0, content: Vec::new(), subtree: Some(*root), target: None };
    for c in path.components() {
        let Component::Normal(name) = c else { continue };
        let Some(sub) = node.subtree else { return Ok(None) };
        let tree = repo.tree(&sub)?;
        match tree.get(name.as_encoded_bytes()) {
            Some(n) => node = n.clone(),
            None => return Ok(None),
        }
    }
    Ok(Some(node))
}

/// One version of a file: what it held, as the newest snapshot holding it
/// kept it, and when it was first kept.
#[derive(Debug, Clone, PartialEq)]
pub struct Version {
    /// The newest snapshot holding it, and its time.
    pub snapshot: Id,
    pub time: i64,
    /// The oldest snapshot's time holding it.
    pub first: i64,
    pub node: Node,
}

/// The versions of `path` the snapshots kept (`snapshots` any order),
/// newest first: one for each content it had (a file's chunks, a link's
/// target), however many snapshots kept it.
pub fn versions(repo: &impl Trees, snapshots: &[(Id, Snapshot)], path: &Path) -> Result<Vec<Version>> {
    let mut by_time: Vec<&(Id, Snapshot)> = snapshots.iter().collect();
    by_time.sort_by_key(|(_, s)| std::cmp::Reverse(s.time));
    let mut out: Vec<Version> = Vec::new();
    for (id, s) in by_time {
        let Some(node) = find(repo, &s.tree, path)? else { continue };
        if node.kind == Kind::Dir {
            continue;
        }
        match out.iter_mut().find(|v| v.node.kind == node.kind && v.node.content == node.content && v.node.target == node.target) {
            Some(v) => v.first = v.first.min(s.time),
            None => out.push(Version { snapshot: *id, time: s.time, first: s.time, node }),
        }
    }
    Ok(out)
}

/// Put `path` of the snapshot whose tree is `root` back as `target` (which
/// is replaced if it's a file; a folder's contents are put in it).
pub fn restore(repo: &Repo, root: &Id, path: &Path, target: &Path, cancel: &AtomicBool, progress: &Progress) -> Result<()> {
    let node = restored_node(repo, root, path)?;
    put(repo, &node, target, None, cancel, progress)
}

fn restored_node(repo: &Repo, root: &Id, path: &Path) -> Result<Node> {
    find(repo, root, path)?.ok_or_else(|| Error::Io(std::io::Error::new(std::io::ErrorKind::NotFound, format!("{} isn't in this snapshot", path.display()))))
}

#[derive(Clone, Copy)]
pub enum RestoreMode {
    Replace,
    KeepBoth,
}

impl RestoreMode {
    /// Keep the path the worker will report in step with the name
    /// actually used, including a number added for a second copy.
    pub fn restore(self, repo: &Repo, root: &Id, path: &Path, target: &mut PathBuf, cancel: &AtomicBool, progress: &Progress) -> Result<()> {
        match self {
            Self::Replace => restore(repo, root, path, target, cancel, progress),
            Self::KeepBoth => {
                *target = restore_beside(repo, root, path, target, cancel, progress)?;
                Ok(())
            }
        }
    }
}

/// Restore a Keep Both copy without replacing an existing entry. Publish
/// the complete file, link or folder under the first name still available.
pub fn restore_beside(repo: &Repo, root: &Id, path: &Path, target: &Path, cancel: &AtomicBool, progress: &Progress) -> Result<PathBuf> {
    use olo_files::file::{numbered, rename_new_from};

    let node = restored_node(repo, root, path)?;
    let parent = target.parent().filter(|_| target.file_name().is_some()).ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let parent = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
    let scratch = tempfile::Builder::new().prefix(".olo-restore-").permissions(std::fs::Permissions::from_mode(0o700)).tempdir_in(parent)?;
    let dir = std::fs::File::open(scratch.path())?;
    let name = std::ffi::OsStr::new("item");
    let result = (|| {
        put(repo, &node, target, Some(&scratch.path().join(name)), cancel, progress)?;
        let mut candidates = numbered(target);
        let mut to = target.to_owned();
        loop {
            if cancel.load(Relaxed) {
                return Err(Error::Cancelled);
            }
            match rename_new_from(&dir, name, &to) {
                Ok(()) => return Ok(to),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    to = candidates.next().ok_or(error)?;
                }
                Err(error) => return Err(error.into()),
            }
        }
    })();
    // A completed subfolder might already have its read-only mode.
    // In the private staging tree only, allow removing its contents.
    if result.is_err() {
        allow_cleanup(scratch.path())?;
    }
    scratch.close()?;
    result
}

fn allow_cleanup(dir: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            let path = entry.path();
            olo_files::file::OwnFolder::open(&path)?.widen(0o700)?;
            allow_cleanup(&path)?;
        }
    }
    Ok(())
}

fn put(repo: &Repo, node: &Node, target: &Path, stage: Option<&Path>, cancel: &AtomicBool, progress: &Progress) -> Result<()> {
    if cancel.load(Relaxed) {
        return Err(Error::Cancelled);
    }
    let output = stage.unwrap_or(target);
    match node.kind {
        Kind::Dir => {
            if stage.is_some() {
                std::fs::create_dir(output)?;
            } else {
                std::fs::create_dir_all(output)?;
            }
            if let Some(id) = node.subtree {
                for child in repo.tree(&id)?.nodes {
                    let name = std::ffi::OsStr::from_encoded_bytes_checked(&child.name);
                    if stage.is_some() && Path::new(name).file_name() != Some(name) {
                        return Err(Error::Damaged("invalid name in snapshot".into()));
                    }
                    let staged = stage.map(|dir| dir.join(name));
                    put(repo, &child, &target.join(name), staged.as_deref(), cancel, progress)?;
                }
            }
            // (Times after what's in it, which changes them.)
            std::fs::set_permissions(output, std::fs::Permissions::from_mode(node.mode))?;
            set_mtime(output, node.mtime);
        }
        Kind::File => {
            use std::io::Write;
            if let Ok(mut c) = progress.current.lock() {
                *c = target.display().to_string();
            }
            // A staged tree may itself contain a file named .NAME.restoring.
            // Its files can be written directly until the tree is published.
            let tmp = stage.map(Path::to_owned).unwrap_or_else(|| target.with_file_name(format!(".{}.restoring", target.file_name().unwrap_or_default().to_string_lossy())));
            {
                let file = if stage.is_some() { std::fs::File::create_new(&tmp)? } else { std::fs::File::create(&tmp)? };
                let mut f = std::io::BufWriter::new(file);
                for id in &node.content {
                    if cancel.load(Relaxed) {
                        drop(f);
                        let _ = std::fs::remove_file(&tmp);
                        return Err(Error::Cancelled);
                    }
                    let data = repo.get(id)?;
                    f.write_all(&data)?;
                    progress.bytes.fetch_add(data.len() as u64, Relaxed);
                }
                f.into_inner().map_err(|e| e.into_error())?.sync_all()?;
            }
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(node.mode))?;
            set_mtime(&tmp, node.mtime);
            if stage.is_none() {
                std::fs::rename(&tmp, target)?;
            }
            progress.files.fetch_add(1, Relaxed);
        }
        Kind::Symlink => {
            let to = std::ffi::OsString::from_encoded_bytes_checked(node.target.clone().unwrap_or_default());
            if stage.is_none() {
                let _ = std::fs::remove_file(target);
            }
            std::os::unix::fs::symlink(to, output)?;
        }
    }
    Ok(())
}

fn set_mtime(p: &Path, ns: i64) {
    let t = std::time::UNIX_EPOCH + std::time::Duration::from_nanos(ns.max(0) as u64);
    if let Ok(f) = std::fs::File::open(p) {
        let _ = f.set_times(std::fs::FileTimes::new().set_modified(t));
    }
}

/// The bytes of `OsStr`'s and `OsString`'s, back (they came from one).
trait FromBytes {
    fn from_encoded_bytes_checked(b: &[u8]) -> &Self;
}

impl FromBytes for std::ffi::OsStr {
    fn from_encoded_bytes_checked(b: &[u8]) -> &std::ffi::OsStr {
        use std::os::unix::ffi::OsStrExt;
        std::ffi::OsStr::from_bytes(b)
    }
}

trait FromBytesOwned {
    fn from_encoded_bytes_checked(b: Vec<u8>) -> Self;
}

impl FromBytesOwned for std::ffi::OsString {
    fn from_encoded_bytes_checked(b: Vec<u8>) -> std::ffi::OsString {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(b)
    }
}
