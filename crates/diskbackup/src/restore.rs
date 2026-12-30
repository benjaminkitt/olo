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
    lookup(repo, root, path, |_| {})
}

fn lookup(repo: &impl Trees, root: &Id, path: &Path, mut parent: impl FnMut(u32)) -> Result<Option<Node>> {
    let mut node = Node { name: b"/".to_vec(), kind: Kind::Dir, mode: 0o755, mtime: 0, ctime: 0, ino: 0, size: 0, content: Vec::new(), subtree: Some(*root), target: None };
    for c in path.components() {
        let Component::Normal(name) = c else { continue };
        let Some(sub) = node.subtree else { return Ok(None) };
        parent(node.mode);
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

/// Restore one entry, replacing a file or merging a folder.
pub fn restore(repo: &Repo, root: &Id, path: &Path, target: &Path, cancel: &AtomicBool, progress: &Progress) -> Result<()> {
    RestoreMode::Replace.restore(repo, root, path, &mut target.to_owned(), cancel, progress)
}

#[derive(Clone, Copy)]
pub enum RestoreMode {
    New,
    Replace,
    KeepBoth,
}

/// A folder checked before the person answered the Replace question.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FolderId {
    device: u64,
    inode: u64,
}

impl FolderId {
    fn of(metadata: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self { device: metadata.dev(), inode: metadata.ino() }
    }

    pub fn parent_of(target: &Path) -> Result<Self> {
        let md = destination_folder(target)?.metadata()?;
        if !md.is_dir() {
            return Err(std::io::Error::from(std::io::ErrorKind::NotADirectory).into());
        }
        Ok(Self::of(&md))
    }
}

#[derive(Clone, Copy, Default)]
pub struct Destination {
    pub here: bool,
    pub parent: Option<FolderId>,
}

impl RestoreMode {
    /// Restore Here can recover an entry even when its original parent
    /// is gone. Report the name actually used for a Keep Both copy.
    pub fn restore(self, repo: &Repo, root: &Id, path: &Path, target: &mut PathBuf, cancel: &AtomicBool, progress: &Progress) -> Result<()> {
        self.restore_at(repo, root, (path, target), Destination { here: true, parent: None }, cancel, progress)
    }

    /// A folder picked in Restore To must still exist, even if the
    /// person picked the original folder.
    pub fn restore_to(self, repo: &Repo, root: &Id, path: &Path, target: &mut PathBuf, cancel: &AtomicBool, progress: &Progress) -> Result<()> {
        self.restore_at(repo, root, (path, target), Destination::default(), cancel, progress)
    }

    /// Use the folder that was checked, including when its path is an alias.
    pub fn restore_at(self, repo: &Repo, root: &Id, (path, target): (&Path, &mut PathBuf), destination: Destination, cancel: &AtomicBool, progress: &Progress) -> Result<()> {
        if cancel.load(Relaxed) {
            return Err(Error::Cancelled);
        }
        let here = destination.here && path == target.as_path() && !matches!(self, Self::KeepBoth);
        let (folder, branch) = Folder::parent(target, here)?;
        if let Some(expected) = destination.parent
            && (branch != target.as_path() || FolderId::of(&folder.fd.metadata()?) != expected)
        {
            return Err(std::io::Error::from(std::io::ErrorKind::NotFound).into());
        }
        let mut modes = Vec::new();
        let node = lookup(repo, root, path, |mode| {
            if branch != target.as_path() {
                modes.push(mode);
            }
        })?
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, format!("{} isn't in this snapshot", path.display())))?;
        if matches!(self, Self::Replace) && branch == target.as_path() {
            return put(repo, &node, target, Place::In(&folder), cancel, progress);
        }
        let saved = restore_staged(repo, &node, target, (&folder, branch, &modes), cancel, progress, matches!(self, Self::KeepBoth))?;
        if matches!(self, Self::KeepBoth) {
            *target = saved;
        }
        Ok(())
    }
}

/// Publish a Keep Both copy under the first name still available.
pub fn restore_beside(repo: &Repo, root: &Id, path: &Path, target: &Path, cancel: &AtomicBool, progress: &Progress) -> Result<PathBuf> {
    let mut to = target.to_owned();
    RestoreMode::KeepBoth.restore_to(repo, root, path, &mut to, cancel, progress)?;
    Ok(to)
}

