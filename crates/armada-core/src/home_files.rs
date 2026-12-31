//! The home of the host's account, for a person's file manager ([`olo_armada_proto::folders`]):
//! a stream a connection of the app's, each folder listed, an item looked at, the folders
//! shown followed as they change; and a file of home read on a file's stream of its own
//! ([`get`]).
//!
//! **Scoped to home, checked at each act.** Every path is found from home's descriptor, a
//! part at a time, each part opened by its name alone in the folder held before it with
//! `O_NOFOLLOW` ([`Home::find`]): a folder swapped for a link once it was found changes
//! nothing, the act is on what was opened. A link is read and followed by its words, against
//! home: one leading to a full path inside home, or by a relative path that stays inside, is
//! followed as the person's own `ls` would; one leading out of home (a full path elsewhere,
//! or `..` above home) is shown as a link, its target said, and never followed. `..` is
//! taken by the parts found, never by asking the kernel, so it never leaves home either.
//!
//! **Nothing at rest.** A stream's thread waits on the app's next line; what it follows is
//! olo-watch's (the kernel's events, one thread a process); listings run on threads of
//! their own, four at most a stream, and end with it. Nothing is started before a person's
//! app opens a stream, and nothing of it stays once the stream closes.

use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, CString, OsStr, OsString};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use olo_armada_proto::Principal;
use olo_armada_proto::files::FileAnswer;
use olo_armada_proto::folders::{self as fo, FolderAsk, FolderHeader, FolderItem, FolderSaid, ItemKind};
use olo_files::file::OwnFolder;
use olo_files::kept::{Quiet, Written};
use olo_sync::{Condvar, Mutex};
use sha2::Digest as _;

use super::ArmadaEngine;

#[path = "home_changes.rs"]
pub(crate) mod changes;
#[cfg(test)]
#[path = "home_disk_calls.rs"]
pub(crate) mod disk_calls;
#[path = "home_find.rs"]
pub(crate) mod find;
#[path = "home_take.rs"]
pub(crate) mod take;
#[path = "home_trash.rs"]
pub(crate) mod trash;
#[path = "home_upload.rs"]
pub(crate) mod upload;

pub(crate) use changes::make_folder_at;

/// How many links one path may be led through before it is taken for a loop (as Linux's
/// own `ELOOP`).
const MAX_LINKS: usize = 40;
/// How long a line to the app may wait to be taken before the stream is given up (an app
/// that stopped reading).
const STALL: Duration = Duration::from_secs(60);
/// The most asks a stream may have waiting or running at once; one more is refused.
const MAX_WAITING: usize = 64;
/// How many changes (a copy, a move, the Trash, …) one stream runs at once; the rest wait.
const CHANGES_AT_ONCE: usize = 2;

/// Why a path wasn't found in home, as the person is told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Unfound {
    /// It leads out of home: by `..` above it, or through a link to `target` elsewhere.
    Out { target: Option<String> },
    Missing,
    /// A part on the way is a file, not a folder.
    NotFolder,
    Denied,
    Loop,
    TooLong { what: &'static str, bytes: usize, most: usize },
    Other(String),
}

impl Unfound {
    fn of(e: std::io::Error) -> Self {
        match e.raw_os_error() {
            Some(libc::ENOENT) => Unfound::Missing,
            Some(libc::ENOTDIR) => Unfound::NotFolder,
            Some(libc::EACCES | libc::EPERM) => Unfound::Denied,
            Some(libc::ELOOP) => Unfound::Loop,
            Some(libc::ENAMETOOLONG) => Unfound::TooLong { what: "name", bytes: 0, most: fo::MAX_NAME },
            _ => Unfound::Other(e.to_string()),
        }
    }

    fn code(&self) -> &'static str {
        match self {
            Unfound::Out { .. } => "outside_home",
            Unfound::Missing => "not_found",
            Unfound::NotFolder => "not_a_folder",
            Unfound::Denied => "denied",
            Unfound::Loop => "loop",
            Unfound::TooLong { .. } => "too_long",
            Unfound::Other(_) => "failed",
        }
    }

    /// In words, of `path` (as the app named it).
    fn said(&self, path: &str) -> String {
        let shown = if path.is_empty() { "~".to_owned() } else { format!("~/{path}") };
        match self {
            Unfound::Out { target: Some(target) } => format!(/* words */ "{shown} leads out of your home, to {target}: only your home on this host is shown here."),
            Unfound::Out { target: None } => /* words */ "Only your home on this host can be shown here.".into(),
            Unfound::Missing => format!(/* words */ "There’s nothing at {shown}."),
            Unfound::NotFolder => format!(/* words */ "{shown} isn’t in a folder: part of the way there is a file."),
            Unfound::Denied => format!(/* words */ "You don’t have permission to open {shown}."),
            Unfound::Loop => format!(/* words */ "{shown} leads through links that go round in a loop."),
            Unfound::TooLong { what, bytes, most } => format!("That {what} is too long: {} bytes, at most {}.", thousands(*bytes), thousands(*most)),
            Unfound::Other(why) => format!(/* words */ "{shown} couldn’t be read: {why}."),
        }
    }
}

/// Why the host's home couldn't be opened.
fn no_home(e: &std::io::Error) -> String {
    format!(/* words */ "This host’s home can’t be opened: {e}.")
}

/// `words` as a sentence of its own: with a period, where an error had none.
fn ended(words: &str) -> String {
    format!("{}.", words.trim_end_matches('.'))
}

/// `n` with its thousands set apart ("65,536").
fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// What was found at a path in home.
pub(crate) struct Found {
    /// Its parts from home, as found (links inside home followed where asked).
    pub(crate) parts: Vec<OsString>,
    /// What is there, held (`O_PATH`): the link itself where its last part is one not
    /// followed.
    pub(crate) fd: OwnedFd,
    /// The folder it is in, held, and its name there (none for home itself).
    pub(crate) parent: Option<(Arc<OwnedFd>, OsString)>,
    pub(crate) st: libc::stat,
}

impl Found {
    /// Its path from home, as the stream says it.
    pub(crate) fn said(&self) -> String {
        self.parts.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>().join("/")
    }

    fn is_folder(&self) -> bool {
        self.st.st_mode & libc::S_IFMT == libc::S_IFDIR
    }
}

/// The home of the host's account, held.
pub(crate) struct Home {
    fd: Arc<OwnedFd>,
    /// Its path as the account has it, and as it really is where that differs (a home
    /// reached through a link, `/home` → `/var/home`): a link's full target is read against
    /// both.
    path: PathBuf,
    real: Option<PathBuf>,
}

fn stat_of(fd: libc::c_int) -> std::io::Result<libc::stat> {
    // SAFETY: a stat filled by the kernel from a descriptor we hold.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(st)
}

fn stat_at(dir: libc::c_int, name: &CStr) -> std::io::Result<libc::stat> {
    // SAFETY: as `stat_of`; one name in a folder held, never followed.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatat(dir, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(st)
}

