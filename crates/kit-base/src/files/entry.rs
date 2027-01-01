//! Where a save puts a document, and how (the roads of part 8 of the
//! file-attributes design). An [`Entry`] is a name in a real folder: the
//! folder is opened once, and every check and change goes through it
//! and the name, never through a link at the name. A save writes a
//! whole [`Draft`] beside the name, under a hidden name of its own, and
//! puts it under the name by one road:
//!
//! - [`Entry::put_new`], a new name: a move that refuses a taken name,
//!   or a hard link, which never replaces. Neither: refused.
//! - [`Entry::replace`], another file's name, after the person was asked
//!   about that file: the two names exchanged and what came out checked
//!   to be that file, else the exchange undone. Where names can't be
//!   exchanged, one last check and the move.
//! - [`Entry::replace_keeping`], the document's own name for a document
//!   its file can't hold: the original kept beside it under a second
//!   name, pinned by a hidden spare name while the save runs.
//! - [`Entry::put_in_place`], the document's own file as it was read
//!   (Markdown, plain text, code): the move, with no check, as before.
//!
//! What a save may do to a name: it removes only names it made for
//! itself (its draft and its spare name: hidden, and chosen at random,
//! so no other program picks the same one, though any can find it in
//! the folder once it is there), and never removes, empties or writes
//! into anything under a name a person or another program can see.
//!
//! Each road looks at the draft's hidden name once more just before it
//! moves the draft, and again before a fallback when the file system
//! can't make the first move: a draft that isn't there as it was sealed
//! goes under no name, and the save fails. After an exchange, the roads
//! that exchange names check both files and undo the exchange when
//! either is wrong. A change made between a look and the move after it
//! isn't seen.
//!
//! The calls that change names go through [`Calls`]: the system's
//! ([`System`]), or a test's, which refuses one as a file system without
//! it would, or lets another program act before a step.

use std::{
    ffi::{CStr, CString, OsStr, OsString},
    fs::File,
    io,
    os::{
        fd::{AsFd as _, AsRawFd as _, BorrowedFd, FromRawFd as _, OwnedFd},
        unix::{
            ffi::{OsStrExt as _, OsStringExt as _},
            fs::MetadataExt as _,
        },
    },
    path::{Path, PathBuf},
};

use crate::files::{self, Identity};

/// How a move treats the name it moves to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum How {
    /// Replace what is there.
    Replace,
    /// Refuse a name that is taken (`RENAME_NOREPLACE`).
    NoReplace,
    /// Exchange the two names (`RENAME_EXCHANGE`).
    Exchange,
}

/// The points between a road's steps where a test lets another program
/// act ([`Calls::before`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Before a file copied into its draft is looked at again, to tell
    /// whether it was written meanwhile.
    Copied,
    /// Before the road's last look at the draft and its move under the
    /// name.
    Put,
    /// Before a new document's last look at its folder for its number
    /// under another ending, its draft written.
    Look,
    /// Before an exchange that put another file out is undone.
    Undo,
    /// Road c: before the original gets its second name.
    SecondName,
    /// Road c: before the spare name is let go.
    LetGo,
}

/// The calls a road makes that change names, in the folder open.
pub trait Calls {
    fn rename(&self, dir: BorrowedFd, from: &OsStr, to: &OsStr, how: How) -> io::Result<()>;
    /// A second name, `to`, for the file named `from`: never replaces.
    fn link(&self, dir: BorrowedFd, from: &OsStr, to: &OsStr) -> io::Result<()>;
    fn unlink(&self, dir: BorrowedFd, name: &OsStr) -> io::Result<()>;
    /// The folder synced, once, so the names a save made last; or a
    /// draft whose mode changed after it was sealed, so its mode does.
    fn fsync(&self, dir: BorrowedFd) -> io::Result<()> {
        // SAFETY: an open folder.
        done(unsafe { libc::fsync(dir.as_raw_fd()) })
    }
    /// Before `step` of a road.
    fn before(&self, _step: Step) {}
    /// A draft given `mode`, the permissions of the file it replaces.
    fn chmod(&self, file: &File, mode: u32) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(std::fs::Permissions::from_mode(mode))
    }
}

/// The system's calls.
pub struct System;

/// How many times a road follows a mode that changed while it synced the
/// last one it gave its draft, before it refuses the put.
const MODE_SYNCS: usize = 3;

/// A folder opened by its path: to be read (`O_RDONLY`), so a save can
/// sync it, or, where reading it is refused (EACCES: a folder that can be
/// written and searched but not listed), only to find names in
/// (`O_PATH`), which can't be synced. `O_PATH` asked for is given as it
/// is. Says whether the folder can be synced.
fn open_folder(path: &CStr, access: libc::c_int) -> io::Result<(OwnedFd, bool)> {
    let open = |access: libc::c_int| {
        // SAFETY: a C string, alive for the call.
        let fd = unsafe { libc::open(path.as_ptr(), access | libc::O_DIRECTORY | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a descriptor just opened, owned from here.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    };
    match open(access) {
        Ok(dir) => Ok((dir, access != libc::O_PATH)),
        Err(e) if access == libc::O_RDONLY && e.raw_os_error() == Some(libc::EACCES) => Ok((open(libc::O_PATH)?, false)),
        Err(e) => Err(e),
    }
}

/// A plain file's identity, from what `fstatat` said of it.
#[allow(clippy::unnecessary_cast)]
fn identity_of(st: &libc::stat) -> Identity {
    Identity { dev: st.st_dev as u64, ino: st.st_ino as u64, size: st.st_size as u64, written: (st.st_mtime as i64, st.st_mtime_nsec as i64) }
}

fn c_name(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes()).map_err(|_| io::ErrorKind::InvalidInput.into())
}

fn done(result: libc::c_int) -> io::Result<()> {
    if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

impl Calls for System {
    fn rename(&self, dir: BorrowedFd, from: &OsStr, to: &OsStr, how: How) -> io::Result<()> {
        let (from, to) = (c_name(from)?, c_name(to)?);
        let flags = match how {
            How::Replace => 0,
            How::NoReplace => libc::RENAME_NOREPLACE,
            How::Exchange => libc::RENAME_EXCHANGE,
        };
        // SAFETY: an open folder and two C strings, alive for the call.
        done(unsafe { libc::renameat2(dir.as_raw_fd(), from.as_ptr(), dir.as_raw_fd(), to.as_ptr(), flags) })
    }

    fn link(&self, dir: BorrowedFd, from: &OsStr, to: &OsStr) -> io::Result<()> {
        let (from, to) = (c_name(from)?, c_name(to)?);
        // SAFETY: as above. (No AT_SYMLINK_FOLLOW: the name's own file.)
        done(unsafe { libc::linkat(dir.as_raw_fd(), from.as_ptr(), dir.as_raw_fd(), to.as_ptr(), 0) })
    }

    fn unlink(&self, dir: BorrowedFd, name: &OsStr) -> io::Result<()> {
        let name = c_name(name)?;
        // SAFETY: as above.
        done(unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) })
    }
}

/// Whether `e` says the file system has no such call: a road then takes
/// the way the design gives for it, and the call did nothing.
fn unsupported(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP))
}

/// The folder `path` is in: `.` for a bare name.
fn parent_of(path: &Path) -> &Path {
    path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."))
}

/// Whether a hard link failed because the file system makes none.
fn no_links(e: &io::Error) -> bool {
    unsupported(e) || matches!(e.raw_os_error(), Some(libc::EPERM | libc::EMLINK))
}

/// What a name holds, looked at in the folder, a link there not followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Held {
    Nothing,
    /// A plain file.
    File(Identity),
    /// Anything else: a link, a folder, a pipe.
    Other,
}

/// A save that was done: where the original is, for a save that kept it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Saved {
    Done,
    /// Road c: the original under the second name the card showed.
    Kept(OsString),
    /// Road c: the original under another name than the card showed
    /// (another save took that one), to be said.
    KeptElsewhere(OsString),
}

/// A save refused: nothing under the name was replaced. `kept` is where
/// road c left the original once it had its second name, to be said.
#[derive(Debug)]
pub enum Refused {
    /// A new name is taken now: the panel asks the ordinary question.
    Taken,
    /// A new name, where the file system can't make a file without the
    /// risk of replacing one (neither the move that refuses a taken name
    /// nor a hard link).
    NoSafeNew,
    /// The name holds another file than the one the save checks for.
    Changed { kept: Option<OsString> },
    /// Road c: the original can't be kept beside the new file here (no
    /// hard links, or no exchange).
    CantKeep,
    /// Road c: the second name the card showed is taken now.
    SecondTaken,
    /// An exchange put another program's file out, and its undo left a
    /// file under the hidden name `displaced`, kept there. `back`: the
    /// undo was made, so the other program's file is back under the name,
    /// and what is left is a third file, the draft written into, or the
    /// draft whose removal failed. Otherwise it is the other program's
    /// file, and the draft is under the name.
    Unfinished { displaced: OsString, back: bool, kept: Option<OsString> },
    /// A call failed. (Or the folder couldn't be synced once the new
    /// file was under the name: it isn't saved for sure, and the window
    /// keeps its changes. `put` is then the entry and the new file there,
    /// as the draft was sealed.)
    Failed { error: io::Error, kept: Option<OsString>, put: Option<(PathBuf, Identity)> },
}

impl Refused {
    fn failed(error: io::Error) -> Refused {
        Refused::Failed { error, kept: None, put: None }
    }

    /// Where road c left the original, when it says.
    pub fn kept(&self) -> Option<&OsStr> {
        match self {
            Refused::Changed { kept } | Refused::Unfinished { kept, .. } | Refused::Failed { kept, .. } => kept.as_deref(),
            _ => None,
        }
    }
}

impl From<io::Error> for Refused {
    fn from(e: io::Error) -> Refused {
        Refused::failed(e)
    }
}

/// A name in a real folder, the folder open.
pub struct Entry {
    dir: OwnedFd,
    folder: PathBuf,
    /// What the entry was asked for, looked at again as a file is put.
    asked: Asked,
    name: OsString,
    /// Whether the folder was opened so it can be synced: not when it
    /// was opened only to find names in (`O_PATH`).
    syncable: bool,
}

/// What a checked replacement must find under the displaced name.
#[derive(Clone, Copy)]
enum Expected<'a> {
    File(&'a Identity),
    Link { link: &'a Identity, file: &'a Identity },
}

/// What an entry was asked for, as the caller spelled it.
enum Asked {
    /// A folder, for a new name in it (`leaf`): its path still names the
    /// folder open.
    Folder(PathBuf),
    /// A path (`open`), with the folder its own folder's path named then
    /// (device, inode): that path still names that folder, and the path
    /// still leads to the entry's name in the folder open.
    Path(PathBuf, (u64, u64)),
}

/// A hidden name, chosen at random (128 bits in it): no other program
/// picks the same one, though any can find it in the folder once it is
/// made.
fn hidden(ending: &str) -> io::Result<OsString> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(OsString::from(format!(".olo-{:032x}.{ending}", u128::from_ne_bytes(bytes))))
}

impl Entry {
    /// `path`'s entry: links in its folder followed, and one at its name
    /// too (`files::entry`). None for a link to a file that isn't there.
    pub fn open(path: &Path) -> io::Result<Option<Entry>> {
        Self::open_with(path, libc::O_RDONLY)
    }

    /// `name` in `folder`, for a new file: links in the folder's path
    /// followed, and none at the name. A link put at the name, even one
    /// that leads nowhere, takes the name as anything else there does:
    /// road a refuses it, so the new file never goes where a link put
    /// there late leads.
    pub fn leaf(folder: &Path, name: &OsStr) -> io::Result<Entry> {
        let real = std::fs::canonicalize(folder)?;
        let (dir, syncable) = open_folder(&c_name(real.as_os_str())?, libc::O_RDONLY)?;
        Ok(Entry { dir, folder: real, asked: Asked::Folder(folder.to_path_buf()), name: name.to_os_string(), syncable })
    }