// Keep staging, publication and cleanup in the same directory while
// the backup is read. A link substituted for it must not redirect any
// of those operations. Keep the original path for progress and checks.
struct Folder<'a> {
    path: &'a Path,
    fd: std::fs::File,
}

impl<'a> Folder<'a> {
    fn open(path: &'a Path, at: &Path, aliases: bool) -> std::io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let flags = libc::O_PATH | libc::O_DIRECTORY | if aliases { 0 } else { libc::O_NOFOLLOW };
        let fd = std::fs::File::options().read(true).custom_flags(flags).open(at)?;
        Ok(Self { path, fd })
    }

    fn through_fd(&self) -> PathBuf {
        use std::os::fd::AsRawFd;
        PathBuf::from(format!("/proc/self/fd/{}", self.fd.as_raw_fd()))
    }

    fn child(&self, path: &Path) -> Result<PathBuf> {
        let name = path.file_name().ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        Ok(self.through_fd().join(name))
    }

    fn check(&self) -> Result<()> {
        if FolderId::of(&self.fd.metadata()?) != FolderId::of(&self.path.metadata()?) {
            return Err(std::io::Error::from(std::io::ErrorKind::NotFound).into());
        }
        Ok(())
    }

    // The first missing component is what we will publish. Everything
    // below it can be built in private and removed together on Stop.
    fn parent(target: &'a Path, here: bool) -> Result<(Self, &'a Path)> {
        let parent = destination_folder(target)?;
        if !here {
            // The chosen folder may be an existing alias or a relative
            // path such as ../saved. Resolve it once, before reading.
            return Ok((Self::open(parent, parent, true)?, target));
        }
        let start = if target.is_absolute() { Path::new("/") } else { Path::new(".") };
        let mut dir = Self::open(start, start, false)?;
        let ancestors: Vec<_> = parent.ancestors().take_while(|p| !p.as_os_str().is_empty() && *p != start).collect();
        if parent.components().any(|c| c == Component::ParentDir) {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput).into());
        }
        for path in ancestors.into_iter().rev() {
            match Self::open(path, &dir.child(path)?, false) {
                Ok(next) => dir = next,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((dir, path)),
                Err(e) => return Err(e.into()),
            }
        }
        Ok((dir, target))
    }
}

