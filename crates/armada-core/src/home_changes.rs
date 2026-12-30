//! What a person's file manager changes in the host's home ([`fo::FolderAsk::MakeFolder`]
//! and the rest): a new folder, a rename, a copy, a move, a duplicate, the Trash and Put
//! Back, each asked on the folders stream, which only a person's app may open.
//!
//! **Found again at each act, never outside home.** Every path an ask names is found from
//! home's descriptor at the moment of the act ([`Home::find`]): an item to act on as its
//! entry itself (a link is moved, renamed, copied or trashed as the link, never what it
//! leads to), a folder to put things in with its links inside home followed. Each act is
//! one call on a folder held and a single name (`mkdirat`, `renameat2` with
//! `RENAME_NOREPLACE`, `openat` with `O_NOFOLLOW`, `symlinkat`, `unlinkat`), so a folder
//! swapped for a link once it was found changes nothing outside home. A copy walks each
//! folder from descriptors opened without following a link, and makes a link it meets
//! as a link. The folder a change puts things in is found again before each one: renamed
//! while the person was asked, or while a long copy ran, it takes nothing more.
//!
//! **Nothing replaced is lost.** A name taken is never written over: the person chooses
//! (Keep Both, Skip, Replace, Stop), and what Replace replaces goes to the host's Trash,
//! its receipt in the answer. A copy is made under a temporary name (the upload's, which
//! the listings hide and a daemon's start clears) and given its name only once it is
//! whole. A move to another disk lets go of the original only once that disk says the copy
//! is on it, and only of what the copy still has then; a disk that can't say so has the
//! copy taken back, unless somebody has changed it. Each answer says what was placed, with
//! identities, so Undo acts only on what this change made.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, OsStr, OsString};
use std::io::{self, BufRead as _};
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use olo_armada_proto::files::home_upload::Choice;
use olo_armada_proto::folders::{self as fo, Conflict, FolderSaid, Ident, Placed, Source, Stopped, TransferOp, TrashReceipt, Trashed};
use olo_files::file::StillMoved;
use olo_files::kept::{self, Tree, Was, Written, was};
use olo_files::progress::Progress;

use super::trash::{self, Kept, Part, Trash, rename, until};
use super::{DiskCall, Found, Home, Unfound, before, create_at, disk_of, hold, ident_of, open_at, read_link_at, read_names_while, stat_at, stat_of, upload, written_through};
use crate::engine::ArmadaEngine;

/// Why a change was refused, or stopped partway: a code and the person's words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refused {
    pub(crate) code: &'static str,
    pub(crate) words: String,
    pub(crate) removal: Option<fo::RemovalError>,
}

impl Refused {
    pub(crate) fn new(code: &'static str, words: impl Into<String>) -> Self {
        Self { code, words: words.into(), removal: None }
    }

    /// Item `name` isn't the one it was when it was seen, or found.
    pub(crate) fn changed(name: &str) -> Self {
        Self::new("changed", format!(/* words */ "“{name}” isn’t the item it was, so it was left as it is."))
    }

    fn taken(name: &str) -> Self {
        Self::new("taken", format!(/* words */ "There’s already an item named “{name}” in this folder."))
    }

    /// Item `name` is in the Trash, not where it was.
    pub(crate) fn in_trash(code: &'static str, name: &str) -> Self {
        Self::new(code, format!(/* words */ "“{name}” is in the Trash already."))
    }

    /// Item `name` isn't in the Trash (any more, or as it was put there).
    pub(crate) fn not_in_trash(code: &'static str, name: &str) -> Self {
        Self::new(code, format!(/* words */ "“{name}” isn’t in the Trash any more."))
    }

    /// Whether it says the item asked for isn't in the Trash any more ([`Self::not_in_trash`]).
    pub(super) fn isnt_there(&self) -> bool {
        matches!(self.code, "changed" | "not_a_name")
    }

    /// It would change the Trash's own folders, or part an item in it from its record.
    fn trash_itself() -> Self {
        Self::new("not_allowed", /* words */ "The Trash’s own folders can’t be changed from here.")
    }

    fn no_name_left(name: &str) -> Self {
        Self::new("taken", format!(/* words */ "There’s no free name left for “{name}” in this folder."))
    }

    pub(crate) fn not_a_name(name: &str) -> Self {
        Self::new("not_a_name", format!(/* words */ "“{name}” can’t be a name: a name has no “/”, isn’t “.” or “..”, and is 255 bytes at most."))
    }

    pub(crate) fn home_itself() -> Self {
        Self::new("not_allowed", /* words */ "Your home folder itself can’t be changed from here.")
    }

    pub(crate) fn too_many() -> Self {
        Self::new("too_many", format!(/* words */ "That’s more than {} items at once. Choose fewer.", thousands(fo::MAX_SOURCES)))
    }

    pub(crate) fn stopped() -> Self {
        Self::new("stopped", "Stopped.")
    }

    fn said(self, id: u64) -> FolderSaid {
        FolderSaid::Refused { id: Some(id), code: self.code.into(), words: self.words }
    }

    fn stopped_as(self) -> Stopped {
        Stopped { code: self.code.into(), words: self.words, removal: self.removal }
    }
}

/// Why `path` (as asked) wasn't found in home, as a refusal.
pub(crate) fn refused_at(path: &str, why: Unfound) -> Refused {
    Refused::new(why.code(), why.said(path))
}

/// What a stream's changes share: the daemon (its state folder keeps a copy's temporary
/// names, its holds keep room on a disk) and the home they change.
#[derive(Clone)]
pub(crate) struct Ctx {
    pub(crate) engine: Arc<ArmadaEngine>,
    pub(crate) home: Arc<Home>,
}

fn cname(name: &OsStr) -> Result<CString, Refused> {
    CString::new(name.as_bytes()).map_err(|_| Refused::not_a_name(&name.to_string_lossy()))
}

fn checked_name(name: &str) -> Result<CString, Refused> {
    if !fo::is_name(name.as_bytes()) {
        return Err(Refused::not_a_name(name));
    }
    cname(OsStr::new(name))
}

/// `parts` (from home) as the stream says a path.
fn joined(parts: &[OsString]) -> String {
    parts.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>().join("/")
}