fn open_at(dir: libc::c_int, name: &CStr, flags: libc::c_int) -> std::io::Result<OwnedFd> {
    // SAFETY: one name in a folder held; the descriptor returned is ours alone.
    let fd = unsafe { libc::openat(dir, name.as_ptr(), flags | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: just opened, owned by nothing else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// `name` made a new file in folder `dir` (held), with `mode` before the umask: never
/// through a link, never over anything.
fn create_at(dir: libc::c_int, name: &CStr, mode: libc::mode_t) -> std::io::Result<std::fs::File> {
    // SAFETY: one name in a folder held; the descriptor returned is ours alone.
    let fd = unsafe { libc::openat(dir, name.as_ptr(), libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC, libc::c_uint::from(mode)) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: just opened, owned by nothing else.
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

/// A call that changes the disk or writes it through, or an item found a moment ago read or
/// held, which a test can have another program's act come before, or fail (`disk_calls`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiskCall {
    Read,
    /// A file held as it is: failed, its disk holds none.
    Hold,
    Sync,
    /// A [`DiskCall::Sync`] of all that is on the disk, not of a few items.
    SyncDisk,
    Rename,
    /// A file about to be given a second name.
    Link,
    Remove,
    /// A [`DiskCall::Remove`] with every check of the item done: the call itself.
    Unlink,
    /// A folder looked at a moment ago opened, to be opened up or shut again.
    Open,
    /// A folder that was opened up given its own mode again.
    Shut,
    /// An item looked for by its name, which its disk can take its time to say, or can't.
    Look,
    /// A folder about to be listed.
    List,
    /// The next of a listed folder's entries about to be read.
    Entry,
    /// A line of a record about to be written: that is all of the path there is.
    Write,
    /// A record about to lose the lines at its end that aren't so.
    Cut,
}

#[cfg(test)]
use disk_calls::before;
#[cfg(not(test))]
fn before(_: DiskCall, _: &impl std::os::fd::AsRawFd, _: &CStr) -> std::io::Result<()> {
    Ok(())
}

/// [`Quiet::of`]: file `name` of folder `dir` (held), held so that nothing is written to it.
fn hold(dir: &OwnedFd, name: &CStr) -> std::io::Result<Option<Quiet>> {
    if before(DiskCall::Hold, dir, name).is_ok() { Quiet::of(dir, name) } else { Ok(None) }
}

/// [`OwnFolder::open_at`]: folder `name` of folder `dir` (held), whichever has that name by now.
fn own_folder(dir: &OwnedFd, name: &CStr) -> std::io::Result<OwnFolder> {
    before(DiskCall::Open, dir, name)?;
    OwnFolder::open_at(dir.as_raw_fd(), name)
}

/// [`OwnFolder::shut`]: folder `own`, `name` of folder `dir` (held), given its own mode again
/// where it was opened up.
fn shut(own: &OwnFolder, dir: &OwnedFd, name: &CStr) -> std::io::Result<()> {
    if own.is_opened() {
        before(DiskCall::Shut, dir, name)?;
    }
    own.shut()
}

/// The mode folder `own`, now in folder `dir` (held), has is on its disk, or why that can't be said:
/// written by itself, or, only where its mode lets nobody open it, with all there is on that disk.
/// (A disk that failed to write the folder says so once: asked for all of it after, it can say that
/// all is written.)
fn mode_written(own: &OwnFolder, dir: &OwnedFd) -> std::io::Result<()> {
    match own.list() {
        Ok(own) => {
            before(DiskCall::Sync, &own, c"")?;
            std::fs::File::from(own).sync_all()
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => disk_written(&disk_of(dir, c".")?),
        Err(e) => Err(e),
    }
}

/// The names in folder `dir` (held) are on its disk, or why that can't be said.
fn names_written(dir: &OwnedFd) -> std::io::Result<()> {
    before(DiskCall::Sync, dir, c"")?;
    std::fs::File::from(open_at(dir.as_raw_fd(), c".", libc::O_RDONLY | libc::O_DIRECTORY)?).sync_all()
}

/// The disk item `name` of folder `dir` (held) is on, opened before anything is written
/// there: what [`written_through`] then says covers every write from here on.
fn disk_of(dir: &OwnedFd, name: &CStr) -> std::io::Result<OwnedFd> {
    open_at(dir.as_raw_fd(), name, libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOCTTY)
}

/// Items `names` of folder `dir` (held) with everything in them, and the names there and in
/// folders `also`, are on their disk now, or why that can't be said: written by themselves
/// where they are few, the files first by what they were written with (`files`), and with
/// everything written to `disk` ([`disk_of`]) since it was opened where they aren't.
fn written_through(disk: &OwnedFd, files: Written, dir: &OwnedFd, names: &[&CStr], also: &[&OwnedFd]) -> std::io::Result<()> {
    before(DiskCall::Sync, disk, c"")?;
    if files.through()? && olo_files::kept::few_written(dir, names, also)? { Ok(()) } else { disk_written(disk) }
}

/// Everything written to `disk` ([`disk_of`]) since it was opened is on it now, or why
/// that can't be said.
fn disk_written(disk: &OwnedFd) -> std::io::Result<()> {
    before(DiskCall::SyncDisk, disk, c"")?;
    // SAFETY: a descriptor of ours.
    if unsafe { libc::syncfs(disk.as_raw_fd()) } == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

/// A folder being listed.
struct Entries(*mut libc::DIR);

impl Drop for Entries {
    fn drop(&mut self) {
        // SAFETY: a stream of ours, closed once.
        unsafe { libc::closedir(self.0) };
    }
}

impl Entries {
    /// Those of folder `dir`, opened to be read.
    fn of(dir: OwnedFd) -> std::io::Result<Entries> {
        let open = || {
            // SAFETY: a descriptor of ours, of a folder.
            let stream = unsafe { libc::fdopendir(dir.as_raw_fd()) };
            if stream.is_null() { Err(std::io::Error::last_os_error()) } else { Ok(Entries(stream)) }
        };
        let entries = before(DiskCall::List, &dir, c"").and_then(|()| open())?;
        // (The stream closes it, once there is one.)
        std::mem::forget(dir);
        Ok(entries)
    }

    /// The name of the next, `.` and `..` left out: none at the end.
    fn next(&mut self) -> std::io::Result<Option<&OsStr>> {
        loop {
            // SAFETY: the stream is open.
            before(DiskCall::Entry, &unsafe { libc::dirfd(self.0) }, c"")?;
            // (Its end and its failure are both a null: told apart by errno, cleared before
            // each read, as what was read in between may have set it. Taken for the end, a
            // folder whose disk failed midway was said listed, short.)
            // SAFETY: this thread's errno, set to nothing.
            unsafe { *libc::__errno_location() = 0 };
            // SAFETY: the stream is open; the entry is read before the next call.
            let entry = unsafe { libc::readdir(self.0) };
            if entry.is_null() {
                let failed = std::io::Error::last_os_error();
                return if failed.raw_os_error().is_some_and(|e| e != 0) { Err(failed) } else { Ok(None) };
            }
            // SAFETY: a name the kernel ended with a nul, in the entry just read.
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
            if name != b"." && name != b".." {
                return Ok(Some(OsStr::from_bytes(name)));
            }
        }
    }
}

/// The names in folder `dir` (held, `O_PATH` or not), read through a descriptor opened
/// from it.
fn read_names(dir: &OwnedFd) -> std::io::Result<Vec<OsString>> {
    read_names_while(dir, &|| true)
}

/// [`read_names`], for as long as `goes_on` says so before each: `Interrupted` where it ended.
fn read_names_while(dir: &OwnedFd, goes_on: &dyn Fn() -> bool) -> std::io::Result<Vec<OsString>> {
    let mut names = Vec::new();
    each_name(dir, goes_on, |name| {
        names.push(name.to_owned());
        Ok(())
    })?;
    Ok(names)
}

/// Read one name at a time when a caller doesn't need the whole list.
fn each_name(dir: &OwnedFd, goes_on: &dyn Fn() -> bool, mut visit: impl FnMut(&OsStr) -> std::io::Result<()>) -> std::io::Result<()> {
    let mut entries = Entries::of(open_at(dir.as_raw_fd(), c".", libc::O_RDONLY | libc::O_DIRECTORY)?)?;
    while goes_on() {
        let Some(name) = entries.next()? else { return Ok(()) };
        visit(name)?;
    }
    Err(std::io::ErrorKind::Interrupted.into())
}

/// An entry's identity, as the stream says it.
pub(crate) fn ident_of(st: &libc::stat) -> fo::Ident {
    fo::Ident { dev: st.st_dev, ino: st.st_ino }
}

fn read_link_at(dir: libc::c_int, name: &CStr) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0u8; fo::MAX_PATH + 1];
    // SAFETY: the buffer is ours and its length said.
    let n = unsafe { libc::readlinkat(dir, name.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let n = n as usize;
    if n > fo::MAX_PATH {
        return Err(std::io::Error::from_raw_os_error(libc::ENAMETOOLONG));
    }
    buf.truncate(n);
    Ok(buf)
}

fn cname(name: &OsStr) -> Result<CString, Unfound> {
    CString::new(name.as_bytes()).map_err(|_| Unfound::Missing)
}

/// `path`'s parts, `.` and empty ones left out.
fn parts_of(path: &[u8]) -> VecDeque<OsString> {
    path.split(|b| *b == b'/').filter(|p| !p.is_empty() && *p != b".").map(|p| OsString::from_vec(p.to_vec())).collect()
}

fn kind_of(st: &libc::stat) -> ItemKind {
    match st.st_mode & libc::S_IFMT {
        libc::S_IFDIR => ItemKind::Folder,
        libc::S_IFREG => ItemKind::File,
        libc::S_IFCHR | libc::S_IFBLK => ItemKind::Device,
        libc::S_IFSOCK => ItemKind::Socket,
        libc::S_IFIFO => ItemKind::Pipe,
        _ => ItemKind::Other,
    }
}

// (Both are i64 on each host the daemon is built for, x86_64 and aarch64.)
/// User `uid`'s name on this host (its number where it has none).
fn user_name(uid: libc::uid_t) -> String {
    let mut buf = vec![0 as libc::c_char; 4096];
    // SAFETY: a passwd and a buffer of ours, their sizes said.
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut out = std::ptr::null_mut();
    if unsafe { libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr(), buf.len(), &mut out) } == 0 && !out.is_null() && !pw.pw_name.is_null() {
        // SAFETY: a C string in our buffer, set by the call.
        return unsafe { CStr::from_ptr(pw.pw_name) }.to_string_lossy().into_owned();
    }
    uid.to_string()
}

/// Group `gid`'s name on this host (its number where it has none).
fn group_name(gid: libc::gid_t) -> String {
    let mut buf = vec![0 as libc::c_char; 4096];
    // SAFETY: a group and a buffer of ours, their sizes said.
    let mut gr: libc::group = unsafe { std::mem::zeroed() };
    let mut out = std::ptr::null_mut();
    if unsafe { libc::getgrgid_r(gid, &mut gr, buf.as_mut_ptr(), buf.len(), &mut out) } == 0 && !out.is_null() && !gr.gr_name.is_null() {
        // SAFETY: a C string in our buffer, set by the call.
        return unsafe { CStr::from_ptr(gr.gr_name) }.to_string_lossy().into_owned();
    }
    gid.to_string()
}

// Unix file times round seconds down, so the fraction is always positive or zero.
// Keep zero and negative dates as signed milliseconds.
fn file_millis(seconds: i64, nanos: i64) -> Option<i64> {
    i64::try_from(i128::from(seconds) * 1_000 + i128::from(nanos / 1_000_000)).ok()
}

fn modified_ms(st: &libc::stat) -> Option<i64> {
    file_millis(st.st_mtime, st.st_mtime_nsec)
}

impl Home {
    pub(crate) fn open(path: &Path) -> std::io::Result<Home> {
        use std::os::unix::fs::OpenOptionsExt as _;
        olo_files::kept::watch_starts();
        // (Home itself may be reached through a link, as `/home` is on some systems: it is
        // the account's own, and taken as it is; only what is in it is held to it.)
        let fd: OwnedFd = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC).open(path)?.into();
        let real = std::fs::canonicalize(path).ok().filter(|r| r != path);
        Ok(Home { fd: Arc::new(fd), path: path.to_owned(), real })
    }

    /// `target` (a link's full target) as parts from home, where it is in home.
    fn inside(&self, target: &[u8]) -> Option<VecDeque<OsString>> {
        let target = Path::new(OsStr::from_bytes(target));
        [Some(&self.path), self.real.as_ref()].into_iter().flatten().find_map(|home| target.strip_prefix(home).ok()).map(|rest| parts_of(rest.as_os_str().as_bytes()))
    }

    /// `path` (a full path) as a path from home, where it is in home: never one with a
    /// `..` in it.
    pub(crate) fn inside_path(&self, path: &Path) -> Option<String> {
        let parts = self.inside(path.as_os_str().as_bytes())?;
        if parts.iter().any(|p| p == "..") {
            return None;
        }
        Some(parts.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>().join("/"))
    }

    /// What is at `path` (relative to home, `/`-separated), found a part at a time from
    /// home's descriptor; its last part, where a link, followed when `follow` (and only
    /// where it leads inside home), else held as the link.
    pub(crate) fn find(&self, path: &str, follow: bool) -> Result<Found, Unfound> {
        self.find_bytes(path.as_bytes(), follow)
    }

    /// [`Home::find`], of a path's own bytes (a name that isn't UTF-8 found as it is).
    fn find_bytes(&self, path: &[u8], follow: bool) -> Result<Found, Unfound> {
        if path.len() > fo::MAX_PATH {
            return Err(Unfound::TooLong { what: "path", bytes: path.len(), most: fo::MAX_PATH });
        }
        // (Every path asked is from home: a full one is the app's to make so, and one that
        // isn't is somewhere else.)
        if path.starts_with(b"/") {
            return Err(Unfound::Out { target: None });
        }
        let mut todo = parts_of(path);
        // (The folders on the way, each held, from home down; and their names.)
        let mut held: Vec<Arc<OwnedFd>> = vec![self.fd.clone()];
        let mut names: Vec<OsString> = Vec::new();
        let mut links = 0;
        let mut last: Option<(OwnedFd, libc::stat)> = None;
        while let Some(part) = todo.pop_front() {
            if part.len() > fo::MAX_NAME {
                return Err(Unfound::TooLong { what: "name", bytes: part.len(), most: fo::MAX_NAME });
            }
            // (A part after one that wasn't a folder.)
            if let Some((_, st)) = &last
                && st.st_mode & libc::S_IFMT != libc::S_IFDIR
            {
                return Err(Unfound::NotFolder);
            }
            if let Some((fd, _)) = last.take() {
                held.push(Arc::new(fd));
            }
            if part == ".." {
                if names.is_empty() {
                    return Err(Unfound::Out { target: None });
                }
                names.pop();
                held.pop();
                continue;
            }
            let dir = held.last().expect("home is held");
            let c = cname(&part)?;
            let fd = before(DiskCall::Look, dir, &c).and_then(|()| open_at(dir.as_raw_fd(), &c, libc::O_PATH)).map_err(Unfound::of)?;
            let st = stat_of(fd.as_raw_fd()).map_err(Unfound::of)?;
            if st.st_mode & libc::S_IFMT == libc::S_IFLNK && (follow || !todo.is_empty()) {
                links += 1;
                if links > MAX_LINKS {
                    return Err(Unfound::Loop);
                }
                let target = read_link_at(dir.as_raw_fd(), &c).map_err(Unfound::of)?;
                let mut led = if target.starts_with(b"/") {
                    let Some(parts) = self.inside(&target) else {
                        return Err(Unfound::Out { target: Some(String::from_utf8_lossy(&target).into_owned()) });
                    };
                    // (From home again.)
                    held.truncate(1);
                    names.clear();
                    parts
                } else {
                    parts_of(&target)
                };
                // (A relative target leaving home by `..` is refused as its `..` is met,
                // with what the link says.)
                if !target.starts_with(b"/") {
                    let depth = names.len() as isize;
                    let mut d = depth;
                    for p in &led {
                        d += if p == ".." { -1 } else { 1 };
                        if d < 0 {
                            return Err(Unfound::Out { target: Some(String::from_utf8_lossy(&target).into_owned()) });
                        }
                    }
                }
                while let Some(p) = led.pop_back() {
                    todo.push_front(p);
                }
                continue;
            }
            names.push(part);
            last = Some((fd, st));
        }
        match last {
            Some((fd, st)) => {
                let name = names.last().cloned().expect("a part found has its name");
                let parent = held.last().expect("its folder is held").clone();
                Ok(Found { parts: names, fd, parent: Some((parent, name)), st })
            }
            // (Home itself, or a path that came back to it.)
            None => {
                let parent = (held.len() > 1).then(|| (held[held.len() - 2].clone(), names.last().cloned().unwrap_or_default()));
                let top = held.pop().expect("home is held");
                // SAFETY: a copy of a descriptor we hold, ours alone.
                let copy = unsafe { libc::fcntl(top.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
                if copy < 0 {
                    return Err(Unfound::of(std::io::Error::last_os_error()));
                }
                let fd = unsafe { OwnedFd::from_raw_fd(copy) };
                let st = stat_of(fd.as_raw_fd()).map_err(Unfound::of)?;
                Ok(Found { parts: names, fd, parent, st })
            }
        }
    }

    /// Item `name` of folder `dir` (found), as the file manager shows it: a link inside
    /// home as what it leads to, one out of home or to nothing said so. None where it
    /// has gone.
    pub(crate) fn item(&self, dir: &Found, name: &OsStr) -> Option<FolderItem> {
        self.listed_item(dir, name).ok().flatten()
    }

    /// Only a vanished entry may be left out of a complete listing.
    fn listed_item(&self, dir: &Found, name: &OsStr) -> Result<Option<FolderItem>, Unfound> {
        let c = CString::new(name.as_bytes()).map_err(|e| Unfound::Other(e.to_string()))?;
        let lst = match before(DiskCall::Look, &dir.fd, &c).and_then(|()| stat_at(dir.fd.as_raw_fd(), &c)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            stat => stat.map_err(Unfound::of)?,
        };
        let shown = name.to_string_lossy().into_owned();
        let raw = (shown.as_bytes() != name.as_bytes()).then(|| name.as_bytes().to_vec());
        let mut item =
            FolderItem { name: shown, raw, kind: kind_of(&lst), size: lst.st_size as u64, modified_ms: modified_ms(&lst), mode: lst.st_mode, link: None, ident: Some(ident_of(&lst)), visit: None };
        if lst.st_mode & libc::S_IFMT == libc::S_IFLNK {
            let target = read_link_at(dir.fd.as_raw_fd(), &c).ok().map(|t| String::from_utf8_lossy(&t).into_owned());
            let mut path = dir.parts.clone();
            path.push(name.to_owned());
            let joined = path.iter().map(|p| p.as_bytes()).collect::<Vec<_>>().join(&b'/');
            match self.find_bytes(&joined, true) {
                Ok(found) => {
                    item.kind = kind_of(&found.st);
                    item.size = if item.kind == ItemKind::Folder { 0 } else { found.st.st_size as u64 };
                    item.modified_ms = modified_ms(&found.st);
                    item.mode = found.st.st_mode;
                }
                Err(Unfound::Out { .. }) => item.kind = ItemKind::Out,
                _ => item.kind = ItemKind::Broken,
            }
            item.link = target;
        } else if item.kind == ItemKind::Folder {
            item.size = 0;
        }
        Ok(Some(item))
    }

    /// The items of folder `path` (its links inside home followed), in pages given to
    /// `page` (which says false to stop), till all are or `cancel` is set: the folder as
    /// found, its file system's room left, and how many there were.
    pub(crate) fn list(&self, path: &str, hidden: bool, cancel: &AtomicBool, mut page: impl FnMut(Vec<FolderItem>) -> bool) -> Result<(String, Option<u64>, u64), Unfound> {
        let mut found = self.find(path, true)?;
        if !found.is_folder() {
            return Err(Unfound::NotFolder);
        }
        // (Empty Trash names an item by its visit, too. The Trash and its folder found once more
        // while both stay as they are: an emptying can have put another in its place.)
        let mut trash = None;
        if self.is_trash_files(&found) {
            let opened = trash::Trash::open(self, false).ok().flatten();
            // Empty Trash asks for the whole listing, including hidden
            // items, before it asks the person what to remove.
            if hidden && let Some(trash) = &opened {
                trash.recover_for_listing(cancel).map_err(Unfound::of)?;
            }
            let kept = opened.as_ref().and_then(|trash| trash.kept(&trash::until(cancel)).ok());
            found = self.find(path, true)?;
            // (With an `info` that can be opened but not listed nothing is kept: each item's record is
            // looked for there all the same.)
            trash = kept.as_deref().or(opened.as_ref()).filter(|trash| trash.is_files(&found)).cloned();
        }
        // (Read through the folder found, never opened again by a path.)
        let dir = open_at(found.fd.as_raw_fd(), c".", libc::O_RDONLY | libc::O_DIRECTORY).map_err(Unfound::of)?;
        let free = {
            // SAFETY: filled by the kernel from a descriptor we hold.
            let mut vfs: libc::statvfs = unsafe { std::mem::zeroed() };
            (unsafe { libc::fstatvfs(dir.as_raw_fd(), &mut vfs) } == 0).then(|| vfs.f_bavail as u64 * vfs.f_frsize as u64)
        };
        let mut entries = Entries::of(dir).map_err(Unfound::of)?;
        let (mut items, mut bytes, mut count) = (Vec::new(), 0usize, 0u64);
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Unfound::Other("stopped".into()));
            }
            let Some(name) = entries.next().map_err(|failed| Unfound::Other(format!("{failed}, partway through")))? else { break };
            if upload::staging_name(name.as_bytes()) || (!hidden && name.as_bytes().starts_with(b".")) {
                continue;
            }
            let Some(mut item) = self.listed_item(&found, name)? else { continue };
            item.visit = trash.as_ref().and_then(|trash| trash.visit(name).ok()?);
            // (Measured as it is said: a name's quotes are longer there than on the disk.)
            let length = said_length(&item) + 1;
            if items.len() >= fo::PAGE || bytes + length > fo::PAGE_BYTES {
                bytes = 0;
                if !page(std::mem::take(&mut items)) {
                    return Err(Unfound::Other("stopped".into()));
                }
            }
            bytes += length;
            items.push(item);
            count += 1;
        }
        if !items.is_empty() && !page(items) {
            return Err(Unfound::Other("stopped".into()));
        }
        Ok((self.said_path(&found.parts), free, count))
    }

    /// Whether folder `dir` (found) is the one that has the Trash's items.
    fn is_trash_files(&self, dir: &Found) -> bool {
        matches!(self.in_trash(&dir.parts), Ok(Some(trash::Part::Own))) && dir.parts.last().is_some_and(|name| name == "files")
    }

    /// What Get Info shows of item `path` (from home, as [`Self::stat`] said it), besides
    /// the item: when it was made, whose it is, a folder's items counted, and where an item
    /// in the Trash came from. Each where the host can say it; none of it outside home.
    pub(crate) fn details(&self, path: &str, stop: &AtomicBool) -> fo::Details {
        let mut details = fo::Details::default();
        // (A link that leads nowhere inside home is what it is itself.)
        let Ok(found) = self.find(path, true).or_else(|_| self.find(path, false)) else { return details };
        let fd = found.fd.as_raw_fd();
        // SAFETY: a statx of a descriptor held, written into a struct of ours.
        let mut stx: libc::statx = unsafe { std::mem::zeroed() };
        if unsafe { libc::statx(fd, c"".as_ptr(), libc::AT_EMPTY_PATH, libc::STATX_BTIME, &mut stx) } == 0 && stx.stx_mask & libc::STATX_BTIME != 0 {
            details.created_ms = file_millis(stx.stx_btime.tv_sec, i64::from(stx.stx_btime.tv_nsec));
        }
        details.owner = Some(user_name(found.st.st_uid));
        details.group = Some(group_name(found.st.st_gid));
        if found.is_folder()
            && let Ok(mut entries) = open_at(fd, c".", libc::O_RDONLY | libc::O_DIRECTORY).and_then(Entries::of)
        {
            let mut count = 0u64;
            // Read one extra entry to tell whether the count is complete.
            // A failed read leaves the count unknown.
            for read in 0..=fo::MAX_COUNTED {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                match entries.next() {
                    Ok(Some(name)) if read < fo::MAX_COUNTED => count += u64::from(!upload::staging_name(name.as_bytes())),
                    Ok(next) => {
                        details.items = Some(count);
                        details.more = next.is_some();
                        break;
                    }
                    Err(_) => break,
                }
            }
        }
        // (An item at the top of the Trash, a link as itself: where its record says it came
        // from.)
        if let Ok(own) = self.find(path, false)
            && matches!(self.in_trash(&own.parts), Ok(Some(trash::Part::Item)))
            && let Some(name) = own.parts.last()
            && let Ok(Some(t)) = trash::Trash::open(self, false)
            && let Some((from, deleted)) = t.origin_of(self, name)
        {
            details.trashed_from = Some(from);
            details.deleted_ms = deleted;
        }
        details
    }

    /// What is at `path`, as listed (the path as found, its last link followed where it
    /// leads inside home); none where nothing is.
    pub(crate) fn stat(&self, path: &str) -> Result<(String, Option<FolderItem>), Unfound> {
        // (The path as asked, within its bounds and from home, before any part of it is.)
        if path.len() > fo::MAX_PATH {
            return Err(Unfound::TooLong { what: "path", bytes: path.len(), most: fo::MAX_PATH });
        }
        if path.starts_with('/') {
            return Err(Unfound::Out { target: None });
        }
        let mut parts = parts_of(path.as_bytes());
        let Some(name) = parts.back().filter(|n| *n != "..").cloned() else {
            // (Home, or a path ending in `..`: a folder, found as it is.)
            let found = self.find(path, true)?;
            let name = found.parts.last().cloned().unwrap_or_else(|| self.path.file_name().map(OsStr::to_owned).unwrap_or_default());
            let item = FolderItem { name: name.to_string_lossy().into_owned(), kind: kind_of(&found.st), modified_ms: modified_ms(&found.st), mode: found.st.st_mode, ..FolderItem::default() };
            return Ok((self.said_path(&found.parts), Some(item)));
        };
        // (Its folder, of its own parts: `a/b/` is `b` in `a`, as `a/./b` is.)
        parts.pop_back();
        let parent = parts.iter().map(|p| p.as_bytes()).collect::<Vec<_>>().join(&b'/');
        let dir = self.find_bytes(&parent, true)?;
        if !dir.is_folder() {
            return Err(Unfound::NotFolder);
        }
        // (Where it leads, found first: a link out, a loop or a name past its bound is said
        // so, and never looked at; only where nothing is there, a broken link or no item at
        // all, is the folder's own item of it given.)
        let at = match self.find(path, true) {
            Ok(found) => self.said_path(&found.parts),
            Err(Unfound::Missing) => {
                let mut parts = dir.parts.clone();
                parts.push(name.clone());
                self.said_path(&parts)
            }
            Err(why) => return Err(why),
        };
        Ok((at, self.item(&dir, &name)))
    }

    /// `dir` is about to be shown: the Trash, before anything was moved to it, is made, so
    /// it shows empty and what comes into it is seen. So is what has gone of it.
    fn trash_shown(&self, dir: &str) {
        if dir == fo::TRASH_FILES {
            let _ = trash::Trash::open(self, true);
        }
    }

    /// The link at `path` as its folder lists it, not followed; none where the item there
    /// isn't a link.
    fn own_link(&self, path: &str) -> Option<(String, Option<FolderItem>)> {
        let own = self.find(path, false).ok().filter(|f| f.st.st_mode & libc::S_IFMT == libc::S_IFLNK)?;
        let (name, folder) = own.parts.split_last()?;
        let folder = self.find_bytes(&folder.iter().map(|p| p.as_bytes()).collect::<Vec<_>>().join(&b'/'), false).ok()?;
        Some((self.said_path(&own.parts), self.item(&folder, name)))
    }
}

/// The host's own name.
fn host_name() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is ours and its length said.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return String::new();
    }
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

/// A line the app sent, read within [`fo::MAX_ASK`].
enum Line {
    Said(Vec<u8>),
    /// Longer than allowed: how long it was (all of it read and let go).
    TooLong(usize),
    End,
}

fn read_line(reader: &mut BufReader<UnixStream>) -> Line {
    let (mut line, mut length) = (Vec::new(), 0usize);
    loop {
        let buf = match reader.fill_buf() {
            Ok([]) => return Line::End,
            Ok(buf) => buf,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Line::End,
        };
        let (take, ended) = match buf.iter().position(|b| *b == b'\n') {
            Some(i) => (i + 1, true),
            None => (buf.len(), false),
        };
        let body = if ended { &buf[..take - 1] } else { buf };
        length += body.len();
        if length <= fo::MAX_ASK {
            line.extend_from_slice(body);
        } else {
            line.clear();
        }
        reader.consume(take);
        if ended {
            return if length > fo::MAX_ASK { Line::TooLong(length) } else { Line::Said(line) };
        }
    }
}

/// The stream's end the daemon writes to: each line whole, whichever thread says it.
#[derive(Clone)]
struct Out(Arc<Mutex<UnixStream>>);

impl Out {
    fn say(&self, said: &FolderSaid) -> bool {
        let Ok(mut json) = serde_json::to_vec(said) else { return false };
        json.push(b'\n');
        self.0.lock().unwrap_or_else(|e| e.into_inner()).write_all(&json).is_ok()
    }

    /// How a change ended, or the names it asks about, in as many lines as it takes: one
    /// of thousands of items is longer than the app reads in a line.
    fn say_change(&self, mut said: FolderSaid) -> bool {
        loop {
            let part = match &mut said {
                FolderSaid::Conflicts { id, names } => {
                    page(names).map(|names| FolderSaid::Part { id: *id, names, placed: Vec::new(), skipped: Vec::new(), receipts: Vec::new(), relinked: Vec::new() })
                }
                // (Only an Empty Trash has any `relinked`, and it has nothing else.)
                FolderSaid::Done { id, placed, skipped, relinked, .. } => match (page(placed), page(skipped), page(relinked)) {
                    (None, None, None) => None,
                    (placed, skipped, relinked) => Some(FolderSaid::Part {
                        id: *id,
                        names: Vec::new(),
                        placed: placed.unwrap_or_default(),
                        skipped: skipped.unwrap_or_default(),
                        receipts: Vec::new(),
                        relinked: relinked.unwrap_or_default(),
                    }),
                },
                FolderSaid::Trashed { id, receipts, .. } => {
                    page(receipts).map(|receipts| FolderSaid::Part { id: *id, names: Vec::new(), placed: Vec::new(), skipped: Vec::new(), receipts, relinked: Vec::new() })
                }
                _ => None,
            };
            match part {
                Some(part) if self.say(&part) => {}
                Some(_) => return false,
                None => return self.say(&said),
            }
        }
    }

    fn refuse(&self, id: Option<u64>, code: &str, words: String) -> bool {
        self.say(&FolderSaid::Refused { id, code: code.into(), words })
    }
}

/// How many bytes `value` is in a line.
fn said_length(value: &impl serde::Serialize) -> usize {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    let _ = serde_json::to_writer(&mut count, value);
    count.0
}

/// The first of `items`, as many as fill half a line ([`fo::PAGE_BYTES`]: a change's end
/// has two lists), taken out of them; none where all of them fit in that.
fn page<T: serde::Serialize>(items: &mut Vec<T>) -> Option<Vec<T>> {
    let mut bytes = 0;
    let past = items.iter().position(|item| {
        bytes += said_length(item) + 1;
        bytes > fo::PAGE_BYTES / 2
    })?;
    let rest = items.split_off(past.max(1));
    Some(std::mem::replace(items, rest))
}

/// The asks running or waiting on a stream of one kind, and the gate that lets `most` of
/// them run at once: listings [`fo::MAX_AT_ONCE`], changes [`CHANGES_AT_ONCE`], a Find
/// one. They run on a pool of `most` threads of the stream's own.
struct Asks {
    state: Mutex<AsksState>,
    turn: Condvar,
    most: usize,
    pool: StreamPool,
}

#[derive(Default)]
struct AsksState {
    running: usize,
    stops: HashMap<u64, Arc<AtomicBool>>,
}

impl Asks {
    fn new(most: usize) -> Arc<Asks> {
        Arc::new(Asks { state: Mutex::default(), turn: Condvar::new(), most, pool: StreamPool::new(most) })
    }

    /// `id` taken on, with its stop; none where too many are waiting already.
    fn take(&self, id: u64) -> Option<Arc<AtomicBool>> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.stops.len() >= MAX_WAITING {
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        st.stops.insert(id, stop.clone());
        Some(stop)
    }

    /// Waits for a turn to run (false: stopped meanwhile).
    fn wait_turn(&self, stop: &AtomicBool) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while st.running >= self.most && !stop.load(Ordering::Relaxed) {
            st = self.turn.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        st.running += 1;
        true
    }

    fn done(&self, id: u64, ran: bool) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.stops.remove(&id);
        if ran {
            st.running -= 1;
        }
        drop(st);
        self.turn.notify_all();
    }

    fn stop(&self, id: u64) {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(stop) = st.stops.get(&id) {
            stop.store(true, Ordering::Relaxed);
        }
        drop(st);
        self.turn.notify_all();
    }

    /// Every ask stopped, and those not started let go: the stream has ended.
    fn stop_all(&self) {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for stop in st.stops.values() {
            stop.store(true, Ordering::Relaxed);
        }
        drop(st);
        self.turn.notify_all();
        self.pool.close();
    }
}

/// The folders a stream follows: each by the path olo-watch follows, to the paths the app
/// asked it by (a folder and a link to it, both shown).
type Followed = Arc<Mutex<HashMap<PathBuf, Vec<String>>>>;

/// The transfers waiting for the person's choice, by id: [`FolderAsk::Choose`] hands it
/// on; a Cancel or the stream's end is a Stop.
type Choices = Arc<Mutex<HashMap<u64, mpsc::Sender<olo_armada_proto::files::home_upload::Choice>>>>;

/// Serves a connection turned to a folders stream (`said`: its header, after
/// [`fo::FOLDERS_HEADER`]): `principal`'s, on the daemon's own socket where `people`.
pub fn serve(engine: &Arc<ArmadaEngine>, said: &str, reader: BufReader<UnixStream>, out: UnixStream, principal: &Principal, people: bool) {
    let _ = out.set_write_timeout(Some(STALL));
    let out = Out(Arc::new(Mutex::new(out)));
    if let Err((code, why)) = super::access::may_use_home_files(engine, principal, people) {
        out.refuse(None, &code, why);
        return;
    }
    if said.len() > fo::MAX_HEADER {
        out.refuse(None, "too_long", Unfound::TooLong { what: "header", bytes: said.len(), most: fo::MAX_HEADER }.said(""));
        return;
    }
    if let Err(e) = serde_json::from_str::<FolderHeader>(said) {
        out.refuse(None, "bad_header", format!("Not a folders stream’s header: {e}."));
        return;
    }
    let home = match Home::open(&engine.home_dir) {
        Ok(home) => Arc::new(home),
        Err(e) => {
            out.refuse(None, "no_home", no_home(&e));
            return;
        }
    };
    tracing::info!("a person's file manager opened on the host's home");
    if !out.say(&FolderSaid::Hello { home: engine.home_dir.to_string_lossy().into_owned(), host: host_name() }) {
        return;
    }
    session(engine, home, reader, out);
    tracing::info!("a person's file manager closed");
}

/// A stream's asks taken till it ends; all of it let go then: its listings stopped, what
/// it followed no longer followed.
fn session(engine: &Arc<ArmadaEngine>, home: Arc<Home>, mut reader: BufReader<UnixStream>, out: Out) {
    let asks = Asks::new(fo::MAX_AT_ONCE);
    let changing = Asks::new(CHANGES_AT_ONCE);
    let finding = Asks::new(1);
    let choices: Choices = Arc::default();
    let ctx = changes::Ctx { engine: engine.clone(), home: home.clone() };
    // (While a stream is open the host's Find index is kept; the last one's end lets it go
    // a while after.)
    let _finds = find::Using::new(&home.path);
    let followed: Followed = Arc::default();
    let mut watch: Option<olo_watch::Watch> = None;
    loop {
        let line = match read_line(&mut reader) {
            Line::End => break,
            Line::TooLong(n) => {
                if !out.refuse(None, "too_long", format!("That ask is too long: {} bytes, at most {}.", thousands(n), thousands(fo::MAX_ASK))) {
                    break;
                }
                continue;
            }
            Line::Said(line) => line,
        };
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let ask = match serde_json::from_slice::<FolderAsk>(&line) {
            Ok(ask) => ask,
            Err(e) => {
                if !out.refuse(None, "bad_ask", format!("Not an ask this host knows: {e}.")) {
                    break;
                }
                continue;
            }
        };
        match ask {
            FolderAsk::List { id, dir, hidden } => run(&asks, &out, id, {
                let (home, out) = (home.clone(), out.clone());
                move |stop: &AtomicBool| {
                    home.trash_shown(&dir);
                    let listed = home.list(&dir, hidden, stop, |items| !stop.load(Ordering::Relaxed) && out.say(&FolderSaid::Items { id, items }));
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    match listed {
                        Ok((dir, free_bytes, count)) => out.say(&FolderSaid::Listed { id, dir, free_bytes, count }),
                        Err(why) => out.refuse(Some(id), why.code(), why.said(&dir)),
                    };
                }
            }),
            FolderAsk::Stat { id, path, details } => run(&asks, &out, id, {
                let (home, out) = (home.clone(), out.clone());
                move |stop: &AtomicBool| {
                    let found = home.stat(&path).or_else(|why| match details {
                        // (Get Info of a link that leads nowhere in home is of the link.)
                        true => home.own_link(&path).ok_or(why),
                        false => Err(why),
                    });
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    match found {
                        Ok((found, item)) => {
                            let details = (details && item.is_some()).then(|| home.details(&path, stop));
                            out.say(&FolderSaid::Info { id, path: found, item, details })
                        }
                        Err(Unfound::Missing) => out.say(&FolderSaid::Info { id, path, item: None, details: None }),
                        Err(why) => out.refuse(Some(id), why.code(), why.said(&path)),
                    };
                }
            }),
            FolderAsk::Cancel { id } => {
                for gate in [&asks, &changing, &finding] {
                    gate.stop(id);
                }
                if let Some(choice) = choices.lock().unwrap_or_else(|e| e.into_inner()).remove(&id) {
                    let _ = choice.send(olo_armada_proto::files::home_upload::Choice::Stop);
                }
            }
            FolderAsk::Choose { id, choice } => {
                let waiting = choices.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                if waiting.is_none_or(|w| w.send(choice).is_err()) && !out.refuse(Some(id), "not_asked", "Nothing is waiting for that choice.".into()) {
                    break;
                }
            }
            FolderAsk::MakeFolder { id, dir, name, unique } => change(&changing, &out, id, {
                let home = home.clone();
                move |stop, _| changes::make_folder(&home, id, &dir, &name, unique, stop)
            }),
            FolderAsk::Rename { id, path, name, ident } => change(&changing, &out, id, {
                let home = home.clone();
                move |stop, _| changes::rename_item(&home, id, &path, &name, ident, stop)
            }),
            FolderAsk::Transfer { id, op, sources, dest } => {
                let (tell, choose) = mpsc::channel();
                choices.lock().unwrap_or_else(|e| e.into_inner()).insert(id, tell);
                let (ctx, waiting) = (ctx.clone(), choices.clone());
                let taken = change_taken(&changing, &out, id, move |stop, say| {
                    let done = changes::transfer(&ctx, id, op, &sources, &dest, stop, say, &choose);
                    waiting.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                    done
                });
                if !taken {
                    choices.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                }
            }
            FolderAsk::Return { id, items } => change(&changing, &out, id, {
                let ctx = ctx.clone();
                move |stop, say| changes::return_items(&ctx, id, &items, stop, say)
            }),
            FolderAsk::Trash { id, items } => change(&changing, &out, id, {
                let home = home.clone();
                move |stop, say| changes::trash_items(&home, id, &items, stop, say)
            }),
            FolderAsk::PutBack { id, receipts } => change(&changing, &out, id, {
                let home = home.clone();
                move |stop, say| changes::put_back(&home, id, &receipts, stop, say)
            }),
            FolderAsk::Restore { id, items } => change(&changing, &out, id, {
                let home = home.clone();
                move |stop, say| changes::restore(&home, id, &items, stop, say)
            }),
            FolderAsk::Delete { id, items } => change(&changing, &out, id, {
                let home = home.clone();
                move |stop, say| changes::delete(&home, id, &items, stop, say)
            }),
            FolderAsk::EmptyTrash { id, only } => change(&changing, &out, id, {
                let home = home.clone();
                move |stop, say| changes::empty_trash(&home, id, only.as_deref(), stop, say)
            }),
            FolderAsk::Find { id, text, mode, under, everything } => run(&finding, &out, id, {
                let (home, out) = (home.clone(), out.clone());
                move |stop: &AtomicBool| find::find(&home, id, &text, mode, &under, everything, stop, &|said| out.say(said))
            }),
            FolderAsk::Follow { dirs } => {
                if dirs.len() > fo::MAX_FOLLOWED {
                    if !out.refuse(None, "too_many", format!("That’s {} folders to follow at once: at most {}.", thousands(dirs.len()), fo::MAX_FOLLOWED)) {
                        break;
                    }
                    continue;
                }
                let mut paths = HashMap::new();
                for dir in dirs {
                    home.trash_shown(&dir);
                    // (Followed only where it is a folder in home now; one that isn't is
                    // told when it is listed.)
                    if let Ok(found) = home.find(&dir, true)
                        && found.is_folder()
                    {
                        let mut path = home.path.clone();
                        path.extend(&found.parts);
                        paths.entry(path).or_insert_with(Vec::new).push(dir);
                    }
                }
                let want: Vec<PathBuf> = paths.keys().cloned().collect();
                *followed.lock().unwrap_or_else(|e| e.into_inner()) = paths;
                match &watch {
                    Some(w) => w.set(want),
                    None if !want.is_empty() => watch = follow(home.clone(), out.clone(), followed.clone(), want),
                    None => {}
                }
            }
        }
    }
    for gate in [&asks, &changing, &finding] {
        gate.stop_all();
    }
    // (A transfer waiting for a choice takes the stream's end for a Stop.)
    choices.lock().unwrap_or_else(|e| e.into_inner()).clear();
    drop(watch);
}

#[cfg(test)]
#[derive(Clone)]
struct WakeGate(Arc<(Mutex<bool>, Condvar)>);

#[cfg(test)]
impl WakeGate {
    fn new() -> Self {
        Self(Arc::new((Mutex::new(true), Condvar::new())))
    }

    fn wait(&self) {
        let mut held = self.0.0.lock().unwrap_or_else(|e| e.into_inner());
        while *held {
            held = self.0.1.wait(held).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn release(&self) {
        *self.0.0.lock().unwrap_or_else(|e| e.into_inner()) = false;
        self.0.1.notify_all();
    }
}

struct PoolQueue {
    tasks: std::collections::VecDeque<Box<dyn FnOnce() + Send>>,
    idle: usize,
    workers: usize,
    closed: bool,
    #[cfg(test)]
    hold_wake: Option<WakeGate>,
}

struct PoolShared {
    queue: Mutex<PoolQueue>,
    wake: Condvar,
}

/// Per-stream lazy bounded worker pool for one kind of File Manager ask ([`Asks`]).
/// Reuses up to `max_workers` threads on this stream without blocking other streams,
/// propagates spawn errors cleanly, and drops queued tasks immediately on disconnect.
struct StreamPool {
    shared: Arc<PoolShared>,
    max_workers: usize,
}

impl StreamPool {
    fn new(max_workers: usize) -> Self {
        Self {
            shared: Arc::new(PoolShared {
                queue: Mutex::new(PoolQueue {
                    tasks: std::collections::VecDeque::new(),
                    idle: 0,
                    workers: 0,
                    closed: false,
                    #[cfg(test)]
                    hold_wake: None,
                }),
                wake: Condvar::new(),
            }),
            max_workers: max_workers.max(1),
        }
    }

    fn submit(&self, task: Box<dyn FnOnce() + Send>) -> std::io::Result<()> {
        let mut pending_task = Some(task);
        let (spawn_id, pushed) = {
            let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            if q.closed {
                return Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "stream pool closed"));
            }
            // Account for already-queued tasks so two rapid submissions before a woken
            // idle worker reacquires the queue still spawn an additional worker.
            let need_spawn = q.tasks.len() >= q.idle && q.workers < self.max_workers;
            let had_live_worker = q.workers > 0;
            let spawn_id = if need_spawn {
                q.workers += 1;
                Some(q.workers)
            } else {
                None
            };
            // On a warm pool (at least one live worker exists), enqueue immediately under
            // the same lock so concurrent submissions observe the updated queue depth.
            // On a cold pool, wait until the first worker spawns so a transient spawn error
            // leaves the queue untouched and returns Err cleanly.
            if had_live_worker {
                q.tasks.push_back(pending_task.take().unwrap());
                self.shared.wake.notify_one();
                (spawn_id, true)
            } else {
                (spawn_id, false)
            }
        };
        if let Some(id) = spawn_id {
            let shared = self.shared.clone();
            if let Err(err) = std::thread::Builder::new().name(format!("home-files-{id}")).spawn(move || {
                loop {
                    let task = {
                        let mut q = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if q.closed {
                                q.workers = q.workers.saturating_sub(1);
                                return;
                            }
                            if let Some(task) = q.tasks.pop_front() {
                                break task;
                            }
                            q.idle += 1;
                            q = shared.wake.wait(q).unwrap_or_else(|e| e.into_inner());
                            #[cfg(test)]
                            {
                                let gate = q.hold_wake.clone();
                                if let Some(gate) = gate {
                                    drop(q);
                                    gate.wait();
                                    q = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
                                }
                            }
                            q.idle = q.idle.saturating_sub(1);
                        }
                    };
                    task();
                }
            }) {
                let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
                q.workers = q.workers.saturating_sub(1);
                if q.workers == 0 && !pushed {
                    return Err(err);
                }
            }
        }
        if let Some(task) = pending_task {
            let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            if q.closed {
                return Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "stream pool closed"));
            }
            q.tasks.push_back(task);
            self.shared.wake.notify_one();
        }
        Ok(())
    }
}

