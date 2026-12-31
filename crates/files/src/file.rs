//! Bounded regular-file reads, renames that leave existing entries in place,
//! and access to folders their owner's permissions would otherwise keep closed.

use std::{
    cell::Cell,
    fs::{self, File},
    io::{self, Read, Seek},
    os::{
        fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd},
        unix::{ffi::OsStrExt as _, fs::OpenOptionsExt as _},
    },
    path::Path,
};

/// Open a regular file for reading, following symlinks. Pin its inode with
/// `O_PATH` so checking its type cannot open a device or wait for a FIFO.
pub fn open_regular(path: &Path) -> io::Result<File> {
    let pinned = File::options().read(true).custom_flags(libc::O_PATH).open(path)?;
    if !pinned.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected a regular file"));
    }
    File::options().read(true).custom_flags(libc::O_NONBLOCK).open(format!("/proc/self/fd/{}", pinned.as_raw_fd()))
}

/// Read a regular file from its start, refusing it if it exceeds `limit`
/// bytes, including if the file grows while being read.
pub fn read_bounded(mut file: File, limit: u64) -> io::Result<Vec<u8>> {
    if file.metadata()?.len() > limit {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    file.rewind()?;
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    Ok(bytes)
}

/// Withdraw a generated file that still carries its ownership marker.
/// Copies identical to the bundle can be reinstalled. Keep any other
/// marked version beside the original, under an unused hidden name.
pub fn withdraw_marked(path: &Path, marker: &str, bundled: &str) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt as _;

    const MAX: u64 = 1 << 20;
    let before = match path.symlink_metadata() {
        Ok(meta) if meta.is_file() && meta.len() <= MAX && meta.nlink() == 1 => meta,
        Ok(_) => return Ok(false),
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => return Ok(false),
        Err(e) => return Err(e),
    };
    let file = File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
    let same =
        |m: &fs::Metadata| m.dev() == before.dev() && m.ino() == before.ino() && m.nlink() == 1 && m.len() == before.len() && m.mtime() == before.mtime() && m.mtime_nsec() == before.mtime_nsec();
    if !same(&file.metadata()?) {
        return Ok(false);
    }
    let bytes = read_bounded(file.try_clone()?, MAX)?;
    let Ok(text) = std::str::from_utf8(&bytes) else { return Ok(false) };
    if marker.is_empty() || !text.lines().any(|line| line.starts_with(marker)) {
        return Ok(false);
    }
    let mut name = std::ffi::OsString::from(".");
    name.push(path.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    name.push(".olo-disabled");
    let first = path.with_file_name(name);
    for aside in std::iter::once(first.clone()).chain(numbered(&first)).take(16) {
        match rename_new(path, &aside) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
            Ok(()) => {}
        }
        // A writer may have replaced the file since we checked the marker.
        if !same(&aside.symlink_metadata()?) {
            rename_new(&aside, path)?;
            return Ok(false);
        }
        if text == bundled {
            fs::remove_file(&aside)?;
        }
        return Ok(true);
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

/// A folder of the person's own, held by a descriptor that needs no
/// permission on it: what removes, empties or moves a folder whose mode
/// keeps even its owner out (`0555`: nothing in it can be removed, and it
/// can't go to another parent; `0000`: it can't be listed either).
///
/// It is opened `O_PATH | O_NOFOLLOW | O_DIRECTORY`, so never through a
/// link and never anything but a folder, and only where it is the
/// person's (`st_uid`, checked on the descriptor: another user's is
/// refused with [`NotYours`]). The owner's bits it needs are added on that
/// inode ([`OwnFolder::allow`]), wherever its name goes meanwhile, and its
/// own mode is put back by [`OwnFolder::shut`] where it survives, unless
/// somebody has given it another by then.
#[derive(Debug)]
pub struct OwnFolder {
    fd: OwnedFd,
    mode: u32,
    /// The mode it had once bits were added here: none where none were.
    opened: Cell<Option<u32>>,
}

/// Why [`OwnFolder`] refuses a folder: it is another user's.
#[derive(Debug)]
pub struct NotYours;

impl std::fmt::Display for NotYours {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("not yours")
    }
}

impl std::error::Error for NotYours {}

impl OwnFolder {
    /// The folder at `path`.
    pub fn open(path: &Path) -> io::Result<OwnFolder> {
        OwnFolder::open_at(libc::AT_FDCWD, &cstr(path.as_os_str())?)
    }

    /// The folder `name` in `dir` (a directory's descriptor): `ENOTDIR`
    /// where it is anything else (a link too), [`NotYours`] where it is
    /// another user's.
    pub fn open_at(dir: RawFd, name: &std::ffi::CStr) -> io::Result<OwnFolder> {
        // SAFETY: `name` is NUL-terminated and outlives the call.
        let raw = unsafe { libc::openat(dir, name.as_ptr(), libc::O_PATH | libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: just opened, and owned here.
        let mut own = OwnFolder { fd: unsafe { OwnedFd::from_raw_fd(raw) }, mode: 0, opened: Cell::new(None) };
        let st = own.stat()?;
        // SAFETY: no arguments, no failure.
        if st.st_uid != unsafe { libc::geteuid() } {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, NotYours));
        }
        own.mode = st.st_mode & 0o7777;
        Ok(own)
    }

    /// The folder held as it is now, whatever has its name by then: which
    /// one it is, and its mode.
    pub fn stat(&self) -> io::Result<libc::stat> {
        #[cfg(test)]
        tests::before(tests::Call::Stat)?;
        // SAFETY: a plain old type, written by the call.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `fd` is open; `st` is ours.
        if unsafe { libc::fstat(self.fd.as_raw_fd(), &mut st) } == 0 { Ok(st) } else { Err(io::Error::last_os_error()) }
    }

    /// Whether another volume is mounted on it (the root of a mount: a
    /// stick, a share, a bind mount). What is under it is that volume's,
    /// and is never removed by walking into it from here: a folder in the
    /// Trash with a volume mounted inside it was emptied through the mount.
    /// (A btrfs subvolume's root is no mount, and reads as none.)
    pub fn is_mount_root(&self) -> bool {
        const MOUNT_ROOT: u64 = 0x2000; // STATX_ATTR_MOUNT_ROOT
        // SAFETY: a plain old type, written by the call.
        let mut stx: libc::statx = unsafe { std::mem::zeroed() };
        // SAFETY: `fd` is open, the path empty and NUL-terminated, `stx` ours.
        let r = unsafe { libc::statx(self.fd.as_raw_fd(), c"".as_ptr(), libc::AT_EMPTY_PATH, 0, &mut stx) };
        r == 0 && stx.stx_attributes_mask & MOUNT_ROOT != 0 && stx.stx_attributes & MOUNT_ROOT != 0
    }

    /// Its own mode, as it was when opened.
    pub fn mode(&self) -> u32 {
        self.mode
    }

    /// The owner's `bits` (of `0o700`) added where its mode lacks them.
    pub fn allow(&self, bits: u32) -> io::Result<()> {
        let asked = self.mode | bits & 0o700;
        if asked == self.mode {
            return Ok(());
        }
        // (Known before that is done. What it has once it is can be somebody's,
        // given to it just then.)
        let opened = self.given(asked)?;
        chmod(self.fd.as_raw_fd(), asked)?;
        #[cfg(test)]
        tests::given_another();
        self.opened.set(Some(opened));
        Ok(())
    }

    /// `bits` added ([`OwnFolder::allow`]) while its mode is still the one it
    /// had when opened: whether it was. One that somebody has given another
    /// mode since keeps that.
    pub fn widen(&self, bits: u32) -> io::Result<bool> {
        if self.stat()?.st_mode & 0o7777 != self.mode { Ok(false) } else { self.allow(bits).map(|()| true) }
    }

    /// The mode [`OwnFolder::widen`] by `bits` is to leave it with, for whoever
    /// writes that down before, or the one it was left with already.
    pub fn opens_to(&self, bits: u32) -> io::Result<u32> {
        self.opened.get().map_or_else(|| self.given(self.mode | bits & 0o700), Ok)
    }

    /// The mode opening it up leaves it with where its own is `mode`.
    pub(crate) fn opened_from(&self, mode: u32) -> io::Result<u32> {
        self.given(mode & 0o7777 | 0o700)
    }

    /// The mode it has once this account has given it `mode`: the kernel
    /// clears the set-group-ID bit of a folder whose group the account isn't
    /// in.
    fn given(&self, mode: u32) -> io::Result<u32> {
        Ok(if mode & 0o2000 == 0 || in_group(self.stat()?.st_gid) { mode } else { mode & !0o2000 })
    }

    /// Whether bits were added here, which [`OwnFolder::shut`] takes back.
    pub fn is_opened(&self) -> bool {
        self.opened.get().is_some()
    }

    /// Its own mode again where bits were added to it here, or why it
    /// couldn't have it. One that somebody has given another mode since
    /// keeps that.
    pub fn shut(&self) -> io::Result<()> {
        self.opened.get().map_or(Ok(()), |opened| self.shut_from(opened, self.mode))
    }

    /// Its own `mode` again after a walk that never finished left it with
    /// `opened` ([`OwnFolder::opens_to`]), as [`OwnFolder::shut`] gives it.
    pub fn shut_from(&self, opened: u32, mode: u32) -> io::Result<()> {
        if self.stat()?.st_mode & 0o7777 == opened { chmod(self.fd.as_raw_fd(), mode & 0o7777) } else { Ok(()) }
    }

    /// [`OwnFolder::shut`], best effort: one already removed has nothing to
    /// put back.
    pub fn restore(&self) {
        let _ = self.shut();
    }

    /// Whether it is what has the name `name` in folder `dir` (a descriptor).
    /// A name alone says nothing of that: any program can have put another
    /// there since the folder was found by it, or moved to it.
    pub fn is_at(&self, dir: RawFd, name: &std::ffi::CStr) -> io::Result<bool> {
        let own = self.stat()?;
        Ok(there(dir, name)?.is_some_and(|there| (own.st_dev, own.st_ino) == (there.st_dev, there.st_ino)))
    }

    /// A descriptor to list it by (it needs the owner's read and search
    /// bits: [`OwnFolder::allow`] first).
    pub fn list(&self) -> io::Result<OwnedFd> {
        // SAFETY: "." is NUL-terminated; the descriptor is open.
        let raw = unsafe { libc::openat(self.fd.as_raw_fd(), c".".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
        // SAFETY: just opened, and owned here.
        if raw < 0 { Err(io::Error::last_os_error()) } else { Ok(unsafe { OwnedFd::from_raw_fd(raw) }) }
    }
}

/// Whether this account is in group `gid`, or root, for which that is as
/// good: what keeps a folder's set-group-ID bit as its mode changes.
fn in_group(gid: libc::gid_t) -> bool {
    // SAFETY: no arguments, no failure.
    if unsafe { libc::geteuid() == 0 || libc::getegid() == gid } {
        return true;
    }
    // SAFETY: room for none asks only how many there are.
    let mut groups = vec![0; usize::try_from(unsafe { libc::getgroups(0, std::ptr::null_mut()) }).unwrap_or(0)];
    // SAFETY: room for as many as are said to be there.
    let n = unsafe { libc::getgroups(groups.len() as libc::c_int, groups.as_mut_ptr()) };
    groups[..usize::try_from(n).unwrap_or(0)].contains(&gid)
}

/// The mode of what `fd` (an `O_PATH` descriptor, which `fchmod` refuses)
/// holds: `fchmodat2` with `AT_EMPTY_PATH` (Linux 6.6), else through the
/// descriptor's name in `/proc`, which names the same inode.
fn chmod(fd: RawFd, mode: u32) -> io::Result<()> {
    // (Its number is one on every machine Linux runs on: it came after
    // their tables were made the same. Named here because `libc` has no
    // name for it under musl on aarch64, which is what Olo's programs for
    // Rex hosts are built for: Token Manager's for those hosts failed to
    // build, and the app was made without it; found 2026-12-01.)
    const SYS_FCHMODAT2: libc::c_long = 452;
    // SAFETY: an empty NUL-terminated path with `AT_EMPTY_PATH`: `fd` itself.
    if unsafe { libc::syscall(SYS_FCHMODAT2, fd, c"".as_ptr(), mode as libc::c_uint, libc::AT_EMPTY_PATH) } == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    if !matches!(e.raw_os_error(), Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP)) {
        return Err(e);
    }
    let through = std::ffi::CString::new(format!("/proc/self/fd/{fd}")).map_err(|_| e)?;
    // SAFETY: NUL-terminated, and it outlives the call.
    if unsafe { libc::chmod(through.as_ptr(), mode as libc::mode_t) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// `rename`, and where the kernel refuses it because what is moved is a
/// folder of the person's own that isn't writable (to go to another parent
/// its `..` changes, which needs write permission on it: rename(2),
/// `EACCES`), once more with the owner's write bit added for the rename
/// alone (`widen`: [`OwnFolder::widen`] by [`TO_MOVE`], told before anything is
/// changed so that it can write down the folder's own mode first; it isn't
/// moved where that says no), its own mode put back after (`shut`:
/// [`OwnFolder::shut`]), moved or not, unless somebody has given it another
/// meanwhile. Writing its mode down can take a while: what has its name after
/// that is moved only where it is still the folder (`NotFound`). Any other
/// refusal (a parent that isn't writable, another
/// user's folder) is returned as it came. A mode that couldn't be put back is
/// no refusal of the rename: it is said apart from that ([`NotShut`]).
pub fn moving_own_folder(
    dir: RawFd,
    name: &std::ffi::CStr,
    widen: impl FnOnce(&OwnFolder) -> io::Result<bool>,
    rename: impl Fn() -> io::Result<()>,
    shut: impl FnOnce(&OwnFolder) -> io::Result<()>,
) -> Result<io::Result<()>, NotShut> {
    let refused = match rename() {
        Err(e) if e.raw_os_error() == Some(libc::EACCES) => e,
        other => return Ok(other),
    };
    let Ok(own) = OwnFolder::open_at(dir, name) else { return Ok(Err(refused)) };
    if own.mode() & TO_MOVE != 0 {
        return Ok(Err(refused));
    }
    match widen(&own) {
        Ok(true) => {}
        Ok(false) => return Ok(Err(refused)),
        Err(unwidened) => return Ok(Err(unwidened)),
    }
    // (Said as the kernel says it of a name that nothing has.)
    let moved = own.is_at(dir, name).and_then(|is_it| if is_it { rename() } else { Err(io::Error::from_raw_os_error(libc::ENOENT)) });
    match shut(&own) {
        Ok(()) => Ok(moved),
        Err(error) => Err(NotShut { own, moved, error }),
    }
}

/// What the owner of a folder has to be let do to it for it to go to another
/// parent.
pub const TO_MOVE: u32 = 0o200;

/// A folder [`moving_own_folder`] opened up, which couldn't have its own mode
/// again after.
#[derive(Debug)]
pub struct NotShut {
    pub own: OwnFolder,
    /// Whether it was moved, or why not.
    pub moved: io::Result<()>,
    /// Why it couldn't have its own mode.
    pub error: io::Error,
}

/// Why a folder that was moved isn't as it was: it couldn't have its own mode
/// again, and couldn't go back where it was ([`NotShut::undone`]).
#[derive(Debug)]
pub struct StillMoved(io::Error);

impl std::fmt::Display for StillMoved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for StillMoved {}

impl StillMoved {
    /// Whether that is what `error` says: any other says that nothing moved.
    pub fn says(error: &io::Error) -> bool {
        error.get_ref().is_some_and(|why| why.is::<StillMoved>())
    }
}

impl NotShut {
    /// The folder where it was, by `back` where it moved and is still what
    /// has the name it was moved to (`to`, in a folder's descriptor), and shut
    /// (`shut`, as [`moving_own_folder`] was given it)
    /// there if it can be by now: an error says why it hasn't moved, its mode
    /// the reason where that is still not its own. One that can't go back has
    /// moved ([`StillMoved`]), as has one that isn't there any more: what has
    /// its name by then is somebody else's, and stays.
    pub fn undone(self, (dir, to): (RawFd, &std::ffi::CStr), back: impl FnOnce() -> io::Result<()>, shut: impl FnOnce(&OwnFolder) -> io::Result<()>) -> io::Result<()> {
        let is_back = self.moved.is_ok().then(|| matches!(self.own.is_at(dir, to), Ok(true)) && back().is_ok());
        let NotShut { own, moved, error } = self;
        match (moved, is_back, shut(&own)) {
            (Err(refused), _, Ok(())) => Err(refused),
            (_, Some(false), Ok(())) => Ok(()),
            (_, Some(false), Err(_)) => Err(io::Error::other(StillMoved(error))),
            _ => Err(error),
        }
    }

    /// [`NotShut::undone`] for whoever asks no more than where the folder is.
    fn undone_or_moved(self, to: &std::ffi::CStr, back: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        self.undone((libc::AT_FDCWD, to), back, OwnFolder::shut).or_else(|e| if StillMoved::says(&e) { Ok(()) } else { Err(e) })
    }
}

/// `from` renamed `to`, never over anything there: `renameat2`'s
/// `RENAME_NOREPLACE`, so a name taken is `EEXIST` and both are as they were.
///
/// If the file system or kernel cannot perform a no-replace rename, return
/// its error without attempting another move.
///
/// A folder of the person's own that isn't writable is moved all the same
/// ([`moving_own_folder`]): its mode is no reason it can't be put in the
/// Trash, restored or moved into a folder beside it. Where it can't have that
/// again after, it goes back where it was, and that is the error; it stays
/// where another has the name it was given by then.
pub fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    rename_path(from, to, std::convert::identity)
}

/// Edit Name changes one entry in its own folder. Only explain a
/// refusal of the rename itself. Permission and recovery errors have
/// their own reasons, and callers moving files need the original errno.
pub fn rename_item(from: &Path, to: &Path) -> io::Result<()> {
    rename_path(from, to, |e| rename_error(from, to, e))
}

fn rename_path(from: &Path, to: &Path, explain: impl Fn(io::Error) -> io::Error) -> io::Result<()> {
    let (from_c, to_c) = (cstr(from.as_os_str())?, cstr(to.as_os_str())?);
    let give = |from_c: &std::ffi::CStr, to_c: &std::ffi::CStr| renamed(libc::AT_FDCWD, from_c, libc::AT_FDCWD, to_c);
    moving_own_folder(libc::AT_FDCWD, &from_c, |own| own.widen(TO_MOVE), || give(&from_c, &to_c).map_err(&explain), OwnFolder::shut)
        .unwrap_or_else(|unshut| unshut.undone_or_moved(&to_c, || give(&to_c, &from_c)))
}

/// How a file has the name [`publish_new`] gave it.
#[derive(Debug)]
#[must_use]
pub enum Published {
    /// That is its one name.
    Alone,
    /// It has the name it had before too, which couldn't be removed, and why.
    Twice(io::Error),
}

/// `from`, a file, given the name `to`, never over anything there: [`rename_new`], and where
/// the file system can't rename without replacing, a link under the new name (which such a
/// file system refuses where the name is taken) before the old one goes. Where it can't do
/// that either, its error, with `to` as it was: for a file that must never replace another,
/// not even one made in the moment between a look and a rename. An error says `to` isn't
/// this file: where only the old name couldn't be removed, that is [`Published::Twice`].
pub fn publish_new(from: &Path, to: &Path) -> io::Result<Published> {
    let (from_c, to_c) = (cstr(from.as_os_str())?, cstr(to.as_os_str())?);
    match renamed(libc::AT_FDCWD, &from_c, libc::AT_FDCWD, &to_c) {
        Err(e) if cannot_leave_alone(&e) => linked_new(from, to),
        other => other.map(|()| Published::Alone),
    }
}

/// [`publish_new`] by a link: `to` made a second name of `from`'s file, then `from` removed.
fn linked_new(from: &Path, to: &Path) -> io::Result<Published> {
    fs::hard_link(from, to)?;
    match fs::remove_file(from) {
        Err(why) if why.kind() != io::ErrorKind::NotFound => Ok(Published::Twice(why)),
        _ => Ok(Published::Alone),
    }
}

/// The names after `path` by Tracker's rule ([`crate::trash::unique`]):
/// “NAME 2.png”, “NAME 3.png” and on, its ending kept, by the name's
/// bytes. Looks at nothing: what makes a file under one must refuse it
/// taken and try the next.
pub fn numbered(path: &Path) -> impl Iterator<Item = std::path::PathBuf> + '_ {
    use std::os::unix::ffi::OsStringExt as _;
    let name = path.file_name().map(|n| n.as_bytes()).unwrap_or_default();
    let (stem, ending) = match name.iter().rposition(|&b| b == b'.') {
        Some(dot) if dot > 0 => name.split_at(dot),
        _ => (name, &[][..]),
    };
    (2u64..).map(move |n| path.with_file_name(std::ffi::OsString::from_vec([stem, format!(" {n}").as_bytes(), ending].concat())))
}

/// [`rename_new`] from `name` in `dir` (a directory's descriptor) to `to`: what a
/// staged copy is published by, so a rename of the directory's own name can't
/// redirect it. The same refusal applies when a no-replace rename is unavailable.
pub fn rename_new_from(dir: &File, name: &std::ffi::OsStr, to: &Path) -> io::Result<()> {
    let (name_c, to_c) = (cstr(name)?, cstr(to.as_os_str())?);
    moving_own_folder(dir.as_raw_fd(), &name_c, |own| own.widen(TO_MOVE), || renamed(dir.as_raw_fd(), &name_c, libc::AT_FDCWD, &to_c), OwnFolder::shut)
        .unwrap_or_else(|unshut| unshut.undone_or_moved(&to_c, || renamed(libc::AT_FDCWD, &to_c, dir.as_raw_fd(), &name_c)))
}

/// A path or a name the kernel can be given.
fn cstr(p: &std::ffi::OsStr) -> io::Result<std::ffi::CString> {
    std::ffi::CString::new(p.as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a name that can’t be given to the kernel"))
}

/// `name` in `dir` renamed `to` in `to_dir`, never over a name taken.
fn renamed(dir: libc::c_int, name: &std::ffi::CStr, to_dir: libc::c_int, to: &std::ffi::CStr) -> io::Result<()> {
    #[cfg(test)]
    if let Some(error) = tests::RENAME_ERROR.get() {
        return Err(io::Error::from_raw_os_error(error));
    }
    // SAFETY: both names are NUL-terminated and outlive the call; the descriptors are the caller's.
    if unsafe { libc::renameat2(dir, name.as_ptr(), to_dir, to.as_ptr(), libc::RENAME_NOREPLACE) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// What is at `name` in `dir`: none where nothing is.
fn there(dir: libc::c_int, name: &std::ffi::CStr) -> io::Result<Option<libc::stat>> {
    // SAFETY: `name` is NUL-terminated; `st` is a plain old type, written by the call.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatat(dir, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } == 0 {
        return Ok(Some(st));
    }
    let e = io::Error::last_os_error();
    if e.kind() == io::ErrorKind::NotFound { Ok(None) } else { Err(e) }
}

/// Report the refused protection only for ordinary sibling names. A
/// move inside the source directory can return EINVAL for another reason.
pub fn rename_error(from: &Path, to: &Path, error: io::Error) -> io::Error {
    let ordinary = |path: &Path| path.file_name().is_some_and(|name| path.as_os_str().as_bytes().ends_with(name.as_bytes()));
    if from != to && from.parent() == to.parent() && ordinary(from) && ordinary(to) && cannot_leave_alone(&error) {
        io::Error::new(io::ErrorKind::Unsupported, "Renaming on this drive could replace another file.")
    } else {
        error
    }
}

/// Whether the file system says it can't rename without replacing.
fn cannot_leave_alone(e: &io::Error) -> bool {
    // (`EINVAL`: the flag isn't supported; `ENOSYS`: no `renameat2` at all;
    // `EOPNOTSUPP`: likewise. A name taken is `EEXIST`, which is the caller's
    // own to answer. vfat answers neither: it renames without replacing.)
    matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A call to the disk that a test counts, or has fail.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Call {
        /// A folder looked at.
        Stat,
        /// All that is on a disk written through.
        Sync,
        /// A mode in what says them crossed out.
        Cross,
        /// A file locked.
        Lock,
    }

    thread_local! {
        pub(super) static RENAME_ERROR: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
        /// Which call fails, how many of its kind from now, and how.
        static FAILS: Cell<Option<(Call, usize, i32)>> = const { Cell::new(None) };
        /// How many folders were looked at.
        static LOOKED: Cell<usize> = const { Cell::new(0) };
    }

    pub(crate) fn before(call: Call) -> io::Result<()> {
        LOOKED.set(LOOKED.get() + usize::from(call == Call::Stat));
        match FAILS.get() {
            Some((fails, 0, how)) if fails == call => {
                FAILS.set(None);
                Err(io::Error::from_raw_os_error(how))
            }
            Some((fails, after, how)) if fails == call => {
                FAILS.set(Some((fails, after - 1, how)));
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// `act` done with one `call` failing, after `after` others: what it says, and whether one did.
    pub(crate) fn failing<T>(call: Call, after: usize, act: impl FnOnce() -> T) -> (T, bool) {
        failing_as(call, after, libc::EIO, act)
    }

    /// [`failing`], with the error `how`.
    pub(crate) fn failing_as<T>(call: Call, after: usize, how: i32, act: impl FnOnce() -> T) -> (T, bool) {
        FAILS.set(Some((call, after, how)));
        let said = act();
        (said, FAILS.take().is_none())
    }

    /// How many folders `act` looks at.
    pub(crate) fn looks(act: impl FnOnce()) -> usize {
        LOOKED.set(0);
        act();
        LOOKED.get()
    }

    #[test]
    fn unsupported_no_replace_rename_leaves_both_names_alone() {
        use std::os::unix::fs::MetadataExt as _;
        let scratch = crate::test_dir::new("file-no-replace-");
        let mut failures = Vec::new();
        for errno in [libc::EINVAL, libc::ENOSYS, libc::EOPNOTSUPP] {
            for kind in ["file", "symlink", "directory"] {
                for pinned in [false, true] {
                    for occupied in [false, true] {
                        let case = scratch.path().join(format!("{errno}-{kind}-{pinned}-{occupied}"));
                        let stage = case.join("stage");
                        fs::create_dir_all(&stage).unwrap();
                        let source = stage.join("entry");
                        let target = case.join("target");
                        let make = |path: &Path, content: &str| match kind {
                            "file" => fs::write(path, content).unwrap(),
                            "symlink" => std::os::unix::fs::symlink(content, path).unwrap(),
                            "directory" => {
                                fs::create_dir(path).unwrap();
                                fs::write(path.join("payload"), content).unwrap();
                            }
                            _ => unreachable!(),
                        };
                        let snapshot = |path: &Path| {
                            let meta = fs::symlink_metadata(path).ok()?;
                            let contents = match kind {
                                "file" => fs::read(path).unwrap(),
                                "symlink" => fs::read_link(path).unwrap().as_os_str().as_bytes().to_vec(),
                                "directory" => fs::read(path.join("payload")).unwrap(),
                                _ => unreachable!(),
                            };
                            Some((meta.dev(), meta.ino(), meta.mode(), contents))
                        };
                        make(&source, "ours");
                        if occupied {
                            make(&target, "theirs");
                        }
                        let before = (snapshot(&source), snapshot(&target));
                        let fd = open_dir(&stage);
                        RENAME_ERROR.set(Some(errno));
                        let result = if pinned { rename_new_from(&fd, std::ffi::OsStr::new("entry"), &target) } else { rename_new(&source, &target) };
                        RENAME_ERROR.set(None);
                        let after = (snapshot(&source), snapshot(&target));
                        if result.as_ref().err().and_then(io::Error::raw_os_error) != Some(errno) || before != after {
                            failures.push(format!("{case:?}: {result:?}; before {before:?}, after {after:?}"));
                        }
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn a_refused_rename_explains_why_the_original_name_stays() {
        let scratch = crate::test_dir::new("rename-item-");
        let source = scratch.path().join("old");
        let target = scratch.path().join("new");
        fs::write(&source, "mine").unwrap();
        let refusal = |to: &Path, errno| {
            RENAME_ERROR.set(Some(errno));
            let error = rename_item(&source, to).unwrap_err();
            RENAME_ERROR.set(None);
            error
        };
        for how in [libc::EINVAL, libc::ENOSYS, libc::EOPNOTSUPP] {
            let error = refusal(&target, how);
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
            assert_eq!(error.to_string(), "Renaming on this drive could replace another file.");
        }
        assert!(!target.exists());
        for how in [libc::EXDEV, libc::EIO, libc::EACCES, libc::EEXIST, libc::ENAMETOOLONG] {
            assert_eq!(refusal(&target, how).raw_os_error(), Some(how));
        }
        for other in [source.join("inside"), scratch.path().join("."), scratch.path().join("..")] {
            assert_eq!(refusal(&other, libc::EINVAL).raw_os_error(), Some(libc::EINVAL));
        }
        fs::write(&target, "theirs").unwrap();
        assert_eq!(refusal(&target, libc::EINVAL).kind(), io::ErrorKind::Unsupported);
        assert_eq!(fs::read(&source).unwrap(), b"mine");
        assert_eq!(fs::read(&target).unwrap(), b"theirs");
    }

    #[test]
    fn a_bounded_read_includes_the_bytes_already_probed() {
        let scratch = crate::test_dir::new("file-bounded-");
        let path = scratch.path().join("data");
        fs::write(&path, b"abcdef").unwrap();
        let mut file = open_regular(&path).unwrap();
        let mut prefix = [0; 3];
        file.read_exact(&mut prefix).unwrap();
        assert_eq!(&prefix, b"abc");
        assert_eq!(read_bounded(file, 6).unwrap(), b"abcdef");
    }

    /// A folder another volume is mounted on is told from one that is only
    /// a folder (what is under a mount is never removed by walking into it:
    /// Tracker's removal asks this of each folder it enters). The person's
    /// runtime folder is a volume of its own wherever there is one.
    #[test]
    fn a_mounted_volumes_root_is_told_from_a_folder() {
        let scratch = crate::test_dir::new("mount-");
        let plain = scratch.path();
        assert!(!OwnFolder::open(plain).unwrap().is_mount_root());
        // SAFETY: no arguments, no failure.
        let runtime = PathBuf::from(format!("/run/user/{}", unsafe { libc::geteuid() }));
        if let Ok(own) = OwnFolder::open(&runtime) {
            assert!(own.is_mount_root(), "{} is a mount of its own", runtime.display());
        }
    }

    /// A folder opened up for a moment has its own mode again, all of it, but not once somebody
    /// has given it another, also one that differs in nothing but who may remove what is in it,
    /// or whose group what is made in it has. (Faults: the sticky bit was taken from it again;
    /// and a set-group-ID bit its owner had cleared was given back, also where they did that as it
    /// was opened up.)
    #[test]
    fn a_folder_opened_up_keeps_the_mode_somebody_gives_it() {
        let scratch = crate::test_dir::new("opened-");
        let mode = || std::os::unix::fs::MetadataExt::mode(&fs::metadata(scratch.path()).unwrap()) & 0o7777;
        let set = |mode| fs::set_permissions(scratch.path(), std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
        let mut after = Vec::new();
        for (own, given) in [(0o500, None), (0o2500, None), (0o1500, None), (0o500, Some(0o755)), (0o500, Some(0o1700)), (0o1500, Some(0o700)), (0o2500, Some(0o700))] {
            set(own);
            let folder = OwnFolder::open(scratch.path()).unwrap();
            folder.allow(0o700).unwrap();
            assert_eq!(mode(), own | 0o700);
            given.into_iter().for_each(set);
            folder.shut().unwrap();
            after.push(mode());
        }
        // (Given to it before the call that opened it up has come back.)
        set(0o2500);
        let folder = OwnFolder::open(scratch.path()).unwrap();
        let path = scratch.path().to_owned();
        GIVEN.set(Some(Box::new(move || fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap())));
        folder.allow(0o700).unwrap();
        folder.shut().unwrap();
        after.push(mode());
        set(0o700);
        assert_eq!(after, [0o500, 0o2500, 0o1500, 0o755, 0o1700, 0o700, 0o700, 0o700]);
    }

    thread_local! {
        /// What somebody does to a folder just as it has been opened up, once.
        static GIVEN: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
    }

    pub(super) fn given_another() {
        if let Some(act) = GIVEN.take() {
            act();
        }
    }

    /// So does a folder opened up to go to another parent: a mode its owner gives it as it is
    /// moved stays. (Fault: it had the one it was opened with again.)
    #[test]
    fn a_folder_being_moved_keeps_the_mode_somebody_gives_it() {
        use std::os::unix::fs::PermissionsExt as _;
        let scratch = crate::test_dir::new("moving-");
        let (from, to) = (scratch.path().join("from"), scratch.path().join("into/to"));
        fs::create_dir(scratch.path().join("into")).unwrap();
        fs::create_dir(&from).unwrap();
        let set = |mode| fs::set_permissions(&from, fs::Permissions::from_mode(mode)).unwrap();
        set(0o500);
        let tries = Cell::new(0);
        let rename = || {
            tries.set(tries.get() + 1);
            if tries.get() == 1 {
                return Err(io::Error::from_raw_os_error(libc::EACCES));
            }
            set(0o755);
            fs::rename(&from, &to)
        };
        moving_own_folder(libc::AT_FDCWD, &cstr(from.as_os_str()).unwrap(), |own| own.widen(TO_MOVE), rename, OwnFolder::shut).unwrap().unwrap();
        assert_eq!((tries.get(), fs::metadata(&to).unwrap().permissions().mode() & 0o7777), (2, 0o755));
    }

    /// What has the name of a folder by the time its mode is written down to move it stays where it
    /// is, and the folder has its own mode where it went. (Fault: whatever had the name was moved in
    /// the folder's stead.)
    #[test]
    fn what_takes_the_name_of_a_folder_about_to_be_moved_stays() {
        use std::os::unix::fs::PermissionsExt as _;
        let scratch = crate::test_dir::new("swapped-");
        let [from, aside, into] = ["from", "aside", "into"].map(|name| scratch.path().join(name));
        for dir in [&from, &into] {
            fs::create_dir(dir).unwrap();
        }
        fs::set_permissions(&from, fs::Permissions::from_mode(0o500)).unwrap();
        let widen = |own: &OwnFolder| {
            fs::rename(&from, &aside).unwrap();
            fs::write(&from, "another").unwrap();
            own.widen(TO_MOVE)
        };
        let said = moving_own_folder(libc::AT_FDCWD, &cstr(from.as_os_str()).unwrap(), widen, || fs::rename(&from, into.join("to")), OwnFolder::shut).unwrap();
        assert_eq!((fs::read_to_string(&from).ok().as_deref(), into.join("to").exists()), (Some("another"), false), "{said:?}");
        assert_eq!((said.map_err(|e| e.kind()), fs::metadata(&aside).unwrap().permissions().mode() & 0o7777), (Err(io::ErrorKind::NotFound), 0o500));
    }

    /// A directory's descriptor, as the Trash's and Tracker's stages open one.
    fn open_dir(p: &Path) -> File {
        fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC).open(p).unwrap()
    }

    /// Where the file system can't rename without replacing, a file gets its name by a link
    /// (called directly: this one's takes the flag): a name taken in the moment between is
    /// refused, both files as they were, and a free one has the file alone, its mode kept.
    /// Where the file's first name can't be removed after, it has the new one all the same.
    /// (Fault: that was an error as a taken name is, so the file was said not to be saved,
    /// and saved again under the next name.)
    #[test]
    fn a_file_given_its_name_by_a_link_never_replaces_one() {
        use std::os::unix::fs::PermissionsExt as _;
        let scratch = crate::test_dir::new("file-link-");
        let dir = scratch.path();
        let (part, name) = (dir.join("part"), dir.join("key.pem"));
        fs::write(&part, b"ours").unwrap();
        fs::set_permissions(&part, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&name, b"theirs").unwrap();
        for publish in [linked_new, publish_new] {
            assert_eq!(publish(&part, &name).unwrap_err().raw_os_error(), Some(libc::EEXIST));
            assert_eq!((fs::read(&name).unwrap(), fs::read(&part).unwrap()), (b"theirs".to_vec(), b"ours".to_vec()));
        }
        fs::remove_file(&name).unwrap();
        assert!(matches!(linked_new(&part, &name), Ok(Published::Alone)));
        assert_eq!((fs::read(&name).unwrap(), fs::metadata(&name).unwrap().permissions().mode() & 0o777), (b"ours".to_vec(), 0o600));
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1, "the file has a second name left");
        // (Several at once for one free name: one gets it, and the others keep their files. In
        // the second half, but for root, the files are in a folder nothing can be removed from.)
        let kept = dir.join("kept");
        fs::create_dir(&kept).unwrap();
        for n in 0..4 {
            fs::write(kept.join(format!("part-{n}")), [n]).unwrap();
        }
        fs::set_permissions(&kept, fs::Permissions::from_mode(0o555)).unwrap();
        // SAFETY: geteuid has no preconditions.
        let rounds = if unsafe { libc::geteuid() } == 0 { 100 } else { 200 };
        for round in 0..rounds {
            let (name, ready) = (dir.join(format!("round-{round}")), std::sync::Barrier::new(4));
            let from = if round < 100 { dir } else { &kept };
            let named: Vec<bool> = std::thread::scope(|scope| {
                let publish = |n: u8| {
                    let (part, name, ready) = (from.join(format!("part-{n}")), &name, &ready);
                    scope.spawn(move || {
                        fs::write(&part, [n]).unwrap();
                        ready.wait();
                        let named = linked_new(&part, name);
                        assert!(!matches!(named, Ok(Published::Alone)) || round < 100, "round {round}: the first name is gone");
                        named.is_ok()
                    })
                };
                let writers: Vec<_> = (0..4).map(publish).collect();
                writers.into_iter().map(|w| w.join().unwrap()).collect()
            });
            assert_eq!(named.iter().filter(|ok| **ok).count(), 1, "round {round}: files that were given the one name: {named:?}");
            assert_eq!(fs::read(&name).unwrap(), [named.iter().position(|ok| *ok).unwrap() as u8], "round {round}: the name has another's file");
        }
        fs::set_permissions(&kept, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A staged copy is published by the descriptor of the directory it was made
    /// in: that directory renamed aside and a decoy put at its old name change
    /// nothing, and a name taken is still refused. (The fault: publishing by a
    /// public path, where a synchroniser can put another file of its own.)
    #[test]
    fn a_stage_published_by_its_descriptor_cannot_be_redirected() {
        let scratch = crate::test_dir::new("file-stage-");
        let dir = scratch.path();
        let stage = dir.join("stage");
        fs::create_dir(&stage).unwrap();
        fs::write(stage.join("child"), b"ours").unwrap();
        let fd = open_dir(&stage);
        // (Renamed aside, a decoy where it was.)
        fs::rename(&stage, dir.join("moved")).unwrap();
        fs::create_dir(&stage).unwrap();
        fs::write(stage.join("child"), b"decoy").unwrap();
        let published = dir.join("published");
        rename_new_from(&fd, std::ffi::OsStr::new("child"), &published).unwrap();
        assert_eq!(fs::read(&published).unwrap(), b"ours", "ours, not the decoy");
        assert_eq!(fs::read(stage.join("child")).unwrap(), b"decoy", "the decoy is untouched");
        // (A name taken is refused, and the staged copy stays.)
        fs::write(dir.join("moved/child2"), b"ours2").unwrap();
        let taken = dir.join("taken");
        fs::write(&taken, b"theirs").unwrap();
        let e = rename_new_from(&fd, std::ffi::OsStr::new("child2"), &taken).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EEXIST), "{e}");
        assert_eq!(fs::read(&taken).unwrap(), b"theirs");
        assert_eq!(fs::read(dir.join("moved/child2")).unwrap(), b"ours2", "still staged");
    }
    /// A folder of the person's own that isn't writable goes to another
    /// parent all the same, by either rename, with its own mode after —
    /// where it went, and where it couldn't go (the kernel refuses to move a
    /// folder it can't write `..` in: "Permission denied" was all a person
    /// got, moving a read-only folder or putting it in the Trash).
    #[test]
    fn a_read_only_folder_of_ones_own_is_moved_with_its_mode_kept() {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |p: &Path| fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777;
        let scratch = crate::test_dir::new("file-own-");
        let dir = scratch.path();
        for (name, bits) in [("ro", 0o555), ("none", 0o000)] {
            let (from, to) = (dir.join(name), dir.join("into").join(name));
            fs::create_dir_all(from.join("sub")).unwrap();
            fs::create_dir_all(dir.join("into")).unwrap();
            fs::set_permissions(&from, fs::Permissions::from_mode(bits)).unwrap();
            rename_new(&from, &to).unwrap();
            assert_eq!(mode(&to), bits, "{name}: its own mode, where it went");
            // (And back, by a directory's descriptor, as a stage publishes.)
            rename_new_from(&open_dir(&dir.join("into")), std::ffi::OsStr::new(name), &from).unwrap();
            assert_eq!(mode(&from), bits, "{name}: its own mode, back");
            // (Into a parent that isn't writable: refused as it was, and
            // its mode is still its own.)
            let shut = dir.join("shut");
            fs::create_dir_all(&shut).unwrap();
            fs::set_permissions(&shut, fs::Permissions::from_mode(0o555)).unwrap();
            let e = rename_new(&from, &shut.join(name)).unwrap_err();
            assert_eq!(e.raw_os_error(), Some(libc::EACCES), "{e}");
            assert_eq!(mode(&from), bits, "{name}: its own mode, refused");
            fs::set_permissions(&shut, fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(&from, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
}