/// Whether `path` is the own path of the Trash's `files` ([`fo::TRASH_FILES`]), or one below it.
fn is_of_trash_files(path: &str) -> bool {
    path.strip_prefix(fo::TRASH_FILES).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// `name` in folder `dir`, as the stream says a path from home.
fn within(dir: &Found, name: &OsStr) -> String {
    let mut parts = dir.parts.clone();
    parts.push(name.to_owned());
    joined(&parts)
}

/// The item `src` names, to act on: its entry itself, with the folder it is in held;
/// home itself, the Trash's own folders, a temporary name, or an item no longer the one
/// named (`ident`) refused.
fn locate(home: &Home, src: &Source) -> Result<Found, Refused> {
    located(home, src).map(|(found, _)| found)
}

/// [`locate`], and where in the Trash the item is, looked for once.
fn located(home: &Home, src: &Source) -> Result<(Found, Option<Part>), Refused> {
    let found = home.find(&src.path, false).map_err(|why| refused_at(&src.path, why))?;
    if found.parent.is_none() || found.parts.is_empty() {
        return Err(Refused::home_itself());
    }
    let part = home.in_trash(&found.parts)?;
    if matches!(part, Some(Part::Own | Part::Removed)) {
        return Err(Refused::trash_itself());
    }
    if found.parts.iter().any(|p| upload::staging_name(p.as_bytes())) {
        return Err(refused_at(&src.path, Unfound::Missing));
    }
    if src.ident.is_some_and(|want| want != ident_of(&found.st)) {
        return Err(Refused::changed(&leaf(&found)));
    }
    Ok((found, part))
}

/// Folder `dir`, to put things in (its links inside home followed): not the Trash or a folder in it,
/// by whatever path. What is put there by its name has no record, or that of another item.
fn folder_outside(home: &Home, dir: &str) -> Result<Found, Refused> {
    let found = folder(home, dir)?;
    not_in_trash(home, &found)?;
    Ok(found)
}

/// Refused where folder `dir` (found) is the Trash or in it.
pub(super) fn not_in_trash(home: &Home, dir: &Found) -> Result<(), Refused> {
    if home.in_trash(&dir.parts)?.is_some() { Err(Refused::trash_itself()) } else { Ok(()) }
}

/// Folder `dir`, for what goes back to it (its links inside home followed).
fn folder(home: &Home, dir: &str) -> Result<Found, Refused> {
    let found = home.find(dir, true).map_err(|why| refused_at(dir, why))?;
    if !found.is_folder() {
        return Err(refused_at(dir, Unfound::NotFolder));
    }
    if found.parts.iter().any(|p| upload::staging_name(p.as_bytes())) {
        return Err(refused_at(dir, Unfound::Missing));
    }
    Ok(found)
}

/// The held folder an item found is in, and its name there.
fn place(found: &Found) -> Result<(&Arc<OwnedFd>, &OsString), Refused> {
    found.parent.as_ref().map(|(dir, name)| (dir, name)).ok_or_else(Refused::home_itself)
}

/// `name`, or where `unique` the next free "name 2", "name 3", …, made a folder in `dir`:
/// its name.
fn make_dir_in(dir: &Found, name: &str, unique: bool) -> Result<OsString, Refused> {
    checked_name(name)?;
    for n in 1..=10_000u32 {
        let next = olo_files::trash::nth_name(OsStr::new(name), n);
        let c = cname(&next)?;
        // SAFETY: a held folder and one name; the mode is the umask's to narrow.
        if unsafe { libc::mkdirat(dir.fd.as_raw_fd(), c.as_ptr(), 0o777) } == 0 {
            return Ok(next);
        }
        let e = io::Error::last_os_error();
        match e.kind() {
            io::ErrorKind::AlreadyExists if unique => continue,
            io::ErrorKind::AlreadyExists => return Err(Refused::taken(name)),
            _ if e.raw_os_error() == Some(libc::EACCES) || e.raw_os_error() == Some(libc::EPERM) => {
                return Err(Refused::new("denied", format!(/* words */ "You don’t have permission to make a folder in ~/{}.", dir.said())));
            }
            _ => return Err(Refused::new("failed", format!(/* words */ "The folder couldn’t be made: {e}."))),
        }
    }
    Err(Refused::no_name_left(name))
}

/// [`fo::FolderAsk::MakeFolder`].
pub(crate) fn make_folder(home: &Home, id: u64, dir: &str, name: &str, unique: bool, stop: &AtomicBool) -> FolderSaid {
    let made = (|| {
        let found = folder_outside(home, dir)?;
        if stop.load(Ordering::Relaxed) {
            return Err(Refused::stopped());
        }
        let made = make_dir_in(&found, name, unique)?;
        Ok::<_, Refused>((within(&found, &made), home.item(&found, &made)))
    })();
    match made {
        Ok((path, item)) => FolderSaid::Made { id, path, item },
        Err(why) => why.said(id),
    }
}

/// A new folder for the host folder picker ([`olo_armada_proto::Request::FsMakeFolder`]):
/// `name` (with `exact`) or the next free one in `dir` (a full path, or `~/…`), only in
/// home: its full path.
pub(crate) fn make_folder_at(home_dir: &std::path::Path, dir: &str, name: &str, exact: bool) -> Result<String, (String, String)> {
    let home = Home::open(home_dir).map_err(|e| ("no_home".to_owned(), super::no_home(&e)))?;
    let outside = || ("outside_home".to_owned(), /* words */ "New folders can be made only in your home on this host.".to_owned());
    let rel = if dir.starts_with('/') { home.inside_path(std::path::Path::new(dir)).ok_or_else(outside)? } else { fo::relative_to_home(dir, &home.path.to_string_lossy()).ok_or_else(outside)? };
    let found = folder_outside(&home, &rel).map_err(|why| (why.code.to_owned(), why.words))?;
    let made = make_dir_in(&found, name, !exact).map_err(|why| (why.code.to_owned(), why.words))?;
    let mut full = home.path.clone();
    full.extend(&found.parts);
    full.push(made);
    Ok(full.to_string_lossy().into_owned())
}

/// [`fo::FolderAsk::Rename`]: the entry itself renamed in its folder, never over another. Not an
/// item in the Trash nor its record: each is found by the other's name.
pub(crate) fn rename_item(home: &Home, id: u64, path: &str, name: &str, ident: Option<Ident>, stop: &AtomicBool) -> FolderSaid {
    let done = (|| {
        let (found, part) = located(home, &Source { path: path.to_owned(), ident })?;
        if matches!(part, Some(Part::Item | Part::Record)) {
            return Err(Refused::trash_itself());
        }
        let (dir, old) = place(&found)?;
        let to = checked_name(name)?;
        let parts = &found.parts[..found.parts.len() - 1];
        let new_path = home.said_path(&[parts, &[OsString::from(name)]].concat());
        if old.as_bytes() == name.as_bytes() {
            return Ok((new_path, ident_of(&found.st)));
        }
        let from = cname(old)?;
        if !stat_at(dir.as_raw_fd(), &from).is_ok_and(|st| ident_of(&st) == ident_of(&found.st)) {
            return Err(Refused::changed(&leaf(&found)));
        }
        if stop.load(Ordering::Relaxed) {
            return Err(Refused::stopped());
        }
        match rename(dir, &from, dir, &to) {
            Ok(()) => Ok((new_path, ident_of(&found.st))),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(Refused::taken(name)),
            Err(e) => Err(Refused::new("failed", format!(/* words */ "“{}” couldn’t be renamed: {e}.", old.to_string_lossy()))),
        }
    })();
    match done {
        Ok((path, ident)) => FolderSaid::Renamed { id, path, ident: Some(ident) },
        Err(why) => why.said(id),
    }
}

/// Where a transfer gets the person's choice for names taken: the session hands each
/// [`fo::FolderAsk::Choose`] here; a Cancel, or the stream's end, is a Stop.
pub(crate) type Chooser = mpsc::Receiver<Choice>;
/// How often a change, or a Find, that isn't moving is said all the same: the app gives up
/// on a host that says nothing for 90 seconds.
pub(crate) const STILL_AT_IT: Duration = Duration::from_secs(20);
/// Says what a change is doing on its stream: false where the stream is gone.
pub(crate) type Say = Arc<dyn Fn(FolderSaid) -> bool + Send + Sync>;

/// A change's progress, said at most [`fo::WORKING_PER_SECOND`] times a second while it
/// moves, by a thread that ends with it (nothing is said once it is done), and every
/// [`STILL_AT_IT`] while it doesn't: a disk can take minutes to write a copy through.
struct Ticker {
    done: Arc<(olo_sync::Mutex<bool>, olo_sync::Condvar)>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Ticker {
    fn start(id: u64, progress: Arc<Progress>, say: Say) -> Ticker {
        let done = Arc::new((olo_sync::Mutex::new(false), olo_sync::Condvar::new()));
        let held = done.clone();
        let every = Duration::from_millis(1000 / u64::from(fo::WORKING_PER_SECOND));
        let thread = std::thread::Builder::new()
            .name("home-working".into())
            .spawn(move || {
                let (mut last, mut said_at) = ((u64::MAX, u64::MAX, u64::MAX), Instant::now());
                let (lock, wake) = &*held;
                let mut ended = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !*ended {
                    ended = wake.wait_timeout(ended, every).unwrap_or_else(|e| e.into_inner()).0;
                    if *ended {
                        break;
                    }
                    let now = (progress.done_items.load(Ordering::Relaxed), progress.done_bytes.load(Ordering::Relaxed), progress.total_items.load(Ordering::Relaxed));
                    if now == last && said_at.elapsed() < STILL_AT_IT {
                        continue;
                    }
                    (last, said_at) = (now, Instant::now());
                    let counting = progress.counting.load(Ordering::Relaxed);
                    let total = |n: &std::sync::atomic::AtomicU64| (!counting).then(|| n.load(Ordering::Relaxed)).filter(|n| *n > 0);
                    let current = progress.current.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    let said = FolderSaid::Working { id, files: now.0, bytes: now.1, total_files: total(&progress.total_items), total_bytes: total(&progress.total_bytes), current };
                    if !say(said) {
                        break;
                    }
                }
            })
            .ok();
        Ticker { done, thread }
    }
}

impl Drop for Ticker {
    fn drop(&mut self) {
        *self.done.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.done.1.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// What a copy walks with: its progress, what it passed over, what it copied, the files it
/// wrote, where in the item it is, and Stop.
struct Copying<'a> {
    /// Which item is copied.
    of: Ident,
    progress: &'a Progress,
    skipped: Vec<String>,
    copied: Copied,
    files: Written,
    path: Vec<u8>,
    stop: &'a AtomicBool,
}

/// What a copy read and what it made of it, each by its path from the item copied: an item
/// as it was when it was read, and its copy as it was made. A move to another file system
/// lets go of these alone where they were, as Tracker's does, and only of one whose copy is
/// still there.
#[derive(Default)]
struct Copied {
    from: Tree,
    to: Tree,
}

impl Copied {
    /// Whether neither the original nor its copy at `path` was written to while it compares
    /// the same.
    fn is_sure(&self, path: &[u8]) -> bool {
        self.from.is_sure(path) && self.to.is_sure(path)
    }
}

/// One of the two a copy leaves, an original or its copy, as the other is about to go.
#[derive(Clone, Copy)]
struct Side<'a> {
    /// Its name in a folder held.
    at: (&'a OwnedFd, &'a CStr),
    /// Whether that folder is where the person has it still.
    placed: &'a dyn Fn() -> bool,
    tree: &'a Tree,
}

/// Asked just before `item`, the original or its copy, goes for good: whether the `other` of
/// the two still has at `path` what it had, unchanged, in the same folders all the way, and
/// that, a file held, to be looked at once more as `item` goes. Where a program can't be kept
/// from writing to one of them (`item` is `held`, or not), or could have before (they aren't
/// `sure`), they must read the same too, by the time `stop` is set.
fn other_stays<'a>(other: Side<'a>, path: &[u8], item: (&OwnedFd, &CStr), held: bool, sure: bool, stop: &AtomicBool) -> Option<Option<upload::Other<'a>>> {
    let known = *other.tree.get(path)?;
    let path = path.to_vec();
    let find = move || before(DiskCall::Look, other.at.0, other.at.1).and_then(|()| other.tree.inside(other.at.0, other.at.1, &path));
    let (dir, name) = find().ok()?;
    let kind = stat_at(dir.as_raw_fd(), &name).ok().filter(|st| kept::id_of(st) == known.0)?.st_mode & libc::S_IFMT;
    let is_known = move |st: &libc::stat| if kind == libc::S_IFDIR { kept::id_of(st) == known.0 } else { was(st) == known };
    let stays = move || (other.placed)() && find().and_then(|(dir, name)| stat_at(dir.as_raw_fd(), &name)).is_ok_and(|st| is_known(&st));
    let quiet = if kind == libc::S_IFREG { hold(&dir, &name).ok()? } else { None };
    let known_alike = kind != libc::S_IFREG || (held && quiet.is_some() && sure);
    let alike = stays() && (known_alike || (read_alike(item, (&dir, &name), stop).unwrap_or(false) && stays()));
    alike.then(|| Some(upload::Other::new(quiet, stays)))
}