impl StreamPool {
    /// Closed: what is queued is let go now, and each thread ends after its task.
    fn close(&self) {
        let dropped = {
            let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.closed = true;
            #[cfg(test)]
            let gate = q.hold_wake.take();
            let tasks = std::mem::take(&mut q.tasks);
            drop(q);
            #[cfg(test)]
            if let Some(gate) = gate {
                gate.release();
            }
            tasks
        };
        self.shared.wake.notify_all();
        drop(dropped);
    }
}

impl Drop for StreamPool {
    fn drop(&mut self) {
        self.close();
    }
}

/// Change `id` run on the stream's pool, when its turn comes: what it did is said when
/// it ends, stopped or not; one stopped before its turn came is said refused, as stopped.
fn change(asks: &Arc<Asks>, out: &Out, id: u64, work: impl FnOnce(&AtomicBool, changes::Say) -> FolderSaid + Send + 'static) {
    change_taken(asks, out, id, work);
}

/// [`change`]: whether it was taken on.
fn change_taken(asks: &Arc<Asks>, out: &Out, id: u64, work: impl FnOnce(&AtomicBool, changes::Say) -> FolderSaid + Send + 'static) -> bool {
    let said = out.clone();
    let unstarted = FolderSaid::Refused { id: Some(id), code: "stopped".into(), words: "Stopped before it started: nothing was changed".into() };
    run_or(asks, out, id, Some(unstarted), move |stop| {
        let going = said.clone();
        said.say_change(work(stop, Arc::new(move |s| going.say_change(s))));
    })
}

