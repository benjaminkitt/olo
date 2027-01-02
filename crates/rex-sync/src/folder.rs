//! A folder held open, and everything below it reached by descriptor, one
//! name at a time and never through a symlink.
//!
//! The kernel looks a path up afresh each time it is used. Where someone else
//! can write in the tree (a host in its own folder in Downloads), a folder can
//! be swapped for a link after the scan looked at it and before its files are
//! read, and the same path then leads out of the tree. Here every step starts
//! from a folder that is already open and takes one name from it with
//! `O_NOFOLLOW`. What was looked at is what is read or written, even if it was
//! moved meanwhile, and a link in the way is refused.

use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::ptr::NonNull;
use std::sync::Arc;

use crate::index::validate_rel_path;

/// A folder is opened to look things up from, which takes no permission to
/// list it.
const HOLD: libc::c_int = libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

/// A file is opened itself, never what a link at its name leads to.
const FILE: libc::c_int = libc::O_NOFOLLOW | libc::O_CLOEXEC;

/// A folder held open. A clone is the same open folder.
#[derive(Clone)]
pub(crate) struct Folder(Arc<OwnedFd>);

impl AsRawFd for Folder {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

impl Folder {
    /// Opens the folder at `path`, which must not be a link itself. (A link
    /// named with a `/` after it means the folder it leads to, as it does to
    /// every program.)
    pub fn open(path: &Path) -> io::Result<Folder> {
        let name = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: `name` ends in NUL.
        match again(|| unsafe { libc::open(name.as_ptr(), HOLD) }) {
            // SAFETY: this descriptor was opened above and has no other owner.
            Ok(fd) => Ok(Folder(Arc::new(unsafe { OwnedFd::from_raw_fd(fd) }))),
            Err(e) if is_no_folder(&e) => Err(io::Error::new(io::ErrorKind::NotADirectory, format!("{} isn't a folder", path.display()))),
            Err(e) => Err(e),
        }
    }

    /// Opens the folder `name` in this one.
    pub fn folder(&self, name: impl AsRef<OsStr>) -> io::Result<Folder> {
        let name = name.as_ref();
        match self.open_in(name, HOLD, 0) {
            Ok(fd) => Ok(Folder(Arc::new(fd))),
            // (The kernel says the same of a file and of a link. The receiver
            // replaces a file where a folder goes, and refuses a link.)
            Err(e) if is_no_folder(&e) && self.stat(name).is_ok_and(|st| st.is_link()) => Err(through_link(name)),
            Err(e) => Err(e),
        }
    }

    /// Opens the folder at `rel` below this one.
    pub fn below(&self, rel: &str) -> io::Result<Folder> {
        rel.split('/').try_fold(self.clone(), |at, name| at.folder(name))
    }

    /// Opens the folder that holds `rel`, and gives the name `rel` has in it.
    pub fn parent_of<'a>(&self, rel: &'a str) -> io::Result<(Folder, &'a str)> {
        match rel.rsplit_once('/') {
            Some((folder, name)) => Ok((self.below(folder)?, name)),
            None => Ok((self.clone(), rel)),
        }
    }

    /// Opens the file at `rel` below this folder for reading.
    pub fn file_below(&self, rel: &str) -> io::Result<fs::File> {
        validate_rel_path(rel).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let (folder, name) = self.parent_of(rel)?;
        folder.file(name)
    }