/// Whether two files, each a name in a folder held, have the same bytes: not once `stop` is
/// set.
fn read_alike(one: (&OwnedFd, &CStr), other: (&OwnedFd, &CStr), stop: &AtomicBool) -> io::Result<bool> {
    let open = |(dir, name): (&OwnedFd, &CStr)| {
        open_at(dir.as_raw_fd(), name, libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOCTTY).map(|fd| std::io::BufReader::with_capacity(256 * 1024, std::fs::File::from(fd)))
    };
    let (mut one, mut other) = (open(one)?, open(other)?);
    while !stop.load(Ordering::Relaxed) {
        let (a, b) = (one.fill_buf()?, other.fill_buf()?);
        let n = a.len().min(b.len());
        if n == 0 {
            return Ok(a.is_empty() && b.is_empty());
        }
        if a[..n] != b[..n] {
            return Ok(false);
        }
        one.consume(n);
        other.consume(n);
    }
    Ok(false)
}

/// Whether an item is one a copy makes again: a file, a folder or a link (not a device, a
/// socket or a pipe).
fn is_copied(st: &libc::stat) -> bool {
    matches!(st.st_mode & libc::S_IFMT, libc::S_IFREG | libc::S_IFDIR | libc::S_IFLNK)
}

/// The deepest a copy goes, as an upload and a download do: each level holds two
/// descriptors, and the daemon's are every agent's.
const MAX_DEPTH: usize = olo_armada_proto::files::home_upload::MAX_DEPTH;