/// Why an ask that no thread could be started for isn't answered.
fn unstarted_words() -> String {
    /* words */
    "The host couldn’t start reading it.".into()
}

/// Ask `id` run on the stream's pool, when its turn comes.
fn run(asks: &Arc<Asks>, out: &Out, id: u64, work: impl FnOnce(&AtomicBool) + Send + 'static) {
    run_or(asks, out, id, None, work);
}

/// [`run`], with what is said where it is stopped before its turn comes: whether it was
/// taken on.
fn run_or(asks: &Arc<Asks>, out: &Out, id: u64, unstarted: Option<FolderSaid>, work: impl FnOnce(&AtomicBool) + Send + 'static) -> bool {
    let Some(stop) = asks.take(id) else {
        out.refuse(Some(id), "busy", format!("{MAX_WAITING} asks are waiting already. Ask again once some are answered."));
        return false;
    };
    let (asks2, out2) = (asks.clone(), out.clone());
    let sent = asks.pool.submit(Box::new(move || {
        let ran = asks2.wait_turn(&stop);
        if ran {
            // (An ask that fails in itself is answered too, and gives its turn back: the
            // stream serves on.)
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&stop))).is_err() {
                out2.refuse(Some(id), "failed", unstarted_words());
            }
        } else if let Some(said) = unstarted {
            out2.say(&said);
        }
        asks2.done(id, ran);
    }));
    if sent.is_err() {
        asks.done(id, false);
        out.refuse(Some(id), "failed", unstarted_words());
        return false;
    }
    true
}

