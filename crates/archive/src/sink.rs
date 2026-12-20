//! Where extraction writes, and what compression reads.
//!
//! A `Sink` writes into one folder of its own and never outside it:
//! every name is a `safe_path` (no `..`, nothing absolute), every file is
//! made new (never through something already there), every folder on the
//! way is one it made itself, and links are made last, a symbolic one
//! only when what it points to stays inside the folder, a hard one only
//! to a file it wrote. setuid and setgid are dropped from permissions; a
//! folder's own permissions and time are set at the end, deepest first,
//! so a read-only folder is still filled.

use std::{
    collections::HashSet,
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use crate::{Control, Error, Result, unique};

pub struct Sink {
    root: PathBuf,
    /// Folders made (relative).
    dirs: HashSet<PathBuf>,
    /// Files written (relative), for hard links to point to.
    files: HashSet<PathBuf>,
    symlinks: Vec<(PathBuf, String)>,
    hardlinks: Vec<(PathBuf, PathBuf)>,
    /// Folders' permissions and times, set at the end.
    dir_meta: Vec<(PathBuf, Option<u32>, Option<i64>)>,
    /// Only these entries (and what's in them), their paths with `strip`
    /// taken off: `extract_some`.
    only: Option<(Vec<PathBuf>, PathBuf)>,
}

/// Permissions as they're kept: the ordinary bits, without setuid,
/// setgid or sticky.
fn plain(mode: u32) -> u32 {
    mode & 0o777
}

/// Set `path`'s modification time (not following a link).
pub(crate) fn set_mtime(path: &Path, mtime: i64) {
    let Ok(c) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) else { return };
    let t = libc::timespec { tv_sec: mtime as libc::time_t, tv_nsec: 0 };
    let times = [t, t];
    // SAFETY: a valid C string and two timespecs.
    unsafe {
        libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW);
    }
}

impl Sink {
    pub fn new(root: &Path) -> Sink {
        Sink { root: root.to_owned(), dirs: HashSet::new(), files: HashSet::new(), symlinks: Vec::new(), hardlinks: Vec::new(), dir_meta: Vec::new(), only: None }
    }

    /// Only `names` (entries' paths, folders with what's in them), each
    /// written with `strip` taken off the front of its path.
    pub fn only(mut self, names: Vec<PathBuf>, strip: PathBuf) -> Sink {
        self.only = Some((names, strip));
        self
    }

    /// Where an entry at `rel` goes, or None when it isn't wanted.
    pub fn map(&self, rel: PathBuf) -> Option<PathBuf> {
        let Some((names, strip)) = &self.only else { return Some(rel) };
        if !names.iter().any(|n| rel.starts_with(n)) {
            return None;
        }
        rel.strip_prefix(strip).ok().map(Path::to_owned).filter(|p| !p.as_os_str().is_empty())
    }

    /// Every folder above `rel`, made (or one made already: never a link
    /// or a file in the way).
    fn parents(&mut self, rel: &Path) -> io::Result<()> {
        let mut at = PathBuf::new();
        let parts: Vec<_> = rel.components().collect();
        for part in &parts[..parts.len().saturating_sub(1)] {
            at.push(part);
            if self.dirs.contains(&at) {
                continue;
            }
            let full = self.root.join(&at);
            match full.symlink_metadata() {
                Ok(m) if m.is_dir() => {}
                Ok(_) => return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{} is a file, and something goes in it", at.display()))),
                Err(_) => fs::create_dir(&full)?,
            }
            self.dirs.insert(at.clone());
        }
        Ok(())
    }

    pub fn dir(&mut self, rel: &Path, mode: Option<u32>, mtime: Option<i64>) -> io::Result<()> {
        self.parents(rel)?;
        let full = self.root.join(rel);
        if !self.dirs.contains(rel) {
            match full.symlink_metadata() {
                Ok(m) if m.is_dir() => {}
                Ok(_) => return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{} is there already", rel.display()))),
                Err(_) => fs::create_dir(&full)?,
            }
            self.dirs.insert(rel.to_owned());
        }
        if mode.is_some() || mtime.is_some() {
            self.dir_meta.push((rel.to_owned(), mode, mtime));
        }
        Ok(())
    }