    /// `open`, for a read: the folder opened only to find names in
    /// (`O_PATH`), so one that can be searched but not listed serves. An
    /// entry opened so can't sync its folder, so it is never saved
    /// through.
    pub fn open_to_read(path: &Path) -> io::Result<Option<Entry>> {
        Self::open_with(path, libc::O_PATH)
    }

    fn open_with(path: &Path, access: libc::c_int) -> io::Result<Option<Entry>> {
        let real = match files::entry(path)? {
            files::Entry::At(real) => real,
            files::Entry::Dangling => return Ok(None),
        };
        let (Some(folder), Some(name)) = (real.parent(), real.file_name()) else { return Err(io::ErrorKind::InvalidInput.into()) };
        let (dir, syncable) = open_folder(&c_name(folder.as_os_str())?, access)?;
        let spelled = std::fs::metadata(parent_of(path))?;
        let asked = Asked::Path(path.to_path_buf(), (spelled.dev(), spelled.ino()));
        Ok(Some(Entry { dir, folder: folder.to_path_buf(), asked, name: name.to_os_string(), syncable }))
    }

    /// The real folder.
    pub fn folder(&self) -> &Path {
        &self.folder
    }

    pub fn name(&self) -> &OsStr {
        &self.name
    }

    /// The entry as a path.
    pub fn path(&self) -> PathBuf {
        self.folder.join(&self.name)
    }

