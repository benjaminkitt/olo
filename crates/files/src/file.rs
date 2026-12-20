//! Bounded regular-file reads, renames that leave existing entries in place,
//! and access to folders their owner's permissions would otherwise keep closed.

use std::{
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
/// own mode is put back by [`OwnFolder::restore`] where it survives.
#[derive(Debug)]
pub struct OwnFolder {
    fd: OwnedFd,
    mode: u32,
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
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: a plain old type, written by the call.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `fd` is open; `st` is ours.
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: no arguments, no failure.
        if st.st_uid != unsafe { libc::geteuid() } {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, NotYours));
        }
        Ok(OwnFolder { fd, mode: st.st_mode & 0o7777 })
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
        let bits = bits & 0o700;
        if self.mode & bits == bits { Ok(()) } else { chmod(self.fd.as_raw_fd(), self.mode | bits) }
    }

    /// Its own mode again (it survived: a Stop, a failure, a move done).
    /// Best effort: one already removed has nothing to put back.
    pub fn restore(&self) {
        let _ = chmod(self.fd.as_raw_fd(), self.mode);
    }

    /// Its mode made `mode`: one a walk that never finished left changed,
    /// put back from what was kept of it.
    pub fn set_mode(&self, mode: u32) -> io::Result<()> {
        chmod(self.fd.as_raw_fd(), mode & 0o7777)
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
/// alone, its own mode put back after, moved or not. Any other refusal — a
/// parent that isn't writable, another user's folder — is returned as it
/// came.
fn moving_own_folder(dir: RawFd, name: &std::ffi::CStr, rename: impl Fn() -> io::Result<()>) -> io::Result<()> {
    let refused = match rename() {
        Err(e) if e.raw_os_error() == Some(libc::EACCES) => e,
        other => return other,
    };
    let Ok(own) = OwnFolder::open_at(dir, name) else { return Err(refused) };
    if own.mode() & 0o200 != 0 || own.allow(0o200).is_err() {
        return Err(refused);
    }
    let moved = rename();
    own.restore();
    moved
}

/// `from` renamed `to`, never over anything there: `renameat2`'s
/// `RENAME_NOREPLACE`, so a name taken is `EEXIST` and both are as they were.
///
/// Where the file system can't rename without replacing (`EINVAL`, `ENOSYS`,
/// `EOPNOTSUPP`) the name is looked up and, only where there is nothing, renamed
/// over it: a window the file system leaves open, and a narrower one than the plain
/// rename this replaces (which looked for nothing). An entry there is `EEXIST`, a
/// lookup that fails for another reason is returned — never taken for a free name —
/// and nothing is ever removed to make room. Every other error of the rename itself
/// is the caller's.
///
/// A folder of the person's own that isn't writable is moved all the same
/// ([`moving_own_folder`]): its mode is no reason it can't be put in the
/// Trash, restored or moved into a folder beside it.
pub fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    let (from_c, to_c) = (cstr(from.as_os_str())?, cstr(to.as_os_str())?);
    moving_own_folder(libc::AT_FDCWD, &from_c, || match renamed(libc::AT_FDCWD, &from_c, libc::AT_FDCWD, &to_c) {
        Err(e) if cannot_leave_alone(&e) => without_replacing(from, to),
        other => other,
    })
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
/// redirect it. Where the file system can't rename without replacing, the same
/// fallback as [`rename_new`]'s, looking up `to`.
pub fn rename_new_from(dir: &File, name: &std::ffi::OsStr, to: &Path) -> io::Result<()> {
    let (name_c, to_c) = (cstr(name)?, cstr(to.as_os_str())?);
    moving_own_folder(dir.as_raw_fd(), &name_c, || match renamed(dir.as_raw_fd(), &name_c, libc::AT_FDCWD, &to_c) {
        Err(e) if cannot_leave_alone(&e) => without_replacing_from(dir, name, to),
        other => other,
    })
}

/// What is done where the file system can't rename without replacing: the name
/// `to` is looked up — never the one being moved — and only where there is
/// nothing is it renamed over. An entry is `EEXIST`, a lookup that fails for
/// another reason is returned (never taken for a free name), and nothing is
/// ever removed. The window between the lookup and the rename is the file
/// system's, said in [`rename_new`]'s own words.
fn without_replacing(from: &Path, to: &Path) -> io::Result<()> {
    let to_c = cstr(to.as_os_str())?;
    give_way(|| there(libc::AT_FDCWD, &to_c), || fs::rename(from, to))
}

/// [`without_replacing`] for a name in `dir`, the descriptor publishing is by.
fn without_replacing_from(dir: &File, name: &std::ffi::OsStr, to: &Path) -> io::Result<()> {
    let (name, to_c) = (cstr(name)?, cstr(to.as_os_str())?);
    let fd = dir.as_raw_fd();
    give_way(
        || there(libc::AT_FDCWD, &to_c),
        || {
            // SAFETY: as in `renamed`; `name` is in `dir`, the target as given.
            if unsafe { libc::renameat(fd, name.as_ptr(), libc::AT_FDCWD, to_c.as_ptr()) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
        },
    )
}

/// The fallback's one rule, for both ways of renaming: `look` says whether
/// something is at the target (an error of its own is returned), and `rename`
/// is the rename itself.
fn give_way(look: impl FnOnce() -> io::Result<bool>, rename: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    match look()? {
        true => Err(io::Error::from_raw_os_error(libc::EEXIST)),
        false => rename(),
    }
}

/// A path or a name the kernel can be given.
fn cstr(p: &std::ffi::OsStr) -> io::Result<std::ffi::CString> {
    std::ffi::CString::new(p.as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a name that can’t be given to the kernel"))
}

/// `name` in `dir` renamed `to` in `to_dir`, never over a name taken.
fn renamed(dir: libc::c_int, name: &std::ffi::CStr, to_dir: libc::c_int, to: &std::ffi::CStr) -> io::Result<()> {
    // SAFETY: both names are NUL-terminated and outlive the call; the descriptors are the caller's.
    if unsafe { libc::renameat2(dir, name.as_ptr(), to_dir, to.as_ptr(), libc::RENAME_NOREPLACE) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Whether there is anything at `name` in `dir`.
fn there(dir: libc::c_int, name: &std::ffi::CStr) -> io::Result<bool> {
    // SAFETY: `name` is NUL-terminated; `st` is a plain old type, written by the call.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatat(dir, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } == 0 {
        return Ok(true);
    }
    let e = io::Error::last_os_error();
    if e.kind() == io::ErrorKind::NotFound { Ok(false) } else { Err(e) }
}

/// Whether the file system says it can't rename without replacing.
fn cannot_leave_alone(e: &io::Error) -> bool {
    // (`EINVAL`: the flag isn't supported; `ENOSYS`: no `renameat2` at all;
    // `EOPNOTSUPP`: likewise. A name taken is `EEXIST`, which is the caller's
    // own to answer. vfat answers neither: it renames without replacing.)
    matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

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

    /// A directory's descriptor, as the Trash's and Tracker's stages open one.
    fn open_dir(p: &Path) -> File {
        fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC).open(p).unwrap()
    }

    /// The fallback every file system without `RENAME_NOREPLACE` gets, called
    /// directly (this one's takes the flag, so nothing else reaches it): a free
    /// name is renamed, a name taken is `EEXIST` with both as they were, and a
    /// lookup that fails for another reason is returned, nothing moved. Both
    /// ways in look up the *target*: the descriptor's used to look up its own
    /// child, which a completed stage always has, so every publish answered
    /// `EEXIST` and the numbering never ended.
    #[test]
    fn the_fallback_renames_only_where_there_is_nothing() {
        let scratch = crate::test_dir::new("file-fallback-");
        let dir = scratch.path();
        let (mine, theirs) = (dir.join("mine"), dir.join("theirs"));
        // (Nothing there: renamed.)
        fs::write(&mine, b"mine").unwrap();
        without_replacing(&mine, &theirs).unwrap();
        assert_eq!(fs::read(&theirs).unwrap(), b"mine");
        assert!(!mine.exists());
        // (An entry: EEXIST, both as they were.)
        fs::write(&mine, b"mine2").unwrap();
        let e = without_replacing(&mine, &theirs).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EEXIST), "{e}");
        assert_eq!(fs::read(&theirs).unwrap(), b"mine");
        assert_eq!(fs::read(&mine).unwrap(), b"mine2");
        // (A lookup that fails for another reason: returned, nothing moved.)
        let a_file = dir.join("a file");
        fs::write(&a_file, b"x").unwrap();
        let e = without_replacing(&mine, &a_file.join("child")).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::ENOTDIR), "{e}");
        assert_eq!(fs::read(&mine).unwrap(), b"mine2");
        // (And by a descriptor: the same three, the child being its own name.)
        let fd = open_dir(dir);
        let staged = std::ffi::OsStr::new("staged");
        fs::write(dir.join(staged), b"staged").unwrap();
        let published = dir.join("published");
        without_replacing_from(&fd, staged, &published).unwrap();
        assert_eq!(fs::read(&published).unwrap(), b"staged");
        assert!(!dir.join(staged).exists());
        fs::write(dir.join(staged), b"staged2").unwrap();
        let e = without_replacing_from(&fd, staged, &published).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EEXIST), "{e}");
        assert_eq!(fs::read(dir.join(staged)).unwrap(), b"staged2", "still staged");
        let e = without_replacing_from(&fd, staged, &a_file.join("child")).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::ENOTDIR), "{e}");
        assert!(dir.join(staged).exists());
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