    /// Opens the folder `name` in this one, making it where there is none.
    pub fn folder_made(&self, name: &str) -> io::Result<Folder> {
        match self.folder(name) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                match self.make_folder(name) {
                    Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
                    _ => {}
                }
                self.folder(name)
            }
            found => found,
        }
    }

    /// Like [`Folder::parent_of`], making each folder on the way that isn't
    /// there.
    pub fn parent_made<'a>(&self, rel: &'a str) -> io::Result<(Folder, &'a str)> {
        match rel.rsplit_once('/') {
            Some((folders, name)) => Ok((folders.split('/').try_fold(self.clone(), |at, name| at.folder_made(name))?, name)),
            None => Ok((self.clone(), rel)),
        }
    }

    /// What `name` is. A link is described itself, not what it leads to.
    pub fn stat(&self, name: impl AsRef<OsStr>) -> io::Result<Stat> {
        let name = one(name.as_ref())?;
        let mut st = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: the folder is open, `name` ends in NUL and `st` has room for
        // what is written.
        again(|| unsafe { libc::fstatat(self.as_raw_fd(), name.as_ptr(), st.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW) })?;
        // SAFETY: the call above succeeded, so it filled `st` in.
        Ok(Stat(unsafe { st.assume_init() }))
    }

    /// The names of everything in this folder, in the order the filesystem
    /// gives them.
    pub fn names(&self) -> io::Result<Names> {
        // SAFETY: the folder is open and the name ends in NUL.
        let fd = again(|| unsafe { libc::openat(self.as_raw_fd(), c".".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) })?;
        // SAFETY: this descriptor was opened above and has no other owner.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: `fd` is a folder open for reading.
        let dir = NonNull::new(unsafe { libc::fdopendir(fd.as_raw_fd()) }).ok_or_else(io::Error::last_os_error)?;
        // (The listing owns the descriptor now, and closes it.)
        let _ = fd.into_raw_fd();
        Ok(Names { dir, ended: false })
    }

    /// Where the link `name` leads, as it was written.
    pub fn link(&self, name: impl AsRef<OsStr>) -> io::Result<OsString> {
        let name = one(name.as_ref())?;
        // (Linux allows no target longer than this.)
        let mut target = [0u8; libc::PATH_MAX as usize];
        // SAFETY: the folder is open, `name` ends in NUL and `target` is as
        // long as is said.
        let len = unsafe { libc::readlinkat(self.as_raw_fd(), name.as_ptr(), target.as_mut_ptr().cast(), target.len()) };
        if len < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(OsString::from_vec(target[..len as usize].to_vec()))
    }

    /// Opens the file `name` for reading.
    pub fn file(&self, name: impl AsRef<OsStr>) -> io::Result<fs::File> {
        self.open_file(name.as_ref(), libc::O_RDONLY)
    }

    /// Opens the file `name` for reading and writing where it is.
    pub fn file_to_change(&self, name: impl AsRef<OsStr>) -> io::Result<fs::File> {
        self.open_file(name.as_ref(), libc::O_RDWR)
    }

    /// Makes the file `name`, which only its owner can open until it is given
    /// its mode. Anything already there, a link too, is an error.
    pub fn create(&self, name: impl AsRef<OsStr>) -> io::Result<fs::File> {
        self.open_in(name.as_ref(), libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC, 0o600).map(fs::File::from)
    }

    /// Makes the folder `name`.
    pub fn make_folder(&self, name: impl AsRef<OsStr>) -> io::Result<()> {
        let name = one(name.as_ref())?;
        // SAFETY: the folder is open and `name` ends in NUL.
        again(|| unsafe { libc::mkdirat(self.as_raw_fd(), name.as_ptr(), 0o777) }).map(drop)
    }

    /// Makes the link `name`, which leads to `target`.
    pub fn symlink(&self, target: impl AsRef<OsStr>, name: impl AsRef<OsStr>) -> io::Result<()> {
        let (target, name) = (CString::new(target.as_ref().as_bytes())?, one(name.as_ref())?);
        // SAFETY: the folder is open and both strings end in NUL.
        again(|| unsafe { libc::symlinkat(target.as_ptr(), self.as_raw_fd(), name.as_ptr()) }).map(drop)
    }

    /// Gives the file `name` a second name, `other` in `to`.
    pub fn hard_link(&self, name: impl AsRef<OsStr>, to: &Folder, other: impl AsRef<OsStr>) -> io::Result<()> {
        let (name, other) = (one(name.as_ref())?, one(other.as_ref())?);
        // SAFETY: both folders are open and both names end in NUL.
        again(|| unsafe { libc::linkat(self.as_raw_fd(), name.as_ptr(), to.as_raw_fd(), other.as_ptr(), 0) }).map(drop)
    }

    /// Renames `from` to `to` in this folder, replacing a file or link there.
    pub fn rename(&self, from: impl AsRef<OsStr>, to: impl AsRef<OsStr>) -> io::Result<()> {
        let (from, to) = (one(from.as_ref())?, one(to.as_ref())?);
        // SAFETY: the folder is open and both names end in NUL.
        again(|| unsafe { libc::renameat(self.as_raw_fd(), from.as_ptr(), self.as_raw_fd(), to.as_ptr()) }).map(drop)
    }

    /// Removes the file or link `name`.
    pub fn remove(&self, name: impl AsRef<OsStr>) -> io::Result<()> {
        self.unlink(name.as_ref(), 0)
    }

    /// Removes the empty folder `name`.
    pub fn remove_folder(&self, name: impl AsRef<OsStr>) -> io::Result<()> {
        self.unlink(name.as_ref(), libc::AT_REMOVEDIR)
    }

    /// Removes the folder `name` and everything in it. A link in it is
    /// removed, and what it leads to stays.
    pub fn remove_tree(&self, name: impl AsRef<OsStr>) -> io::Result<()> {
        let name = name.as_ref();
        let inner = self.folder(name)?;
        for child in inner.names()?.collect::<io::Result<Vec<_>>>()? {
            let removed = match inner.stat(&child) {
                Ok(st) if st.is_dir() => inner.remove_tree(&child),
                Ok(_) => inner.remove(&child),
                Err(e) => Err(e),
            };
            match removed {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        self.remove_folder(name)
    }

    /// Sets the mode of the file or folder `name`, and of nothing a link
    /// there leads to.
    pub fn set_mode(&self, name: impl AsRef<OsStr>, mode: u32) -> io::Result<()> {
        let name = name.as_ref();
        // (Opening a FIFO would wait for a program at its other end.)
        if let Ok(fd) = self.open_in(name, libc::O_RDONLY | libc::O_NONBLOCK | FILE, 0) {
            return fs::File::from(fd).set_permissions(fs::Permissions::from_mode(mode));
        }
        // (One its owner can't read can't be opened for this. The C library
        // has its own way for it, which needs /proc or a recent kernel.)
        let name = one(name)?;
        // SAFETY: the folder is open and `name` ends in NUL.
        again(|| unsafe { libc::fchmodat(self.as_raw_fd(), name.as_ptr(), mode, libc::AT_SYMLINK_NOFOLLOW) }).map(drop)
    }

    /// Sets when `name` was last changed, a link's own time where it is one.
    pub fn set_mtime(&self, name: impl AsRef<OsStr>, mtime_ns: i64) -> io::Result<()> {
        let name = one(name.as_ref())?;
        let (secs, nanos) = (mtime_ns.div_euclid(1_000_000_000), mtime_ns.rem_euclid(1_000_000_000));
        // (When it was last read stays as it is.)
        let times = [libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT }, libc::timespec { tv_sec: secs, tv_nsec: nanos }];
        // SAFETY: the folder is open, `name` ends in NUL and `times` has the
        // two times the call reads.
        again(|| unsafe { libc::utimensat(self.as_raw_fd(), name.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW) }).map(drop)
    }

    fn unlink(&self, name: &OsStr, flags: libc::c_int) -> io::Result<()> {
        let name = one(name)?;
        // SAFETY: the folder is open and `name` ends in NUL.
        again(|| unsafe { libc::unlinkat(self.as_raw_fd(), name.as_ptr(), flags) }).map(drop)
    }

    fn open_file(&self, name: &OsStr, access: libc::c_int) -> io::Result<fs::File> {
        let file = match self.open_in(name, access | FILE, 0) {
            Ok(fd) => fs::File::from(fd),
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Err(through_link(name)),
            Err(e) => return Err(e),
        };
        if !Stat::of(&file)?.is_file() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("'{}' isn't a file", name.to_string_lossy())));
        }
        Ok(file)
    }

    fn open_in(&self, name: &OsStr, flags: libc::c_int, mode: libc::c_uint) -> io::Result<OwnedFd> {
        let name = one(name)?;
        // SAFETY: the folder is open and `name` ends in NUL.
        let fd = again(|| unsafe { libc::openat(self.as_raw_fd(), name.as_ptr(), flags, mode) })?;
        // SAFETY: this descriptor was opened above and has no other owner.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

/// Folders below one that is held open, where the last one used is kept open
/// too. Paths come in order, so most are in the same folder as the one before
/// and cost no more than their own name to look up.
pub(crate) struct Near {
    root: Folder,
    last: Option<(String, Folder)>,
}

impl Near {
    pub fn new(root: Folder) -> Near {
        Near { root, last: None }
    }

    /// Like [`Folder::parent_of`] from the root.
    pub fn parent_of<'a>(&mut self, rel: &'a str) -> io::Result<(Folder, &'a str)> {
        let Some((path, name)) = rel.rsplit_once('/') else {
            return Ok((self.root.clone(), rel));
        };
        if let Some((last, folder)) = &self.last
            && last == path
        {
            return Ok((folder.clone(), name));
        }
        let folder = self.root.below(path)?;
        self.last = Some((path.to_owned(), folder.clone()));
        Ok((folder, name))
    }
}