    fn fd(&self) -> BorrowedFd<'_> {
        self.dir.as_fd()
    }

    /// Whether what the entry was asked for still leads here, as a file is
    /// about to be put in the folder. A folder moved away since the entry
    /// was opened (and perhaps another made under its path, or a link in
    /// the path pointed elsewhere) is refused as not found: a file put
    /// there would be where no one looks for it. A path whose name now
    /// leads to another file (a link at it pointed elsewhere or removed,
    /// or another file put there) is refused as changed: the name would no
    /// longer open the file saved. (A change in the instant between this
    /// look and the put can't be told.)
    pub fn in_its_folder(&self) -> Result<(), Refused> {
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: an open folder and room for the answer.
        if unsafe { libc::fstat(self.dir.as_raw_fd(), st.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        // SAFETY: fstat answered.
        let st = unsafe { st.assume_init() };
        #[allow(clippy::unnecessary_cast)]
        let open = (st.st_dev as u64, st.st_ino as u64);
        let named = |path: &Path| std::fs::metadata(path).map(|m| (m.dev(), m.ino()));
        let gone = || Refused::failed(io::ErrorKind::NotFound.into());
        match &self.asked {
            Asked::Folder(folder) => {
                if named(folder)? != open {
                    return Err(gone());
                }
            }
            Asked::Path(path, folder) => {
                if named(parent_of(path))? != *folder {
                    return Err(gone());
                }
                let changed = || Refused::Changed { kept: None };
                let files::Entry::At(real) = files::entry(path)? else { return Err(changed()) };
                let (Some(parent), Some(name)) = (real.parent(), real.file_name()) else { return Err(changed()) };
                if named(parent)? != open || name != self.name {
                    return Err(changed());
                }
            }
        }
        Ok(())
    }

    /// What `fstatat` says of `name` in this folder, a link there
    /// followed or not (`flags`); None when nothing is there.
    fn stat_at(&self, name: &OsStr, flags: libc::c_int) -> io::Result<Option<libc::stat>> {
        let c = c_name(name)?;
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: an open folder, a C string and room for the answer.
        if unsafe { libc::fstatat(self.dir.as_raw_fd(), c.as_ptr(), st.as_mut_ptr(), flags) } != 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::NotFound { Ok(None) } else { Err(e) };
        }
        // SAFETY: filled by the call that succeeded.
        Ok(Some(unsafe { st.assume_init() }))
    }

    /// What `name`, in this folder, holds.
    pub fn look_at(&self, name: &OsStr) -> io::Result<Held> {
        Ok(match self.stat_at(name, libc::AT_SYMLINK_NOFOLLOW)? {
            None => Held::Nothing,
            Some(st) if st.st_mode & libc::S_IFMT != libc::S_IFREG => Held::Other,
            Some(st) => Held::File(identity_of(&st)),
        })
    }

    /// What the name holds.
    pub fn look(&self) -> io::Result<Held> {
        self.look_at(&self.name)
    }

    /// The permissions of the plain file at the name, or of the one a link
    /// there leads to, for the file that replaces it: a file kept from
    /// others stays so when a save replaces the link itself. (Only read
    /// through the link: nothing is written through it.) None when
    /// nothing is there, or it isn't a plain file; an error when it can't
    /// be looked at, so a save that would lose them fails instead.
    pub fn mode(&self) -> io::Result<Option<u32>> {
        Ok(self.stat_at(&self.name, 0)?.filter(|st| st.st_mode & libc::S_IFMT == libc::S_IFREG).map(|st| st.st_mode & 0o7777))
    }

    /// The file's permissions while this is still the expected entry.
    /// A relative link still resolves from the same folder after exchange.
    fn mode_of(&self, name: &OsStr, expected: Expected<'_>) -> io::Result<Option<u32>> {
        let (flags, file) = match expected {
            Expected::File(file) => (libc::AT_SYMLINK_NOFOLLOW, file),
            Expected::Link { link, file } => {
                if !self.stat_at(name, libc::AT_SYMLINK_NOFOLLOW)?.is_some_and(|st| st.st_mode & libc::S_IFMT == libc::S_IFLNK && identity_of(&st) == *link) {
                    return Ok(None);
                }
                (0, file)
            }
        };
        Ok(self.stat_at(name, flags)?.filter(|st| st.st_mode & libc::S_IFMT == libc::S_IFREG && identity_of(st) == *file).map(|st| st.st_mode & 0o7777))
    }

    /// The plain file at the name, opened to read: no link at the name
    /// followed (ELOOP: one was put there since the name was looked up),
    /// and opened without waiting, so a pipe or a device there holds up no
    /// worker. Anything but a plain file is refused (EISDIR for a folder,
    /// ENXIO for the rest).
    pub fn read_file(&self) -> io::Result<File> {
        let c = c_name(&self.name)?;
        // SAFETY: an open folder and a C string, alive for the call.
        let fd = unsafe { libc::openat(self.dir.as_raw_fd(), c.as_ptr(), libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a descriptor just opened, owned from here.
        let file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        let kind = file.metadata()?.file_type();
        match (kind.is_file(), kind.is_dir()) {
            (true, _) => Ok(file),
            (false, true) => Err(io::Error::from_raw_os_error(libc::EISDIR)),
            (false, false) => Err(io::Error::from_raw_os_error(libc::ENXIO)),
        }
    }

    /// Whether this process may write the file at the name (no link at
    /// the name followed).
    pub fn writable(&self) -> bool {
        c_name(&self.name)
            // SAFETY: an open folder and a C string, alive for the call.
            .is_ok_and(|c| unsafe { libc::faccessat(self.dir.as_raw_fd(), c.as_ptr(), libc::W_OK, libc::AT_SYMLINK_NOFOLLOW) } == 0)
    }

    /// Whether `name` holds `draft`'s own file, as it was sealed.
    fn holds_draft(&self, name: &OsStr, draft: &Draft<'_>) -> bool {
        matches!(self.look_at(name), Ok(Held::File(id)) if draft.is(&id))
    }

    /// The draft given the permissions the file at the name has now,
    /// where its own differ, just before a road puts it over that file:
    /// the file put there keeps the mode it has at the put, though it was
    /// made private while the save ran, whatever the draft was sealed
    /// with. With `read`, only the file the save read gives its mode, so
    /// another program's file put there meanwhile gives none; without,
    /// the plain file at the name does, or the one a link there leads
    /// to. Nothing at the name, or something other than a plain file,
    /// changes nothing. A mode given is synced, as the seal syncs its
    /// own, and as that sync can take a while, the folder, the draft and
    /// the mode are looked at again after it: a mode changed again is
    /// followed in turn, up to [`MODE_SYNCS`] times, and one that changes
    /// after every sync refuses the put (EAGAIN). A mode that can't be
    /// read, set or synced refuses it too. (A change in the instant
    /// between the last look and the put can't be told.)
    fn follow_mode(&self, draft: &mut Draft<'_>, read: Option<Expected<'_>>, calls: &dyn Calls) -> Result<(), Refused> {
        let mut synced = 0;
        loop {
            let now = match read {
                Some(read) => self.mode_of(&self.name, read),
                None => self.mode(),
            };
            let Some(now) = now.map_err(Refused::failed)? else {
                return if matches!(read, Some(Expected::Link { .. })) { Err(Refused::Changed { kept: None }) } else { Ok(()) };
            };
            let own = draft.file.metadata().map_err(Refused::failed)?.mode() & 0o7777;
            if own == now {
                return Ok(());
            }
            if synced == MODE_SYNCS {
                return Err(Refused::failed(io::Error::from_raw_os_error(libc::EAGAIN)));
            }
            synced += 1;
            calls.chmod(&draft.file, now).map_err(Refused::failed)?;
            calls.fsync(draft.file.as_fd()).map_err(Refused::failed)?;
            self.in_its_folder()?;
            self.unchanged(draft)?;
        }
    }

    /// The draft still under its hidden name as it was sealed, looked at
    /// just before a road puts it under a name. When another program has
    /// written into it, or put another file at its hidden name, the save
    /// fails (as a call that couldn't be made, `EAGAIN`) and the hidden
    /// name is left as it is: their bytes may be under it.
    fn unchanged(&self, draft: &mut Draft<'_>) -> Result<(), Refused> {
        if self.holds_draft(&draft.name, draft) {
            return Ok(());
        }
        draft.settled = true;
        Err(Refused::failed(io::Error::from_raw_os_error(libc::EAGAIN)))
    }

    /// Whether this process may write `file`, opened from this entry
    /// (`read_file`). The file itself is asked (`faccessat2` on it), not
    /// the name, which may hold another file by now. Where the kernel has
    /// no such call, the name's answer counts while the name still holds
    /// `file`; else it may not.
    pub fn may_write(&self, file: &File) -> bool {
        // SAFETY: an open file and an empty C string, alive for the call.
        let asked = unsafe { libc::syscall(libc::SYS_faccessat2, file.as_raw_fd(), c"".as_ptr(), libc::W_OK, libc::AT_EMPTY_PATH) };
        if asked == 0 {
            return true;
        }
        match io::Error::last_os_error().raw_os_error() {
            // (Asked again after the name's answer: a file put at the
            // name meanwhile would have answered for this one.)
            Some(libc::ENOSYS | libc::EINVAL | libc::EPERM) => file.metadata().is_ok_and(|m| {
                let id = Identity::of(&m);
                self.holds(&self.name, &id) && self.writable() && self.holds(&self.name, &id)
            }),
            _ => false,
        }
    }

    /// Whether `name` holds the file `id` (by its device, inode, size and
    /// time of last writing).
    fn holds(&self, name: &OsStr, id: &Identity) -> bool {
        matches!(self.look_at(name), Ok(Held::File(found)) if found == *id)
    }

    /// A draft beside the name, under a hidden name of its own, made
    /// with `mode` (the umask applies).
    pub fn draft(&self, mode: u32) -> io::Result<Draft<'_>> {
        loop {
            let name = hidden("saving")?;
            let c = c_name(&name)?;
            // SAFETY: an open folder and a C string, alive for the call.
            let fd = unsafe { libc::openat(self.dir.as_raw_fd(), c.as_ptr(), libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC, mode as libc::c_uint) };
            if fd < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::AlreadyExists {
                    continue;
                }
                return Err(e);
            }
            // SAFETY: a descriptor just opened, owned from here.
            let file = unsafe { File::from_raw_fd(fd) };
            let id = Identity::of(&file.metadata()?);
            let own = (id.dev, id.ino);
            return Ok(Draft { entry: self, name, file, own, sealed: None, settled: false });
        }
    }

    /// Sync the folder, so the names a save made last: again when a
    /// signal broke in, and as synced as it can be where its file system
    /// can't sync a folder (EINVAL, or ENOTSUP, which is EOPNOTSUPP on
    /// Linux). A file put under its name whose folder then can't be synced
    /// isn't saved for sure: that save fails, and says why.
    fn sync(&self, calls: &dyn Calls) -> io::Result<()> {
        // (A folder that can be written and searched but not listed, held
        // `O_PATH`: no descriptor that can sync it opens without reading
        // it.)
        if !self.syncable {
            return Ok(());
        }
        loop {
            match calls.fsync(self.fd()) {
                Ok(()) => return Ok(()),
                Err(e) => match e.raw_os_error() {
                    Some(libc::EINTR) => continue,
                    Some(libc::EINVAL | libc::ENOTSUP) => return Ok(()),
                    _ => return Err(e),
                },
            }
        }
    }

    /// The folder synced once `draft` is under the name: a sync that
    /// fails says which file is there.
    fn synced(&self, draft: &Draft<'_>, calls: &dyn Calls) -> Result<(), Refused> {
        self.sync(calls).map_err(|error| Refused::Failed { error, kept: None, put: draft.sealed.map(|id| (self.path(), id)) })
    }

    /// Road a: the draft under a new name. A move that refuses a taken
    /// name; where there is none, a hard link (which never replaces) and
    /// the draft's own name removed; where there are no hard links
    /// either, refused, and nothing is made under the name.
    pub fn put_new(&self, mut draft: Draft<'_>, calls: &dyn Calls) -> Result<Saved, Refused> {
        calls.before(Step::Put);
        self.in_its_folder()?;
        self.unchanged(&mut draft)?;
        match calls.rename(self.fd(), &draft.name, &self.name, How::NoReplace) {
            Ok(()) => {
                draft.settled = true;
                self.synced(&draft, calls)?;
                return Ok(Saved::Done);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(Refused::Taken),
            Err(e) if unsupported(&e) => {}
            Err(e) => return Err(e.into()),
        }
        // (Looked at again: the move refused may have taken a while.)
        self.in_its_folder()?;
        self.unchanged(&mut draft)?;
        match calls.link(self.fd(), &draft.name, &self.name) {
            Ok(()) => {
                // (The file is under the name now: the draft's own name
                // only adds to it.)
                draft.remove_extra_name();
                self.synced(&draft, calls)?;
                Ok(Saved::Done)
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(Refused::Taken),
            Err(e) if no_links(&e) => Err(Refused::NoSafeNew),
            Err(e) => Err(e.into()),
        }
    }

    /// Road a over several names in this entry's folder: the draft under
    /// the first of `names` that is free now, kept between tries, so what
    /// it holds is written once. The name it went under, or
    /// [`Refused::Taken`] when every name tried was taken (at most
    /// [`NAMES_TRIED`]).
    pub fn put_new_first(&self, mut draft: Draft<'_>, names: impl IntoIterator<Item = OsString>, calls: &dyn Calls) -> Result<OsString, Refused> {
        // (A file system with no move that refuses a taken name says so
        // once: the rest go by hard link.)
        let mut moves = true;
        for name in names.into_iter().take(NAMES_TRIED) {
            calls.before(Step::Put);
            self.in_its_folder()?;
            self.unchanged(&mut draft)?;
            if moves {
                match calls.rename(self.fd(), &draft.name, &name, How::NoReplace) {
                    Ok(()) => {
                        draft.settled = true;
                        self.synced_at(&name, &draft, calls)?;
                        return Ok(name);
                    }
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) if unsupported(&e) => moves = false,
                    Err(e) => return Err(e.into()),
                }
                self.in_its_folder()?;
                self.unchanged(&mut draft)?;
            }
            match calls.link(self.fd(), &draft.name, &name) {
                Ok(()) => {
                    draft.remove_extra_name();
                    self.synced_at(&name, &draft, calls)?;
                    return Ok(name);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) if no_links(&e) => return Err(Refused::NoSafeNew),
                Err(e) => return Err(e.into()),
            }
        }
        Err(Refused::Taken)
    }

    /// The folder synced once `draft` is under `name` of it: a sync that
    /// fails says which file is there.
    fn synced_at(&self, name: &OsStr, draft: &Draft<'_>, calls: &dyn Calls) -> Result<(), Refused> {
        self.sync(calls).map_err(|error| Refused::Failed { error, kept: None, put: draft.sealed.map(|id| (self.folder.join(name), id)) })
    }

    /// Road b: the draft under the name of `asked`, the file the person
    /// was asked about. The two names are exchanged, what came out is
    /// checked to be `asked` and what went in the draft as it was sealed;
    /// otherwise the exchange is undone. Where the file system can't exchange, one last check and
    /// the move (a file put there between the two is replaced, and
    /// nothing can tell: that window is the file system's).
    pub fn replace(&self, draft: Draft<'_>, asked: &Identity, calls: &dyn Calls) -> Result<Saved, Refused> {
        self.replace_checked(draft, Expected::File(asked), calls, true)
    }

    /// Keep the sealed draft private throughout a checked replacement.
    /// A snapshot from an older release may have wider permissions.
    pub(crate) fn replace_private(&self, draft: Draft<'_>, asked: &Identity) -> Result<Saved, Refused> {
        self.replace_checked(draft, Expected::File(asked), &System, false)
    }

    /// Replace the link itself only while it still leads to the file read.
    /// Open the entry with [`Entry::leaf`] to keep the link's own name.
    pub fn replace_link(&self, draft: Draft<'_>, link: &Identity, file: &Identity, calls: &dyn Calls) -> Result<Saved, Refused> {
        self.replace_checked(draft, Expected::Link { link, file }, calls, true)
    }

    fn replace_checked(&self, mut draft: Draft<'_>, asked: Expected<'_>, calls: &dyn Calls, inherit_mode: bool) -> Result<Saved, Refused> {
        let holds = |name: &OsStr| self.mode_of(name, asked).is_ok_and(|mode| mode.is_some());
        calls.before(Step::Put);
        self.in_its_folder()?;
        self.unchanged(&mut draft)?;
        if inherit_mode {
            self.follow_mode(&mut draft, Some(asked), calls)?;
        }
        match calls.rename(self.fd(), &draft.name, &self.name, How::Exchange) {
            Ok(()) => {}
            // (Nothing is under the name now: asked again, as a new name.)
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(Refused::Changed { kept: None }),
            Err(e) if unsupported(&e) => {
                // (The mode first, as its sync can take a while: nothing
                // that waits comes between the last look and the move.)
                if inherit_mode {
                    self.follow_mode(&mut draft, Some(asked), calls)?;
                }
                self.in_its_folder()?;
                self.unchanged(&mut draft)?;
                if !holds(&self.name) {
                    return Err(Refused::Changed { kept: None });
                }
                calls.rename(self.fd(), &draft.name, &self.name, How::Replace)?;
                draft.settled = true;
                self.synced(&draft, calls)?;
                return Ok(Saved::Done);
            }
            Err(e) => return Err(e.into()),
        }
        // The draft is under the name; what was there is under the
        // draft's hidden name. (What went in is looked at too, while the
        // exchange can still be undone.)
        if holds(&draft.name) && self.holds_draft(&self.name, &draft) {
            let _ = calls.unlink(self.fd(), &draft.name);
            draft.settled = true;
            self.synced(&draft, calls)?;
            return Ok(Saved::Done);
        }
        match self.undo(&mut draft, calls) {
            Ok(()) => Err(Refused::Changed { kept: None }),
            Err((displaced, back)) => Err(Refused::Unfinished { displaced, back, kept: None }),
        }
    }

    /// An exchange that put the wrong file out, or put the draft in
    /// written into, undone: the draft is
    /// removed when one last look finds its hidden name holding it again,
    /// as it was sealed. When the undo can't be made, the hidden name
    /// holds anything else after it (another file, or the draft written
    /// over in place), or the removal fails, that name is kept for good
    /// (another program's bytes may be under it), and is the error, with
    /// whether the undo was made. (The refusal is said as it is, synced or
    /// not.)
    fn undo(&self, draft: &mut Draft<'_>, calls: &dyn Calls) -> Result<(), (OsString, bool)> {
        calls.before(Step::Undo);
        let undone = calls.rename(self.fd(), &draft.name, &self.name, How::Exchange).is_ok();
        let removed = undone && draft.remove_own();
        // (Its name is the draft's no longer, removed or kept.)
        draft.settled = true;
        let _ = self.sync(calls);
        if removed { Ok(()) } else { Err((draft.name.clone(), undone)) }
    }

    /// Road c: the draft under the document's own name, `read` the file
    /// the window read (or last wrote), the original kept beside it as
    /// `second`, the name the card showed. When `second` is taken by
    /// then, refused (`SecondTaken`), and the panel opens again with the
    /// card naming the next free one. `next` gives the second names to
    /// try after it, in order, for where the original goes when another
    /// save took `second` while this one ran.
    pub fn replace_keeping(&self, mut draft: Draft<'_>, read: &Identity, second: &OsStr, next: &mut dyn Iterator<Item = OsString>, calls: &dyn Calls) -> Result<Saved, Refused> {
        // 1. Hard links and exchange, found out with two hidden files of
        // its own, before anything a person can see is made.
        if !self.keeps_beside(calls)? {
            return Err(Refused::CantKeep);
        }
        // 2. Still the file that was read, and a plain file.
        if !self.holds(&self.name, read) {
            return Err(Refused::Changed { kept: None });
        }
        // 3. (The draft is written and synced.)
        // 4. A hidden spare name pins the original from here on.
        let spare = hidden("original")?;
        match calls.link(self.fd(), &self.name, &spare) {
            Ok(()) => {}
            Err(e) if no_links(&e) => return Err(Refused::CantKeep),
            Err(e) => return Err(e.into()),
        }
        if !self.holds(&spare, read) {
            // (It only added a name to another file.)
            let _ = calls.unlink(self.fd(), &spare);
            return Err(Refused::Changed { kept: None });
        }
        let pin = Pin { entry: self, spare, read: *read, second: second.to_os_string() };
        // 5. The original's second name, the one the card showed. Taken
        // meanwhile, steps 7 and 8 all the same: while the original is
        // still under its own name, the card asks again; when another
        // program has replaced it there too, the original goes under the
        // next free second name a person can see, which is said.
        calls.before(Step::SecondName);
        match self.in_its_folder().and_then(|()| calls.link(self.fd(), &pin.spare, second).map_err(Refused::failed)) {
            Ok(()) => {}
            Err(Refused::Failed { error, .. }) if error.kind() == io::ErrorKind::AlreadyExists => {
                let (home, kept) = pin.let_go(next, calls);
                let _ = self.sync(calls);
                return Err(if home { Refused::SecondTaken } else { Refused::Changed { kept } });
            }
            Err(refused) => {
                let (_, kept) = pin.let_go(next, calls);
                let _ = self.sync(calls);
                return Err(match refused {
                    Refused::Failed { error, .. } => Refused::Failed { error, kept, put: None },
                    _ => Refused::Changed { kept },
                });
            }
        }
        // 6. The draft and the name exchanged, and what came out and what
        // went in checked.
        calls.before(Step::Put);
        let refusal = match self.in_its_folder().and_then(|()| self.unchanged(&mut draft)).and_then(|()| self.follow_mode(&mut draft, Some(Expected::File(read)), calls)) {
            Err(refused) => Some(refused),
            Ok(()) => match calls.rename(self.fd(), &draft.name, &self.name, How::Exchange) {
                Ok(()) if self.holds(&draft.name, read) && self.holds_draft(&self.name, &draft) => {
                    // (The original, still pinned by the spare name.)
                    let _ = calls.unlink(self.fd(), &draft.name);
                    draft.settled = true;
                    None
                }
                Ok(()) => Some(match self.undo(&mut draft, calls) {
                    Ok(()) => Refused::Changed { kept: None },
                    Err((displaced, back)) => Refused::Unfinished { displaced, back, kept: None },
                }),
                Err(e) => Some(Refused::failed(e)),
            },
        };
        // 7. The pin let go, on every road that reached step 4.
        calls.before(Step::LetGo);
        let (home, kept) = pin.let_go(next, calls);
        // 8. (Saved only once the names are synced: the new file is under
        // the name by now, so a sync that fails says where the original
        // is.)
        let synced = self.synced(&draft, calls);
        match (refusal, kept) {
            // The original back under its own name: nothing of this save
            // is there, whatever second name still holds it too.
            (None, _) if home => Err(Refused::Changed { kept: None }),
            // The new file no longer under the name (taken away, or
            // another program's put over it): no save, the original
            // where it is said.
            (None, Some(name)) if !self.holds_draft(&self.name, &draft) => Err(Refused::Changed { kept: Some(name) }),
            (None, Some(name)) => match synced {
                Ok(()) if name == second => Ok(Saved::Kept(name)),
                Ok(()) => Ok(Saved::KeptElsewhere(name)),
                Err(Refused::Failed { error, put, .. }) => Err(Refused::Failed { error, kept: Some(name), put }),
                Err(other) => Err(other),
            },
            // (Never: away from its own name, the original keeps a name.)
            (None, None) => Err(Refused::Changed { kept: None }),
            (Some(Refused::Changed { .. }), kept) => Err(Refused::Changed { kept }),
            (Some(Refused::Unfinished { displaced, back, .. }), kept) => Err(Refused::Unfinished { displaced, back, kept }),
            (Some(Refused::Failed { error, .. }), kept) => Err(Refused::Failed { error, kept, put: None }),
            (Some(other), _) => Err(other),
        }
    }

    /// Whether this folder can make hard links and exchange two names:
    /// tried with hidden files of StyledEdit's own, removed after.
    fn keeps_beside(&self, calls: &dyn Calls) -> io::Result<bool> {
        let (a, b, c) = (hidden("probe")?, hidden("probe")?, hidden("probe")?);
        let made = |name: &OsStr| -> io::Result<()> {
            let n = c_name(name)?;
            // SAFETY: an open folder and a C string, alive for the call.
            let fd = unsafe { libc::openat(self.dir.as_raw_fd(), n.as_ptr(), libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC, 0o600) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: a descriptor just opened.
            unsafe { libc::close(fd) };
            Ok(())
        };
        made(&a)?;
        let result = (|| {
            made(&b)?;
            match calls.rename(self.fd(), &a, &b, How::Exchange) {
                Ok(()) => {}
                Err(e) if unsupported(&e) => return Ok(false),
                Err(e) => return Err(e),
            }
            match calls.link(self.fd(), &a, &c) {
                Ok(()) => Ok(true),
                Err(e) if no_links(&e) => Ok(false),
                Err(e) => Err(e),
            }
        })();
        for name in [&a, &b, &c] {
            let _ = calls.unlink(self.fd(), name);
        }
        result
    }

    /// Put the draft under the requested name without checking what is there.
    pub fn put_in_place(&self, mut draft: Draft<'_>, calls: &dyn Calls) -> Result<Saved, Refused> {
        calls.before(Step::Put);
        self.in_its_folder()?;
        self.unchanged(&mut draft)?;
        self.follow_mode(&mut draft, None, calls)?;
        calls.rename(self.fd(), &draft.name, &self.name, How::Replace)?;
        draft.settled = true;
        self.synced(&draft, calls)?;
        Ok(Saved::Done)
    }

    /// The first of `names` that holds nothing now. None when a name
    /// can't be looked at (too long, the folder gone): those after it
    /// couldn't be either.
    pub fn first_free(&self, names: impl IntoIterator<Item = OsString>) -> Option<OsString> {
        for name in names.into_iter().take(NAMES_TRIED) {
            match self.look_at(&name) {
                Ok(Held::Nothing) => return Some(name),
                Ok(_) => {}
                Err(_) => return None,
            }
        }
        None
    }
}

/// The original of road c, pinned by a hidden spare name from step 4.
struct Pin<'e> {
    entry: &'e Entry,
    spare: OsString,
    read: Identity,
    second: OsString,
}

impl Pin<'_> {
    /// Step 7: the spare name is removed only once the original is found
    /// under a name a person can see: its own name, the second name, or
    /// a fresh second name (the first of `next` free), linked from the
    /// spare by a link that never replaces. Whether the original is under
    /// its own name then, and the second name that holds it (the second
    /// name it has, or, away from its own name, a fresh one, or the spare
    /// name when no other could be made).
    fn let_go(self, next: &mut dyn Iterator<Item = OsString>, calls: &dyn Calls) -> (bool, Option<OsString>) {
        let (e, fd) = (self.entry, self.entry.fd());
        let home = e.holds(&e.name, &self.read);
        let second = e.holds(&self.second, &self.read).then(|| self.second.clone());
        if home || second.is_some() {
            let _ = calls.unlink(fd, &self.spare);
            return (home, second);
        }
        for name in next.take(NAMES_TRIED) {
            match calls.link(fd, &self.spare, &name) {
                Ok(()) => {
                    let _ = calls.unlink(fd, &self.spare);
                    return (false, Some(name));
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(_) => break,
            }
        }
        (false, Some(self.spare))
    }
}

/// A document being written beside its name, under a hidden name.
pub struct Draft<'e> {
    entry: &'e Entry,
    name: OsString,
    file: File,
    /// Its own device and inode: what tells it from any other file.
    own: (u64, u64),
    /// Which file it is once sealed: written whole and synced.
    sealed: Option<Identity>,
    /// Its name is no longer the draft's to remove: put under the name,
    /// or holding another program's file.
    settled: bool,
}