    /// Where a new file `rel` goes, its folders made (for a reader that
    /// writes the file itself).
    pub fn file_path(&mut self, rel: &Path) -> io::Result<PathBuf> {
        self.parents(rel)?;
        let full = self.root.join(rel);
        if full.symlink_metadata().is_ok() {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{} comes twice", rel.display())));
        }
        self.files.insert(rel.to_owned());
        Ok(full)
    }

    /// Write file `rel` from `r`.
    pub fn file(&mut self, rel: &Path, r: &mut dyn Read, mode: Option<u32>, mtime: Option<i64>) -> io::Result<()> {
        let full = self.file_path(rel)?;
        let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&full)?;
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let n = match r.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            f.write_all(&buf[..n])?;
        }
        drop(f);
        fs::set_permissions(&full, fs::Permissions::from_mode(plain(mode.unwrap_or(0o644)) | 0o400))?;
        if let Some(t) = mtime {
            set_mtime(&full, t);
        }
        Ok(())
    }

    /// A symbolic link `rel` to `target`, made at the end if it stays
    /// inside.
    pub fn symlink(&mut self, rel: &Path, target: &str) {
        self.symlinks.push((rel.to_owned(), target.to_owned()));
    }

    /// A hard link `rel` to the file `target` (both inside).
    pub fn hardlink(&mut self, rel: &Path, target: PathBuf) {
        self.hardlinks.push((rel.to_owned(), target));
    }

    /// The links, then the folders' permissions and times.
    pub fn finish(&mut self) -> Result<()> {
        for (rel, target) in std::mem::take(&mut self.hardlinks) {
            if !self.files.contains(&target) {
                continue;
            }
            let full = self.file_path(&rel)?;
            if fs::hard_link(self.root.join(&target), &full).is_err() {
                fs::copy(self.root.join(&target), &full)?;
            }
        }
        for (rel, target) in std::mem::take(&mut self.symlinks) {
            if !stays_inside(&rel, &target) {
                continue;
            }
            self.parents(&rel)?;
            let full = self.root.join(&rel);
            if full.symlink_metadata().is_ok() {
                continue;
            }
            std::os::unix::fs::symlink(&target, &full)?;
        }
        let mut metas = std::mem::take(&mut self.dir_meta);
        metas.sort_by_key(|(p, ..)| std::cmp::Reverse(p.components().count()));
        for (rel, mode, mtime) in metas {
            let full = self.root.join(&rel);
            if let Some(m) = mode {
                let _ = fs::set_permissions(&full, fs::Permissions::from_mode(plain(m) | 0o700));
            }
            if let Some(t) = mtime {
                set_mtime(&full, t);
            }
        }
        Ok(())
    }
}

/// Whether a link at `rel` to `target` points inside the folder: never
/// absolute, and never more `..` than it is deep.
fn stays_inside(rel: &Path, target: &str) -> bool {
    if target.is_empty() || target.starts_with('/') || target.contains('\0') {
        return false;
    }
    let mut depth: i64 = rel.components().count() as i64 - 1;
    for c in Path::new(target).components() {
        match c {
            Component::ParentDir => depth -= 1,
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            _ => return false,
        }
        if depth < 0 {
            return false;
        }
    }
    true
}