/// What the filesystem says of a file, folder or link.
pub(crate) struct Stat(libc::stat);

impl Stat {
    /// What an open file or folder is.
    pub fn of(open: &impl AsRawFd) -> io::Result<Stat> {
        let mut st = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `open` is open, and `st` has room for what is written.
        again(|| unsafe { libc::fstat(open.as_raw_fd(), st.as_mut_ptr()) })?;
        // SAFETY: the call above succeeded, so it filled `st` in.
        Ok(Stat(unsafe { st.assume_init() }))
    }

    pub fn is_dir(&self) -> bool {
        (self.0.st_mode & libc::S_IFMT) == libc::S_IFDIR
    }

    pub fn is_file(&self) -> bool {
        (self.0.st_mode & libc::S_IFMT) == libc::S_IFREG
    }

    pub fn is_link(&self) -> bool {
        (self.0.st_mode & libc::S_IFMT) == libc::S_IFLNK
    }

    /// The permission bits, with the kind of file above them.
    pub fn mode(&self) -> u32 {
        self.0.st_mode
    }

    pub fn size(&self) -> u64 {
        self.0.st_size as u64
    }

    pub fn mtime_ns(&self) -> i64 {
        self.0.st_mtime.saturating_mul(1_000_000_000).saturating_add(self.0.st_mtime_nsec)
    }