impl Draft<'_> {
    /// The draft's initial name. A caller reporting a leftover file
    /// must still check that the name refers to the same file.
    pub fn path(&self) -> PathBuf {
        self.entry.folder.join(&self.name)
    }

    pub fn file(&self) -> &File {
        &self.file
    }

    /// Whether `id` is this draft: as it was sealed (nothing written
    /// into it since), or its own file before then.
    fn is(&self, id: &Identity) -> bool {
        self.sealed.map_or((id.dev, id.ino) == self.own, |sealed| *id == sealed)
    }

    /// Its hidden name removed, when one look finds it holding this
    /// draft (`is`): whether it was. The name is the draft's no longer
    /// either way.
    fn remove_own(&mut self) -> bool {
        self.settled = true;
        matches!(self.entry.look_at(&self.name), Ok(Held::File(id)) if self.is(&id)) && System.unlink(self.entry.fd(), &self.name).is_ok()
    }

    /// Its hidden name removed, once the file is under another name too:
    /// only a name of that file goes, whatever was written into it since.
    fn remove_extra_name(&mut self) {
        self.settled = true;
        if matches!(self.entry.look_at(&self.name), Ok(Held::File(id)) if (id.dev, id.ino) == self.own) {
            let _ = System.unlink(self.entry.fd(), &self.name);
        }
    }

    /// `bytes` written.
    pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        use std::io::Write as _;
        self.file.write_all(bytes)
    }

    /// Done: given `mode` (a replaced file's), once its attributes are
    /// set, and synced. Which file it is now. A mode that can't be set
    /// fails it, as the file put in place would not be to others what
    /// the one it replaces was. (A draft that will be given a mode is
    /// made `0600`, so it is never more open than that file meanwhile.)
    pub fn seal(&mut self, mode: Option<u32>) -> io::Result<Identity> {
        self.seal_with(mode, &System)
    }

    /// [`Draft::seal`], its mode set by `calls`.
    pub fn seal_with(&mut self, mode: Option<u32>, calls: &dyn Calls) -> io::Result<Identity> {
        if let Some(mode) = mode {
            calls.chmod(&self.file, mode)?;
        }
        self.file.sync_all()?;
        let identity = Identity::of(&self.file.metadata()?);
        self.sealed = Some(identity);
        Ok(identity)
    }
}

impl Drop for Draft<'_> {
    fn drop(&mut self) {
        if !self.settled {
            let _ = self.remove_own();
        }
    }
}

/// How many names are tried for a free one, at most.
pub const NAMES_TRIED: usize = 10_000;

/// The second names to try after `second`, the one the card showed:
/// those that follow it, or all of them from the first when it isn't one
/// of them (the card was shown in another language). At most
/// `NAMES_TRIED`.
pub fn second_names_after(name: &OsStr, second: &OsStr) -> impl Iterator<Item = OsString> + use<> {
    let at = second_names(name).take(NAMES_TRIED).position(|n| n == second);
    second_names(name).take(NAMES_TRIED).skip(at.map_or(0, |i| i + 1))
}

/// The names to try for a document's second name, in the person's
/// language: “STEM (original).EXT”, then “STEM (original 2).EXT” and on.
/// A name with no extension gets the words at its end.
pub fn second_names(name: &OsStr) -> impl Iterator<Item = OsString> + use<> {
    let path = Path::new(name);
    let (stem, ext) = match (path.file_stem(), path.extension()) {
        (Some(stem), Some(ext)) if !stem.is_empty() => (stem.to_os_string(), Some(ext.to_os_string())),
        _ => (name.to_os_string(), None),
    };
    (1..).map(move |n: u32| {
        let lossy = stem.to_string_lossy();
        let words = if n == 1 { crate::tr!("{} (original)", lossy) } else { crate::tr!("{} (original {})", lossy, n) };
        // (The stem's own bytes kept, whatever they are: only the words
        // are new.)
        let mut out = original_bytes(&lossy, &words, &stem);
        if let Some(ext) = &ext {
            out.push(".");
            out.push(ext);
        }
        out
    })
}

/// `words` with the stem as the person's name has it, byte for byte:
/// a stem that isn't UTF-8 was put in the words lossily.
fn original_bytes(lossy: &str, words: &str, stem: &OsStr) -> OsString {
    match words.find(lossy) {
        Some(at) if stem.to_str().is_none() => {
            let mut out = words.as_bytes()[..at].to_vec();
            out.extend_from_slice(stem.as_bytes());
            out.extend_from_slice(&words.as_bytes()[at + lossy.len()..]);
            OsString::from_vec(out)
        }
        _ => OsString::from(words),
    }
}