/// `paths` followed, what changes in them said on `out` as [`FolderSaid::Changed`], each
/// item looked at again beneath home before it is said.
fn follow(home: Arc<Home>, out: Out, followed: Followed, paths: Vec<PathBuf>) -> Option<olo_watch::Watch> {
    let (tx, rx) = mpsc::channel::<Vec<PathBuf>>();
    let watch = olo_watch::watch(paths, move |changed| {
        let _ = tx.send(changed.to_vec());
    })?;
    let started = std::thread::Builder::new().name("home-follow".into()).spawn(move || {
        while let Ok(changed) = rx.recv() {
            let dirs = followed.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if !said_changes(&home, &out, &dirs, &changed) {
                break;
            }
        }
    });
    started.ok().map(|_| watch)
}

/// What olo-watch saw (`changed`: folders followed, each then the items of it that
/// changed), said of each folder.
fn said_changes(home: &Home, out: &Out, dirs: &HashMap<PathBuf, Vec<String>>, changed: &[PathBuf]) -> bool {
    // (Each folder touched, with the names in it that changed, in the order seen.)
    let mut touched: Vec<(&PathBuf, Vec<OsString>)> = Vec::new();
    for path in changed {
        if let Some((dir, _)) = dirs.get_key_value(path)
            && !touched.iter().any(|(d, _)| *d == dir)
        {
            touched.push((dir, Vec::new()));
        }
        // A watched folder is also an entry in its parent.
        if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
            && let Some((dir, _)) = dirs.get_key_value(parent)
            && !upload::staging_name(name.as_bytes())
        {
            match touched.iter_mut().find(|(d, _)| *d == dir) {
                Some((_, names)) if !names.iter().any(|n| n == name) => names.push(name.to_owned()),
                Some(_) => {}
                None => touched.push((dir, vec![name.to_owned()])),
            }
        }
    }
    for (path, names) in touched {
        let Some(dir) = dirs[path].first() else { continue };
        let again = || FolderSaid::Changed { dir: dir.clone(), items: Vec::new(), gone: Vec::new(), relist: true };
        let said = match home.find(dir, true) {
            // (The folder itself changed, or too much to say in a line: list it again.)
            Ok(found) if found.is_folder() && !names.is_empty() => 'changes: {
                let (mut items, mut gone) = (Vec::new(), Vec::new());
                for name in names {
                    match home.listed_item(&found, &name) {
                        Ok(Some(item)) => items.push(item),
                        Ok(None) => match name.into_string() {
                            Ok(name) => gone.push(name),
                            Err(_) => break 'changes again(),
                        },
                        Err(_) => break 'changes again(),
                    }
                }
                let said = FolderSaid::Changed { dir: dir.clone(), items, gone, relist: false };
                if said_length(&said) > fo::PAGE_BYTES { again() } else { said }
            }
            _ => again(),
        };
        // (Said of each name the folder was asked by.)
        for asked in &dirs[path] {
            let said = match &said {
                FolderSaid::Changed { items, gone, relist, .. } => FolderSaid::Changed { dir: asked.clone(), items: items.clone(), gone: gone.clone(), relist: *relist },
                other => other.clone(),
            };
            if !out.say(&said) {
                return false;
            }
        }
    }
    true
}

