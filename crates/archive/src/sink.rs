//! Where extraction writes, and what compression reads.
//!
//! A `Sink` writes into one folder of its own and never outside it:
//! every name is a `safe_path` (no `..`, nothing absolute), every file is
//! made new (never through something already there), every folder on the
//! way is one it made itself, and links are made last, a symbolic one
//! only when what it points to, followed through the other links of the
//! same archive, ends in something that came out with it, a hard one
//! only to a file it wrote. setuid and setgid are dropped from
//! permissions; a folder's own permissions and time are set at the end,
//! deepest first, so a read-only folder is still filled.

use std::{
    collections::{HashMap, HashSet},
    ffi::{OsStr, OsString},
    fs::{self, File, Metadata, OpenOptions, Permissions},
    io::{self, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use crate::{Control, Error, Result, unique};

pub struct Sink {
    root: PathBuf,
    /// Output bytes checked before writing, independent of compressed-read progress.
    written_bytes: u64,
    /// Folders made (relative).
    dirs: HashSet<PathBuf>,
    /// Files written (relative), for hard links to point to.
    files: HashSet<PathBuf>,
    symlinks: Vec<(PathBuf, OsString)>,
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

/// What a reader wrote by itself at `path` (one from `file_path`, or in
/// the stage's private folder), given the permissions that are kept.
/// False when it isn't a regular file with one name: a link, or a file
/// something else names too. A reader that wrote nothing there is an
/// error.
pub(crate) fn seal(path: &Path) -> io::Result<bool> {
    let pinned = File::options().read(true).custom_flags(libc::O_PATH | libc::O_NOFOLLOW).open(path)?;
    let m = pinned.metadata()?;
    if !m.is_file() || m.nlink() != 1 {
        return Ok(false);
    }
    fs::set_permissions(crate::descriptor_path(&pinned), Permissions::from_mode(plain(m.mode()) | 0o400))?;
    Ok(true)
}

/// The regular file at `path`, open to read. None for a link or
/// anything else there, and for nothing there.
pub(crate) fn open_plain(path: &Path) -> io::Result<Option<File>> {
    match File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path) {
        Ok(file) => Ok(file.metadata()?.is_file().then_some(file)),
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ELOOP)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The longest target a symbolic link can have: Linux's `PATH_MAX`, less
/// the NUL that ends it.
pub(crate) const LINK_LIMIT: usize = 4095;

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
        Sink { root: root.to_owned(), written_bytes: 0, dirs: HashSet::new(), files: HashSet::new(), symlinks: Vec::new(), hardlinks: Vec::new(), dir_meta: Vec::new(), only: None }
    }

    /// Check the whole output block before either Olo or unrar writes it.
    /// The free space can change independently of the bytes we have sent,
    /// including on compressed filesystems. The write can still fail.
    pub(crate) fn before_write(&mut self, n: u64) -> io::Result<()> {
        if available(&self.root).is_some_and(|left| left < n) {
            return Err(io::ErrorKind::StorageFull.into());
        }
        self.written_bytes = self.written_bytes.checked_add(n).ok_or(io::ErrorKind::FileTooLarge)?;
        Ok(())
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
            self.before_write(n as u64)?;
            f.write_all(&buf[..n])?;
        }
        f.set_permissions(fs::Permissions::from_mode(plain(mode.unwrap_or(0o644)) | 0o400))?;
        drop(f);
        if let Some(t) = mtime {
            set_mtime(&full, t);
        }
        Ok(())
    }

    /// A size in the directory is a claim. Read one byte beyond it to
    /// detect extra output without expanding the rest of the stream.
    pub(crate) fn sized(&mut self, rel: &Path, r: &mut dyn Read, size: u64, mode: Option<u32>, mtime: Option<i64>) -> io::Result<()> {
        let start = self.written_bytes;
        self.file(rel, &mut r.take(size.saturating_add(1)), mode, mtime)?;
        if self.written_bytes - start != size {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("“{}” has a different size than the archive lists.", rel.display())));
        }
        Ok(())
    }

    /// A file this sink wrote, open to read, for a copy of it. None for
    /// anything else.
    pub(crate) fn written(&self, rel: &Path) -> io::Result<Option<File>> {
        if self.files.contains(rel) { open_plain(&self.root.join(rel)) } else { Ok(None) }
    }

    /// A symbolic link `rel` to `target`, made at the end if it stays
    /// inside.
    pub fn symlink(&mut self, rel: &Path, target: impl AsRef<OsStr>) {
        self.symlinks.push((rel.to_owned(), target.as_ref().to_owned()));
    }

    /// A hard link `rel` to the file `target` (both inside).
    pub fn hardlink(&mut self, rel: &Path, target: PathBuf) {
        self.hardlinks.push((rel.to_owned(), target));
    }

    /// The links, then the folders' permissions and times.
    pub fn finish(&mut self) -> Result<()> {
        self.finish_with(&Control::new(&AtomicBool::new(false), &mut |_| {}))
    }

    pub(crate) fn finish_with(&mut self, ctl: &Control) -> Result<()> {
        for (rel, target) in std::mem::take(&mut self.hardlinks) {
            ctl.check()?;
            if !self.files.contains(&target) {
                continue;
            }
            let full = self.file_path(&rel)?;
            if let Err(e) = link(&self.root.join(&target), &full) {
                if e.kind() == io::ErrorKind::AlreadyExists {
                    return Err(e.into());
                }
                // A filesystem without hard links gets an exclusive,
                // counted copy. A competing file keeps its name.
                let file = self.written(&target)?.ok_or(e)?;
                let m = file.metadata()?;
                ctl.more(m.len());
                ctl.item(&rel.to_string_lossy())?;
                self.sized(&rel, &mut ctl.counted(file), m.len(), Some(m.mode()), Some(m.mtime())).map_err(|e| crate::stopped_or(e, ctl))?;
            }
        }
        let symlinks = std::mem::take(&mut self.symlinks);
        // The first link of a name is the only one of that name, and it
        // is one only where nothing written has that name.
        let mut first: HashMap<&Path, &OsStr> = HashMap::new();
        let mut names: HashSet<&Path> = HashSet::new();
        for (rel, target) in &symlinks {
            if names.insert(rel) && self.root.join(rel).symlink_metadata().is_err() {
                first.insert(rel, target);
            }
        }
        // The links to make are those that stay inside when followed
        // through the links to make, so each round checks against what
        // the last one left, until a round leaves them all. A link whose
        // own path goes through another goes too: it would be made
        // through it.
        let placed = |floor: usize| {
            let mut links = first.clone();
            loop {
                let kept: HashMap<&Path, &OsStr> = links
                    .iter()
                    .filter(|(rel, target)| !rel.ancestors().skip(1).any(|above| links.contains_key(above)) && stays_inside(rel, target, &links, floor))
                    .map(|(rel, target)| (*rel, *target))
                    .collect();
                if kept.len() == links.len() {
                    return kept;
                }
                links = kept;
            }
        };
        // Several things at the top are put in place together in one
        // folder, and there a link may go from one to another. One
        // thing, or each put down by itself (`only`), can get another
        // name where it lands, so its links stay under it.
        let mut links = placed(0);
        let mut tops = fs::read_dir(&self.root)?.map(|e| e.map(|e| e.file_name())).collect::<io::Result<HashSet<OsString>>>()?;
        tops.extend(links.keys().filter_map(|rel| rel.iter().next().map(OsStr::to_owned)));
        if self.only.is_some() || tops.len() < 2 {
            links = placed(1);
        }
        // (In the archive's order.)
        for (rel, _) in &symlinks {
            ctl.check()?;
            let Some(target) = links.remove(rel.as_path()) else { continue };
            self.parents(rel)?;
            std::os::unix::fs::symlink(target, self.root.join(rel))?;
        }
        let mut metas = std::mem::take(&mut self.dir_meta);
        metas.sort_by_key(|(p, ..)| std::cmp::Reverse(p.components().count()));
        for (rel, mode, mtime) in metas {
            ctl.check()?;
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

fn available(root: &Path) -> Option<u64> {
    #[cfg(test)]
    if let Some(bytes) = crate::tests::space_left(root) {
        return Some(bytes);
    }
    let name = std::ffi::CString::new(root.as_os_str().as_bytes()).ok()?;
    let mut st = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: a NUL-terminated stage name and space for the filesystem statistics.
    if unsafe { libc::statvfs(name.as_ptr(), st.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: statvfs wrote the structure on success.
    let st = unsafe { st.assume_init() };
    (st.f_blocks != 0 && st.f_frsize != 0).then(|| st.f_bavail.saturating_mul(st.f_frsize))
}

fn link(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    if crate::tests::NO_HARD_LINKS.get() {
        return Err(io::ErrorKind::Unsupported.into());
    }
    fs::hard_link(from, to)
}

/// Whether a link at `rel` to `target` ends inside what came out. The
/// target is followed name by name from the link's folder, and through
/// `links`, the links of the same extraction, as the file system would
/// follow it: `d/l -> ..` and `d/m -> l/..` count their names the same,
/// and `d/m` ends above `d`. On its way it never goes above `floor`
/// names from the root (0 the root itself, 1 the link's own top
/// folder), and it never ends at the root.
fn stays_inside(rel: &Path, target: &OsStr, links: &HashMap<&Path, &OsStr>, floor: usize) -> bool {
    if target.is_empty() || target.len() > LINK_LIMIT || target.as_bytes().contains(&0) {
        return false;
    }
    let mut at: Vec<&OsStr> = rel.parent().into_iter().flat_map(Path::iter).collect();
    if at.len() < floor {
        return false;
    }
    let mut left: Vec<Component> = Path::new(target).components().rev().collect();
    let mut followed = 0;
    while let Some(part) = left.pop() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                if at.len() <= floor {
                    return false;
                }
                at.pop();
            }
            Component::Normal(name) => {
                at.push(name);
                if let Some(next) = links.get(at.iter().collect::<PathBuf>().as_path()) {
                    // (As many as Linux follows before it gives up.)
                    followed += 1;
                    if followed > 40 {
                        return false;
                    }
                    at.pop();
                    left.extend(Path::new(next).components().rev());
                }
            }
            _ => return false,
        }
    }
    !at.is_empty()
}

/// Where an extraction is put together: a hidden folder of its own in
/// `into`, for nobody else to read, reached through `into` held open. A
/// path that comes to name another folder meanwhile gets nothing.
pub(crate) struct Stage {
    // (The folder is removed before the descriptor its path goes through is closed.)
    dir: tempfile::TempDir,
    out: PathBuf,
    into: File,
}

/// `into` as a folder to open: the empty path, which `Path::parent`
/// gives for a bare name, is the working folder.
fn folder(into: &Path) -> &Path {
    if into.as_os_str().is_empty() { Path::new(".") } else { into }
}

impl Stage {
    pub(crate) fn new(into: &Path) -> io::Result<Stage> {
        let into = File::options().read(true).custom_flags(libc::O_PATH | libc::O_DIRECTORY).open(folder(into))?;
        let dir = tempfile::Builder::new().prefix(".olo-extracting-").permissions(Permissions::from_mode(0o700)).tempdir_in(crate::descriptor_path(&into))?;
        // (With the permissions any new folder gets: when several things
        // come out, this is the folder put in place.)
        let out = dir.path().join("out");
        fs::create_dir(&out)?;
        Ok(Stage { dir, out, into })
    }

    /// Where the extraction is written. What is here at the end is put
    /// in place.
    pub(crate) fn path(&self) -> &Path {
        &self.out
    }

    /// A folder beside it, for what is needed to make an entry and is
    /// none itself. It is never put in place. Whoever uses it makes it.
    pub(crate) fn aside(&self) -> PathBuf {
        self.dir.path().join("aside")
    }

    /// What was written, by name.
    fn top(&self) -> io::Result<Vec<PathBuf>> {
        let mut top = fs::read_dir(&self.out)?.map(|e| e.map(|e| e.path())).collect::<io::Result<Vec<_>>>()?;
        top.sort();
        Ok(top)
    }

    /// That `into` still names the folder held open.
    fn bound(&self, into: &Path) -> io::Result<()> {
        let (now, held) = (folder(into).metadata()?, self.into.metadata()?);
        if (now.dev(), now.ino()) != (held.dev(), held.ino()) {
            return Err(io::Error::other(format!("{} changed during extraction", into.display())));
        }
        Ok(())
    }
}

/// What came out, put in place: one thing as it is beside the archive,
/// several in a folder named for it (a name taken gets a number).
pub(crate) fn settle(stage: &Stage, into: &Path, base: &str, ctl: &Control) -> Result<Vec<PathBuf>> {
    let top = stage.top()?;
    match top.as_slice() {
        [] => Ok(Vec::new()),
        [one] => put(stage, into, &[(one.clone(), one.file_name().unwrap_or_default().to_owned())], ctl),
        // (Together, in the folder they were written in: one move puts them all in place.)
        _ => put(stage, into, &[(stage.out.clone(), OsString::from(base))], ctl),
    }
}

/// What came out, each thing at the top put in `into` as it is (a name
/// taken gets a number).
pub(crate) fn settle_each(stage: &Stage, into: &Path, ctl: &Control) -> Result<Vec<PathBuf>> {
    let named = |p: PathBuf| {
        let name = p.file_name().unwrap_or_default().to_owned();
        (p, name)
    };
    let things: Vec<(PathBuf, OsString)> = stage.top()?.into_iter().map(named).collect();
    put(stage, into, &things, ctl)
}

/// Each of `things` (where it is in the stage, and the name it wants)
/// put in the folder held open, and where each is under `into`. `into`
/// must name that folder before each one and after the last. When it
/// doesn't, or one can't be placed, that is the answer at once: what
/// isn't placed yet stays in the stage and goes with it, and what is
/// placed stays where it landed. Nothing placed is taken back: another
/// program may have saved into it or put something else in its name
/// since, and that can't be told from what was put there. (One thing
/// can still land in the folder held open after `into` stopped naming
/// it, between its check and its move. The check after it refuses.)
fn put(stage: &Stage, into: &Path, things: &[(PathBuf, OsString)], ctl: &Control) -> Result<Vec<PathBuf>> {
    let held = crate::descriptor_path(&stage.into);
    let mut made = Vec::new();
    let mut placed = Vec::new();
    let result = (|| -> Result<()> {
        for (from, name) in things {
            #[cfg(test)]
            crate::tests::before_placing();
            stage.bound(into)?;
            // Only a selection with several moves can leave a partial
            // result. Keep the identities of the items for Undo.
            if things.len() > 1 {
                let m = from.symlink_metadata()?;
                placed.push((m.dev(), m.ino()));
            }
            let output = ctl.hold_output(|| File::options().read(true).custom_flags(libc::O_PATH | libc::O_NOFOLLOW).open(from));
            let destination = place(from, &held.join(name))?;
            let path = into.join(destination.file_name().unwrap_or_default());
            ctl.published(&path, &destination, output);
            made.push(path);
        }
        Ok(())
    })();
    stage.bound(into)?;
    if let Err(error) = result {
        // A replacement at an earlier name must never go into the
        // Trash when the person chooses Undo.
        let made: Vec<_> = made
            .into_iter()
            .zip(placed)
            .filter_map(|(p, id)| {
                let m = p.symlink_metadata().ok()?;
                ((m.dev(), m.ino()) == id).then_some(p)
            })
            .collect();
        stage.bound(into)?;
        return Err(if made.is_empty() { error } else { Error::Partial { made, error: Box::new(error) } });
    }
    Ok(made)
}

/// `from` (in the stage) moved to `wanted`, or to the next free numbered
/// name beside it. `renameat2(RENAME_NOREPLACE)` refuses a name taken
/// meanwhile, so the next is tried. A name found free and then renamed over
/// replaced whatever took it between: another extraction, a download, a save (BUG-16).
/// If the file system cannot perform a no-replace rename, its error is
/// returned without another move.
fn place(from: &Path, wanted: &Path) -> Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt as _;
    let c = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(|_| std::io::Error::other("a name with a NUL in it"));
    let from_c = c(from)?;
    loop {
        let to = unique(wanted);
        let to_c = c(&to)?;
        match rename_noreplace(&from_c, &to_c) {
            Ok(()) => return Ok(to),
            Err(e) if e.raw_os_error() == Some(libc::EEXIST) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

fn rename_noreplace(from: &std::ffi::CStr, to: &std::ffi::CStr) -> io::Result<()> {
    #[cfg(test)]
    if let Some((error, contender)) = tests::RENAME_ERROR.get() {
        if contender {
            fs::write(Path::new(OsStr::from_bytes(to.to_bytes())), b"theirs")?;
        }
        return Err(io::Error::from_raw_os_error(error));
    }
    // SAFETY: two NUL-terminated paths of our own.
    if unsafe { libc::renameat2(libc::AT_FDCWD, from.as_ptr(), libc::AT_FDCWD, to.as_ptr(), libc::RENAME_NOREPLACE) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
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
    let mut names = HashSet::new();
    for s in sources {
        let leaf = s.file_name().ok_or_else(|| Error::Unsupported(format!("{} has no name", s.display())))?;
        let original = member_name(leaf)?;
        let name = if names.insert(original.to_owned()) { original.to_owned() } else { crate::numbered(original).find(|n| names.insert(n.clone())).expect("a free name") };
        walk_one(s, s, name, &mut out, cancel)?;
    }
    Ok(out)
}

fn member_name(name: &OsStr) -> Result<&str> {
    let text = name.to_str().ok_or_else(|| Error::Unsupported(format!("The name {name:?} isn’t valid UTF-8.")))?;
    if text.contains('\\') || text.as_bytes().get(1) == Some(&b':') {
        return Err(Error::Unsupported(format!("An archive can’t keep the name “{text}”. Rename it and try again.")));
    }
    Ok(text)
}

/// Read each child through its open parent. `path` is the original name
/// used for messages and for the checked read when compression starts.
fn walk_one(path: &Path, through: &Path, name: String, out: &mut Vec<Walked>, cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }
    let pinned = File::options().read(true).custom_flags(libc::O_PATH | libc::O_NOFOLLOW).open(through)?;
    let m = pinned.metadata()?;
    let base = |kind, size| Walked { path: path.to_owned(), name: name.clone(), kind, size, metadata: m.clone() };
    let ft = m.file_type();
    if ft.is_symlink() {
        let target = fs::read_link(through)?.into_os_string().into_string().map_err(|_| Error::Unsupported(format!("The link “{name}” has a target that isn’t valid UTF-8.")))?;
        out.push(base(WalkKind::Symlink(target), 0));
    } else if ft.is_dir() {
        out.push(base(WalkKind::Dir, 0));
        let dir = crate::descriptor_path(&pinned);
        let children = fs::read_dir(&dir)?;
        #[cfg(test)]
        let children = crate::tests::walk_entries(path, children);
        let mut children = children.map(|e| e.map(|e| e.file_name())).collect::<io::Result<Vec<_>>>()?;
        children.sort_unstable();
        for c in children {
            let child = format!("{name}/{}", member_name(&c)?);
            walk_one(&path.join(&c), &dir.join(&c), child, out, cancel)?;
        }
    } else if ft.is_file() {
        out.push(base(WalkKind::File, m.len()));
    }
    if ft.is_dir() || ft.is_symlink() {
        let now = through.symlink_metadata()?;
        if (m.dev(), m.ino()) != (now.dev(), now.ino()) {
            return Err(io::Error::other(format!("{} changed during compression", path.display())).into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        pub(super) static RENAME_ERROR: std::cell::Cell<Option<(i32, bool)>> = const { std::cell::Cell::new(None) };
    }

    #[test]
    fn unsupported_no_replace_placement_keeps_source_and_target() {
        let scratch = crate::test_dir::new("archive-no-replace-");
        let mut failures = Vec::new();
        for errno in [libc::EINVAL, libc::ENOSYS, libc::EOPNOTSUPP] {
            for contender in [false, true] {
                let case = scratch.path().join(format!("{errno}-{contender}"));
                fs::create_dir(&case).unwrap();
                let source = case.join("stage");
                let target = case.join("target");
                fs::write(&source, b"ours").unwrap();
                RENAME_ERROR.set(Some((errno, contender)));
                let result = place(&source, &target);
                RENAME_ERROR.set(None);
                let actual_errno = match &result {
                    Err(Error::Io(error)) => error.raw_os_error(),
                    _ => None,
                };
                let source_bytes = fs::read(&source).ok();
                let target_bytes = fs::read(&target).ok();
                let expected = contender.then_some(b"theirs".to_vec());
                if actual_errno != Some(errno) || source_bytes.as_deref() != Some(b"ours") || target_bytes != expected {
                    failures.push(format!("{case:?}: {result:?}; source {source_bytes:?}, target {target_bytes:?}"));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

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
                        let stop = AtomicBool::new(false);
                        let mut progress = |_: &crate::Progress| {};
                        let ctl = Control::new(&stop, &mut progress);
                        (0..each)
                            .flat_map(|i| {
                                let stage = Stage::new(into).unwrap();
                                fs::write(stage.path().join("report.txt"), format!("{w}:{i}")).unwrap();
                                if i % 2 == 0 { settle(&stage, into, "archive", &ctl).unwrap() } else { settle_each(&stage, into, &ctl).unwrap() }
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
}