/// Item `name` of folder `from_dir` copied as `to` into folder `to_dir` (both held), and
/// everything in it: a file's bytes, permission bits and times, a folder a level at a
/// time from descriptors opened without following a link, a link made again as the same
/// link. A device, a socket or a pipe is passed over (said in `skipped`, by `shown`). The item
/// itself has to be `copying.of`, whatever has its name by now: `ESTALE` where it isn't.
fn copy_tree(from_dir: &OwnedFd, name: &CString, to_dir: &OwnedFd, to: &CString, shown: &str, copying: &mut Copying, depth: usize) -> io::Result<()> {
    if copying.stop.load(Ordering::Relaxed) {
        return Err(olo_files::progress::cancelled());
    }
    let st = stat_at(from_dir.as_raw_fd(), name)?;
    if depth == 0 && ident_of(&st) != copying.of {
        return Err(io::Error::from_raw_os_error(libc::ESTALE));
    }
    *copying.progress.current.lock().unwrap_or_else(|e| e.into_inner()) = shown.to_owned();
    match st.st_mode & libc::S_IFMT {
        libc::S_IFREG => {
            let src = std::fs::File::from(open_at(from_dir.as_raw_fd(), name, libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOCTTY)?);
            let now = stat_of(src.as_raw_fd())?;
            if ident_of(&now) != ident_of(&st) || now.st_mode & libc::S_IFMT != libc::S_IFREG {
                return Err(io::Error::other(format!(/* words */ "“{shown}” changed as it was copied.")));
            }
            // (The person's alone till it is whole, and written by nobody else meanwhile.)
            let dst = create_at(to_dir.as_raw_fd(), to, 0o600)?;
            let changed = || io::Error::other(format!(/* words */ "“{shown}” changed as it was copied."));
            let held = kept::hold_new(&dst).map_err(|_| changed())?;
            olo_files::copy::copy_data(&src, &dst, now.st_size as u64, copying.progress, copying.stop)?;
            finish(&dst, &now)?;
            let made = was(&stat_of(dst.as_raw_fd())?);
            if !kept::written_alone(&dst, held) {
                return Err(changed());
            }
            copying.copied.from.insert(copying.path.clone(), was(&now));
            copying.copied.to.insert(copying.path.clone(), made);
            copying.files.add(dst);
        }
        libc::S_IFDIR => {
            if depth >= MAX_DEPTH {
                return Err(io::Error::other(format!(/* words */ "“{shown}” holds folders nested more than 128 deep.")));
            }
            let src = open_at(from_dir.as_raw_fd(), name, libc::O_RDONLY | libc::O_DIRECTORY)?;
            if ident_of(&stat_of(src.as_raw_fd())?) != ident_of(&st) {
                return Err(io::Error::other(format!(/* words */ "“{shown}” changed as it was copied.")));
            }
            // SAFETY: a held folder and one name; opened to the person alone till it is whole.
            if unsafe { libc::mkdirat(to_dir.as_raw_fd(), to.as_ptr(), 0o700) } != 0 {
                return Err(io::Error::last_os_error());
            }
            let dst = open_at(to_dir.as_raw_fd(), to, libc::O_RDONLY | libc::O_DIRECTORY)?;
            for child in read_names_while(&src, &|| !copying.stop.load(Ordering::Relaxed))? {
                if upload::staging_name(child.as_bytes()) {
                    continue;
                }
                let c = CString::new(child.as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
                let here = copying.path.len();
                copying.path.push(b'/');
                copying.path.extend_from_slice(child.as_bytes());
                copy_tree(&src, &c, &dst, &c, &format!("{shown}/{}", child.to_string_lossy()), copying, depth + 1)?;
                copying.path.truncate(here);
            }
            let dst = std::fs::File::from(dst);
            finish(&dst, &st)?;
            copying.copied.from.insert(copying.path.clone(), was(&st));
            copying.copied.to.insert(copying.path.clone(), was(&stat_of(dst.as_raw_fd())?));
        }
        libc::S_IFLNK => {
            let src = open_at(from_dir.as_raw_fd(), name, libc::O_PATH)?;
            if ident_of(&stat_of(src.as_raw_fd())?) != ident_of(&st) {
                return Err(io::Error::other(format!(/* words */ "“{shown}” changed as it was copied.")));
            }
            let target = read_link_at(src.as_raw_fd(), c"")?;
            let target = CString::new(target).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
            // SAFETY: the link's words, a held folder and one name; nothing is followed.
            if unsafe { libc::symlinkat(target.as_ptr(), to_dir.as_raw_fd(), to.as_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            copying.copied.from.insert(copying.path.clone(), was(&st));
            copying.copied.to.insert(copying.path.clone(), was(&stat_at(to_dir.as_raw_fd(), to)?));
        }
        _ => copying.skipped.push(shown.to_owned()),
    }
    copying.progress.done_items.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

/// A copy given its source's permission bits (no set-id bits) and times.
fn finish(dst: &std::fs::File, src: &libc::stat) -> io::Result<()> {
    // SAFETY: a descriptor of ours.
    if unsafe { libc::fchmod(dst.as_raw_fd(), src.st_mode & 0o1777) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let times = [libc::timespec { tv_sec: src.st_atime, tv_nsec: src.st_atime_nsec }, libc::timespec { tv_sec: src.st_mtime, tv_nsec: src.st_mtime_nsec }];
    // SAFETY: a descriptor of ours and two times.
    unsafe { libc::futimens(dst.as_raw_fd(), times.as_ptr()) };
    Ok(())
}

/// What there is to copy of item `name` in `dir`: items and bytes, counted from
/// descriptors as the copy walks them.
pub(crate) fn count(dir: &OwnedFd, name: &CString, progress: &Progress, stop: &AtomicBool, depth: usize) {
    if stop.load(Ordering::Relaxed) || depth >= MAX_DEPTH {
        return;
    }
    let Ok(st) = stat_at(dir.as_raw_fd(), name) else { return };
    progress.total_items.fetch_add(1, Ordering::Relaxed);
    match st.st_mode & libc::S_IFMT {
        libc::S_IFREG => {
            progress.total_bytes.fetch_add(st.st_size as u64, Ordering::Relaxed);
        }
        libc::S_IFDIR => {
            let Ok(sub) = open_at(dir.as_raw_fd(), name, libc::O_RDONLY | libc::O_DIRECTORY) else { return };
            for child in read_names_while(&sub, &|| !stop.load(Ordering::Relaxed)).unwrap_or_default() {
                if let Ok(c) = CString::new(child.as_bytes()) {
                    count(&sub, &c, progress, stop, depth + 1);
                }
            }
        }
        _ => {}
    }
}

/// One item a transfer takes, as planned: by its path and the identity it had, found
/// again when its turn comes. A plan holds no descriptor of an item's (ten thousand would
/// be more than the daemon may have, and its agents need them).
struct Planned {
    from: Source,
    /// Its name where it goes, chosen.
    name: OsString,
    /// A name taken there, to be replaced (put in the Trash) first, as it was when the
    /// person was asked about it.
    replace: Option<(Source, Was)>,
    /// The bytes of its files, where it is copied.
    bytes: u64,
}

/// A transfer as planned: its items, and the folder they go into, held, with its path as
/// asked (none for a duplicate: each goes into the folder it is in).
struct Plan {
    items: Vec<Planned>,
    dest: Option<(Arc<Found>, String)>,
}

/// One item of a transfer at its turn, found.
struct Item {
    found: Found,
    /// The folder it goes into (for a duplicate, the one it is in).
    dest: Arc<Found>,
    /// That folder's path, to find it by again.
    dest_path: String,
    name: OsString,
    replace: Option<Found>,
    bytes: u64,
    /// It goes back where it was moved from (Undo).
    goes_back: bool,
}

impl Item {
    /// Whether it still goes where it was to go ([`still_there`]), and that isn't in the Trash now.
    /// Asked right before it is given its name there: writing something through to the disk, or a copy,
    /// can have taken long.
    fn goes_there(&self, home: &Home) -> Result<(), Refused> {
        let now = still_there(home, &self.dest, &self.dest_path)?;
        // (What was moved out of the Trash goes back to `files`, or to the folder in it that it was in,
        // said by its own path, and nowhere else: not where a link in that folder's place leads. By any
        // other path it was in a folder of the person's, which leads to the Trash only by now.)
        if !self.goes_back || !is_of_trash_files(&self.dest_path) {
            return not_in_trash(home, &now);
        }
        if home.is_at_own_path(&now.parts, &self.dest_path)? { Ok(()) } else { Err(Refused::trash_itself()) }
    }
}

impl Planned {
    /// The item found again, and what it replaces: each only while it is still the one
    /// planned, and what it replaces only while nobody has edited it since they were asked.
    fn found(&self, home: &Home, dest: Option<&(Arc<Found>, String)>) -> Result<Item, Refused> {
        let found = locate(home, &self.from)?;
        let (dest, dest_path) = match dest {
            Some((dest, path)) => (dest.clone(), path.clone()),
            None => {
                let dest = folder_of(home, &found, &self.from.path)?;
                let path = dest.said();
                (Arc::new(dest), path)
            }
        };
        let replace =
            self.replace.as_ref().map(|(old, asked)| locate(home, old).and_then(|found| if was(&found.st) == *asked { Ok(found) } else { Err(Refused::changed(&leaf(&found))) })).transpose()?;
        let item = Item { found, dest, dest_path, name: self.name.clone(), replace, bytes: self.bytes, goes_back: false };
        item.goes_there(home).map(|()| item)
    }
}

/// Whether the folder at `path` is still `dest`, the one the person chose: what is put in
/// it goes where they see it, or nowhere.
fn still_there(home: &Home, dest: &Found, path: &str) -> Result<Found, Refused> {
    match home.find(path, true) {
        Ok(now) if ident_of(&now.st) == ident_of(&dest.st) => Ok(now),
        _ => Err(Refused::changed(path.rsplit('/').next().unwrap_or(path))),
    }
}

fn is_file(st: &libc::stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFREG
}

/// The identities of folder `dir` and of every folder above it, up to home.
fn chain(home: &Home, dir: &Found) -> Vec<Ident> {
    let mut idents = Vec::with_capacity(dir.parts.len() + 1);
    for n in 0..=dir.parts.len() {
        let path = dir.parts[..n].iter().map(|p| p.as_bytes()).collect::<Vec<_>>().join(&b'/');
        if let Ok(found) = home.find_bytes(&path, false) {
            idents.push(ident_of(&found.st));
        }
    }
    idents
}

/// The folder item `found` is in.
fn folder_of(home: &Home, found: &Found, asked: &str) -> Result<Found, Refused> {
    let parent = found.parts[..found.parts.len().saturating_sub(1)].iter().map(|p| p.as_bytes()).collect::<Vec<_>>().join(&b'/');
    home.find_bytes(&parent, false).map_err(|why| refused_at(asked, why))
}

/// [`fo::FolderAsk::Transfer`]: `sources` copied, moved or duplicated into `dest`.
/// `say` says what it is doing, `choose` waits for the person's choice where names are
/// taken. Ends with what it placed, and why it stopped where it did.
#[allow(clippy::too_many_arguments)]
pub(crate) fn transfer(ctx: &Ctx, id: u64, op: TransferOp, sources: &[Source], dest: &str, stop: &AtomicBool, say: Say, choose: &Chooser) -> FolderSaid {
    let progress = Arc::new(Progress::default());
    progress.counting.store(true, Ordering::Relaxed);
    let working = || Ticker::start(id, progress.clone(), say.clone());
    // (Said to be at it from the start: finding thousands of items on a slow disk takes long, and so
    // does finding each a free name. Not while the person is asked.)
    let mut ticker = Some(working());
    let mut ask = |names| {
        ticker = None;
        if !say(FolderSaid::Conflicts { id, names }) {
            return Err(Refused::stopped());
        }
        let choice = choose.recv().unwrap_or(Choice::Stop);
        ticker = Some(working());
        Ok(choice)
    };
    let nothing = |stopped| FolderSaid::Done { id, placed: Vec::new(), removed: 0, skipped: Vec::new(), left: None, stopped, gone: Vec::new(), relinked: Vec::new() };
    match plan(&ctx.home, op, sources, dest, stop, &mut ask) {
        Ok(Some(plan)) => run_transfer(ctx, id, op, plan, stop, &progress, ticker),
        Ok(None) => nothing(None),
        Err(why) if why.code == "stopped" => nothing(Some(why.stopped_as())),
        Err(why) => why.said(id),
    }
}

/// What a transfer will do: each item found, where it goes and by what name, the person
/// asked (`ask`) where names are taken. None where the person chose Stop.
fn plan(home: &Home, op: TransferOp, sources: &[Source], dest: &str, stop: &AtomicBool, ask: &mut dyn FnMut(Vec<Conflict>) -> Result<Choice, Refused>) -> Result<Option<Plan>, Refused> {
    let goes_on = || if stop.load(Ordering::Relaxed) { Err(Refused::stopped()) } else { Ok(()) };
    if sources.len() > fo::MAX_SOURCES {
        return Err(Refused::too_many());
    }
    let dest_found = match op {
        TransferOp::Duplicate => None,
        _ => Some(Arc::new(folder_outside(home, dest)?)),
    };
    let dest_chain = dest_found.as_ref().map(|d| chain(home, d)).unwrap_or_default();
    // (Each item found, whether it is a file, and the folder it is in, once a folder;
    // nothing goes into itself. `asked`: what a Replace never puts in the Trash.)
    let mut found: Vec<(Source, OsString, bool, Ident)> = Vec::with_capacity(sources.len());
    let mut asked: HashSet<Ident> = HashSet::new();
    let mut folders: HashMap<Vec<OsString>, Ident> = HashMap::new();
    for src in sources {
        goes_on()?;
        let (item, part) = located(home, src)?;
        if (op == TransferOp::Duplicate && part.is_some()) || (op == TransferOp::Move && part == Some(Part::Record)) {
            return Err(Refused::trash_itself());
        }
        let ident = ident_of(&item.st);
        if dest_chain.contains(&ident) {
            let name = leaf(&item);
            return Err(Refused::new(
                "into_itself",
                if op == TransferOp::Move {
                    format!(/* words */ "“{name}” can’t be moved into itself.")
                } else {
                    format!(/* words */ "“{name}” can’t be copied into itself.")
                },
            ));
        }
        asked.insert(ident);
        let parent = &item.parts[..item.parts.len() - 1];
        let from = match folders.get(parent) {
            Some(from) => *from,
            None => {
                let from = folder_of(home, &item, &src.path)?;
                folders.insert(parent.to_vec(), ident_of(&from.st));
                ident_of(&from.st)
            }
        };
        found.push((Source { path: src.path.clone(), ident: Some(ident) }, item.parts.last().cloned().unwrap_or_default(), is_file(&item.st), from));
    }
    let mut items: Vec<Planned> = Vec::with_capacity(found.len());
    let mut conflicts: Vec<(usize, Conflict)> = Vec::new();
    let mut used: HashSet<(Ident, OsString)> = HashSet::new();
    // (A duplicate's folder, held while its items come one after another.)
    let mut beside_in: Option<Arc<Found>> = None;
    for (src, own, file, from) in found {
        goes_on()?;
        let into = dest_found.as_ref().map_or(from, |d| ident_of(&d.st));
        if op == TransferOp::Move && into == from {
            continue;
        }
        let (name, replace) = if into == from {
            // (Beside itself: "name copy", the next free one, as Tracker names a duplicate.)
            let dest = match (&dest_found, &beside_in) {
                (Some(dest), _) => dest.clone(),
                (None, Some(held)) if ident_of(&held.st) == from => held.clone(),
                _ => beside_in.insert(Arc::new(folder_of(home, &locate(home, &src)?, &src.path)?)).clone(),
            };
            (free_name(&dest, OsStr::new(&olo_files::names::copy_name(&own.to_string_lossy())), &used, stop)?, None)
        } else {
            let dest = dest_found.as_ref().expect("only a duplicate has no folder to go to, and it is beside itself");
            let index = items.len();
            let taken_here = used.contains(&(into, own.clone()));
            let there = within(dest, &own);
            match home.find(&there, false) {
                Ok(old) => {
                    let ident = ident_of(&old.st);
                    let replaceable = file && is_file(&old.st) && !taken_here && !asked.contains(&ident);
                    conflicts.push((index, Conflict { name: own.to_string_lossy().into_owned(), replaceable }));
                    (own, replaceable.then_some((Source { path: there, ident: Some(ident) }, was(&old.st))))
                }
                Err(Unfound::Missing) if taken_here => {
                    conflicts.push((index, Conflict { name: own.to_string_lossy().into_owned(), replaceable: false }));
                    (own, None)
                }
                Err(Unfound::Missing) => (own, None),
                Err(why) => return Err(refused_at(&there, why)),
            }
        };
        used.insert((into, name.clone()));
        items.push(Planned { from: src, name, replace, bytes: 0 });
    }
    let plan = |items| Plan { items, dest: dest_found.clone().map(|found| (found, dest.to_owned())) };
    if conflicts.is_empty() {
        return Ok(Some(plan(items)));
    }
    let choice = ask(conflicts.iter().map(|(_, c)| c.clone()).collect())?;
    if choice == Choice::Stop || stop.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let mut keep = vec![true; items.len()];
    for (at, conflict) in &conflicts {
        match choice {
            Choice::Replace if conflict.replaceable => {}
            Choice::KeepBoth => {
                let dest = dest_found.as_ref().expect("a duplicate has no name taken to ask about");
                let item = &mut items[*at];
                item.replace = None;
                item.name = free_name(dest, &item.name, &used, stop)?;
                used.insert((ident_of(&dest.st), item.name.clone()));
            }
            _ => keep[*at] = false,
        }
    }
    let mut kept = keep.into_iter();
    items.retain(|_| kept.next().unwrap_or(false));
    Ok(Some(plan(items)))
}

/// `items` placed one after another till one fails or Stop, what it is doing (`progress`, which
/// counts still) said by `ticker` as it goes.
fn run_transfer(ctx: &Ctx, id: u64, op: TransferOp, plan: Plan, stop: &AtomicBool, progress: &Progress, ticker: Option<Ticker>) -> FolderSaid {
    let Plan { mut items, dest } = plan;
    // (What there is to copy, counted first; a move is counted by its items.)
    for item in &mut items {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        // (One gone or changed since is found so again at its turn, and said there.)
        let found = if op == TransferOp::Move { None } else { locate(&ctx.home, &item.from).ok() };
        match found.as_ref().and_then(|f| f.parent.as_ref()) {
            None => {
                progress.total_items.fetch_add(1, Ordering::Relaxed);
            }
            Some((dir, name)) => {
                let Ok(c) = cname(name) else { continue };
                let before = progress.total_bytes.load(Ordering::Relaxed);
                count(dir, &c, progress, stop, 0);
                item.bytes = progress.total_bytes.load(Ordering::Relaxed) - before;
            }
        }
    }
    progress.counting.store(false, Ordering::Relaxed);
    let trash = if items.iter().any(|i| i.replace.is_some()) {
        match Trash::open(&ctx.home, true) {
            Ok(trash) => trash,
            Err(why) => return why.said(id),
        }
    } else {
        None
    };
    let mut placed = Vec::new();
    let mut aside = Aside::default();
    let mut stopped = None;
    for item in items {
        if stop.load(Ordering::Relaxed) {
            stopped = Some(Refused::stopped().stopped_as());
            break;
        }
        let find = || item.found(&ctx.home, dest.as_ref());
        let done = with_trash_kept(&ctx.home, find, stop).and_then(|(_kept, item)| place_item(ctx, &item, op, trash.as_ref(), progress, stop, &mut aside));
        let ended = done.map(|done| placed.extend(done)).err().or_else(|| aside.unshut.take());
        if let Some(why) = ended {
            stopped = Some(why.stopped_as());
            break;
        }
    }
    drop(ticker);
    FolderSaid::Done { id, placed, removed: 0, skipped: aside.skipped, left: aside.left, stopped, gone: Vec::new(), relinked: Vec::new() }
}

/// `n` with its thousands set apart ("10,000").
fn thousands(n: usize) -> String {
    super::thousands(n)
}

/// An item's own name, as said.
fn leaf(found: &Found) -> String {
    found.parts.last().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()
}

/// The item `find` gives, about to be moved or copied. Where it is in the Trash or goes there, it is
/// found again with the Trash's folders kept where they are ([`Trash::kept`]), and that is given with
/// it.
fn with_trash_kept(home: &Home, find: impl Fn() -> Result<Item, Refused>, stop: &AtomicBool) -> Result<(Option<Kept>, Item), Refused> {
    let item = find()?;
    if home.in_trash(&item.found.parts)?.or(home.in_trash(&item.dest.parts)?).is_none() {
        return Ok((None, item));
    }
    // (Never without: where it can't be opened, nobody can say that it isn't being emptied.)
    let kept = Trash::open(home, true)?.ok_or_else(no_trash)?.kept(&until(stop))?;
    Ok((Some(kept), find()?))
}

/// A name in `dest` free for `name`: itself, or "name 2", "name 3", …, passing over those
/// there and those this transfer has taken already.
fn free_name(dest: &Found, name: &OsStr, taken: &HashSet<(Ident, OsString)>, stop: &AtomicBool) -> Result<OsString, Refused> {
    let here = ident_of(&dest.st);
    for n in 1..=10_000u32 {
        if stop.load(Ordering::Relaxed) {
            return Err(Refused::stopped());
        }
        let next = olo_files::trash::nth_name(name, n);
        let c = cname(&next)?;
        if taken.contains(&(here, next.clone())) {
            continue;
        }
        match before(DiskCall::Look, &dest.fd, &c).and_then(|()| stat_at(dest.fd.as_raw_fd(), &c)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(next),
            _ => continue,
        }
    }
    Err(Refused::no_name_left(&name.to_string_lossy()))
}

/// One item of a transfer placed: what it replaces first put in the Trash (and put back
/// where the item can't be placed), then a move's rename, or a copy made whole in a
/// holder the listings hide and given its name. A move to another file system is a copy
/// written through before it has its name, and once more after for the name, then what was
/// copied let go of where it was: after a power cut there is the copy or the original,
/// never neither. What is moved or copied is still the item found, looked at right before the rename and
/// as the copy opens it, and it still goes to the folder chosen ([`Item::goes_there`]), looked for right
/// before anything there has another name: writing what it replaces and the holder through to the disk
/// can take long. Where either isn't so, what it replaces is put back. A copy whose
/// name the disk can't keep is taken back, unless somebody has changed it by then: it stays, and so does
/// the original, which is said.
/// None where it is passed over: a device, a socket or a pipe can be moved, but not copied.
fn place_item(ctx: &Ctx, item: &Item, op: TransferOp, trash: Option<&Trash>, progress: &Progress, stop: &AtomicBool, aside: &mut Aside) -> Result<Option<Placed>, Refused> {
    let home = &*ctx.home;
    // Undo can ask for a move without a transfer plan.
    if op == TransferOp::Move && home.in_trash(&item.found.parts)? == Some(Part::Record) {
        return Err(Refused::trash_itself());
    }
    let (from_dir, from_name) = place(&item.found)?;
    let from_c = cname(from_name)?;
    let to_c = cname(&item.name)?;
    let shown = from_name.to_string_lossy().into_owned();
    // (Still the item found, or nothing is done with it.)
    let is_it = || stat_at(from_dir.as_raw_fd(), &from_c).is_ok_and(|st| ident_of(&st) == ident_of(&item.found.st));
    if !is_it() {
        return Err(Refused::changed(&shown));
    }
    let mut pass_over = || {
        aside.skipped.push(shown.clone());
        progress.done_items.fetch_add(1, Ordering::Relaxed);
        Ok(None)
    };
    if op != TransferOp::Move && !is_copied(&item.found.st) {
        return pass_over();
    }
    // (Room for a copy, as an upload keeps it, before anything is replaced.)
    let room_for = |bytes| upload::room_for(&ctx.engine, &item.dest, bytes).map_err(|why| Refused::new(why.code, why.error));
    let mut room = if op == TransferOp::Move { None } else { Some(room_for(item.bytes)?) };
    let replaced = match (&item.replace, trash) {
        (Some(old), Some(trash)) => {
            let put = trash.kept(&until(stop)).and_then(|trash| trash.put(home, old, &|| item.goes_there(home).is_ok(), stop));
            let stays = |why: Refused| Refused::new(why.code, format!(/* words */ "“{}” couldn’t be replaced: {}", item.name.to_string_lossy(), why.words));
            // (Where it is the folder that isn't there, that is why.)
            Some(put.map_err(|why| item.goes_there(home).err().unwrap_or_else(|| stays(why)))?)
        }
        _ => None,
    };
    let put_back = |why: Refused| {
        // (Whatever Stop says: nothing takes its place.)
        if let (Some(receipt), Some(trash)) = (&replaced, trash)
            && let Err(left) = trash.kept(&|| true).and_then(|trash| trash.put_back(home, receipt, &mut None))
        {
            tracing::warn!(words = %left.words, "an item replaced couldn’t be put back from the host's Trash");
        }
        why
    };
    // (In the Trash by its own path, which Undo and Redo go by: `Item::goes_there`.)
    let from_path = home.said_path(&item.found.parts);
    let to_path = home.said_path(&[&item.dest.parts[..], std::slice::from_ref(&item.name)].concat());
    let mut disk = None;
    if op == TransferOp::Move {
        let not_moved = |e: io::Error| Refused::new("failed", format!(/* words */ "“{shown}” couldn’t be moved: {e}."));
        let refused = Cell::new(None);
        let may = || {
            // (The item last: looking for the folder takes a while too.)
            let why = item.goes_there(home).err().or_else(|| (!is_it()).then(|| Refused::changed(&shown)));
            let goes = why.is_none();
            refused.set(why);
            goes
        };
        let moved = match trash::rename_it((from_dir, &from_c), (&item.dest.fd, &to_c), may) {
            // (It is where it goes, though without its own mode: it is said to be, and that too.)
            Err(e) if StillMoved::says(&e) => {
                aside.unshut = Some(not_moved(e));
                Ok(())
            }
            moved => moved,
        };
        match moved {
            Ok(()) => {
                progress.done_items.fetch_add(1, Ordering::Relaxed);
                return Ok(Some(Placed { from: from_path, to: to_path, ident: Some(ident_of(&item.found.st)), replaced }));
            }
            Err(e) if e.raw_os_error() == Some(libc::EXDEV) && !is_copied(&item.found.st) => return pass_over(),
            Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
                // (Its disk held before a byte is written there: it is asked afterwards.)
                disk = Some(disk_of(&item.dest.fd, c".").map_err(|e| put_back(not_moved(e)))?);
                // (To another file system, a copy: what is in it counted now, in place of
                // the one item it was, and given room.)
                let before = progress.total_bytes.load(Ordering::Relaxed);
                count(from_dir, &from_c, progress, stop, 0);
                progress.total_items.fetch_sub(1, Ordering::Relaxed);
                room = Some(room_for(progress.total_bytes.load(Ordering::Relaxed) - before).map_err(put_back)?);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(put_back(Refused::taken(&item.name.to_string_lossy()))),
            Err(e) if e.raw_os_error() == Some(libc::ESTALE) => return Err(put_back(refused.take().unwrap_or_else(|| Refused::changed(&shown)))),
            Err(e) => return Err(put_back(not_moved(e))),
        }
    }
    if !is_it() {
        return Err(put_back(Refused::changed(&shown)));
    }
    // (The folder the original is in, where it is still where the person has it.)
    let from_folder = || folder_of(home, &item.found, &item.found.said()).ok().filter(|dir| stat_of(from_dir.as_raw_fd()).is_ok_and(|st| ident_of(&st) == ident_of(&dir.st)));
    let made = (|| {
        let mut holder = upload::Holder::make(&ctx.engine, &item.dest)?;
        let mut copying = Copying { of: ident_of(&item.found.st), progress, skipped: Vec::new(), copied: Copied::default(), files: Written::default(), path: Vec::new(), stop };
        copy_tree(from_dir, &from_c, &holder.fd, &to_c, &shown, &mut copying, 0)?;
        let st = stat_at(holder.fd.as_raw_fd(), &to_c)?;
        let files = std::mem::take(&mut copying.files);
        disk.as_ref().map_or(Ok(()), |disk| written_through(disk, files, &holder.fd, &[&to_c], &[]))?;
        if let Err(why) = item.goes_there(home) {
            return Err(io::Error::other(why.words));
        }
        holder.publish(&to_c, &to_c, &mut copying.copied.to)?;
        let mut both = false;
        if let Some(Err(e)) = disk.as_ref().map(|disk| written_through(disk, Written::default(), &item.dest.fd, &[&to_c], &[&holder.fd])) {
            let copied = &copying.copied;
            // (To its end, whatever Stop says: half a copy is no use to anyone.)
            let on = AtomicBool::new(false);
            let original = Side { at: (from_dir, &from_c), placed: &|| from_folder().is_some(), tree: &copied.from };
            if holder.take_back(&to_c, &copied.to, &mut |path, copy, held| other_stays(original, path, copy, held, copied.is_sure(path), &on)) {
                return Err(e);
            }
            tracing::warn!(error = %e, "a moved item's copy its disk didn't keep can't be taken back whole: the original stays too");
            both = true;
        }
        Ok::<_, io::Error>((st, copying.skipped, copying.copied, both))
    })();
    drop(room);
    let (st, skipped, copied, both) = match made {
        Ok(made) => made,
        Err(e) => {
            let why = if e.kind() == io::ErrorKind::Interrupted {
                Refused::stopped()
            } else if e.kind() == io::ErrorKind::AlreadyExists {
                Refused::taken(&item.name.to_string_lossy())
            } else if e.raw_os_error() == Some(libc::ESTALE) {
                Refused::changed(&shown)
            } else if e.get_ref().is_some() {
                // (Said by the copy itself, whole.)
                Refused::new("failed", super::ended(&e.to_string()))
            } else {
                Refused::new("failed", format!(/* words */ "“{shown}” couldn’t be copied: {e}."))
            };
            return Err(put_back(why));
        }
    };
    aside.skipped.extend(skipped);
    let original_goes = || {
        let Some(dir) = from_folder() else { return false };
        match upload::Holder::taking(&ctx.engine, &dir) {
            Ok(out) => {
                let copy = Side { at: (&item.dest.fd, &to_c), placed: &|| item.goes_there(home).is_ok(), tree: &copied.to };
                let mut may = |path: &[u8], original: (&OwnedFd, &CStr), held: bool| other_stays(copy, path, original, held, copied.is_sure(path), stop);
                out.let_go(&from_c, &copied.from, &mut may, stop)
            }
            Err(error) => {
                tracing::warn!(%error, "a moved item's original can’t be taken out of its folder, so it stays");
                false
            }
        }
    };
    if op == TransferOp::Move && (both || !original_goes()) {
        aside.left.get_or_insert_with(|| item.found.said());
    }
    Ok(Some(Placed { from: from_path, to: to_path, ident: Some(ident_of(&st)), replaced }))
}

/// What a transfer says besides what it placed: what it passed over, the first item
/// moved to another file system whose original partly stayed, and why a folder it did place
/// hasn't its own mode, which ends it.
#[derive(Default)]
struct Aside {
    skipped: Vec<String>,
    left: Option<String>,
    unshut: Option<Refused>,
}

/// [`fo::FolderAsk::Return`]: each item placed moved back from where it is (`to`) to
/// where it was (`from`): only while it is still the one placed, never over anything;
/// Undo of a move or a rename, and (from and to swapped) its Redo.
pub(crate) fn return_items(ctx: &Ctx, id: u64, items: &[Placed], stop: &AtomicBool, say: Say) -> FolderSaid {
    let home = &*ctx.home;
    if items.len() > fo::MAX_SOURCES {
        return Refused::too_many().said(id);
    }
    let progress = Arc::new(Progress::default());
    progress.total_items.store(items.len() as u64, Ordering::Relaxed);
    let _ticker = Ticker::start(id, progress.clone(), say);
    let mut placed = Vec::new();
    let mut aside = Aside::default();
    let mut stopped = None;
    for back in items {
        if stop.load(Ordering::Relaxed) {
            stopped = Some(Refused::stopped().stopped_as());
            break;
        }
        let done = (|| {
            let (dir, name) = back.from.rsplit_once('/').unwrap_or(("", back.from.as_str()));
            checked_name(name)?;
            let find = || {
                let found = locate(home, &Source { path: back.to.clone(), ident: back.ident })?;
                Ok(Item { found, dest: Arc::new(folder(home, dir)?), dest_path: dir.to_owned(), name: OsString::from(name), replace: None, bytes: 0, goes_back: true })
            };
            let (_kept, item) = with_trash_kept(home, find, stop)?;
            let done = place_item(ctx, &item, TransferOp::Move, None, &progress, stop, &mut aside)?;
            // (As it was asked, by which the app knows its step and what was replaced there; in the
            // Trash by its own path.)
            Ok::<_, Refused>(done.map(|done| if is_of_trash_files(&done.from) { done } else { Placed { from: back.to.clone(), ..done } }))
        })();
        let ended = done.map(|done| placed.extend(done)).err().or_else(|| aside.unshut.take());
        if let Some(why) = ended {
            stopped = Some(why.stopped_as());
            break;
        }
    }
    FolderSaid::Done { id, placed, removed: 0, skipped: aside.skipped, left: aside.left, stopped, gone: Vec::new(), relinked: Vec::new() }
}

/// [`fo::FolderAsk::Trash`].
pub(crate) fn trash_items(home: &Home, id: u64, items: &[Source], stop: &AtomicBool, say: Say) -> FolderSaid {
    if items.len() > fo::MAX_SOURCES {
        return Refused::too_many().said(id);
    }
    let trash = match Trash::open(home, true) {
        Ok(Some(trash)) => trash,
        Ok(None) => return no_trash().said(id),
        Err(why) => return why.said(id),
    };
    let progress = Arc::new(Progress::default());
    progress.total_items.store(items.len() as u64, Ordering::Relaxed);
    let _ticker = Ticker::start(id, progress.clone(), say);
    let mut receipts: Vec<TrashReceipt> = Vec::new();
    let mut ended = Ok(());
    for some in items.chunks(TRASHED_AT_ONCE) {
        ended = trash.kept(&until(stop)).and_then(|trash| {
            trash_some(home, &trash, some, stop, |receipt| {
                receipts.push(receipt);
                progress.done_items.fetch_add(1, Ordering::Relaxed);
            })
        });
        if ended.is_err() {
            break;
        }
    }
    FolderSaid::Trashed { id, receipts, stopped: ended.err().map(Refused::stopped_as) }
}

/// The items whose records are written to the disk together ([`trash::write_through`]).
const TRASHED_AT_ONCE: usize = 64;

/// The item `src` names, to move to the Trash. One in it already stays there: Delete
/// removes it.
pub(super) fn to_trash(home: &Home, src: &Source) -> Result<Found, Refused> {
    let (found, part) = located(home, src)?;
    if part == Some(Part::Record) {
        return Err(Refused::trash_itself());
    }
    if matches!(part, Some(Part::Item | Part::InItem)) {
        return Err(Refused::in_trash("in_trash", &leaf(&found)));
    }
    Ok(found)
}

/// `items` moved to the Trash in turn, each `done` with its receipt, till one can’t be:
/// their records written first, together, up to that one.
fn trash_some(home: &Home, trash: &Kept, items: &[Source], stop: &AtomicBool, mut done: impl FnMut(TrashReceipt)) -> Result<(), Refused> {
    let (mut went, mut records, mut ended) = (Vec::new(), Vec::new(), Ok(()));
    for src in items {
        match to_trash(home, src).and_then(|found| Ok((trash.record(home, &found.parts, &found.st, 1, stop)?, found))) {
            Ok((record, found)) => {
                records.push(record);
                went.push((src, ident_of(&found.st), found.parts));
            }
            Err(why) => {
                ended = Err(why);
                break;
            }
        }
    }
    trash::write_through(&records.iter().collect::<Vec<_>>())?;
    for ((src, ident, origin), record) in went.into_iter().zip(records) {
        // (Found again: one before it may have taken it along, or it changed meanwhile.)
        let found = to_trash(home, src)?;
        let Some((parent, name)) = found.parent.as_ref().filter(|_| ident_of(&found.st) == ident && found.parts == origin) else {
            return Err(Refused::changed(&leaf(&found)));
        };
        if stop.load(Ordering::Relaxed) {
            return Err(Refused::stopped());
        }
        done(trash.take_in(home, parent, name, &origin, record, &mut |dir, name, _| stat_at(dir.as_raw_fd(), name).is_ok_and(|st| ident_of(&st) == ident), &mut |_| Ok(()), stop)?);
    }
    ended
}

/// [`fo::FolderAsk::PutBack`]: each, though one before it can't be.
pub(crate) fn put_back(home: &Home, id: u64, receipts: &[TrashReceipt], stop: &AtomicBool, say: Say) -> FolderSaid {
    // (No Trash at all: what was in it is nowhere.)
    if matches!(Trash::open(home, false), Ok(None)) && receipts.len() <= fo::MAX_SOURCES {
        let gone = (0..receipts.len() as u32).collect();
        return FolderSaid::Done { id, placed: Vec::new(), removed: 0, skipped: Vec::new(), left: None, stopped: Some(no_trash().stopped_as()), gone, relinked: Vec::new() };
    }
    let progress = Arc::new(Progress::default());
    progress.total_items.store(receipts.len() as u64, Ordering::Relaxed);
    let (mut stayed, mut nowhere, mut looked) = (None, Vec::new(), None);
    let said = with_trash(home, id, receipts.len(), stop, say, &progress, |trash, at| {
        let placed = trash.kept(&until(stop)).and_then(|trash| trash.put_back(home, &receipts[at], &mut looked));
        progress.done_items.fetch_add(1, Ordering::Relaxed);
        Ok(placed
            .map_err(|why| {
                nowhere.extend(why.isnt_there().then_some(at as u32));
                stayed.get_or_insert_with(|| why.stopped_as());
            })
            .ok())
    });
    match said {
        // (Why the first of them stayed, though a Stop came after: only that says it didn't.)
        FolderSaid::Done { id, placed, removed, skipped, left, stopped, relinked, .. } => FolderSaid::Done { id, placed, removed, skipped, left, stopped: stayed.or(stopped), gone: nowhere, relinked },
        other => other,
    }
}

/// The item `src` names, where it is directly in the Trash's `files`: its name there, and
/// which item it is.
fn in_trash(home: &Home, src: &Source) -> Result<(OsString, Ident), Refused> {
    let (found, part) = located(home, src)?;
    let (_, name) = place(&found)?;
    if part != Some(Part::Item) {
        return Err(Refused::not_in_trash("not_in_trash", &name.to_string_lossy()));
    }
    Ok((name.clone(), ident_of(&found.st)))
}

/// [`fo::FolderAsk::Restore`].
pub(crate) fn restore(home: &Home, id: u64, items: &[Source], stop: &AtomicBool, say: Say) -> FolderSaid {
    let progress = Arc::new(Progress::default());
    progress.total_items.store(items.len() as u64, Ordering::Relaxed);
    with_trash(home, id, items.len(), stop, say, &progress, |trash, at| {
        let trash = trash.kept(&until(stop))?;
        let (name, ident) = in_trash(home, &items[at])?;
        let placed = trash.restore(home, &name, ident)?;
        progress.done_items.fetch_add(1, Ordering::Relaxed);
        Ok(Some(placed))
    })
}

/// [`fo::FolderAsk::Delete`]: items directly in the Trash removed for good.
pub(crate) fn delete(home: &Home, id: u64, items: &[Source], stop: &AtomicBool, say: Say) -> FolderSaid {
    let progress = Arc::new(Progress::default());
    let mut removing = None;
    let said = with_trash(home, id, items.len(), stop, say, &progress, |trash, at| {
        let (name, ident) = in_trash(home, &items[at])?;
        let removing = match &mut removing {
            Some(removing) => removing,
            none => none.insert(trash.removing(stop)?),
        };
        if !removing.remove(&name, ident, None, &mut None, stop, &progress.done_items)? {
            return Err(Refused::not_in_trash("not_found", &name.to_string_lossy()));
        }
        Ok(None)
    });
    drop(removing);
    match said {
        FolderSaid::Done { id, placed, skipped, left, stopped, gone, relinked, .. } => {
            FolderSaid::Done { id, placed, removed: progress.done_items.load(Ordering::Relaxed), skipped, left, stopped, gone, relinked }
        }
        other => other,
    }
}

/// [`fo::FolderAsk::EmptyTrash`]: of what is in the Trash now, all, or `only` these.
pub(crate) fn empty_trash(home: &Home, id: u64, only: Option<&[Trashed]>, stop: &AtomicBool, say: Say) -> FolderSaid {
    let trash = match Trash::open(home, false) {
        Ok(Some(trash)) => trash,
        Ok(None) => return FolderSaid::Done { id, placed: Vec::new(), removed: 0, skipped: Vec::new(), left: None, stopped: None, gone: Vec::new(), relinked: Vec::new() },
        Err(why) => return why.said(id),
    };
    let progress = Arc::new(Progress::default());
    let ticker = Ticker::start(id, progress.clone(), say);
    let mut relinked = Vec::new();
    let stopped = trash.empty(only, stop, &progress, &mut relinked).err().map(Refused::stopped_as);
    drop(ticker);
    FolderSaid::Done { id, placed: Vec::new(), removed: progress.done_items.load(Ordering::Relaxed), skipped: Vec::new(), left: None, stopped, gone: Vec::new(), relinked }
}

pub(super) fn no_trash() -> Refused {
    Refused::new("not_found", /* words */ "There’s no Trash on this host yet.")
}

/// `count` acts on the Trash, one after another till one refuses or Stop, `progress` said
/// as they move it: what they placed, and why they stopped where they did.
fn with_trash(home: &Home, id: u64, count: usize, stop: &AtomicBool, say: Say, progress: &Arc<Progress>, mut act: impl FnMut(&Trash, usize) -> Result<Option<Placed>, Refused>) -> FolderSaid {
    if count > fo::MAX_SOURCES {
        return Refused::too_many().said(id);
    }
    let trash = match Trash::open(home, false) {
        Ok(Some(trash)) => trash,
        Ok(None) => return no_trash().said(id),
        Err(why) => return why.said(id),
    };
    let _ticker = Ticker::start(id, progress.clone(), say);
    let mut placed = Vec::new();
    let mut stopped = None;
    for at in 0..count {
        if stop.load(Ordering::Relaxed) {
            stopped = Some(Refused::stopped().stopped_as());
            break;
        }
        match act(&trash, at) {
            Ok(done) => placed.extend(done),
            Err(why) => {
                stopped = Some(why.stopped_as());
                break;
            }
        }
    }
    FolderSaid::Done { id, placed, removed: 0, skipped: Vec::new(), left: None, stopped, gone: Vec::new(), relinked: Vec::new() }
}