    pub fn ctime_ns(&self) -> i64 {
        self.0.st_ctime.saturating_mul(1_000_000_000).saturating_add(self.0.st_ctime_nsec)
    }

    pub fn ino(&self) -> u64 {
        self.0.st_ino
    }

    pub fn dev(&self) -> u64 {
        self.0.st_dev
    }

    /// Which file this is, whatever its name: the same for two hard links.
    pub fn id(&self) -> (u64, u64) {
        (self.dev(), self.ino())
    }

    /// Whether the file has another name somewhere (a hard link).
    pub fn has_twins(&self) -> bool {
        self.0.st_nlink > 1
    }

    /// Whether it was deleted while it was held open.
    pub fn is_gone(&self) -> bool {
        self.0.st_nlink == 0
    }
}

/// The names in a folder ([`Folder::names`]), without `.` and `..`. An error
/// ends the listing.
pub(crate) struct Names {
    dir: NonNull<libc::DIR>,
    ended: bool,
}

impl Iterator for Names {
    type Item = io::Result<OsString>;

    fn next(&mut self) -> Option<Self::Item> {
        while !self.ended {
            // SAFETY: `dir` is open until this is dropped, and `errno`
            // belongs to this thread. `readdir` returns null both at the end
            // and on an error, and only `errno` tells them apart.
            let entry = unsafe {
                *libc::__errno_location() = 0;
                libc::readdir(self.dir.as_ptr())
            };
            if entry.is_null() {
                self.ended = true;
                let e = io::Error::last_os_error();
                return (e.raw_os_error() != Some(0)).then_some(Err(e));
            }
            // SAFETY: the entry stands until the next `readdir`, and the name
            // in it ends in NUL.
            let name = unsafe { CStr::from_ptr((&raw const (*entry).d_name).cast()) }.to_bytes();
            if name != b"." && name != b".." {
                return Some(Ok(OsString::from_vec(name.to_vec())));
            }
        }
        None
    }
}

impl Drop for Names {
    fn drop(&mut self) {
        // SAFETY: `dir` was opened by `Folder::names` and is closed only here.
        unsafe { libc::closedir(self.dir.as_ptr()) };
    }
}

/// Makes a system call again for as long as a signal interrupts it.
fn again(mut call: impl FnMut() -> libc::c_int) -> io::Result<libc::c_int> {
    loop {
        let got = call();
        if got != -1 {
            return Ok(got);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// `name` as the kernel takes it, if it is one name and no more. `..` would
/// lead out of the folder, and a name with a `/` in it would be looked up
/// through any link before the `/`.
fn one(name: &OsStr) -> io::Result<CString> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes == b"." || bytes == b".." || bytes.contains(&b'/') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("'{}' isn't one name", name.to_string_lossy())));
    }
    Ok(CString::new(bytes)?)
}

/// Whether what was to be opened as a folder isn't one. (Kernels differ in
/// what they say of a link.)
fn is_no_folder(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ENOTDIR | libc::ELOOP))
}

fn through_link(name: &OsStr) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, format!("traverses symlink at '{}'", name.to_string_lossy()))
}