/// The names to try after a refused save for another name: “STEM 2.EXT”,
/// “STEM 3.EXT” and on.
pub fn next_names(name: &OsStr) -> impl Iterator<Item = OsString> + use<> {
    let path = Path::new(name);
    let (stem, ext) = match (path.file_stem(), path.extension()) {
        (Some(stem), Some(ext)) if !stem.is_empty() => (stem.to_os_string(), Some(ext.to_os_string())),
        _ => (name.to_os_string(), None),
    };
    (2..).map(move |n: u32| {
        let mut out = stem.clone();
        out.push(format!(" {n}"));
        if let Some(ext) = &ext {
            out.push(".");
            out.push(ext);
        }
        out
    })
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;

    /// The system's calls, but for those a test refuses as a file system
    /// without them would, and with another program's act before a step.
    #[derive(Default)]
    struct Test {
        /// Moves of these kinds fail as unsupported.
        no: Vec<How>,
        /// Hard links fail as unsupported.
        no_links: bool,
        /// Exchanges that work before the rest fail (an undo that can't be made).
        exchanges: Option<Cell<usize>>,
        /// Another program's acts, each before its step.
        act: RefCell<Vec<Act>>,
        /// Another program's acts, each right after the next exchange of
        /// the draft's name or move of it that refuses a taken name, made
        /// or failed.
        after_move: RefCell<Vec<Box<dyn FnOnce()>>>,
        /// What the folder's syncs answer, in turn (errno), before they
        /// work.
        syncs: RefCell<Vec<i32>>,
        /// Another program's acts, each while the next sync of a file (a
        /// draft, not the folder) runs.
        during_sync: RefCell<Vec<Box<dyn FnOnce()>>>,
    }

    type Act = (Step, Box<dyn FnOnce()>);

    impl Calls for Test {
        fn rename(&self, dir: BorrowedFd, from: &OsStr, to: &OsStr, how: How) -> io::Result<()> {
            let renamed = self.renamed(dir, from, to, how);
            if matches!(how, How::Exchange | How::NoReplace) && from.as_bytes().ends_with(b".saving") {
                let act = {
                    let mut acts = self.after_move.borrow_mut();
                    (!acts.is_empty()).then(|| acts.remove(0))
                };
                if let Some(act) = act {
                    act();
                }
            }
            renamed
        }

        fn link(&self, dir: BorrowedFd, from: &OsStr, to: &OsStr) -> io::Result<()> {
            if self.no_links {
                return Err(io::Error::from_raw_os_error(libc::EPERM));
            }
            System.link(dir, from, to)
        }

        fn unlink(&self, dir: BorrowedFd, name: &OsStr) -> io::Result<()> {
            System.unlink(dir, name)
        }

        fn fsync(&self, dir: BorrowedFd) -> io::Result<()> {
            // SAFETY: zeroes are a valid `stat`, filled in by the call.
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            // SAFETY: an open descriptor and a `stat` to fill.
            let file = unsafe { libc::fstat(dir.as_raw_fd(), &mut st) } == 0 && st.st_mode & libc::S_IFMT == libc::S_IFREG;
            let act = {
                let mut acts = self.during_sync.borrow_mut();
                (file && !acts.is_empty()).then(|| acts.remove(0))
            };
            if let Some(act) = act {
                act();
            }
            let mut syncs = self.syncs.borrow_mut();
            match syncs.is_empty() {
                true => System.fsync(dir),
                false => Err(io::Error::from_raw_os_error(syncs.remove(0))),
            }
        }

        fn before(&self, step: Step) {
            let mut act = self.act.borrow_mut();
            if let Some(at) = act.iter().position(|(s, _)| *s == step) {
                let (_, f) = act.remove(at);
                drop(act);
                f();
            }
        }
    }

    impl Test {
        fn renamed(&self, dir: BorrowedFd, from: &OsStr, to: &OsStr, how: How) -> io::Result<()> {
            if self.no.contains(&how) {
                return Err(io::Error::from_raw_os_error(libc::EINVAL));
            }
            if how == How::Exchange
                && let Some(left) = &self.exchanges
            {
                if left.get() == 0 {
                    return Err(io::Error::from_raw_os_error(libc::EIO));
                }
                left.set(left.get() - 1);
            }
            System.rename(dir, from, to, how)
        }

        fn before(mut self, step: Step, f: impl FnOnce() + 'static) -> Test {
            self.act.get_mut().push((step, Box::new(f)));
            self
        }

        /// And another program's `f` right after the next exchange of the
        /// draft's name or move of it that refuses a taken name, made or
        /// failed.
        fn after_move(mut self, f: impl FnOnce() + 'static) -> Test {
            self.after_move.get_mut().push(Box::new(f));
            self
        }

        fn syncs(self, errors: &[i32]) -> Test {
            Test { syncs: RefCell::new(errors.to_vec()), ..self }
        }

        fn during_sync(mut self, f: impl FnOnce() + 'static) -> Test {
            self.during_sync.get_mut().push(Box::new(f));
            self
        }
    }

    /// What the folder holds, by name, the save's hidden names among them.
    fn listed(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    /// `text` saved at `path` by `road`, its draft written as a save's.
    fn save(path: &Path, text: &str, road: impl FnOnce(&Entry, Draft<'_>) -> Result<Saved, Refused>) -> Result<Saved, Refused> {
        let entry = Entry::open(path).unwrap().expect("a name, not a link to nothing");
        let mut draft = entry.draft(0o644).unwrap();
        draft.write(text.as_bytes()).unwrap();
        draft.seal(None).unwrap();
        road(&entry, draft)
    }

    /// Another program's write at `path`: a new file moved over it, as
    /// editors save.
    fn theirs(path: &Path, text: &str) {
        let new = path.with_extension("theirs");
        std::fs::write(&new, text).unwrap();
        std::fs::rename(&new, path).unwrap();
    }

    fn identity(path: &Path) -> Identity {
        Identity::at(path).unwrap().expect("a plain file")
    }

    /// The save's draft in `folder`, under its hidden name.
    fn draft_in(folder: &Path) -> Option<PathBuf> {
        listed(folder).into_iter().find(|n| n.ends_with(".saving")).map(|n| folder.join(n))
    }

    /// Another program's bytes added to the file at `at`, in place.
    fn append(at: &Path) {
        use std::io::Write as _;
        std::fs::OpenOptions::new().append(true).open(at).unwrap().write_all(b" and theirs").unwrap();
    }

    /// A folder moved away while a save ran, and another made under its
    /// path, gets nothing on any road: each refuses as not found before
    /// it puts the draft, and the draft goes. Neither folder keeps a name
    /// of the save's but road c's second name, made before the move, which
    /// it says it kept. Before, the file went into the folder moved away,
    /// where no one looks for it.
    #[test]
    fn a_folder_moved_away_during_a_save_gets_nothing() {
        type Road = fn(&Entry, Draft<'_>, &Identity, &Test) -> Result<Saved, Refused>;
        let roads: [(&str, bool, Step, Option<How>, Road, &[&str]); 9] = [
            ("road a", true, Step::Put, None, |e, d, _, t| e.put_new(d, t), &[]),
            ("road a, several names", true, Step::Put, None, |e, d, _, t| e.put_new_first(d, [OsString::from("New 2.txt")], t).map(|_| Saved::Done), &[]),
            ("road b", false, Step::Put, None, |e, d, was, t| e.replace(d, was, t), &[]),
            ("road a, fallback", true, Step::Put, Some(How::NoReplace), |e, d, _, t| e.put_new(d, t), &[]),
            ("road a, several names, fallback", true, Step::Put, Some(How::NoReplace), |e, d, _, t| e.put_new_first(d, [OsString::from("New 2.txt")], t).map(|_| Saved::Done), &[]),
            ("road b, fallback", false, Step::Put, Some(How::Exchange), |e, d, was, t| e.replace(d, was, t), &[]),
            ("in place", false, Step::Put, None, |e, d, _, t| e.put_in_place(d, t), &[]),
            ("road c", false, Step::SecondName, None, |e, d, was, t| e.replace_keeping(d, was, OsStr::new("Notes (original).txt"), &mut std::iter::empty(), t), &[]),
            ("road c", false, Step::Put, None, |e, d, was, t| e.replace_keeping(d, was, OsStr::new("Notes (original).txt"), &mut std::iter::empty(), t), &["Notes (original).txt"]),
        ];
        for (road, new, step, fallback, go, kept) in roads {
            let scratch = tempfile::tempdir().unwrap();
            let (out, moved) = (scratch.path().join("out"), scratch.path().join("moved"));
            std::fs::create_dir(&out).unwrap();
            std::fs::write(out.join("Notes.txt"), "as read").unwrap();
            let was = identity(&out.join("Notes.txt"));
            let entry = if new { Entry::leaf(&out, OsStr::new("New.txt")).unwrap() } else { Entry::open(&out.join("Notes.txt")).unwrap().unwrap() };
            let mut draft = entry.draft(0o644).unwrap();
            draft.write(b"mine").unwrap();
            draft.seal(None).unwrap();
            let (o, m) = (out.clone(), moved.clone());
            let move_folder = move || {
                std::fs::rename(&o, &m).unwrap();
                std::fs::create_dir(&o).unwrap();
            };
            let test = match fallback {
                None => Test::default().before(step, move_folder),
                Some(how) => Test { no: vec![how], ..Test::default() }.after_move(move_folder),
            };
            let saved = go(&entry, draft, &was, &test);
            assert!(matches!(&saved, Err(Refused::Failed { error, .. }) if error.kind() == io::ErrorKind::NotFound), "{road}, before {step:?}: {saved:?}");
            let mut left: Vec<String> = kept.iter().map(|n| n.to_string()).chain(["Notes.txt".into()]).collect();
            left.sort();
            assert_eq!(listed(&moved), left, "{road}, before {step:?}: the save left a name in the folder moved away");
            assert_eq!(read(&moved.join("Notes.txt")), "as read", "{road}");
            assert_eq!(listed(&out), Vec::<String>::new(), "{road}, before {step:?}: the folder made under the old path got a name");
        }
    }

    /// A path whose link was pointed elsewhere while a save ran gets
    /// nothing: a link in its folder's path that now names another folder
    /// is refused as not found, and a link at its name that now leads to
    /// another file as changed. Both files stay as they were, and no draft
    /// is left. Before, the save went into the file the path led to when
    /// it was opened, though the path now opens another.
    #[test]
    fn an_opened_entry_refuses_a_path_that_leads_elsewhere_now() {
        type Road = fn(&Entry, Draft<'_>, &Identity, &Test) -> Result<Saved, Refused>;
        let roads: [(&str, Road); 2] = [("in place", |e, d, _, t| e.put_in_place(d, t)), ("road b", |e, d, was, t| e.replace(d, was, t))];
        for (road, go) in roads {
            for folder_link in [true, false] {
                let scratch = tempfile::tempdir().unwrap();
                let (a, b) = (scratch.path().join("A"), scratch.path().join("B"));
                for (folder, words) in [(&a, "in A"), (&b, "in B")] {
                    std::fs::create_dir(folder).unwrap();
                    std::fs::write(folder.join("Notes.txt"), words).unwrap();
                }
                std::fs::write(a.join("Other.txt"), "other").unwrap();
                // (“album”, a link to A, and the document album/Notes.txt
                // pointed at B; or “Link.txt”, a link to A/Notes.txt,
                // pointed at A/Other.txt.)
                let (link, first, then, path) = if folder_link {
                    let album = scratch.path().join("album");
                    (album.clone(), a.clone(), b.clone(), album.join("Notes.txt"))
                } else {
                    let link = scratch.path().join("Link.txt");
                    (link.clone(), a.join("Notes.txt"), a.join("Other.txt"), link)
                };
                std::os::unix::fs::symlink(&first, &link).unwrap();
                let was = identity(&a.join("Notes.txt"));
                let entry = Entry::open(&path).unwrap().unwrap();
                let mut draft = entry.draft(0o644).unwrap();
                draft.write(b"mine").unwrap();
                draft.seal(None).unwrap();
                let test = Test::default().before(Step::Put, move || {
                    std::fs::remove_file(&link).unwrap();
                    std::os::unix::fs::symlink(&then, &link).unwrap();
                });
                let saved = go(&entry, draft, &was, &test);
                let case = if folder_link { "a folder link pointed elsewhere" } else { "a link at the name pointed elsewhere" };
                if folder_link {
                    assert!(matches!(&saved, Err(Refused::Failed { error, .. }) if error.kind() == io::ErrorKind::NotFound), "{road}, {case}: {saved:?}");
                } else {
                    assert!(matches!(&saved, Err(Refused::Changed { kept: None })), "{road}, {case}: {saved:?}");
                }
                assert_eq!((read(&a.join("Notes.txt")).as_str(), read(&b.join("Notes.txt")).as_str()), ("in A", "in B"), "{road}, {case}: a file was replaced");
                assert_eq!(listed(&a), ["Notes.txt", "Other.txt"], "{road}, {case}: the draft was left");
            }
        }
    }

    /// A file whose permissions were tightened while a save ran keeps
    /// them: the file put under its name has the mode it has at the put,
    /// on every road that puts over a file, and on road b where the file
    /// system can't exchange names, tightened after the exchange was
    /// refused. A draft whose mode changed that then can't be synced is
    /// not put, as its mode might not outlast a crash. Before, the save
    /// put back the mode it read first, and a file made private was open
    /// to others again.
    #[test]
    fn a_mode_tightened_before_the_put_is_kept() {
        use std::os::unix::fs::PermissionsExt as _;
        type Road = fn(&Entry, Draft<'_>, &Identity, &Test) -> Result<Saved, Refused>;
        type Setup = fn(PathBuf) -> Test;
        fn tighten(at: &Path) {
            std::fs::set_permissions(at, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let at_put: Setup = |at| Test::default().before(Step::Put, move || tighten(&at));
        let roads: [(&str, Road, Setup); 4] = [
            ("in place", |e, d, _, t| e.put_in_place(d, t), at_put),
            ("road b", |e, d, was, t| e.replace(d, was, t), at_put),
            ("road c", |e, d, was, t| e.replace_keeping(d, was, OsStr::new("Notes (original).txt"), &mut std::iter::empty(), t), at_put),
            ("road b, no exchange", |e, d, was, t| e.replace(d, was, t), |at| Test { no: vec![How::Exchange], ..Test::default() }.after_move(move || tighten(&at))),
        ];
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        // (Notes.txt at 0644, and a draft of “mine” sealed with that.)
        let made = |dir: &Path| {
            let path = dir.join("Notes.txt");
            std::fs::write(&path, "as read").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            path
        };
        for (road, go, test) in roads {
            let scratch = tempfile::tempdir().unwrap();
            let path = made(scratch.path());
            let was = identity(&path);
            let entry = Entry::open(&path).unwrap().unwrap();
            let first = entry.mode().unwrap();
            assert_eq!(first, Some(0o644), "{road}");
            let mut draft = entry.draft(0o600).unwrap();
            draft.write(b"mine").unwrap();
            draft.seal(first).unwrap();
            let saved = go(&entry, draft, &was, &test(path.clone()));
            assert!(saved.is_ok(), "{road}: {saved:?}");
            assert_eq!(read(&path), "mine", "{road}");
            assert_eq!(mode(&path), 0o600, "{road}: the save put back the mode it read first");
        }
        let scratch = tempfile::tempdir().unwrap();
        let path = made(scratch.path());
        let entry = Entry::open(&path).unwrap().unwrap();
        let mut draft = entry.draft(0o600).unwrap();
        draft.write(b"mine").unwrap();
        draft.seal(Some(0o644)).unwrap();
        let unsynced = at_put(path.clone()).syncs(&[libc::EIO]);
        let saved = entry.put_in_place(draft, &unsynced);
        assert!(matches!(&saved, Err(Refused::Failed { error, put: None, .. }) if error.raw_os_error() == Some(libc::EIO)), "a draft whose new mode couldn't be synced: {saved:?}");
        assert_eq!((read(&path).as_str(), mode(&path)), ("as read", 0o600), "a draft whose new mode couldn't be synced was put");
        assert_eq!(listed(scratch.path()), ["Notes.txt"], "the draft was left");
    }

    /// A save over a file another program replaced as it ran takes no
    /// mode from that program's file: where the exchange can't be undone
    /// and the draft stays under the name, it is as private as the file
    /// the save read. Before, it took the other file's mode, and was open
    /// to others.
    #[test]
    fn a_late_mode_comes_only_from_the_file_read() {
        use std::os::unix::fs::PermissionsExt as _;
        type Road = fn(&Entry, Draft<'_>, &Identity, &Test) -> Result<Saved, Refused>;
        // (Road c's look at what the folder can do takes one exchange.)
        let roads: [(&str, Road, usize); 2] =
            [("road b", |e, d, was, t| e.replace(d, was, t), 1), ("road c", |e, d, was, t| e.replace_keeping(d, was, OsStr::new("Notes (original).txt"), &mut std::iter::empty(), t), 2)];
        for (road, go, exchanges) in roads {
            let scratch = tempfile::tempdir().unwrap();
            let path = scratch.path().join("Notes.txt");
            std::fs::write(&path, "as read").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            let was = identity(&path);
            let entry = Entry::open(&path).unwrap().unwrap();
            let mut draft = entry.draft(0o600).unwrap();
            draft.write(b"mine").unwrap();
            draft.seal(entry.mode().unwrap()).unwrap();
            let at = path.clone();
            let stuck = Test { exchanges: Some(Cell::new(exchanges)), ..Test::default() }.before(Step::Put, move || {
                theirs(&at, "theirs");
                std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o644)).unwrap();
            });
            let saved = go(&entry, draft, &was, &stuck);
            assert!(matches!(saved, Err(Refused::Unfinished { .. })), "{road}: {saved:?}");
            assert_eq!(read(&path), "mine", "{road}");
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777, 0o600, "{road}: the draft took the mode of another program's file");
        }
    }

    /// A save that gives its draft a late mode syncs it, which can take a
    /// while, and looks again after that sync: a folder moved aside
    /// meanwhile gets nothing on any road (road c keeps the original
    /// under its second name too, as after any refusal once that name is
    /// made), and on road b where names can't be exchanged, another
    /// program's file put at the name meanwhile is not replaced. Before,
    /// the save put the draft into the folder moved and said it was saved
    /// at the old path, or replaced the other program's file.
    #[test]
    fn a_folder_moved_during_a_late_sync_gets_nothing() {
        use std::os::unix::fs::PermissionsExt as _;
        type Road = fn(&Entry, Draft<'_>, &Identity, &Test) -> Result<Saved, Refused>;
        let tighten = |at: &Path| std::fs::set_permissions(at, std::fs::Permissions::from_mode(0o600)).unwrap();
        let roads: [(&str, Road, &[&str]); 3] = [
            ("in place", |e, d, _, t| e.put_in_place(d, t), &["Notes.txt"]),
            ("road b", |e, d, was, t| e.replace(d, was, t), &["Notes.txt"]),
            ("road c", |e, d, was, t| e.replace_keeping(d, was, OsStr::new("Notes (original).txt"), &mut std::iter::empty(), t), &["Notes (original).txt", "Notes.txt"]),
        ];
        // (Notes.txt at 0644, in a folder of its own, and a draft of “mine”
        // sealed with that.)
        let made = |scratch: &Path| {
            let (folder, aside) = (scratch.join("Notes"), scratch.join("Aside"));
            std::fs::create_dir(&folder).unwrap();
            let path = folder.join("Notes.txt");
            std::fs::write(&path, "as read").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            (folder, aside, path)
        };
        for (road, go, left) in roads {
            let scratch = tempfile::tempdir().unwrap();
            let (folder, aside, path) = made(scratch.path());
            let was = identity(&path);
            let entry = Entry::open(&path).unwrap().unwrap();
            let mut draft = entry.draft(0o600).unwrap();
            draft.write(b"mine").unwrap();
            draft.seal(Some(0o644)).unwrap();
            let (at, from, to) = (path.clone(), folder.clone(), aside.clone());
            let moved = Test::default().before(Step::Put, move || tighten(&at)).during_sync(move || std::fs::rename(&from, &to).unwrap());
            let saved = go(&entry, draft, &was, &moved);
            assert!(saved.is_err(), "{road}: the save went into the folder moved aside: {saved:?}");
            assert_eq!(listed(&aside), left, "{road}: the draft was left");
            for name in left {
                assert_eq!(read(&aside.join(name)), "as read", "{road}: {name}");
            }
            assert!(!folder.exists(), "{road}");
        }
        let scratch = tempfile::tempdir().unwrap();
        let (_, _, path) = made(scratch.path());
        let was = identity(&path);
        let entry = Entry::open(&path).unwrap().unwrap();
        let mut draft = entry.draft(0o600).unwrap();
        draft.write(b"mine").unwrap();
        draft.seal(Some(0o644)).unwrap();
        let (at, at_too) = (path.clone(), path.clone());
        let replaced = Test { no: vec![How::Exchange], ..Test::default() }.after_move(move || tighten(&at)).during_sync(move || theirs(&at_too, "theirs"));
        let saved = entry.replace(draft, &was, &replaced);
        assert!(matches!(saved, Err(Refused::Changed { kept: None })), "road b, no exchange: {saved:?}");
        assert_eq!(read(&path), "theirs", "road b, no exchange: another program's file was replaced");
        assert_eq!(listed(path.parent().unwrap()), ["Notes.txt"], "road b, no exchange: the draft was left");
    }

    /// A mode tightened again while the save syncs the mode it gave its
    /// draft is followed too, on every road: the file put under the name
    /// has the mode it has at the put. A mode that changes again after
    /// every sync refuses the put, and the name is left as it was. Before,
    /// the draft kept the mode read before that sync, and a file its owner
    /// had just made private went in open to its group.
    #[test]
    fn a_mode_tightened_again_during_its_sync_is_kept() {
        use std::os::unix::fs::PermissionsExt as _;
        type Road = fn(&Entry, Draft<'_>, &Identity, &Test) -> Result<Saved, Refused>;
        fn set(at: &Path, mode: u32) {
            std::fs::set_permissions(at, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        // (Notes.txt at 0644, and a draft of “mine” sealed with that.)
        fn sealed(entry: &Entry) -> Draft<'_> {
            let mut draft = entry.draft(0o600).unwrap();
            draft.write(b"mine").unwrap();
            draft.seal(Some(0o644)).unwrap();
            draft
        }
        let made = |dir: &Path| {
            let path = dir.join("Notes.txt");
            std::fs::write(&path, "as read").unwrap();
            set(&path, 0o644);
            path
        };
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        let roads: [(&str, Road); 3] = [
            ("in place", |e, d, _, t| e.put_in_place(d, t)),
            ("road b", |e, d, was, t| e.replace(d, was, t)),
            ("road c", |e, d, was, t| e.replace_keeping(d, was, OsStr::new("Notes (original).txt"), &mut std::iter::empty(), t)),
        ];
        for (road, go) in roads {
            let scratch = tempfile::tempdir().unwrap();
            let path = made(scratch.path());
            let was = identity(&path);
            let entry = Entry::open(&path).unwrap().unwrap();
            let (at, again) = (path.clone(), path.clone());
            let twice = Test::default().before(Step::Put, move || set(&at, 0o640)).during_sync(move || set(&again, 0o600));
            let saved = go(&entry, sealed(&entry), &was, &twice);
            assert!(saved.is_ok(), "{road}: {saved:?}");
            assert_eq!(read(&path), "mine", "{road}");
            assert_eq!(mode(&path), 0o600, "{road}: the draft kept the mode read before its sync");
        }
        let scratch = tempfile::tempdir().unwrap();
        let path = made(scratch.path());
        let entry = Entry::open(&path).unwrap().unwrap();
        let mut moving = Test::default().before(Step::Put, {
            let at = path.clone();
            move || set(&at, 0o640)
        });
        for to in [0o600, 0o640, 0o600] {
            let at = path.clone();
            moving = moving.during_sync(move || set(&at, to));
        }
        let saved = entry.put_in_place(sealed(&entry), &moving);
        assert!(matches!(&saved, Err(Refused::Failed { error, put: None, .. }) if error.raw_os_error() == Some(libc::EAGAIN)), "a mode that changed after every sync: {saved:?}");
        assert_eq!(read(&path), "as read");
        assert_eq!(listed(scratch.path()), ["Notes.txt"], "the draft was left");
    }

    /// A folder its owner can write and search but not list (0300) takes
    /// a save, of a new file and over a file there. (Its names can't be
    /// synced: no descriptor that can sync a folder opens without reading
    /// it.) Before, the folder couldn't be opened, and nothing could be
    /// saved there.
    #[test]
    fn a_folder_that_can_be_written_but_not_listed_takes_a_save() {
        use std::os::unix::fs::PermissionsExt as _;
        /// The folder opened again, however the test ends.
        struct Shut<'a>(&'a Path);
        impl Drop for Shut<'_> {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        // SAFETY: no arguments, and it can't fail.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("not run: root can list any folder");
            return;
        }
        let scratch = tempfile::tempdir().unwrap();
        let shut = scratch.path().join("Shut");
        std::fs::create_dir(&shut).unwrap();
        let path = shut.join("Notes.txt");
        std::fs::write(&path, "as read").unwrap();
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o300)).unwrap();
        let _open_after = Shut(&shut);
        let entry = Entry::leaf(&shut, OsStr::new("New.txt")).expect("a folder that can't be listed couldn't take a new file");
        let mut draft = entry.draft(0o666).unwrap();
        draft.write(b"new").unwrap();
        draft.seal(None).unwrap();
        let saved = entry.put_new(draft, &System);
        assert!(saved.is_ok(), "a new file: {saved:?}");
        assert_eq!(read(&shut.join("New.txt")), "new");
        let was = identity(&path);
        let entry = Entry::open(&path).expect("a folder that can't be listed couldn't take a save").unwrap();
        let mut draft = entry.draft(0o600).unwrap();
        draft.write(b"mine").unwrap();
        draft.seal(entry.mode().unwrap()).unwrap();
        let saved = entry.replace(draft, &was, &System);
        assert!(saved.is_ok(), "over a file: {saved:?}");
        assert_eq!(read(&path), "mine");
    }

    /// Road a never writes over a file: one made at the name meanwhile
    /// is left as it is and the save refused (the panel then asks whether
    /// to replace it). Where the move that refuses a taken name is missing
    /// a hard link stands in; where both are, nothing is made. A save
    /// leaves no name of its own behind.
    #[test]
    fn a_new_name_is_never_written_over() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Notes.txt");
        let at = path.clone();
        let taken = Test::default().before(Step::Put, move || std::fs::write(&at, "theirs").unwrap());
        assert!(matches!(save(&path, "mine", |e, d| e.put_new(d, &taken)), Err(Refused::Taken)));
        assert_eq!(read(&path), "theirs");
        assert_eq!(listed(dir.path()), ["Notes.txt"]);
        std::fs::remove_file(&path).unwrap();
        let linked = Test { no: vec![How::NoReplace], ..Test::default() };
        assert!(matches!(save(&path, "mine", |e, d| e.put_new(d, &linked)), Ok(Saved::Done)));
        assert_eq!(read(&path), "mine");
        assert_eq!(listed(dir.path()), ["Notes.txt"]);
        let other = dir.path().join("Other.txt");
        let neither = Test { no: vec![How::NoReplace], no_links: true, ..Test::default() };
        assert!(matches!(save(&other, "mine", |e, d| e.put_new(d, &neither)), Err(Refused::NoSafeNew)));
        assert_eq!(listed(dir.path()), ["Notes.txt"]);
    }

    /// A file put under its name is saved only once its folder is synced:
    /// a sync broken in on by a signal is made again, a sync that fails
    /// fails the save (the file is there, but not for sure), and where the
    /// file system can't sync a folder at all the save is done. Before,
    /// the sync's answer was never read, and a failed one was a save.
    #[test]
    fn a_save_is_done_only_once_its_folder_is_synced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Notes.txt");
        let failed = Test::default().syncs(&[libc::EINTR, libc::EIO]);
        let Err(Refused::Failed { error, kept: None, .. }) = save(&path, "mine", |e, d| e.put_new(d, &failed)) else { panic!("a failed sync was a save") };
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
        assert!(failed.syncs.borrow().is_empty(), "the sync a signal broke in on wasn't made again");
        assert_eq!(read(&path), "mine");
        let none = Test::default().syncs(&[libc::EINVAL]);
        assert!(matches!(save(&path, "again", |e, d| e.put_in_place(d, &none)), Ok(Saved::Done)));
        // Road c: the original is said where it is.
        let second = second_names(OsStr::new("Notes.txt")).next().unwrap();
        let read_as = identity(&path);
        let failed = Test::default().syncs(&[libc::EIO]);
        let Err(Refused::Failed { kept: Some(kept), .. }) = save(&path, "new", |e, d| e.replace_keeping(d, &read_as, &second, &mut std::iter::empty(), &failed)) else {
            panic!("a failed sync was a save, or didn't say where the original is")
        };
        assert_eq!((kept.as_os_str(), read(&dir.path().join(&second)).as_str()), (second.as_os_str(), "again"));
    }

    /// Road b replaces only the file the person was asked about. Another
    /// file put at the name after the question comes back to it and the
    /// save is refused; when that can't be undone, the other file stays,
    /// under the name the save says, and so does whatever the undo left
    /// under that name, said as an undo that was made. A new file another
    /// program wrote into as it went in comes out again, and is kept and
    /// said; a draft another program wrote into is never removed. Through
    /// a link, the file it leads to is replaced and the link stays.
    #[test]
    fn a_replace_puts_back_a_file_that_changed_after_the_question() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Plan.txt");
        std::fs::write(&path, "asked about").unwrap();
        let asked = identity(&path);
        let at = path.clone();
        let changed = Test::default().before(Step::Put, move || theirs(&at, "theirs"));
        assert!(matches!(save(&path, "mine", |e, d| e.replace(d, &asked, &changed)), Err(Refused::Changed { kept: None })));
        assert_eq!(read(&path), "theirs");
        assert_eq!(listed(dir.path()), ["Plan.txt"]);
        // The undo refused: the other program's file is kept, and named.
        let asked = identity(&path);
        let at = path.clone();
        let stuck = Test { exchanges: Some(Cell::new(1)), ..Test::default() }.before(Step::Put, move || theirs(&at, "theirs again"));
        let Err(Refused::Unfinished { displaced, back: false, .. }) = save(&path, "mine", |e, d| e.replace(d, &asked, &stuck)) else { panic!("an exchange that couldn't be undone wasn't said") };
        assert_eq!(read(&dir.path().join(&displaced)), "theirs again");
        assert_eq!(read(&path), "mine");
        std::fs::remove_file(dir.path().join(&displaced)).unwrap();
        // A third program's file put at the name before the undo: the
        // second program's file comes back to the name, and the third's
        // is kept, under the name the save says.
        std::fs::write(&path, "asked about").unwrap();
        let asked = identity(&path);
        let (at, at_too) = (path.clone(), path.clone());
        let third = Test::default().before(Step::Put, move || theirs(&at, "second")).before(Step::Undo, move || theirs(&at_too, "third"));
        let Err(Refused::Unfinished { displaced, back: true, .. }) = save(&path, "mine", |e, d| e.replace(d, &asked, &third)) else { panic!("a third file at the undo wasn't said") };
        assert_eq!((read(&path), read(&dir.path().join(&displaced))), ("second".into(), "third".into()));
        std::fs::remove_file(dir.path().join(&displaced)).unwrap();
        // A third program's bytes written into the new file, under the
        // name, before the undo: kept too, not removed as the save's.
        std::fs::write(&path, "asked about").unwrap();
        let asked = identity(&path);
        let (at, at_too) = (path.clone(), path.clone());
        let written = Test::default().before(Step::Put, move || theirs(&at, "second")).before(Step::Undo, move || std::fs::write(&at_too, "third writer").unwrap());
        let Err(Refused::Unfinished { displaced, back: true, .. }) = save(&path, "mine", |e, d| e.replace(d, &asked, &written)) else { panic!("a draft written into before the undo wasn't said") };
        assert_eq!((read(&path), read(&dir.path().join(&displaced))), ("second".into(), "third writer".into()));
        std::fs::remove_file(dir.path().join(&displaced)).unwrap();
        // The exchange failing, and another program writing into the
        // draft after the save looked at it: the draft isn't removed with
        // their bytes in it.
        let asked = identity(&path);
        let folder = dir.path().to_owned();
        let failing = Test { exchanges: Some(Cell::new(0)), ..Test::default() }.after_move(move || append(&draft_in(&folder).unwrap()));
        assert!(matches!(save(&path, "mine", |e, d| e.replace(d, &asked, &failing)), Err(Refused::Failed { .. })));
        let left = draft_in(dir.path()).expect("a draft written into was removed");
        assert_eq!((read(&path), read(&left)), ("second".into(), "mine and theirs".into()));
        std::fs::remove_file(&left).unwrap();
        // Another program's bytes written into the new file as it went in:
        // the exchange undone, the file asked about back under the name,
        // and the new file with their bytes kept and said.
        let asked = identity(&path);
        let at = path.clone();
        let written = Test::default().after_move(move || append(&at));
        let Err(Refused::Unfinished { displaced, back: true, .. }) = save(&path, "mine", |e, d| e.replace(d, &asked, &written)) else { panic!("a new file written into as it went in was the save") };
        assert_eq!((read(&path), read(&dir.path().join(&displaced))), ("second".into(), "mine and theirs".into()));
        std::fs::remove_file(dir.path().join(&displaced)).unwrap();
        // Changed after the question where there is no exchange: refused,
        // theirs as it is.
        let asked = identity(&path);
        let at = path.clone();
        let plain = Test { no: vec![How::Exchange], ..Test::default() }.before(Step::Put, move || theirs(&at, "theirs plainly"));
        assert!(matches!(save(&path, "mine", |e, d| e.replace(d, &asked, &plain)), Err(Refused::Changed { kept: None })));
        assert_eq!(read(&path), "theirs plainly");
        assert_eq!(listed(dir.path()), ["Plan.txt"]);
        // Asked about and still there: replaced, also with no exchange.
        let link = dir.path().join("Link.txt");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        for calls in [Test::default(), Test { no: vec![How::Exchange], ..Test::default() }] {
            let asked = identity(&path);
            assert!(matches!(save(&link, "replaced", |e, d| e.replace(d, &asked, &calls)), Ok(Saved::Done)));
            assert_eq!(read(&path), "replaced");
            assert!(link.is_symlink());
            assert_eq!(listed(dir.path()), ["Link.txt", "Plan.txt"]);
            std::fs::write(&path, "again").unwrap();
        }
    }

    /// Road c is no save when the original is back under its own name by
    /// the time it lets go of it: another program moved the second name
    /// over the new file, or linked the original there again with the
    /// second name still holding it. Nor when the new file is no longer
    /// under the name then as it was written (removed, another file moved
    /// over it, or other bytes written into it, then or as it went in):
    /// where the original is kept is said, and the new file written into
    /// as it went in comes out again and is kept and said too. Before, the
    /// first was said as kept under the second name, the second as saved,
    /// and the last four as saved with the original kept.
    #[test]
    fn the_original_back_under_its_own_name_is_no_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Trip plan.txt");
        // (Made once: the run's language is set by the first window test,
        // which can run beside this one.)
        let names: Vec<OsString> = second_names(OsStr::new("Trip plan.txt")).take(8).collect();
        let second = names[0].clone();
        let keeping = |calls: &Test| {
            let read = identity(&path);
            save(&path, "new", |e, d| e.replace_keeping(d, &read, &second, &mut names[1..].iter().cloned(), calls))
        };
        // The second name moved over the new file.
        std::fs::write(&path, "original").unwrap();
        let (from, to) = (dir.path().join(&second), path.clone());
        let moved = Test::default().before(Step::LetGo, move || std::fs::rename(&from, &to).unwrap());
        assert!(matches!(keeping(&moved), Err(Refused::Changed { kept: None })));
        assert_eq!(read(&path), "original");
        assert_eq!(listed(dir.path()), ["Trip plan.txt"]);
        // The original linked under its own name again, the second name
        // still holding it.
        let (from, to, spare) = (dir.path().join(&second), path.clone(), dir.path().join("spare"));
        let linked = Test::default().before(Step::LetGo, move || {
            std::fs::hard_link(&from, &spare).unwrap();
            std::fs::rename(&spare, &to).unwrap();
        });
        assert!(matches!(keeping(&linked), Err(Refused::Changed { kept: None })));
        assert_eq!((read(&path), read(&dir.path().join(&second))), ("original".into(), "original".into()));
        // The new file taken from the name, another program's moved over
        // it, or other bytes written into it, before the save let go of
        // the original.
        for how in ["removed", "moved over", "written in place"] {
            std::fs::remove_file(dir.path().join(&second)).unwrap();
            std::fs::write(&path, "original").unwrap();
            let at = path.clone();
            let gone = Test::default().before(Step::LetGo, move || match how {
                "removed" => std::fs::remove_file(&at).unwrap(),
                "moved over" => theirs(&at, "theirs"),
                _ => std::fs::write(&at, "theirs, in place").unwrap(),
            });
            assert!(matches!(keeping(&gone), Err(Refused::Changed { kept: Some(n) }) if n == second), "{how}");
            assert_eq!(read(&dir.path().join(&second)), "original", "{how}");
        }
        // Other bytes written into the new file as it went in.
        std::fs::remove_file(dir.path().join(&second)).unwrap();
        std::fs::write(&path, "original").unwrap();
        let at = path.clone();
        let written = Test::default().after_move(move || append(&at));
        let Err(Refused::Unfinished { displaced, back: true, kept: Some(kept) }) = keeping(&written) else { panic!("a new file written into as it went in was the save") };
        assert_eq!(kept, second);
        assert_eq!((read(&path), read(&dir.path().join(&second)), read(&dir.path().join(&displaced))), ("original".into(), "original".into(), "new and theirs".into()));
        let mut left: Vec<String> = [displaced, second.clone(), "Trip plan.txt".into()].into_iter().map(|n| n.into_string().unwrap()).collect();
        left.sort();
        assert_eq!(listed(dir.path()), left);
    }

    /// Road c puts the new file under the document's own name only with
    /// the original kept beside it under a second name: the one the
    /// question named, or, when another save took that while this one
    /// ran, the next, which is said. A second name taken before, a file
    /// that changed, or a folder that can't keep both, refuse the save with
    /// the original where it was. No name of its own is left behind.
    #[test]
    fn the_original_is_kept_beside_its_own_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Trip plan.txt");
        // (The person's language's: German's in a German desktop. Made
        // once: the run's language is set by the first window test, which
        // can run beside this one.)
        let names: Vec<String> = second_names(OsStr::new("Trip plan.txt")).take(8).map(|n| n.into_string().unwrap()).collect();
        let second = OsString::from(&names[0]);
        let next = || names[1..].iter().map(OsString::from);
        let keeping = |calls: &Test| {
            let read = identity(&path);
            save(&path, "new", |e, d| e.replace_keeping(d, &read, &second, &mut next(), calls))
        };
        std::fs::write(&path, "original").unwrap();
        assert!(matches!(keeping(&Test::default()), Ok(Saved::Kept(n)) if n == second));
        assert_eq!((read(&path), read(&dir.path().join(&second))), ("new".into(), "original".into()));
        assert_eq!(listed(dir.path()), [names[0].as_str(), "Trip plan.txt"]);
        // The second name taken before the original got it.
        std::fs::remove_file(dir.path().join(&second)).unwrap();
        std::fs::write(&path, "original").unwrap();
        let at = dir.path().join(&second);
        let taken = Test::default().before(Step::SecondName, move || std::fs::write(&at, "theirs").unwrap());
        assert!(matches!(keeping(&taken), Err(Refused::SecondTaken)));
        assert_eq!((read(&path), read(&dir.path().join(&second))), ("original".into(), "theirs".into()));
        // Taken from it before the save let go of the original: the next.
        let at = dir.path().join(&second);
        let moved = Test::default().before(Step::LetGo, move || theirs(&at, "theirs too"));
        std::fs::remove_file(dir.path().join(&second)).unwrap();
        let Ok(Saved::KeptElsewhere(elsewhere)) = keeping(&moved) else { panic!("the original's other name wasn't said") };
        assert_eq!(elsewhere, names[1].as_str());
        assert_eq!(read(&dir.path().join(&elsewhere)), "original");
        assert_eq!(listed(dir.path()), [names[1].as_str(), names[0].as_str(), "Trip plan.txt"]);
        // Changed by another program once the original had its second name.
        for name in &names[..2] {
            std::fs::remove_file(dir.path().join(name)).unwrap();
        }
        std::fs::write(&path, "original").unwrap();
        let at = path.clone();
        let changed = Test::default().before(Step::Put, move || theirs(&at, "theirs"));
        assert!(matches!(keeping(&changed), Err(Refused::Changed { kept: Some(n) }) if n == second));
        assert_eq!((read(&path), read(&dir.path().join(&second))), ("theirs".into(), "original".into()));
        // No hard links here: nothing is made.
        std::fs::remove_file(dir.path().join(&second)).unwrap();
        assert!(matches!(keeping(&Test { no_links: true, ..Test::default() }), Err(Refused::CantKeep)));
        assert_eq!(listed(dir.path()), ["Trip plan.txt"]);
        // The second name taken and the file replaced, both before the
        // original got its second name: the original goes under the next,
        // which is said, and nothing hidden is left. Before, it was left
        // under a hidden name nobody was told of.
        std::fs::write(&path, "original").unwrap();
        let (at, primary) = (dir.path().join(&second), path.clone());
        let both = Test::default().before(Step::SecondName, move || {
            std::fs::write(&at, "theirs").unwrap();
            theirs(&primary, "theirs too");
        });
        let Err(Refused::Changed { kept: Some(kept) }) = keeping(&both) else { panic!("where the original went wasn't said") };
        assert_eq!(kept, names[1].as_str());
        assert_eq!((read(&path), read(&dir.path().join(&kept))), ("theirs too".into(), "original".into()));
        assert_eq!(listed(dir.path()), [names[1].as_str(), names[0].as_str(), "Trip plan.txt"]);
        for name in &names[..2] {
            std::fs::remove_file(dir.path().join(name)).unwrap();
        }
        // Replaced as the draft went in, the undo refused, and the
        // original's second name taken over before the pin was let go:
        // both are said, the other program's file and the original, under
        // the next second name.
        std::fs::write(&path, "original").unwrap();
        let (at, at_second) = (path.clone(), dir.path().join(&second));
        let stuck = Test { exchanges: Some(Cell::new(2)), ..Test::default() }.before(Step::Put, move || theirs(&at, "theirs")).before(Step::LetGo, move || theirs(&at_second, "theirs too"));
        let Err(Refused::Unfinished { displaced, back: false, kept: Some(kept) }) = keeping(&stuck) else { panic!("an undo refused in road c didn't say both names") };
        assert_eq!(kept, names[1].as_str());
        assert_eq!((read(&dir.path().join(&displaced)), read(&dir.path().join(&kept))), ("theirs".into(), "original".into()));
        assert_eq!((read(&path), read(&dir.path().join(&second))), ("new".into(), "theirs too".into()));
    }

    /// No road puts a draft under a name once another program has written
    /// into it, or put another file at its hidden name, after the save
    /// sealed it, before the road's move or, where the file system
    /// refused that, before its fallback: the save fails, the name holds
    /// what it held, and their bytes stay under the hidden name. Before,
    /// the draft went under the name with their bytes in it, as the save.
    #[test]
    fn a_draft_changed_before_it_goes_in_is_no_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Plan.txt");
        // (Made once: the run's language is set by the first window test,
        // which can run beside this one.)
        let names: Vec<OsString> = second_names(OsStr::new("Plan.txt")).take(2).collect();
        for road in ["a", "a, linked", "b", "b, no exchange", "c", "d", "d, moved over"] {
            if !road.starts_with('a') {
                std::fs::write(&path, "theirs before").unwrap();
            }
            let folder = dir.path().to_owned();
            let no = match road {
                "a, linked" => vec![How::NoReplace],
                "b, no exchange" => vec![How::Exchange],
                _ => vec![],
            };
            let changed = move || match road {
                "d, moved over" => theirs(&draft_in(&folder).unwrap(), "theirs at the draft"),
                _ => append(&draft_in(&folder).unwrap()),
            };
            // (A fallback's draft changed once the first move is refused.)
            let calls = match road {
                "a, linked" | "b, no exchange" => Test { no, ..Test::default() }.after_move(changed),
                _ => Test { no, ..Test::default() }.before(Step::Put, changed),
            };
            let there = Identity::at(&path).unwrap();
            let done = save(&path, "mine", |e, d| match road {
                "a" | "a, linked" => e.put_new(d, &calls),
                "b" | "b, no exchange" => e.replace(d, &there.unwrap(), &calls),
                "c" => e.replace_keeping(d, &there.unwrap(), &names[0], &mut names[1..].iter().cloned(), &calls),
                _ => e.put_in_place(d, &calls),
            });
            let kept = (road == "c").then(|| names[0].clone());
            assert!(matches!(&done, Err(Refused::Failed { put: None, kept: k, .. }) if *k == kept), "{road}: {done:?}");
            let draft = draft_in(dir.path()).unwrap_or_else(|| panic!("{road}: their bytes were removed"));
            let theirs = if road == "d, moved over" { "theirs at the draft" } else { "mine and theirs" };
            assert_eq!(read(&draft), theirs, "{road}");
            std::fs::remove_file(&draft).unwrap();
            if let Some(kept) = kept {
                std::fs::remove_file(dir.path().join(kept)).unwrap();
            }
            match road.starts_with('a') {
                true => assert_eq!(listed(dir.path()), Vec::<String>::new(), "{road}"),
                false => {
                    assert_eq!((listed(dir.path()), read(&path)), (vec!["Plan.txt".to_owned()], "theirs before".to_owned()), "{road}");
                    std::fs::remove_file(&path).unwrap();
                }
            }
        }
    }

    /// The second names are in the person's language, and a question
    /// shown in another (English, before the desktop's language changed)
    /// leads to the first of them: the names after it are found. Before,
    /// the search for the English name among German ones never ended.
    #[test]
    fn the_names_after_a_question_in_another_language_are_found() {
        crate::test_language::in_language("de", || {
            let name = OsStr::new("Trip plan.txt");
            let german = ["Trip plan (Original).txt", "Trip plan (Original 2).txt"];
            assert_eq!(second_names(name).take(2).collect::<Vec<_>>(), german);
            assert_eq!(second_names_after(name, OsStr::new("Trip plan (original).txt")).take(2).collect::<Vec<_>>(), german);
            assert_eq!(second_names_after(name, OsStr::new(german[0])).next().unwrap(), german[1]);
        });
    }

    /// A link to a file that isn't there is no name to save at: a save
    /// through it would make a file where the person didn't look.
    #[test]
    fn a_link_to_nothing_is_no_place_to_save() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("Notes.txt");
        std::os::unix::fs::symlink(dir.path().join("gone.txt"), &link).unwrap();
        assert!(Entry::open(&link).unwrap().is_none());
    }
}