/// A hidden folder of its own in `into`, for what's extracted.
pub(crate) fn stage_dir(into: &Path) -> io::Result<PathBuf> {
    static N: AtomicU64 = AtomicU64::new(0);
    loop {
        let p = into.join(format!(".olo-extracting-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        match fs::create_dir(&p) {
            Ok(()) => return Ok(p),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

/// What came out, put in place: one thing as it is beside the archive,
/// several in a folder named for it (a name taken gets a number).
pub(crate) fn settle(stage: &Path, into: &Path, base: &str) -> Result<Vec<PathBuf>> {
    let mut top: Vec<PathBuf> = fs::read_dir(stage)?.flatten().map(|e| e.path()).collect();
    top.sort();
    match top.as_slice() {
        [] => Ok(Vec::new()),
        [one] => Ok(vec![place(one, &into.join(one.file_name().unwrap_or_default()))?]),
        _ => {
            // (A folder of its own, made new: `create_dir` refuses a name taken.)
            let folder = loop {
                let folder = unique(&into.join(base));
                match fs::create_dir(&folder) {
                    Ok(()) => break folder,
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e.into()),
                }
            };
            for p in top {
                fs::rename(&p, folder.join(p.file_name().unwrap_or_default()))?;
            }
            Ok(vec![folder])
        }
    }
}

/// What came out, each thing at the top put in `into` as it is (a name
/// taken gets a number).
pub(crate) fn settle_each(stage: &Path, into: &Path) -> Result<Vec<PathBuf>> {
    let mut top: Vec<PathBuf> = fs::read_dir(stage)?.flatten().map(|e| e.path()).collect();
    top.sort();
    let mut made = Vec::new();
    for p in top {
        made.push(place(&p, &into.join(p.file_name().unwrap_or_default()))?);
    }
    Ok(made)
}

/// `from` (in the stage) moved to `wanted`, or to the next free numbered
/// name beside it, never over what is there: the name is tried, not looked
/// for (`renameat2`'s `RENAME_NOREPLACE`), and one taken meanwhile gets
/// the next. A name found free and then renamed over replaced whatever
/// took it between: another extraction, a download, a save (BUG-16).
/// Where the file system can't rename without replacing, the look and
/// the rename, as before. (Its own few lines: Olo's `rename_new` is in
/// olo-xdg, too much for this crate to bring in.)
fn place(from: &Path, wanted: &Path) -> Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt as _;
    let c = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(|_| std::io::Error::other("a name with a NUL in it"));
    let from_c = c(from)?;
    loop {
        let to = unique(wanted);
        let to_c = c(&to)?;
        // SAFETY: two NUL-terminated paths of our own.
        if unsafe { libc::renameat2(libc::AT_FDCWD, from_c.as_ptr(), libc::AT_FDCWD, to_c.as_ptr(), libc::RENAME_NOREPLACE) } == 0 {
            return Ok(to);
        }
        let e = std::io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::EEXIST) => {}
            Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP) => {
                fs::rename(from, &to)?;
                return Ok(to);
            }
            _ => return Err(e.into()),
        }
    }
}

/// What goes into an archive.
#[derive(Clone, Debug)]
pub enum WalkKind {
    File,
    Dir,
    Symlink(String),
}

#[derive(Clone, Debug)]
pub struct Walked {
    pub path: PathBuf,
    /// Its name in the archive ("photos/2026/a.jpg").
    pub name: String,
    pub kind: WalkKind,
    pub size: u64,
    pub metadata: Metadata,
}

impl Walked {
    fn changed(&self) -> io::Error {
        io::Error::other(format!("{} changed during compression", self.path.display()))
    }

    fn check_file(&self, file: &File) -> io::Result<()> {
        let opened = file.metadata()?;
        let stamp = |m: &Metadata| (m.dev(), m.ino(), m.len(), m.ctime(), m.ctime_nsec(), m.mtime(), m.mtime_nsec());
        if opened.is_file() && stamp(&opened) == stamp(&self.metadata) { Ok(()) } else { Err(self.changed()) }
    }