// A number is fine for Keep Both. A destination checked as absent
// has to stay free until publication.
fn restore_staged(repo: &Repo, node: &Node, target: &Path, (folder, branch, modes): (&Folder<'_>, &Path, &[u32]), cancel: &AtomicBool, progress: &Progress, keep_both: bool) -> Result<PathBuf> {
    use olo_files::file::{numbered, rename_new_from};

    let scratch = staging_directory(&folder.child(branch)?)?;
    let dir = std::fs::File::open(scratch.path())?;
    let name = std::ffi::OsStr::new("item");
    let result = (|| {
        let mut staged = scratch.path().join(name);
        let mut parents = Vec::new();
        if branch != target {
            use std::os::unix::fs::DirBuilderExt;
            let rest = target.strip_prefix(branch).map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
            for name in rest {
                if cancel.load(Relaxed) {
                    return Err(Error::Cancelled);
                }
                std::fs::DirBuilder::new().mode(0o700).create(&staged)?;
                parents.push(staged.clone());
                staged.push(name);
            }
        }
        put(repo, node, target, Place::Staged(&staged), cancel, progress)?;
        // Recover only the requested entry. Its missing parents stay
        // private and keep any tighter owner permissions in the backup.
        for (parent, mode) in parents.iter().rev().zip(modes.iter().rev()) {
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(mode & 0o700))?;
        }
        let mut candidates = numbered(branch);
        let mut to = branch.to_owned();
        loop {
            if cancel.load(Relaxed) {
                return Err(Error::Cancelled);
            }
            folder.check()?;
            match rename_new_from(&dir, name, &folder.child(&to)?) {
                Ok(()) => return Ok(to),
                Err(error) if keep_both && error.kind() == std::io::ErrorKind::AlreadyExists => {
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

fn destination_folder(target: &Path) -> Result<&Path> {
    let parent = target.parent().filter(|_| target.file_name().is_some()).ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    Ok(if parent.as_os_str().is_empty() { Path::new(".") } else { parent })
}

fn staging_directory(target: &Path) -> Result<tempfile::TempDir> {
    Ok(tempfile::Builder::new().prefix(".olo-restore-").permissions(std::fs::Permissions::from_mode(0o700)).tempdir_in(destination_folder(target)?)?)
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

#[derive(Clone, Copy)]
enum Place<'a> {
    Staged(&'a Path),
    In(&'a Folder<'a>),
}

fn put(repo: &Repo, node: &Node, target: &Path, place: Place<'_>, cancel: &AtomicBool, progress: &Progress) -> Result<()> {
    if cancel.load(Relaxed) {
        return Err(Error::Cancelled);
    }
    let live;
    let output = match place {
        Place::Staged(path) => path,
        Place::In(folder) => {
            folder.check()?;
            live = folder.child(target)?;
            &live
        }
    };
    match node.kind {
        Kind::Dir => {
            match std::fs::create_dir(output) {
                Ok(()) => {}
                Err(e) if matches!(place, Place::In(_)) && e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
            let merged = match place {
                Place::In(_) => Some(Folder::open(target, output, false)?),
                Place::Staged(_) => None,
            };
            if let Some(id) = node.subtree {
                for child in repo.tree(&id)?.nodes {
                    let name = std::ffi::OsStr::from_encoded_bytes_checked(&child.name);
                    if Path::new(name).file_name() != Some(name) {
                        return Err(Error::Damaged("invalid name in snapshot".into()));
                    }
                    let staged;
                    let dest = if let Some(folder) = &merged {
                        Place::In(folder)
                    } else {
                        staged = output.join(name);
                        Place::Staged(&staged)
                    };
                    put(repo, &child, &target.join(name), dest, cancel, progress)?;
                }
            }
            // Changing a folder's contents changes its time.
            let pinned;
            let output = if let Some(dir) = merged.as_ref() {
                dir.check()?;
                pinned = dir.through_fd();
                &pinned
            } else {
                output
            };
            std::fs::set_permissions(output, std::fs::Permissions::from_mode(node.mode))?;
            set_mtime(output, node.mtime);
        }
        Kind::File => {
            use std::io::Write;
            if let Ok(mut c) = progress.current.lock() {
                *c = target.display().to_string();
            }
            // A Keep Both tree already has a private folder. For
            // Replace, reserve a new name beside this destination.
            // Dropping the pending path removes a failed write.
            let (file, pending) = if let Place::Staged(path) = place {
                (std::fs::File::create_new(path)?, None)
            } else {
                let (file, name) = tempfile::Builder::new().prefix(".olo-restore-").tempfile_in(destination_folder(output)?)?.into_parts();
                (file, Some(name))
            };
            let mut f = std::io::BufWriter::new(file);
            for id in &node.content {
                if cancel.load(Relaxed) {
                    return Err(Error::Cancelled);
                }
                let data = repo.get(id)?;
                f.write_all(&data)?;
                progress.bytes.fetch_add(data.len() as u64, Relaxed);
            }
            let file = f.into_inner().map_err(|e| e.into_error())?;
            file.set_permissions(std::fs::Permissions::from_mode(node.mode))?;
            let _ = file.set_times(modified(node.mtime));
            file.sync_all()?;
            if let (Some(name), Place::In(dir)) = (pending, place) {
                if cancel.load(Relaxed) {
                    return Err(Error::Cancelled);
                }
                dir.check()?;
                name.persist(output).map_err(|error| error.error)?;
            }
            progress.files.fetch_add(1, Relaxed);
        }
        Kind::Symlink => {
            let to = std::ffi::OsString::from_encoded_bytes_checked(node.target.clone().unwrap_or_default());
            if let Place::In(dir) = place {
                // Keep the destination in place until the new link exists.
                let scratch = staging_directory(output)?;
                let link = scratch.path().join("link");
                std::os::unix::fs::symlink(to, &link)?;
                if cancel.load(Relaxed) {
                    return Err(Error::Cancelled);
                }
                dir.check()?;
                std::fs::rename(link, output)?;
            } else {
                std::os::unix::fs::symlink(to, output)?;
            }
        }
    }
    Ok(())
}

fn modified(ns: i64) -> std::fs::FileTimes {
    let t = std::time::UNIX_EPOCH + std::time::Duration::from_nanos(ns.max(0) as u64);
    std::fs::FileTimes::new().set_modified(t)
}

fn set_mtime(p: &Path, ns: i64) {
    if let Ok(f) = std::fs::File::open(p) {
        let _ = f.set_times(modified(ns));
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