/// A file of home read for a person ([`olo_armada_proto::files::FileAsk::HomeGet`]): its
/// size said, its bytes, then their SHA-256; or why not. Only a regular file in home is
/// read (a device, socket or pipe is refused before a byte is); one that changed while it
/// was read is refused at its end, so nothing half old and half new is taken for it.
pub(crate) fn get(engine: &ArmadaEngine, path: &str, out: &mut UnixStream) -> Option<FileAnswer> {
    let home = match Home::open(&engine.home_dir) {
        Ok(home) => home,
        Err(e) => return Some(FileAnswer::refused("no_home", no_home(&e))),
    };
    let found = match home.find(path, true) {
        Ok(found) => found,
        Err(why) => return Some(FileAnswer::refused(why.code(), why.said(path))),
    };
    let shown = if path.is_empty() { "~".to_owned() } else { format!("~/{path}") };
    if found.st.st_mode & libc::S_IFMT != libc::S_IFREG {
        let what = match kind_of(&found.st) {
            ItemKind::Folder => "a folder",
            ItemKind::Device => "a device",
            ItemKind::Socket => "a socket",
            ItemKind::Pipe => "a pipe",
            _ => "not a file",
        };
        return Some(FileAnswer::refused("not_a_file", format!("{shown} is {what}: only a file is read.")));
    }
    let Some((parent, name)) = &found.parent else {
        return Some(FileAnswer::refused("not_a_file", format!("{shown} is a folder: only a file is read.")));
    };
    let Ok(c) = CString::new(name.as_bytes()) else {
        return Some(FileAnswer::refused("not_found", Unfound::Missing.said(path)));
    };
    // (Opened by its name in the folder found, not following a link, and never waiting:
    // what is opened is checked to be what was found, a regular file, before a byte is read.)
    let file = match open_at(parent.as_raw_fd(), &c, libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOCTTY) {
        Ok(fd) => std::fs::File::from(fd),
        Err(e) => {
            let why = Unfound::of(e);
            return Some(FileAnswer::refused(why.code(), why.said(path)));
        }
    };
    let Ok(before) = stat_of(file.as_raw_fd()) else {
        return Some(FileAnswer::refused("failed", format!("{shown} couldn’t be read.")));
    };
    if before.st_mode & libc::S_IFMT != libc::S_IFREG || before.st_dev != found.st.st_dev || before.st_ino != found.st.st_ino {
        return Some(FileAnswer::refused("changed", format!("{shown} changed while it was opened: open it again.")));
    }
    let size = before.st_size as u64;
    let first = FileAnswer { ok: true, size, ..FileAnswer::default() };
    if !say_file(out, &first) {
        return None;
    }
    let mut digest = sha2::Sha256::new();
    let (mut left, mut buf, mut file) = (size, vec![0u8; 256 * 1024], file);
    while left > 0 {
        let want = buf.len().min(left as usize);
        match file.read(&mut buf[..want]) {
            // (Shorter than it was: the stream ends here, short, and the app takes nothing.)
            Ok(0) => return None,
            Ok(n) => {
                digest.update(&buf[..n]);
                if out.write_all(&buf[..n]).is_err() {
                    return None;
                }
                left -= n as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    let after = stat_of(file.as_raw_fd()).ok();
    let same = after.is_some_and(|a| a.st_size == before.st_size && a.st_mtime == before.st_mtime && a.st_mtime_nsec == before.st_mtime_nsec && a.st_ctime == before.st_ctime && a.st_ctime_nsec == before.st_ctime_nsec);
    if !same {
        return Some(FileAnswer::refused("changed", format!("{shown} changed while it was read: open it again.")));
    }
    let hex = digest.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>();
    Some(FileAnswer { ok: true, size, sha256: Some(hex), ..FileAnswer::default() })
}

fn say_file(out: &mut UnixStream, answer: &FileAnswer) -> bool {
    let Ok(mut json) = serde_json::to_vec(answer) else { return false };
    json.push(b'\n');
    out.write_all(&json).is_ok()
}

#[cfg(test)]
#[path = "home_changes_tests.rs"]
mod changes_tests;

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::{BufRead as _, BufReader, Read as _, Write as _};
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use olo_armada_proto::files::{FILES_HEADER, FileAnswer, FileAsk, FileHeader};
    use olo_armada_proto::folders::{self as fo, FolderAsk, FolderHeader, FolderItem, FolderSaid, ItemKind};
    use olo_armada_proto::{AgentManifest, CallerContext, CliKind, Principal, Request, RpcEnvelope};

    use olo_sync::Mutex;

    use super::{ArmadaEngine, Home, Out, said_changes};

    const REPLY_HANG_GUARD: Duration = Duration::from_secs(75);

    /// A daemon whose account's home is a made-up one, and a folder beside it (outside it),
    /// both in the engine's own test folder (gone as the test ends, passed or not).
    pub(super) fn test_engine() -> (Arc<ArmadaEngine>, super::super::tests::TestDir) {
        let (eng, dir) = super::super::tests::test_engine();
        for d in ["home", "outside/secrets"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        std::fs::write(dir.join("outside/secrets/key"), "not yours").unwrap();
        (eng, dir)
    }

    /// A folders stream on the daemon's socket (or an agent's, by its `principal`).
    pub(super) struct Stream {
        pub(super) to: UnixStream,
        pub(super) from: BufReader<UnixStream>,
        closed: Option<std::sync::mpsc::Receiver<()>>,
    }

    impl Drop for Stream {
        fn drop(&mut self) {
            let Some(closed) = &self.closed else { return };
            let _ = self.to.shutdown(std::net::Shutdown::Both);
            if !std::thread::panicking() {
                closed.recv_timeout(REPLY_HANG_GUARD).expect("the folders stream still holds its test engine");
            }
        }
    }

    impl Stream {
        pub(super) fn open(eng: &Arc<ArmadaEngine>, principal: Principal) -> Stream {
            let (ours, theirs) = UnixStream::pair().unwrap();
            let people = principal == Principal::Operator;
            let serving = eng.clone();
            let (done, closed) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                crate::endpoints::serve_rpc(&serving, theirs, principal, people);
                drop(serving);
                let _ = done.send(());
            });
            let mut to = ours.try_clone().unwrap();
            ours.set_read_timeout(Some(REPLY_HANG_GUARD)).unwrap();
            to.write_all(format!("{} {}\n", fo::FOLDERS_HEADER, serde_json::to_string(&FolderHeader::default()).unwrap()).as_bytes()).unwrap();
            Stream { to, from: BufReader::new(ours), closed: Some(closed) }
        }

        /// A person's stream, past its hello.
        pub(super) fn person(eng: &Arc<ArmadaEngine>) -> Stream {
            let mut s = Stream::open(eng, Principal::Operator);
            assert!(matches!(s.next(), Some(FolderSaid::Hello { .. })));
            s
        }

        pub(super) fn ask(&mut self, ask: &FolderAsk) {
            self.to.write_all(format!("{}\n", serde_json::to_string(ask).unwrap()).as_bytes()).unwrap();
        }

        /// The next line said, or none by the read's time.
        pub(super) fn next(&mut self) -> Option<FolderSaid> {
            let mut line = String::new();
            match self.from.read_line(&mut line) {
                Ok(n) if n > 0 => {
                    assert!(n <= fo::MAX_SAID, "a line of {n} bytes, more than the app reads");
                    Some(serde_json::from_str(&line).unwrap_or_else(|e| panic!("not said ({e}): {line:?}")))
                }
                _ => None,
            }
        }

        /// Folder `dir` listed: its items and how it ended (`Listed`, or `Refused`), and how
        /// many lines of items it came in.
        pub(super) fn list(&mut self, id: u64, dir: &str, hidden: bool) -> (Vec<FolderItem>, FolderSaid, usize) {
            self.ask(&FolderAsk::List { id, dir: dir.into(), hidden });
            let (mut items, mut lines) = (Vec::new(), 0);
            loop {
                match self.next().expect("the listing ends") {
                    FolderSaid::Items { id: i, items: more } if i == id => {
                        assert!(more.len() <= fo::PAGE, "a line of {} items", more.len());
                        lines += 1;
                        items.extend(more);
                    }
                    end @ (FolderSaid::Listed { .. } | FolderSaid::Refused { .. }) => return (items, end, lines),
                    other => panic!("{other:?}"),
                }
            }
        }

        fn stat(&mut self, id: u64, path: &str) -> FolderSaid {
            self.ask(&FolderAsk::Stat { id, path: path.into(), details: false });
            self.next().expect("an answer")
        }
    }

    /// A file of home asked for on a file's stream: the first answer, the bytes, the last.
    fn home_get(eng: &Arc<ArmadaEngine>, principal: Principal, path: &str) -> (FileAnswer, Vec<u8>, Option<FileAnswer>) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let people = principal == Principal::Operator;
        let serving = eng.clone();
        std::thread::spawn(move || crate::endpoints::serve_rpc(&serving, theirs, principal, people));
        ours.set_read_timeout(Some(REPLY_HANG_GUARD)).unwrap();
        let mut to = ours.try_clone().unwrap();
        let header = serde_json::to_string(&FileHeader { ask: FileAsk::HomeGet { path: path.into() }, user: None }).unwrap();
        to.write_all(format!("{FILES_HEADER} {header}\n").as_bytes()).unwrap();
        let mut from = BufReader::new(ours);
        let mut line = String::new();
        from.read_line(&mut line).unwrap();
        let first: FileAnswer = serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"));
        if !first.ok {
            return (first, Vec::new(), None);
        }
        let mut bytes = vec![0u8; first.size as usize];
        from.read_exact(&mut bytes).unwrap();
        line.clear();
        from.read_line(&mut line).unwrap();
        (first, bytes, Some(serde_json::from_str(&line).unwrap()))
    }

    pub(super) fn refused(said: &FolderSaid) -> (&str, &str) {
        match said {
            FolderSaid::Refused { code, words, .. } => (code, words),
            other => panic!("not refused: {other:?}"),
        }
    }

    pub(super) fn link(target: impl AsRef<Path>, at: impl AsRef<Path>) {
        std::os::unix::fs::symlink(target, at).unwrap();
    }

    /// A folder of 10,000 items comes whole, in lines of a page at most, whatever its size
    /// (a listing cut at 4,000 showed a folder short with nothing said), and none longer than
    /// the app reads, which ended the stream at a folder of some 1,800 files named as here.
    #[test]
    fn a_big_folder_is_listed_whole_in_pages() {
        let (eng, dir) = test_engine();
        let big = dir.join("home/big");
        std::fs::create_dir(&big).unwrap();
        for i in 0..10_000 {
            std::fs::write(big.join(format!("f{i:05} from the \"harbour\" survey, the second copy.txt")), b"").unwrap();
        }
        std::fs::write(big.join(".hidden"), b"").unwrap();
        let mut s = Stream::person(&eng);
        let (items, end, lines) = s.list(1, "big", false);
        assert_eq!((items.len(), lines >= 5), (10_000, true));
        assert!(matches!(end, FolderSaid::Listed { count: 10_000, ref dir, .. } if dir == "big"), "{end:?}");
        let (items, _, _) = s.list(2, "big", true);
        assert_eq!(items.len(), 10_001, "hidden files shown when asked");
    }

    #[test]
    fn listing_and_stat_keep_dates_on_both_sides_of_the_epoch() {
        use std::time::UNIX_EPOCH;

        let (eng, dir) = test_engine();
        let folder = dir.join("home/notes");
        std::fs::create_dir(&folder).unwrap();
        let dates = [
            ("before", UNIX_EPOCH - Duration::from_micros(1_501), -2),
            ("last", UNIX_EPOCH - Duration::from_nanos(1), -1),
            ("epoch", UNIX_EPOCH, 0),
            ("first", UNIX_EPOCH + Duration::from_millis(987), 987),
            ("after", UNIX_EPOCH + Duration::from_millis(1_234), 1_234),
        ];
        for (name, time, _) in dates {
            std::fs::File::create(folder.join(name)).unwrap().set_modified(time).unwrap();
        }
        link("before", folder.join("link"));
        let mut stream = Stream::person(&eng);
        let (items, end, _) = stream.list(1, "notes", false);
        assert!(matches!(end, FolderSaid::Listed { count: 6, .. }), "{end:?}");
        for (name, _, expected) in dates {
            let item = items.iter().find(|item| item.name == name).unwrap();
            assert_eq!(item.modified_ms, Some(expected), "{name}");
        }
        assert_eq!(items.iter().find(|item| item.name == "link").unwrap().modified_ms, Some(-2));
        let FolderSaid::Info { item: Some(item), .. } = stream.stat(2, "notes/before") else { panic!("missing file") };
        assert_eq!(item.modified_ms, Some(-2));
    }

    #[test]
    fn a_listing_distinguishes_a_missing_entry_from_a_failed_lookup() {
        let (eng, dir) = test_engine();
        let home = dir.join("home");
        let folder = home.join("Documents");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("notes"), b"keep").unwrap();
        let mut stream = Stream::person(&eng);
        for (id, error) in [(1, libc::ENOENT), (2, libc::EIO)] {
            let _fault = super::disk_calls::watch(&folder, move |call, path| {
                if call == super::DiskCall::Look && path.ends_with("notes") {
                    return Err(std::io::Error::from_raw_os_error(error));
                }
                Ok(())
            });
            let (_, end, _) = stream.list(id, "Documents", false);
            if error == libc::ENOENT {
                assert!(matches!(end, FolderSaid::Listed { count: 0, .. }), "{end:?}");
            } else {
                assert!(matches!(end, FolderSaid::Refused { .. }), "{end:?}");
            }
        }
        assert_eq!(stream.list(3, "Documents", false).0.len(), 1);
    }

    /// A burst of changes longer than the app reads in a line (an archive opened in a folder
    /// shown) has it list the folder again: such a line ended its stream.
    #[test]
    fn a_burst_too_long_for_a_line_has_the_folder_listed_again() {
        let (_eng, dir) = test_engine();
        let home = Home::open(&dir.join("home")).unwrap();
        let folder = home.path.join("many");
        std::fs::create_dir(&folder).unwrap();
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_read_timeout(Some(Duration::from_secs(75))).unwrap();
        let mut s = Stream { to: ours.try_clone().unwrap(), from: BufReader::new(ours), closed: None };
        let dirs = HashMap::from([(folder.clone(), vec!["many".to_owned()])]);
        let mut changed: Vec<PathBuf> = (0..3000).map(|i| folder.join(format!("{i:04} from the harbour survey, the second copy.txt"))).collect();
        for path in &changed {
            std::fs::write(path, b"").unwrap();
        }
        // (Written on a thread: a line of that length is more than the socket holds.)
        std::thread::spawn(move || {
            let out = Out(Arc::new(Mutex::new(theirs)));
            assert!(said_changes(&home, &out, &dirs, &changed));
            changed.truncate(2);
            assert!(said_changes(&home, &out, &dirs, &changed));
        });
        assert!(matches!(s.next(), Some(FolderSaid::Changed { items, relist: true, .. }) if items.is_empty()));
        assert!(matches!(s.next(), Some(FolderSaid::Changed { items, relist: false, .. }) if items.len() == 2));
    }

    #[test]
    fn a_watched_folder_removed_in_a_burst_is_also_gone_from_its_parent() {
        let (_eng, dir) = test_engine();
        let home = Home::open(&dir.join("home")).unwrap();
        let parent = home.path.join("P");
        let child = parent.join("child");
        let sibling = parent.join("sibling");
        std::fs::create_dir_all(&child).unwrap();
        let dirs = HashMap::from([(parent.clone(), vec!["P".to_owned()]), (child.clone(), vec!["P/child".to_owned()])]);
        std::fs::remove_dir(&child).unwrap();
        std::fs::write(&sibling, b"changed").unwrap();
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_read_timeout(Some(REPLY_HANG_GUARD)).unwrap();
        let mut stream = Stream { to: ours.try_clone().unwrap(), from: BufReader::new(ours), closed: None };
        let out = Out(Arc::new(Mutex::new(theirs)));
        assert!(said_changes(&home, &out, &dirs, &[parent, child, sibling]));
        let Some(FolderSaid::Changed { dir, items, gone, relist: false }) = stream.next() else { panic!("missing parent update") };
        assert_eq!(dir, "P");
        assert_eq!(gone, ["child"]);
        assert_eq!(items[0].name, "sibling");
        assert!(matches!(stream.next(), Some(FolderSaid::Changed { dir, relist: true, .. }) if dir == "P/child"));
    }

    /// Nothing outside home is listed, looked at or read, by any road: `..` above home, a
    /// full path, a part on the way that is a link out, a link out itself.
    #[test]
    fn nothing_outside_home_is_reached() {
        let (eng, dir) = test_engine();
        let home = dir.join("home");
        let outside = dir.join("outside");
        std::fs::create_dir(home.join("src")).unwrap();
        link(&outside, home.join("away"));
        link("../../outside/secrets", home.join("src/up"));
        link(outside.join("secrets/key"), home.join("key"));
        let mut s = Stream::person(&eng);
        for (i, path) in ["..", "../outside", "src/../..", "/etc", &outside.join("secrets").to_string_lossy(), "away", "away/secrets", "src/up", "src/up/key"].into_iter().enumerate() {
            let (items, end, _) = s.list(i as u64, path, true);
            assert!(items.is_empty(), "{path}: {items:?}");
            assert_eq!(refused(&end).0, "outside_home", "{path}: {end:?}");
        }
        for path in ["away/secrets/key", "../outside/secrets/key", "key", "src/up/key"] {
            let said = s.stat(50, path);
            assert_eq!(refused(&said).0, "outside_home", "{path}: {said:?}");
            let (first, bytes, _) = home_get(&eng, Principal::Operator, path);
            assert_eq!((first.ok, first.code.as_deref(), bytes.len()), (false, Some("outside_home"), 0), "{path}: {first:?}");
        }
        // (Said so, with where it leads.)
        let (_, end, _) = s.list(60, "away", false);
        assert!(refused(&end).1.contains("leads out of your home"), "{end:?}");
    }

    /// A link is shown as what it is: one leading inside home (by a full path, or a relative
    /// one that stays inside) is followed, listed and read as its target; one leading out, or
    /// to nothing, is shown as a link with its target said, never followed.
    #[test]
    fn links_inside_home_are_followed_and_links_out_are_shown_not_followed() {
        let (eng, dir) = test_engine();
        let home = dir.join("home");
        std::fs::create_dir_all(home.join("src/olo")).unwrap();
        std::fs::write(home.join("src/olo/README"), b"hello").unwrap();
        link(home.join("src/olo"), home.join("olo-full"));
        link("src/olo/README", home.join("readme"));
        link(dir.join("outside/secrets"), home.join("secrets"));
        link("../outside", home.join("up"));
        link("gone", home.join("broken"));
        let mut s = Stream::person(&eng);
        let (items, _, _) = s.list(1, "", false);
        let of = |name: &str| items.iter().find(|i| i.name == name).unwrap_or_else(|| panic!("{name} listed: {items:?}")).clone();
        assert_eq!((of("olo-full").kind, of("olo-full").link.as_deref()), (ItemKind::Folder, Some(home.join("src/olo").to_str().unwrap())));
        assert_eq!((of("readme").kind, of("readme").size), (ItemKind::File, 5));
        assert_eq!((of("secrets").kind, of("secrets").link.as_deref()), (ItemKind::Out, Some(dir.join("outside/secrets").to_str().unwrap())));
        assert_eq!((of("up").kind, of("up").link.as_deref()), (ItemKind::Out, Some("../outside")));
        assert_eq!(of("broken").kind, ItemKind::Broken);
        let (inside, end, _) = s.list(2, "olo-full", false);
        assert_eq!(inside.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(), ["README"]);
        assert!(matches!(end, FolderSaid::Listed { ref dir, .. } if dir == "src/olo"), "found as where it leads: {end:?}");
        // (A folder looked at by a path ending in `/` is that folder, not one inside it.)
        let said = s.stat(3, "src/olo/");
        assert!(matches!(&said, FolderSaid::Info { path, item: Some(i), .. } if path == "src/olo" && i.name == "olo" && i.kind == ItemKind::Folder), "{said:?}");
        let (first, bytes, last) = home_get(&eng, Principal::Operator, "readme");
        assert_eq!((first.ok, bytes.as_slice()), (true, b"hello".as_slice()));
        assert_eq!(last.and_then(|l| l.sha256), Some("2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824".into()));
    }

    /// A folder swapped for a link out after it was listed: what is asked of it next
    /// reaches nothing outside (the swap leads nowhere, each act finds the path again).
    #[test]
    fn a_folder_swapped_for_a_link_out_leads_nowhere() {
        let (eng, dir) = test_engine();
        let home = dir.join("home");
        std::fs::create_dir(home.join("work")).unwrap();
        std::fs::write(home.join("work/key"), b"mine").unwrap();
        let mut s = Stream::person(&eng);
        let (items, _, _) = s.list(1, "work", false);
        assert_eq!(items.len(), 1);
        std::fs::rename(home.join("work"), home.join("work-old")).unwrap();
        link(dir.join("outside/secrets"), home.join("work"));
        let (items, end, _) = s.list(2, "work", false);
        assert_eq!((items.len(), refused(&end).0), (0, "outside_home"));
        let (first, _, _) = home_get(&eng, Principal::Operator, "work/key");
        assert_eq!(first.code.as_deref(), Some("outside_home"), "{first:?}");
    }

    /// An agent's socket is refused the stream and a file of home, in words that say why.
    #[test]
    fn an_agent_is_refused_a_hosts_files() {
        let (eng, dir) = test_engine();
        std::fs::write(dir.join("home/notes"), b"a person's").unwrap();
        let m = AgentManifest::minimal("t", "b", CliKind::Claude, "/srv/t");
        assert!(eng.handle(RpcEnvelope { id: 1, caller: CallerContext::operator(), request: Request::AgentUpsert { manifest: m, start_now: false } }).ok);
        let id = eng.db.get_agent("t", "b").unwrap().agent_id;
        let principal = eng.endpoints.open(&eng, "t", "b", &id, false).unwrap().principal();
        let mut s = Stream::open(&eng, principal.clone());
        let said = s.next().expect("an answer");
        let (code, words) = refused(&said);
        assert_eq!(code, "forbidden");
        assert!(words.contains("`b` is an agent") && words.contains("its own tools"), "{words}");
        assert!(s.next().is_none(), "nothing more");
        let (first, bytes, _) = home_get(&eng, principal, "notes");
        assert_eq!((first.ok, first.code.as_deref(), bytes.len()), (false, Some("forbidden"), 0));
    }

    /// A folder followed says what changed in it, once, as it changes, and nothing while
    /// nothing does; a folder no longer followed says nothing more.
    #[test]
    fn a_folder_followed_says_each_change_once_and_nothing_at_rest() {
        let (eng, dir) = test_engine();
        let home = dir.join("home");
        std::fs::create_dir(home.join("notes")).unwrap();
        let mut s = Stream::person(&eng);
        s.ask(&FolderAsk::Follow { dirs: vec!["notes".into()] });
        // (Following begins before the next ask is read: that ask answered, it has begun,
        // however slow the computer.)
        s.list(90, "notes", false);
        std::fs::write(home.join("notes/hi.txt"), b"hi").unwrap();
        let said = s.next().expect("the change said");
        let FolderSaid::Changed { dir: d, items, gone, relist } = said else { panic!("{said:?}") };
        assert_eq!((d.as_str(), items.iter().map(|i| (i.name.as_str(), i.size)).collect::<Vec<_>>(), gone.len(), relist), ("notes", vec![("hi.txt", 2)], 0, false));
        // (At rest: nothing, for longer than a burst is gathered.)
        s.from.get_ref().set_read_timeout(Some(Duration::from_millis(600))).unwrap();
        assert!(s.next().is_none(), "said at rest");
        std::fs::remove_file(home.join("notes/hi.txt")).unwrap();
        s.from.get_ref().set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let said = s.next().expect("the change said");
        assert!(matches!(&said, FolderSaid::Changed { gone, .. } if gone == &["hi.txt"]), "{said:?}");
        s.ask(&FolderAsk::Follow { dirs: Vec::new() });
        s.list(91, "notes", false);
        std::fs::write(home.join("notes/later.txt"), b"").unwrap();
        s.from.get_ref().set_read_timeout(Some(Duration::from_millis(600))).unwrap();
        assert!(s.next().is_none(), "a folder no longer followed said something");

        // A stream let go with a folder followed: the daemon watches it no more (the
        // kernel's own list of this process's watches says so).
        s.ask(&FolderAsk::Follow { dirs: vec!["notes".into()] });
        s.list(92, "notes", false);
        let ino = std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(home.join("notes")).unwrap());
        assert!(watched(ino), "the folder followed isn't watched");
        drop(s);
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while watched(ino) && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!watched(ino), "a stream let go left its folder watched");
    }

    /// Whether this process watches the file of inode `ino` (its inotify watches, as the
    /// kernel lists them).
    pub(super) fn watched(ino: u64) -> bool {
        let wanted = format!(" ino:{ino:x} ");
        std::fs::read_dir("/proc/self/fd").unwrap().flatten().any(|fd| {
            std::fs::read_link(fd.path()).is_ok_and(|to| to.as_os_str() == "anon_inode:inotify")
                && std::fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.file_name().to_string_lossy())).is_ok_and(|info| info.lines().any(|l| l.starts_with("inotify ") && l.contains(&wanted)))
        })
    }

    /// Listing and requesting a pipe and a socket must leave the pipe's bytes
    /// for its reader and the socket's listener without a connection.
    #[test]
    fn a_pipe_or_a_socket_is_listed_and_never_read() {
        use std::os::unix::fs::OpenOptionsExt as _;

        let (eng, dir) = test_engine();
        let home = dir.join("home");
        let path = home.join("pipe");
        let fifo = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: fifo holds a NUL-terminated path in the test's home.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        // Keep the reader open and close the writer before asking. A blocking
        // open would wait for another writer, and none will come.
        let reader = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&path).unwrap();
        std::fs::write(&path, "for the reader").unwrap();
        let sock = std::os::unix::net::UnixListener::bind(home.join("sock")).unwrap();
        sock.set_nonblocking(true).unwrap();
        let mut s = Stream::person(&eng);
        let (items, _, _) = s.list(1, "", false);
        let kinds: Vec<_> = items.iter().map(|i| (i.name.as_str(), i.kind)).collect();
        assert!(kinds.contains(&("pipe", ItemKind::Pipe)) && kinds.contains(&("sock", ItemKind::Socket)), "{kinds:?}");
        for path in ["pipe", "sock"] {
            let (first, _, _) = home_get(&eng, Principal::Operator, path);
            assert_eq!((first.ok, first.code.as_deref()), (false, Some("not_a_file")), "{first:?}");
        }
        assert_eq!(std::io::read_to_string(reader).unwrap(), "for the reader");
        assert_eq!(sock.accept().expect_err("a client connected to the listed socket").kind(), std::io::ErrorKind::WouldBlock);
    }

    /// Every line is read within its bound: one at the bound is taken, one past it is
    /// answered in words and the stream goes on; a name or a path too long, the same.
    #[test]
    fn an_ask_past_its_bound_is_said_and_the_stream_goes_on() {
        let (eng, _dir) = test_engine();
        let mut s = Stream::person(&eng);
        // (An ask of exactly MAX_ASK bytes, its newline after: padded by a field it ignores.)
        let bare = serde_json::to_string(&FolderAsk::Stat { id: 1, path: String::new(), details: false }).unwrap();
        let pad = fo::MAX_ASK - bare.len() - r#","pad":"""#.len();
        let at_bound = format!("{},\"pad\":\"{}\"}}", &bare[..bare.len() - 1], "x".repeat(pad));
        assert_eq!(at_bound.len(), fo::MAX_ASK);
        s.to.write_all(format!("{at_bound}\n").as_bytes()).unwrap();
        assert!(matches!(s.next(), Some(FolderSaid::Info { id: 1, .. })));
        let past = format!("{},\"pad\":\"{}\"}}", &bare[..bare.len() - 1], "x".repeat(pad + 1));
        s.to.write_all(format!("{past}\n").as_bytes()).unwrap();
        let said = s.next().expect("said");
        assert_eq!(refused(&said), ("too_long", "That ask is too long: 16,777,217 bytes, at most 16,777,216."));
        let said = s.stat(2, &"n".repeat(256));
        assert_eq!(refused(&said), ("too_long", "That name is too long: 256 bytes, at most 255."));
        let said = s.stat(3, &"a/".repeat(2049));
        assert_eq!(refused(&said), ("too_long", "That path is too long: 4,098 bytes, at most 4,096."));
        assert!(matches!(s.stat(4, ""), FolderSaid::Info { id: 4, .. }), "the stream goes on");
    }

    #[test]
    fn per_stream_pool_isolates_slow_streams_and_drops_queued_tasks_on_disconnect() {
        use super::{Mutex, StreamPool, mpsc};
        let pool_a = StreamPool::new(2);
        let pool_b = StreamPool::new(2);
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));

        // Occupy all workers on pool A (each submits and starts independently).
        for _ in 0..2 {
            let started_tx = started_tx.clone();
            let release_rx = release_rx.clone();
            pool_a
                .submit(Box::new(move || {
                    let _ = started_tx.send(());
                    let _ = release_rx.lock().unwrap().recv();
                }))
                .unwrap();
        }
        for _ in 0..2 {
            started_rx.recv_timeout(Duration::from_secs(5)).expect("worker started on pool A");
        }

        // Queue a task on pool A holding an Arc witness to verify drop on disconnect.
        let witness = Arc::new(());
        let witness_held = witness.clone();
        pool_a
            .submit(Box::new(move || {
                let _keep = witness_held;
            }))
            .unwrap();
        assert_eq!(Arc::strong_count(&witness), 2);

        // Pool B completes work immediately while pool A is completely saturated.
        let (b_tx, b_rx) = mpsc::channel();
        pool_b
            .submit(Box::new(move || {
                let _ = b_tx.send(42u32);
            }))
            .unwrap();
        assert_eq!(b_rx.recv_timeout(Duration::from_secs(5)).expect("pool B must not be blocked by pool A"), 42);

        // Dropping pool A discards queued tasks immediately, releasing witness before active workers finish.
        drop(pool_a);
        assert_eq!(Arc::strong_count(&witness), 1, "queued closures must be dropped immediately on disconnect");
        drop(release_tx);
    }

    #[test]
    fn warm_stream_pool_spawns_second_worker_for_back_to_back_tasks() {
        use super::{StreamPool, WakeGate, mpsc};
        let pool = StreamPool::new(2);
        // Warm up one worker and wait until it is idle on the condvar.
        let (warm_tx, warm_rx) = mpsc::channel();
        pool.submit(Box::new(move || {
            let _ = warm_tx.send(());
        }))
        .unwrap();
        warm_rx.recv_timeout(Duration::from_secs(5)).expect("warmup completed");
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while pool.shared.queue.lock().unwrap().idle != 1 {
            assert!(std::time::Instant::now() < until, "warm worker never returned to idle");
            std::thread::sleep(Duration::from_millis(5));
        }

        // Hold the warmed worker before it decrements `idle` or pops task 1 so both
        // back-to-back submissions deterministically observe `tasks == 1` and `idle == 1`.
        struct ReleaseGate(WakeGate);
        impl Drop for ReleaseGate {
            fn drop(&mut self) {
                self.0.release();
            }
        }
        let gate = WakeGate::new();
        pool.shared.queue.lock().unwrap().hold_wake = Some(gate.clone());
        let release_gate = ReleaseGate(gate);

        // Submit a blocking task and an immediate follow-up task back-to-back before the
        // notified worker decrements `idle`. The pool must spawn a second worker immediately
        // so the follow-up completes while the first remains blocked.
        let (block_tx, block_rx) = mpsc::channel::<()>();
        let (fast_tx, fast_rx) = mpsc::channel();
        pool.submit(Box::new(move || {
            let _ = block_rx.recv();
        }))
        .unwrap();
        pool.submit(Box::new(move || {
            let _ = fast_tx.send(99u32);
        }))
        .unwrap();
        assert_eq!(pool.shared.queue.lock().unwrap().workers, 2, "second back-to-back task while idle worker has not reacquired queue must spawn a second worker");
        drop(release_gate);
        assert_eq!(fast_rx.recv_timeout(Duration::from_secs(5)).expect("second worker must run follow-up task while first blocks"), 99);
        drop(block_tx);
    }
}