    pub(crate) fn with_source(&self, ctl: &Control, write: impl FnOnce(&mut dyn Read) -> Result<()>) -> Result<()> {
        let pinned = File::options().read(true).custom_flags(libc::O_PATH | libc::O_NOFOLLOW).open(&self.path)?;
        self.check_file(&pinned)?;
        let mut file = crate::reopen_regular(&pinned)?;
        drop(pinned);

        let mut input = Read::by_ref(&mut file).take(self.size);
        write(&mut ctl.counted(&mut input))?;
        ctl.check()?;
        if input.limit() != 0 || crate::read_up_to(&mut file, &mut [0])? != 0 {
            return Err(self.changed().into());
        }
        self.check_file(&file)?;
        Ok(())
    }
}

/// Everything under `sources`, each under its own name (links not
/// followed; what can't be put in an archive, sockets and devices, left
/// out).
pub(crate) fn walk(sources: &[PathBuf], cancel: &AtomicBool) -> Result<Vec<Walked>> {
    let mut out = Vec::new();
    for s in sources {
        let name = s.file_name().map(|n| n.to_string_lossy().into_owned()).ok_or_else(|| Error::Unsupported(format!("{} has no name", s.display())))?;
        walk_one(s, name, &mut out, cancel)?;
    }
    Ok(out)
}

fn walk_one(path: &Path, name: String, out: &mut Vec<Walked>, cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }
    let m = path.symlink_metadata()?;
    let base = |kind, size| Walked { path: path.to_owned(), name: name.clone(), kind, size, metadata: m.clone() };
    let ft = m.file_type();
    if ft.is_symlink() {
        let target = fs::read_link(path)?.to_string_lossy().into_owned();
        out.push(base(WalkKind::Symlink(target), 0));
    } else if ft.is_dir() {
        out.push(base(WalkKind::Dir, 0));
        let children = fs::read_dir(path)?;
        #[cfg(test)]
        let children = crate::tests::walk_entries(path, children);
        let mut children = children.collect::<io::Result<Vec<_>>>()?;
        children.sort_by_key(|e| e.file_name());
        for c in children {
            let child = format!("{name}/{}", c.file_name().to_string_lossy());
            walk_one(&c.path(), child, out, cancel)?;
        }
    } else if ft.is_file() {
        out.push(base(WalkKind::File, m.len()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Several extractions that come out as one name, at one moment, each
    /// land under a name of their own with what they held: none is renamed
    /// over another (a name found free and then renamed over replaced the
    /// one that took it between). (BUG-16.)
    #[test]
    fn extractions_of_one_name_at_once_each_land() {
        let scratch = crate::test_dir::new("archive-settle-");
        let dir = scratch.path();
        let into = dir.join("into");
        fs::create_dir_all(&into).unwrap();
        let (workers, each) = (4, 30);
        let landed: Vec<PathBuf> = std::thread::scope(|s| {
            let threads: Vec<_> = (0..workers)
                .map(|w| {
                    let into = &into;
                    s.spawn(move || {
                        (0..each)
                            .flat_map(|i| {
                                let stage = dir.join(format!("stage-{w}-{i}"));
                                fs::create_dir(&stage).unwrap();
                                fs::write(stage.join("report.txt"), format!("{w}:{i}")).unwrap();
                                if i % 2 == 0 { settle(&stage, into, "archive").unwrap() } else { settle_each(&stage, into).unwrap() }
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            threads.into_iter().flat_map(|t| t.join().unwrap()).collect()
        });
        let held: std::collections::HashSet<String> = landed.iter().map(|p| fs::read_to_string(p).unwrap()).collect();
        assert_eq!((landed.len(), held.len(), fs::read_dir(&into).unwrap().count()), (workers * each, workers * each, workers * each), "every one landed, whole, under its own name");
    }

    #[test]
    fn links_stay_inside() {
        assert!(stays_inside(Path::new("a/link"), "b"));
        assert!(stays_inside(Path::new("a/link"), "../c"));
        assert!(!stays_inside(Path::new("a/link"), "../../etc/passwd"));
        assert!(!stays_inside(Path::new("link"), "/etc/passwd"));
        assert!(!stays_inside(Path::new("link"), ".."));
    }
}
