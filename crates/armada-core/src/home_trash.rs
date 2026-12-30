//! The host's Trash, for a person's file manager: the freedesktop Trash of the account
//! (`~/.local/share/Trash`, [`fo::TRASH`]), its records written as Tracker writes them
//! (`olo_files::trash::record_for`), so the host's own tools see the same Trash.
//!
//! **Inside home, by descriptor.** `~/.local/share` is found from home's descriptor as any
//! path is ([`Home::find`]), so a person may keep it elsewhere in home by a link. `Trash`,
//! and `files` and `info` in it, are folders of the account's own on one disk, opened with
//! `O_NOFOLLOW` from the folder each is in: where one is a link nothing is moved to it, and
//! nothing where it leads is ever emptied. They are held open, and every act is one call
//! on a held folder and a single name: a record made new (`O_EXCL`, never through a link),
//! an item moved in or out by `renameat2(RENAME_NOREPLACE)`, which never replaces
//! anything. Put Back reads where an item came from in its record and finds that place
//! in home again: a record that names a place outside home is refused.
//!
//! **Never in folders that are being emptied.** Tracker's Empty Trash gives the names `files` and
//! `info` to two empty folders and deletes what is in those that had them. So whatever moves an
//! item in or out is an act of [`Kept`]: the two folders as they are now, which keep their names
//! until it is dropped (`olo_files::trash::hold_folders`). A removal goes by its turn instead,
//! which no emptying can have at the same time ([`Trash::turn`]).
//!
//! **Only what was trashed.** A receipt names an item and its record by their identities;
//! Put Back moves nothing unless both are still those. An item is moved there only while it
//! is what was meant, looked at again once it is there and given back where it isn't.
//!
//! **Removed for good only out of the Trash.** An item goes by the identity it had when the
//! person was asked, and leaves `files` before anything in it is removed ([`Removing`]):
//! into a folder beside it named and locked as Tracker names and locks its own
//! (`.emptying`, `.emptying 2`, …), so nobody can put half of it back, one removal runs at a
//! time in whatever program, and what a stop, a failure or a crash leaves comes back to the
//! Trash. Then it goes a folder at a time from held descriptors, never following a link and
//! never into another file system. Of a folder with no record only what was seen in it as its
//! removal began goes, each thing matched with that right before.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::FileExt as _;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use olo_armada_proto::files::home_take::LEFT_IN_TRASH;
use olo_armada_proto::folders::{self as fo, Ident, Placed, Relinked, TrashReceipt, Trashed, Visit};
use olo_files::file::{NotShut, OwnFolder, StillMoved, TO_MOVE};
use olo_files::kept::{self, Locked, Quiet, Tree, Was, if_there, same_but_name, was};
use olo_files::progress::Progress;
use olo_files::trash::{Folders, FoldersHeld, GivesModes, MODES, OpenedUp, Restored, Unshut, hold_folders};
use sha2::Digest as _;

use super::changes::{Refused, refused_at};
use super::{DiskCall, Found, Home, before, create_at, hold, ident_of, mode_written, names_written, open_at, read_names, read_names_while, shut, stat_at, stat_of};

/// The host's Trash, held: itself, its `files` and `info` folders as they were when it was opened,
/// and which folder `files` is.
#[derive(Clone)]
pub(crate) struct Trash {
    top: Arc<OwnedFd>,
    files: Arc<OwnedFd>,
    info: Arc<OwnedFd>,
    files_ident: Ident,
    dev: u64,
}

/// The Trash while its `files` and `info` stay the folders that have those names ([`Trash::kept`]):
/// what moves an item in or out of it. Tracker's Empty Trash waits for this to be dropped, so it is
/// held for a few items at a time, and never while the turn is waited for.
pub(crate) struct Kept {
    trash: Trash,
    _held: FoldersHeld,
}

impl std::ops::Deref for Kept {
    type Target = Trash;
    fn deref(&self) -> &Trash {
        &self.trash
    }
}

/// The most records written through at once ([`write_through`]).
const WRITTEN_AT_ONCE: usize = 16;

/// An item's record in the Trash, and the place it keeps there for the item. Removed
/// again as it is dropped, unless the item took its place.
pub(crate) struct Record {
    info: Arc<OwnedFd>,
    slot: OsString,
    /// Which of the names an item may have there `slot` is.
    n: u32,
    name: CString,
    ident: Ident,
    /// Which its item is.
    item: Ident,
    file: File,
    taken: bool,
}

impl Record {
    pub(crate) fn place(&self) -> Place {
        Place { slot: self.slot.clone(), record: self.ident, item: self.item }
    }
}

/// A place kept in the Trash for an item: the item's name in `files`, and which its record and it
/// are.
pub(crate) struct Place {
    pub(crate) slot: OsString,
    pub(crate) record: Ident,
    pub(crate) item: Ident,
}

impl Drop for Record {
    fn drop(&mut self) {
        if !self.taken
            && let Err(error) = unlink_same(&self.info, &self.name, self.ident)
        {
            tracing::warn!(%error, slot = ?self.slot, "a record that no item came for is left in the Trash");
        }
    }
}

/// `name` in folder `dir` (held) removed, while it is still `ident`: an error where that can be
/// there still.
fn unlink_same(dir: &OwnedFd, name: &CStr, ident: Ident) -> io::Result<()> {
    if there(dir, name)?.is_none_or(|st| ident_of(&st) != ident) {
        return Ok(());
    }
    before(DiskCall::Unlink, dir, name)?;
    // SAFETY: a held folder and one name.
    let gone = if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) };
    if_there(gone).map(drop)
}

/// `name` in folder `dir` (held) looked at: none where nothing has it, or can have it, there.
fn there(dir: &OwnedFd, name: &CStr) -> io::Result<Option<libc::stat>> {
    before(DiskCall::Look, dir, name)?;
    match stat_at(dir.as_raw_fd(), name) {
        Ok(st) => Ok(Some(st)),
        // (An item's name can be so long that its record's would be too long.)
        Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ENAMETOOLONG) => Ok(None),
        Err(e) => Err(e),
    }
}

/// `records` written through to the disk, together: they share its commits, where one
/// after another each waits for its own (3,000 items took over two minutes to trash). Their names
/// too: an item in the Trash after a power cut has its record there.
pub(crate) fn write_through(records: &[&Record]) -> Result<(), Refused> {
    let next = AtomicUsize::new(0);
    let each = || -> io::Result<()> {
        while let Some(record) = records.get(next.fetch_add(1, Ordering::Relaxed)) {
            record.file.sync_data()?;
        }
        Ok(())
    };
    std::thread::scope(|scope| {
        // (A thread that can’t be started leaves its share to the others, this one too.)
        let others: Vec<_> = (1..records.len().min(WRITTEN_AT_ONCE)).map_while(|_| std::thread::Builder::new().name("trash-records".into()).spawn_scoped(scope, each).ok()).collect();
        let own = each();
        others.into_iter().map(|other| other.join().unwrap_or_else(|_| Err(io::Error::other("a write ended early")))).fold(own, Result::and)
    })
    .and_then(|()| records.first().map_or(Ok(()), |record| names_written(&record.info)))
    .map_err(|e| no_record(&e))
}

fn c(name: &OsStr) -> Result<CString, Refused> {
    CString::new(name.as_bytes()).map_err(|_| Refused::not_a_name(&name.to_string_lossy()))
}

fn other_disk(name: &OsStr) -> Refused {
    Refused::new("other_disk", format!(/* words */ "“{}” is on another disk than your home’s Trash, so it can’t be moved to the Trash.", name.to_string_lossy()))
}

fn no_record(e: &io::Error) -> Refused {
    Refused::new("failed", format!(/* words */ "The Trash on this host can’t take a record: {e}."))
}

/// When a record was written, as a [`Visit`] has it.
fn written_ns(st: &libc::stat) -> i64 {
    st.st_mtime.saturating_mul(1_000_000_000).saturating_add(st.st_mtime_nsec)
}

/// When an item last changed (what is in it, its name, how many names it has), as a [`Visit`]
/// has it of one with no record.
fn changed_ns(st: &libc::stat) -> i64 {
    st.st_ctime.saturating_mul(1_000_000_000).saturating_add(st.st_ctime_nsec)
}

/// [`changed_ns`] of an item as it was.
fn last_changed(was: &Was) -> i64 {
    was.1[3].saturating_mul(1_000_000_000).saturating_add(was.1[4])
}

/// Which time item `st` was put in the Trash, by its `record`.
fn visit_of(st: &libc::stat, record: Option<libc::stat>) -> Visit {
    match record {
        Some(record) => Visit { record: Some(ident_of(&record)), at_ns: written_ns(&record) },
        None => Visit { record: None, at_ns: changed_ns(st) },
    }
}

fn record_name(slot: &OsStr) -> OsString {
    let mut name = slot.to_os_string();
    name.push(".trashinfo");
    name
}

/// `name` made a folder in `dir` (held) where nothing is there, `mode` before the umask.
fn make_dir(dir: &OwnedFd, name: &OsStr, mode: libc::mode_t) -> io::Result<()> {
    let name = CString::new(name.as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: a held folder and one name.
    if unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), mode) } == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    if e.kind() == io::ErrorKind::AlreadyExists { Ok(()) } else { Err(e) }
}

/// Before the first item moves, each new folder on the way to its
/// file and receipt must have a name that survives a power cut.
fn make_trash_dir(dir: &OwnedFd, name: &OsStr, mode: libc::mode_t) -> io::Result<()> {
    make_dir(dir, name, mode)?;
    names_written(dir)
}

/// Why the Trash can't be opened, from what finding it said.
fn unopened(why: super::Unfound) -> Refused {
    match why {
        super::Unfound::Out { .. } => Refused::new("outside_home", /* words */ "The Trash on this host leads out of your home, so nothing is moved to it from here."),
        why => Refused::new(why.code(), format!(/* words */ "The Trash on this host can’t be opened: {}", why.said(fo::TRASH))),
    }
}

fn no_folder(path: &str) -> Refused {
    Refused::new("not_a_folder", format!(/* words */ "~/{path} isn’t a folder, so the Trash on this host can’t be used."))
}

fn unmade(e: &io::Error) -> Refused {
    Refused::new("failed", format!(/* words */ "The Trash on this host can’t be made: {e}."))
}

/// Folder `path` of the Trash (its last name in `dir`, held), the account's own and never a
/// link: made where it isn't there when `make`, none where it isn't and isn't to be made.
fn own_folder(home: &Home, dir: &OwnedFd, path: &str, make: bool) -> Result<Option<(OwnedFd, libc::stat)>, Refused> {
    let name = path.rsplit('/').next().unwrap_or(path);
    let name_c = c(OsStr::new(name))?;
    let open = || open_at(dir.as_raw_fd(), &name_c, libc::O_PATH | libc::O_DIRECTORY);
    let opened = match open() {
        Err(e) if e.kind() == io::ErrorKind::NotFound && make => {
            make_trash_dir(dir, OsStr::new(name), 0o700).map_err(|e| unmade(&e))?;
            open()
        }
        opened => opened,
    };
    let fd = match opened {
        Ok(fd) => fd,
        Err(e) if e.kind() == io::ErrorKind::NotFound && !make => return Ok(None),
        // (A file, or a link: one that leads out of home, or round in a loop, is said so.)
        Err(e) if e.kind() == io::ErrorKind::NotADirectory => {
            return Err(match home.find(path, true) {
                Err(why @ (super::Unfound::Out { .. } | super::Unfound::Loop)) => unopened(why),
                _ => no_folder(path),
            });
        }
        Err(e) => return Err(unopened(super::Unfound::of(e))),
    };
    let st = stat_of(fd.as_raw_fd()).map_err(io_failed)?;
    // SAFETY: no arguments, no failure.
    if st.st_uid != unsafe { libc::geteuid() } {
        return Err(unopened(super::Unfound::Denied));
    }
    Ok(Some((fd, st)))
}

impl Trash {
    /// The Trash of `home`, made where it isn't there yet when `make`; none where it
    /// isn't and isn't to be made.
    pub(crate) fn open(home: &Home, make: bool) -> Result<Option<Trash>, Refused> {
        // (The folders above it found from home, and made where they aren't there: one that
        // is a link out, or a file, refuses.)
        for path in [".local", ".local/share"] {
            match home.find(path, true) {
                Ok(found) if found.is_folder() => {}
                Ok(_) => return Err(no_folder(path)),
                Err(super::Unfound::Missing) if make => {
                    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
                    let parent = home.find(dir, true).map_err(unopened)?;
                    make_trash_dir(&parent.fd, OsStr::new(name), 0o755).map_err(|e| unmade(&e))?;
                }
                Err(super::Unfound::Missing) => return Ok(None),
                Err(why) => return Err(unopened(why)),
            }
        }
        let share = home.find(SHARE, true).map_err(unopened)?;
        let Some((trash, st)) = own_folder(home, &share.fd, fo::TRASH, make)? else { return Ok(None) };
        let Some((files, files_st)) = own_folder(home, &trash, fo::TRASH_FILES, make)? else { return Ok(None) };
        // (Made wherever `files` is there: what is in that is in the Trash, with no records.)
        let Some((info, info_st)) = own_folder(home, &trash, &format!("{}/info", fo::TRASH), true)? else { return Ok(None) };
        if files_st.st_dev != st.st_dev || info_st.st_dev != st.st_dev {
            return Err(unopened(super::Unfound::of(io::Error::from_raw_os_error(libc::EXDEV))));
        }
        Ok(Some(Trash { top: Arc::new(trash), files: Arc::new(files), info: Arc::new(info), files_ident: ident_of(&files_st), dev: st.st_dev }))
    }

    /// This with the folders that are its `files` and `info` now, checked as [`Self::open`] does.
    fn now(&self) -> io::Result<Trash> {
        let own = |name: &CStr| -> io::Result<(Arc<OwnedFd>, Ident)> {
            let folder = open_at(self.top.as_raw_fd(), name, libc::O_PATH | libc::O_DIRECTORY)?;
            let st = stat_of(folder.as_raw_fd())?;
            // SAFETY: no arguments, no failure.
            if st.st_uid != unsafe { libc::geteuid() } {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            if st.st_dev != self.dev { Err(io::Error::from_raw_os_error(libc::EXDEV)) } else { Ok((Arc::new(folder), ident_of(&st))) }
        };
        let ((files, files_ident), (info, _)) = (own(c"files")?, own(c"info")?);
        Ok(Trash { top: self.top.clone(), files, info, files_ident, dev: self.dev })
    }

    /// This with its `files` and `info` as they are now, which stay so until that is dropped. It
    /// waits while another program gives those names to other folders, and is refused as stopped once
    /// `goes_on` says no.
    pub(crate) fn kept(&self, goes_on: GoesOn) -> Result<Kept, Refused> {
        let mut wait = || if goes_on() { Ok(()) } else { Err(io::ErrorKind::Interrupted.into()) };
        let held = before(DiskCall::Look, &self.top, c"info").and_then(|()| hold_folders(&self.top, Folders::Stay, &mut wait));
        held.and_then(|held| Ok(Kept { trash: self.now()?, _held: held })).map_err(|e| match e.kind() {
            io::ErrorKind::Interrupted => Refused::stopped(),
            _ => unopened(super::Unfound::of(e)),
        })
    }

    /// [`Self::open`], for what a program that ended left to be done in it: what has gone of it is
    /// made again where something there `is_left`, by its name.
    pub(crate) fn left(home: &Home, is_left: impl Fn(&OsStr) -> bool) -> Result<Option<Trash>, Refused> {
        let trash = Trash::open(home, false)?;
        if trash.is_some() {
            return Ok(trash);
        }
        let names = match home.find(fo::TRASH, true) {
            Err(super::Unfound::Missing) => return Ok(None),
            found => read_names(&found.map_err(unopened)?.fd).map_err(io_failed)?,
        };
        if names.iter().any(|name| is_left(name)) { Trash::open(home, true) } else { Ok(None) }
    }

    /// The folders an item moved to the Trash gets a name in: its own, and its record's.
    pub(crate) fn folders(&self) -> [&OwnedFd; 2] {
        [&self.files, &self.info]
    }

    /// The file system the Trash is on: only an item on it can be moved to it.
    pub(crate) fn dev(&self) -> u64 {
        self.dev
    }

    /// Which time what has the name `name` here now was put here: none where nothing has.
    pub(crate) fn visit(&self, name: &OsStr) -> io::Result<Option<Visit>> {
        Ok(self.item(name)?.map(|(_, visit)| visit))
    }

    /// What has the name `name` here now, and which time it was put here.
    fn item(&self, name: &OsStr) -> io::Result<Option<(libc::stat, Visit)>> {
        let Some(st) = there(&self.files, &CString::new(name.as_bytes())?)? else { return Ok(None) };
        Ok(Some((st, self.visit_at(name, &st)?)))
    }

    /// Which time item `st`, which has the name `name` here, was put here.
    fn visit_at(&self, name: &OsStr, st: &libc::stat) -> io::Result<Visit> {
        Ok(visit_of(st, there(&self.info, &CString::new(record_name(name).as_bytes())?)?))
    }

    /// Whether folder `dir` (found in home) is the Trash's `files`.
    pub(crate) fn is_files(&self, dir: &Found) -> bool {
        ident_of(&dir.st) == self.files_ident
    }
}

impl Kept {
    /// The item `item` (found in home, its entry itself, with the folder it is in) moved
    /// to the Trash while it is unchanged since it was found and `may` says that it still goes, asked
    /// right before that, its record written first: the receipt, or why not.
    pub(crate) fn put(&self, home: &Home, item: &Found, may: &dyn Fn() -> bool, stop: &AtomicBool) -> Result<TrashReceipt, Refused> {
        let Some((parent, name)) = &item.parent else {
            return Err(Refused::home_itself());
        };
        let record = self.record(home, &item.parts, &item.st, 1, stop)?;
        write_through(&[&record])?;
        let found = was(&item.st);
        let mut unchanged =
            |dir: &OwnedFd, name: &CStr, moved: bool| (moved || may()) && stat_at(dir.as_raw_fd(), name).is_ok_and(|st| if moved { same_but_name(&st, &found) } else { was(&st) == found });
        self.take_in(home, parent, name, &item.parts, record, &mut unchanged, &mut |_| Ok(()), stop)
    }

    /// The record of an item (`st`) that is at `origin` (its parts from home), made in the
    /// first free place from the `from`th on, which it keeps for the item: let go of
    /// again unless the item takes it. Not on the disk yet ([`write_through`]).
    pub(crate) fn record(&self, home: &Home, origin: &[OsString], st: &libc::stat, from: u32, stop: &AtomicBool) -> Result<Record, Refused> {
        let name = origin.last().map(OsString::as_os_str).unwrap_or_default();
        if st.st_dev != self.dev {
            return Err(other_disk(name));
        }
        let mut full = home.path.clone();
        full.extend(origin);
        let said = olo_files::trash::record_for(&full).map_err(|_| Refused::new("too_long", format!(/* words */ "“{}” can’t be moved to the Trash: its path is too long.", name.to_string_lossy())))?;
        for n in from..=100_000 {
            if stop.load(Ordering::Relaxed) {
                return Err(Refused::stopped());
            }
            let slot = olo_files::trash::trash_name(name, n);
            if stat_at(self.files.as_raw_fd(), &c(&slot)?).is_ok() {
                continue;
            }
            let record_c = c(&record_name(&slot))?;
            // (Made new, never through a link.)
            let file = match create_at(self.info.as_raw_fd(), &record_c, 0o600) {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(no_record(&e)),
            };
            let ident = ident_of(&stat_of(file.as_raw_fd()).map_err(io_failed)?);
            let record = Record { info: self.info.clone(), slot, n, name: record_c, ident, item: ident_of(st), file, taken: false };
            (&record.file).write_all(said.as_bytes()).map_err(|e| no_record(&e))?;
            return Ok(record);
        }
        Err(Refused::new("failed", /* words */ "The Trash on this host has no free name left for it."))
    }

    /// Entry `entry` of folder `parent` (held) moved to the place `record` (on the disk by
    /// now: after a power cut the item in the Trash has its record) keeps for it, as the item
    /// that was at `origin` (its parts from home). `still` says whether what a folder has
    /// under a name is the item meant: asked where it is, and once more (`true`) in the
    /// Trash, which gives it back where it isn't. Either way that is refused. Where it can't
    /// go back (its name is taken again, its folder can't be written to) it stays in the Trash
    /// with its record, to be put back from there, and that is what is said (`left_in_trash`).
    /// `another` is told of each record made in place of that one, on the disk by then, before the
    /// item goes to its place, and refuses that where it can't keep it. An upload's Replace trashes
    /// what it replaced this way, from under a temporary name.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn take_in(
        &self,
        home: &Home,
        parent: &OwnedFd,
        entry: &OsStr,
        origin: &[OsString],
        mut record: Record,
        still: &mut dyn FnMut(&OwnedFd, &CStr, bool) -> bool,
        another: &mut dyn FnMut(&Record) -> io::Result<()>,
        stop: &AtomicBool,
    ) -> Result<TrashReceipt, Refused> {
        let name = origin.last().map(OsString::as_os_str).unwrap_or(entry);
        let changed = || Refused::changed(&name.to_string_lossy());
        let entry = c(entry)?;
        loop {
            // (The item there is still the one meant, or nothing moves.)
            if !still(parent, &entry, false) {
                return Err(changed());
            }
            let slot = c(&record.slot)?;
            let (from, to) = ((parent, &*entry), (&*self.files, &*slot));
            // (What this moves, which can be another than was looked at just now.)
            let went = Cell::new(None);
            let moved = rename_by(from, to, || {
                went.set(stat_at(parent.as_raw_fd(), &entry).ok().map(|st| ident_of(&st)));
                renamed(from, to)
            });
            match moved {
                // (It is there, though without its own mode, and is put back from there.)
                Err(e) if StillMoved::says(&e) => {
                    record.taken = true;
                    return Err(Refused::in_trash(LEFT_IN_TRASH, &name.to_string_lossy()));
                }
                Ok(()) => {
                    // (Changed as it moved, or another by then. That goes back, while what has the name
                    // here is what was moved to it: any program can have put another in its place, as
                    // an editor does that saves over a name, and that stays, with the record.)
                    if !still(&self.files, &slot, true) {
                        let back = match there(&self.files, &slot) {
                            Ok(None) => return Err(changed()),
                            Ok(Some(st)) if went.get() == Some(ident_of(&st)) => rename(&self.files, &slot, parent, &entry),
                            Ok(Some(_)) => Err(io::ErrorKind::NotFound.into()),
                            Err(error) => Err(error),
                        };
                        let Err(error) = back else { return Err(changed()) };
                        record.taken = !matches!(there(&self.files, &slot), Ok(None));
                        return Err(match error.kind() {
                            _ if !record.taken => changed(),
                            io::ErrorKind::AlreadyExists => Refused::new(LEFT_IN_TRASH, came_back_to(name)),
                            _ => Refused::in_trash(LEFT_IN_TRASH, &name.to_string_lossy()),
                        });
                    }
                    record.taken = true;
                    let item = ident_of(&stat_at(self.files.as_raw_fd(), &slot).map_err(|_| changed())?);
                    let at_ns = written_ns(&stat_of(record.file.as_raw_fd()).map_err(io_failed)?);
                    let origin = origin.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>().join("/");
                    return Ok(TrashReceipt { origin, slot: record.slot.to_string_lossy().into_owned(), item, record: record.ident, at_ns });
                }
                // (Its place taken without a record meanwhile: the next.)
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    let st = stat_at(parent.as_raw_fd(), &entry).map_err(|_| changed())?;
                    record = self.record(home, origin, &st, record.n + 1, stop)?;
                    write_through(&[&record])?;
                    another(&record).map_err(|e| no_record(&e))?;
                }
                Err(e) if e.raw_os_error() == Some(libc::EXDEV) => return Err(other_disk(name)),
                Err(e) => return Err(Refused::new("failed", format!(/* words */ "“{}” couldn’t be moved to the Trash: {e}.", name.to_string_lossy()))),
            }
        }
    }

    /// Roll back a replacement only while both the file and its record
    /// match what the upload left in the Trash. [`Trash::drop_records`]
    /// removes the record once the file is out.
    pub(crate) fn give_back(&self, receipt: &TrashReceipt, expected: Was, dir: &OwnedFd, name: &CStr) -> bool {
        let raw = OsStr::new(&receipt.slot);
        let Ok(slot) = c(raw) else { return false };
        rename_it(
            (&self.files, &slot),
            (dir, name),
            || matches!(self.item(raw), Ok(Some((st, visit))) if was(&st) == expected && ident_of(&st) == receipt.item && Some(visit) == receipt.trashed().visit),
        )
        .is_ok()
    }
}

impl Trash {
    /// The records of `places`, each made for an item to be there, removed where that item isn't: the
    /// daemon ended before it moved it, or it was given back. (Another's can be there.) Gone from the
    /// disk too: nothing else that says which they were goes before. An item that a removal has out of
    /// the Trash has its record in it till that goes after it, and again before it is back: they
    /// are looked at with the turn held (`WouldBlock` where another has it), and one that a removal
    /// left out keeps its own. An error where one can be here still.
    pub(crate) fn drop_records<'a>(&self, places: impl IntoIterator<Item = &'a Place>) -> io::Result<()> {
        let (_turn, now) = self.turn()?.ok_or(io::ErrorKind::WouldBlock)?;
        let mut left = HashSet::new();
        for files in now.stages()? {
            for name in read_names(&files)? {
                left.extend(there(&files, &CString::new(name.as_bytes())?)?.map(|st| ident_of(&st)));
            }
        }
        let drop = |place: &Place| -> io::Result<()> {
            let here = there(&now.files, &CString::new(place.slot.as_bytes())?)?;
            if left.contains(&place.item) || here.is_some_and(|st| ident_of(&st) == place.item) {
                return Ok(());
            }
            unlink_same(&now.info, &CString::new(record_name(&place.slot).as_bytes())?, place.record)
        };
        // (Each is tried, whatever becomes of the others.)
        places.into_iter().map(drop).fold(Ok(()), Result::and).and_then(|()| names_written(&now.info))
    }

    /// The `files` of every folder a removal has items in, or left some in, each held.
    fn stages(&self) -> io::Result<Vec<OwnedFd>> {
        let mut stages = Vec::new();
        for name in read_names(&self.top)?.into_iter().filter(|name| is_stage(name)) {
            let open = |dir: &OwnedFd, name: &CStr| open_at(dir.as_raw_fd(), name, libc::O_PATH | libc::O_DIRECTORY);
            let files = open(&self.top, &CString::new(name.as_bytes())?).and_then(|stage| open(&stage, c"files"));
            // (A file of that name is none, nor is one that ended.)
            match files {
                Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {}
                files => stages.push(files?),
            }
        }
        Ok(stages)
    }

    /// The record here that can be that of `item`, which is out of the Trash, in folder `out`
    /// (held) with none beside it: its own goes out after it and comes back before it. One written
    /// since it came to that folder is another's, on its way here. So is one whose place (`slot`)
    /// has an item, unless it is kept for a free one too: only putting its item back does that.
    fn left_record(&self, out: &OwnedFd, item: &libc::stat, (slot, record): (&CStr, &CStr), goes_on: GoesOn) -> io::Result<Option<libc::stat>> {
        let Some(st) = there(&self.info, record)? else { return Ok(None) };
        if written_ns(&st) > changed_ns(item).min(changed_ns(&stat_of(out.as_raw_fd())?)) {
            return Ok(None);
        }
        let kept = || -> io::Result<bool> {
            for slot in if st.st_nlink > 1 { self.slots_of(ident_of(&st), goes_on)? } else { Vec::new() } {
                if self.is_free(&slot)? {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        Ok((there(&self.files, slot)?.is_none() || kept()?).then_some(st))
    }

    /// Whether no item here has the name `slot`.
    fn is_free(&self, slot: &OsStr) -> io::Result<bool> {
        Ok(there(&self.files, &CString::new(slot.as_bytes())?)?.is_none())
    }

    /// The names in the Trash that record `ident` is there for ([`olo_files::trash::slots_of`]),
    /// looked for while `goes_on` says so (`Interrupted`).
    fn slots_of(&self, ident: Ident, goes_on: GoesOn) -> io::Result<Vec<OsString>> {
        let mut slots = Vec::new();
        super::each_name(&self.info, goes_on, |name| {
            if let Some(slot) = name.as_bytes().strip_suffix(b".trashinfo")
                && there(&self.info, &CString::new(name.as_bytes())?)?.is_some_and(|st| ident_of(&st) == ident)
            {
                slots.push(OsStr::from_bytes(slot).to_owned());
            }
            Ok(())
        })?;
        Ok(slots)
    }

    /// Where each item with a record is, with nothing of the Trash's out of it: none where that
    /// can't be, for a removal is under way or what one left can't be put back.
    fn look_through(&self) -> io::Result<Option<Looked>> {
        let Some((turn, now)) = self.turn()? else { return Ok(None) };
        now.give_back_left(&Rc::default(), &AtomicBool::new(false));
        if read_names(&now.top)?.iter().any(|name| is_stage(name)) {
            return Ok(None);
        }
        let mut slots = HashMap::new();
        for name in read_names(&now.info)? {
            let Some(slot) = name.as_bytes().strip_suffix(b".trashinfo").map(OsStr::from_bytes) else { continue };
            if let Some((item, Visit { record: Some(record), .. })) = now.item(slot)? {
                slots.insert((ident_of(&item), record), slot.to_owned());
            }
        }
        Ok(Some(Looked { _turn: turn, slots }))
    }
}

impl Kept {
    /// The item a receipt names put back where it came from (Undo of a Trash): only while
    /// it and its record are those the receipt names, and never over anything. It is said not
    /// to be in the Trash any more (`changed`) only once that is known: not where the Trash
    /// can't be read, and not while a removal has it out of the Trash (`busy`), which gives
    /// it back where it can't end. `looked` keeps what was found out for the next receipt.
    pub(crate) fn put_back(&self, home: &Home, receipt: &TrashReceipt, looked: &mut Option<Looked>) -> Result<Placed, Refused> {
        if !fo::is_name(receipt.slot.as_bytes()) {
            return Err(Refused::not_in_trash("not_a_name", &receipt.slot));
        }
        let name = leaf(&receipt.origin);
        loop {
            let moved = looked.as_ref().and_then(|looked| looked.slots.get(&(receipt.item, receipt.record)));
            let slot = moved.map_or_else(|| OsString::from(&receipt.slot), Clone::clone);
            let (slot_c, record_c) = (c(&slot)?, c(&record_name(&slot))?);
            let here = self.item(&slot).map_err(|e| not_put_back(name, &e))?;
            if here.is_some_and(|(st, visit)| ident_of(&st) == receipt.item && Some(visit) == receipt.trashed().visit) {
                match self.move_out(home, &slot_c, (&record_c, receipt.record), receipt.item, &receipt.origin) {
                    // (Taken out just then: by whom is looked at below.)
                    Err(why) if why.isnt_there() && looked.is_none() => {}
                    done => return done,
                }
            }
            if looked.is_some() {
                return Err(Refused::not_in_trash("changed", name));
            }
            *looked = self.look_through().map_err(|e| not_put_back(name, &e))?;
            if looked.is_none() {
                return Err(Refused::not_in_trash("busy", name));
            }
        }
    }

    /// Item `name` (`ident`) of the Trash's `files` put back where its record says it came
    /// from (Put Back), never over anything; a record naming a place outside home refuses.
    pub(crate) fn restore(&self, home: &Home, name: &OsStr, ident: Ident) -> Result<Placed, Refused> {
        let (slot_c, record_c) = (c(name)?, c(&record_name(name))?);
        let damaged = || Refused::new("no_record", format!(/* words */ "The record of where “{}” came from is damaged.", name.to_string_lossy()));
        let (text, record) = self.read_record(&record_c).map_err(|e| match e.kind() {
            io::ErrorKind::InvalidData => damaged(),
            _ => Refused::new("no_record", format!(/* words */ "There’s no record of where “{}” came from, so it can’t be put back: {e}.", name.to_string_lossy())),
        })?;
        let origin = olo_files::trash::record_origin(&text, &home.path).ok_or_else(damaged)?;
        let origin = home.inside_path(&origin).ok_or_else(|| {
            Refused::new("outside_home", format!(/* words */ "“{}” came from {}, outside your home on this host, so it isn’t put back from here.", name.to_string_lossy(), origin.display()))
        })?;
        self.move_out(home, &slot_c, (&record_c, ident_of(&record)), ident, &origin)
    }

    /// Item `slot` (`ident`) moved from the Trash to `origin` (from home), and its `record`
    /// removed once it is there: each only while it is still that one. Where the record can't be, the
    /// item goes back, and where it can't the record stays. What isn't known to be the item stays
    /// where it is: any program can have put it there, as an editor does that saves over a name.
    /// Nor does it go to a folder that is the Trash's by now, through a link: its record would go.
    fn move_out(&self, home: &Home, slot: &CString, record: (&CString, Ident), ident: Ident, origin: &str) -> Result<Placed, Refused> {
        let (dir, name) = origin.rsplit_once('/').unwrap_or(("", origin));
        if !fo::is_name(name.as_bytes()) {
            return Err(Refused::not_a_name(name));
        }
        let folder = home.find(dir, true).map_err(|why| refused_at(dir, why))?;
        if !folder.is_folder() {
            return Err(Refused::new("not_a_folder", format!(/* words */ "~/{dir} isn’t a folder any more, so “{name}” can’t be put back there.")));
        }
        super::changes::not_in_trash(home, &folder)?;
        let to = c(OsStr::new(name))?;
        let gone = || Refused::not_in_trash("changed", name);
        let is = |dir: &OwnedFd, name: &CStr| there(dir, name).map(|st| st.is_some_and(|st| ident_of(&st) == ident));
        let failed = |e: io::Error| not_put_back(name, &e);
        if !is(&self.files, slot).map_err(failed)? {
            return Err(gone());
        }
        // A program can move this folder while we check the receipt.
        // The descriptor still works even when its path has changed.
        let still_there = || home.find(dir, true).is_ok_and(|now| ident_of(&now.st) == ident_of(&folder.st) && super::changes::not_in_trash(home, &now).is_ok());
        match rename_it((&self.files, slot), (&folder.fd, &to), still_there) {
            Ok(()) => {
                let is_there = || is(&folder.fd, &to);
                if !is_there().map_err(failed)? {
                    return Err(gone());
                }
                if let Err(e) = unlink_same(&self.info, record.0, record.1) {
                    if matches!(is_there(), Ok(true)) {
                        let _ = rename(&folder.fd, &to, &self.files, slot);
                    }
                    return Err(failed(e));
                }
            }
            // (Or the folder it would go back to went.)
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(if is(&self.files, slot).map_err(failed)? { failed(e) } else { gone() }),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                return Err(Refused::new("taken", came_back_to(OsStr::new(&name))));
            }
            Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
                return Err(Refused::new("other_disk", format!(/* words */ "Where “{name}” came from is on another disk now, so it was left in the Trash.")));
            }
            Err(e) => return Err(failed(e)),
        }
        let mut parts = folder.parts.clone();
        parts.push(OsString::from(name));
        let to = parts.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>().join("/");
        Ok(Placed { from: format!("{}/{}", fo::TRASH_FILES, slot.to_string_lossy()), to, ident: Some(ident), replaced: None })
    }
}

impl Trash {
    /// Where item `name` of the Trash's `files` came from (`~/…`, or a full path outside
    /// home) and when it went there (its record's own time, in milliseconds since 1970).
    pub(crate) fn origin_of(&self, home: &Home, name: &OsStr) -> Option<(String, Option<i64>)> {
        let record = c(&record_name(name)).ok()?;
        let (text, st) = self.read_record(&record).ok()?;
        let origin = olo_files::trash::record_origin(&text, &home.path)?;
        let shown = match home.inside_path(&origin) {
            Some(inside) if inside.is_empty() => "~".to_owned(),
            Some(inside) => format!("~/{inside}"),
            None => origin.to_string_lossy().into_owned(),
        };
        Some((shown, Some(st.st_mtime * 1000 + st.st_mtime_nsec / 1_000_000)))
    }

    /// What record `name` says, and which file it is.
    fn read_record(&self, name: &CString) -> io::Result<(String, libc::stat)> {
        let file = std::fs::File::from(open_at(self.info.as_raw_fd(), name, libc::O_RDONLY | libc::O_NONBLOCK)?);
        let st = stat_of(file.as_raw_fd())?;
        if st.st_mode & libc::S_IFMT != libc::S_IFREG {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut text = Vec::new();
        (&file).take(olo_files::trash::RECORD_MAX + 1).read_to_end(&mut text)?;
        if text.len() as u64 > olo_files::trash::RECORD_MAX {
            return Err(io::ErrorKind::InvalidData.into());
        }
        String::from_utf8(text).map(|text| (text, st)).map_err(|_| io::ErrorKind::InvalidData.into())
    }

    /// The turn to remove items for good, waited for while another program has it, and the
    /// folder they are removed in. What one cut short left is put back first.
    pub(crate) fn removing(&self, stop: &AtomicBool) -> Result<Removing, Refused> {
        let (turn, now, not_back) = self.wait_turn(&Rc::default(), stop)?;
        now.stage(turn, Rc::default(), not_back.still_open).map_err(io_failed)
    }

    /// The turn, once no other program has it and what a removal cut short left is back, but for
    /// what couldn't be, and the Trash as it is with that ([`Self::turn`]). What that did to the files
    /// in `linked` is noted there.
    fn wait_turn(&self, linked: &Rc<Linked>, stop: &AtomicBool) -> Result<(Locked, Trash, NotBack), Refused> {
        let (turn, now) = loop {
            match self.turn().map_err(io_failed)? {
                Some(turn) => break turn,
                None if stop.load(Ordering::Relaxed) => return Err(Refused::stopped()),
                // (As Tracker waits for its own: a lock has nothing to wait on and a Stop.)
                None => std::thread::sleep(Duration::from_millis(50)),
            }
        };
        let not_back = now.give_back_left(linked, stop);
        if stop.load(Ordering::Relaxed) {
            Err(Refused::stopped())
        } else if let Some(error) = not_back.unreadable {
            Err(io_failed(error))
        } else {
            Ok((turn, now, not_back))
        }
    }

    /// The turn, where no other program has it: a lock on the Trash's own folder, let go
    /// however its process ends. With it the Trash as it is from here on: an emptying by Tracker can
    /// have given the names `files` and `info` to other folders since this was opened, and none can
    /// while the turn is held.
    fn turn(&self) -> io::Result<Option<(Locked, Trash)>> {
        match Locked::new(open_at(self.top.as_raw_fd(), c".", libc::O_RDONLY | libc::O_DIRECTORY)?.into()) {
            Ok(turn) => Ok(Some((turn, self.now()?))),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The folder items are removed in from here on, but for those that are `still_open`
    /// ([`NotBack`]).
    fn stage(&self, turn: Locked, linked: Rc<Linked>, still_open: HashMap<u64, io::Error>) -> io::Result<Removing> {
        let mut n = 1u32;
        let name = loop {
            let name = CString::new(if n == 1 { EMPTYING.to_owned() } else { format!("{EMPTYING} {n}") })?;
            // SAFETY: a held folder and one name.
            if unsafe { libc::mkdirat(self.top.as_raw_fd(), name.as_ptr(), 0o700) } == 0 {
                break name;
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::AlreadyExists || n == 10_000 {
                return Err(e);
            }
            n += 1;
        };
        let made = (|| {
            let stage = open_at(self.top.as_raw_fd(), &name, libc::O_PATH | libc::O_DIRECTORY)?;
            make_dir(&stage, OsStr::new("files"), 0o700)?;
            make_dir(&stage, OsStr::new("info"), 0o700)?;
            let mut removing = Removing::open(self, &name, stage, linked)?;
            (removing.still_open, removing._turn) = (still_open, Some(turn));
            Ok(removing)
        })();
        if made.is_err() {
            // SAFETY: a held folder and one name; only an empty one goes.
            unsafe { libc::unlinkat(self.top.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) };
        }
        made
    }

    /// A live removal has the turn and will finish its own work.
    /// A failed recovery must not look like an empty Trash.
    pub(super) fn recover_for_listing(&self, stop: &AtomicBool) -> io::Result<()> {
        let Some((_turn, now)) = self.turn()? else { return Ok(()) };
        let left = now.give_back_left(&Rc::default(), stop);
        if let Some(error) = left.unreadable.or_else(|| left.out.into_values().next()).or_else(|| left.still_open.into_values().next()) {
            return Err(error);
        }
        Ok(())
    }

    /// What a removal cut short (a crash, the power gone) left out of the Trash, put back in
    /// it, Tracker's too: called with the turn held. What couldn't be, and why, and which folders in
    /// the Trash haven't their own modes again. What that did to
    /// the items in `linked` is noted there. Once `stop` is set the one on its way back is the last:
    /// the others stay for the next to do this.
    fn give_back_left(&self, linked: &Rc<Linked>, stop: &AtomicBool) -> NotBack {
        let mut not_back = NotBack::default();
        let mut stages = Vec::new();
        if let Err(error) = super::each_name(&self.top, &until(stop), |name| {
            if is_stage(name) {
                stages.push(name.to_owned());
            }
            Ok(())
        }) {
            not_back.unreadable = Some(error);
            return not_back;
        }
        for name in stages {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let left = (|| {
                let name = CString::new(name.as_bytes())?;
                let stage = open_at(self.top.as_raw_fd(), &name, libc::O_PATH | libc::O_DIRECTORY)?;
                // (One of them may have gone, as it was closed.)
                make_dir(&stage, OsStr::new("files"), 0o700)?;
                make_dir(&stage, OsStr::new("info"), 0o700)?;
                Removing::open(self, &name, stage, linked.clone())
            })();
            match left {
                Ok(left) => left.give_all_back(&name, stop, &mut not_back),
                Err(error) => {
                    tracing::warn!(%error, ?name, "what a removal left can’t be put back in the Trash");
                    not_back.out.insert((name, None), error);
                }
            }
        }
        not_back
    }

    /// The items that removals have out of the Trash now, or left out of it.
    fn out(&self, stop: &AtomicBool) -> Result<Vec<Out>, Refused> {
        let mut out = Vec::new();
        for stage in read_names_while(&self.top, &until(stop)).map_err(unlisted)?.into_iter().filter(|name| is_stage(name)) {
            match self.out_in(&stage, stop, &mut out) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(unlisted(e)),
                // (It can end meanwhile: what it had is in the Trash again, or gone.)
                Err(e) if e.kind() != io::ErrorKind::NotFound => out.push(Out { stage, name: None, was: None, visit: Err(e), beside: false }),
                _ => {}
            }
        }
        Ok(out)
    }

    /// Those in folder `stage` added to `out`: `Interrupted` on Stop.
    fn out_in(&self, stage: &OsStr, stop: &AtomicBool, out: &mut Vec<Out>) -> io::Result<()> {
        let within = open_at(self.top.as_raw_fd(), &CString::new(stage.as_bytes())?, libc::O_PATH | libc::O_DIRECTORY)?;
        let files = open_at(within.as_raw_fd(), c"files", libc::O_PATH | libc::O_DIRECTORY)?;
        // (That can have gone, as the stage was closed.)
        let info = if_there(open_at(within.as_raw_fd(), c"info", libc::O_PATH | libc::O_DIRECTORY))?;
        for name in read_names_while(&files, &until(stop))? {
            if stop.load(Ordering::Relaxed) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let (item, record) = (CString::new(name.as_bytes())?, CString::new(record_name(&name).as_bytes())?);
            let mut one = Out { stage: stage.to_owned(), name: Some(name), was: None, visit: Ok(Visit::default()), beside: false };
            match there(&files, &item) {
                Ok(None) => continue,
                Ok(Some(st)) => {
                    let here = || info.as_ref().map_or(Ok(None), |info| there(info, &record));
                    let left = || self.left_record(&files, &st, (&item, &record), &until(stop));
                    // (Its record goes out after it, and back before it.)
                    let found = here().and_then(|own| match own {
                        Some(own) => Ok((Some(own), true)),
                        None => left()?.map_or_else(|| Ok((here()?, true)), |left| Ok((Some(left), false))),
                    });
                    (one.was, one.beside) = (Some(was(&st)), matches!(found, Ok((_, true))));
                    one.visit = found.map(|(record, _)| visit_of(&st, record));
                }
                Err(e) => one.visit = Err(e),
            }
            out.push(one);
        }
        Ok(())
    }

    /// The items there are now removed for good, each with its record, or `only` these of
    /// them: counted first, so `progress` knows how many there are, then each as it goes. One
    /// another removal has out of the Trash is one of them, once that has given it back; it is
    /// refused where that can't be. An item that comes meanwhile stays, and so does one put
    /// back, or put back and trashed again, by then. A record with no item stays: another
    /// program writes one just before it moves its item here. One that can't go, or be looked at,
    /// stays, and the others go: the first refusal is said once they have, and Stop at once. So does
    /// one asked for with no [`Visit`]: whoever asked couldn't be told which time it is there.
    /// `relinked` is told what this did to the files with no record that have a name here still,
    /// for whoever asks about those next.
    pub(crate) fn empty(&self, only: Option<&[Trashed]>, stop: &AtomicBool, progress: &Progress, relinked: &mut Vec<Relinked>) -> Result<(), Refused> {
        let only = only.map(Only::of);
        if only.as_ref().is_some_and(|only| only.idents.is_empty()) {
            return Ok(());
        }
        let count = |trash: &Trash, names: &[&OsStr]| -> Result<(), Refused> {
            progress.counting.store(true, Ordering::Relaxed);
            for name in names {
                super::changes::count(&trash.files, &c(name)?, progress, stop, 0);
            }
            // (A removal goes by items: a file's size says nothing of how long it takes.)
            progress.total_bytes.store(0, Ordering::Relaxed);
            progress.counting.store(false, Ordering::Relaxed);
            Ok(())
        };
        // (Before the items and after: one on its way from one to the other is in either.)
        let (mut were, mut first, mut had) = (WereOut::default(), Vec::new(), HashMap::new());
        if let Some(only) = &only {
            (first, _) = self.items(Some(only), stop)?;
        } else {
            let mut began = Began::of(self.look(stop)?);
            were.add(self.out(stop)?, &HashSet::new(), &had);
            were.at_first = were.unseen.keys().cloned().collect();
            for (name, seen) in self.look(stop)? {
                first.push(seen.map_err(|error| (name.clone(), error)).map(|seen| {
                    let since = began.since(&name, &seen);
                    let item = (name, seen.ident, seen.visit);
                    had.insert(asked_for(&item), since);
                    item
                }));
            }
            let bare = first.iter().flatten().filter(|(.., visit)| visit.record.is_none()).map(|(name, ident, _)| (*ident, name.as_os_str())).collect();
            were.add(self.out(stop)?, &bare, &had);
        }
        count(self, &first.iter().flatten().map(|(name, ..)| name.as_os_str()).collect::<Vec<_>>())?;
        for (name, error) in first.into_iter().filter_map(Result::err) {
            were.unseen.insert((None, Some(name)), error);
        }
        let given_back = Rc::new(were.to_give_back());
        let (turn, trash, mut not_back) = self.wait_turn(&given_back, stop)?;
        // (Another removal can have had any of them out since they were counted, and have given it
        // back, under another name too, or not: what goes is what is here now.)
        let (again, linked) = trash.items(only.as_ref(), stop)?;
        were.have_come_back(&given_back, &again, &not_back);
        let (mut items, mut back, mut unseen, mut stays) = (Vec::new(), Vec::new(), Vec::new(), First::default());
        for (at, item) in (1..).zip(again) {
            if stop.load(Ordering::Relaxed) {
                return Err(Refused::stopped());
            }
            let item = match item {
                Ok(item) => item,
                Err((name, error)) => {
                    unseen.push((at, removal_failed(&name, &error)));
                    continue;
                }
            };
            // (Asked for as it is now, or known by how it was first seen: here, or out of the Trash.)
            if only.is_none() {
                let (name, ident, _) = &item;
                let since = had.get(&asked_for(&item)).or_else(|| had.get(&asked_for(&given_back.before(&item)?)));
                match trash.was_out(&item, &were, &given_back) {
                    Ok(Some(true)) => back.extend(since.is_none().then(|| name.clone())),
                    Ok(Some(false)) => {
                        stays.refuse(at, Refused::changed(&name.to_string_lossy()));
                        continue;
                    }
                    Ok(None) => {
                        // (One that hasn't been here all along can be one that was out and couldn't be
                        // looked at, though it is back by now: how it was isn't known.)
                        let unseen = match since {
                            Some(Since::Still) => None,
                            Some(Since::Unseen(error)) => Some(error),
                            Some(Since::Came) | None => were.unseen(name, *ident),
                            Some(_) => were.unseen_at_first(*ident),
                        };
                        if let Some(error) = unseen {
                            stays.refuse(at, not_removed(name, error));
                            continue;
                        }
                        match since {
                            Some(Since::Still | Since::Touched) => {}
                            Some(Since::Changed) => {
                                stays.refuse(at, Refused::changed(&name.to_string_lossy()));
                                continue;
                            }
                            // (One that came meanwhile.)
                            _ => continue,
                        }
                    }
                    Err(error) => {
                        stays.refuse(at, not_removed(name, &error));
                        continue;
                    }
                }
            }
            items.push((at, item));
        }
        count(&trash, &back.iter().map(OsString::as_os_str).collect::<Vec<_>>())?;
        // (What couldn't be looked at can be one asked for only where one of those isn't there.)
        let missing = only.as_ref().is_none_or(|only| items.len() < only.items.len() + only.unread.len());
        for (at, why) in unseen.into_iter().filter(|_| missing) {
            stays.refuse(at, why);
        }
        // (It isn't known to be gone, so nobody is told that it is.)
        if missing && let Some(left) = trash.out(stop)?.iter().find(|out| only.as_ref().is_none_or(|only| only.may_be(out))) {
            stays.refuse(0, left.is_out(&not_back));
        }
        if items.is_empty() {
            return stays.said();
        }
        let mut names = linked.names.clone();
        let removing = trash.stage(turn, Rc::new(linked), std::mem::take(&mut not_back.still_open)).map_err(io_failed)?;
        let mut remove = |name: &OsStr, ident: Ident, visit: &Visit, seen: &mut Option<Tree>| -> Result<bool, Refused> {
            let went = removing.remove(name, ident, Some(visit), seen, stop, &progress.done_items)?;
            if went && let Some(names) = names.get_mut(&ident).filter(|_| visit.record.is_none()) {
                *names -= 1;
            }
            Ok(went)
        };
        let mut waiting = Vec::new();
        for (at, (name, ident, visit)) in items {
            let mut seen = None;
            let done = remove(&name, ident, &visit, &mut seen);
            let unnoted = removing.unnoted.take();
            match done {
                Ok(_) => {}
                Err(why) if why.code == "stopped" => return Err(why),
                // (No room for the note of a folder's mode: there may be once the others have gone.
                // It goes as it was seen now, not as it is by then, and only while it is the one
                // it was: with a record of its own since, it isn't.)
                Err(why) => {
                    let now = if unnoted { trash.visit(&name).ok().flatten() } else { None };
                    match now.filter(|now| *now == visit || (now.record, visit.record) == (None, None)) {
                        Some(now) => waiting.push((at, now, name, ident, seen, why)),
                        None => stays.refuse(at, why),
                    }
                }
            }
        }
        for (at, visit, name, ident, mut seen, unnoted) in waiting {
            match remove(&name, ident, &visit, &mut seen) {
                Ok(true) => {}
                Ok(false) => stays.refuse(at, unnoted),
                Err(why) if why.code == "stopped" => return Err(why),
                Err(why) => stays.refuse(at, why),
            }
        }
        let seen = removing.linked.seen.borrow();
        let still = seen.iter().filter(|(ident, _)| names.get(ident).is_some_and(|names| *names > 0));
        relinked.extend(still.map(|(&ident, &(was_ns, at_ns))| Relinked { ident, was_ns, at_ns }));
        stays.said()
    }

    /// Whether `item` is one that `were` out of the Trash, back in it as it was: none where it isn't
    /// one of those. One seen there with its record is known by that. Any other is as it was only
    /// where it was given back here, which `given_back` says what it changed of, and nobody had
    /// changed it since it was first seen: a file by writing to it, a folder by what came into it
    /// or left it. (What is farther down in a folder goes as it is once that is removed.) One that
    /// another program gave back can't be told from one changed since.
    fn was_out(&self, (name, ident, visit): &Here, were: &WereOut, given_back: &Linked) -> io::Result<Option<bool>> {
        if visit.record.is_some() && were.recorded.contains(&(*ident, *visit)) {
            return Ok(Some(true));
        }
        let Some(first) = were.bare.get(ident).and_then(|names| names.get(name)) else { return Ok(were.lost.contains(ident).then_some(false)) };
        let Some(now) = there(&self.files, &CString::new(name.as_bytes())?)? else { return Ok(Some(false)) };
        let changed = changed_ns(&now);
        let same_time = visit.record.map_or(visit.at_ns == changed, |_| first.record == Some(*visit));
        let as_it_was = |first: &Was| same_but_name(&now, first) && given_back.seen.borrow().get(ident) == Some(&(last_changed(first), changed));
        Ok(Some(same_time && first.was.as_ref().is_some_and(as_it_was)))
    }

    /// The items there are now, in turn: each by its name, for another name of the same file is another
    /// item, or why it or its record can't be looked at.
    fn look(&self, stop: &AtomicBool) -> Result<Vec<(OsString, io::Result<Seen>)>, Refused> {
        let mut looked = Vec::new();
        for name in read_names_while(&self.files, &until(stop)).map_err(unlisted)? {
            if stop.load(Ordering::Relaxed) {
                return Err(Refused::stopped());
            }
            let seen = match there(&self.files, &c(&name)?) {
                Ok(None) => continue,
                Ok(Some(st)) => self.visit_at(&name, &st).map(|visit| Seen { ident: ident_of(&st), changed: changed_ns(&st), visit }),
                Err(error) => Err(error),
            };
            looked.push((name, seen));
        }
        Ok(looked)
    }

    /// The items there are now, or `only` these of them, in turn, each or why it can't be looked at;
    /// and what a removal has to note of them.
    fn items(&self, only: Option<&Only>, stop: &AtomicBool) -> Result<(Vec<Item>, Linked), Refused> {
        let (mut items, mut linked) = (Vec::new(), Linked::default());
        for name in read_names_while(&self.files, &until(stop)).map_err(unlisted)? {
            if stop.load(Ordering::Relaxed) {
                return Err(Refused::stopped());
            }
            let st = match there(&self.files, &c(&name)?) {
                Ok(None) => continue,
                Ok(Some(st)) => st,
                Err(error) => {
                    items.push(Err((name, error)));
                    continue;
                }
            };
            let (ident, several) = (ident_of(&st), st.st_nlink > 1 && !is_folder(&st));
            // (One not asked for has its record looked at only for what `linked` needs of it.)
            let asked = only.is_none_or(|only| only.idents.contains(&ident));
            if !asked && !several {
                continue;
            }
            let visit = match self.visit_at(&name, &st) {
                Ok(visit) => visit,
                Err(error) => {
                    items.extend(asked.then_some(Err((name, error))));
                    continue;
                }
            };
            if visit.record.is_none() && several {
                *linked.names.entry(ident).or_default() += 1;
            }
            let item = (name, ident, visit);
            if only.is_none_or(|only| only.items.contains(&asked_for(&item))) {
                items.push(Ok(item));
            } else if only.is_some_and(|only| only.unread.contains(&ident)) {
                // (It can be looked at by now, and nothing says that it is as it was shown.)
                items.push(Err((item.0, io::Error::from_raw_os_error(libc::ESTALE))));
            }
        }
        Ok((items, linked))
    }
}

/// An item in the Trash, as a look at it found it.
#[derive(PartialEq)]
struct Seen {
    ident: Ident,
    /// When it last changed, which being moved out of the Trash and back does too.
    changed: i64,
    visit: Visit,
}

/// The items in the Trash as Empty Trash first looked: how each was, or why that can't be told, by its
/// name.
struct Began {
    at: HashMap<OsString, io::Result<Seen>>,
    /// Those with a record, by which each is and which time it was put there: a removal can give one
    /// back under another name.
    put: HashSet<(Ident, Visit)>,
}

/// How an item is, against that. Nobody asked to have what came or changed since removed.
enum Since {
    /// As it was.
    Still,
    /// There, with the record it had, but changed: it can have been out of the Trash, or another name
    /// of the file been made or removed.
    Touched,
    /// With no record, and not as it was.
    Changed,
    /// Put there since, with a record that says so.
    Came,
    /// It couldn't be looked at then, for this: whether it is as it was can't be said, nor that it had
    /// the record it has.
    Unseen(io::Error),
}

impl Began {
    fn of(looked: Vec<(OsString, io::Result<Seen>)>) -> Self {
        let put = looked.iter().filter_map(|(_, seen)| seen.as_ref().ok()).filter(|seen| seen.visit.record.is_some()).map(|seen| (seen.ident, seen.visit)).collect();
        Self { at: looked.into_iter().collect(), put }
    }

    fn since(&mut self, name: &OsStr, now: &Seen) -> Since {
        match self.at.remove(name) {
            Some(Ok(first)) if first == *now => Since::Still,
            _ if self.put.contains(&(now.ident, now.visit)) => Since::Touched,
            Some(Err(error)) => Since::Unseen(error),
            _ if now.visit.record.is_none() => Since::Changed,
            _ => Since::Came,
        }
    }
}

/// An item in the Trash: its name there, which it is, and which time it was put there.
type Here = (OsString, Ident, Visit);

/// An item in the Trash, or the name of one that can't be looked at, and why.
type Item = Result<Here, (OsString, io::Error)>;

/// Why the first of several items stays, told as each does: they aren't come to in turn.
#[derive(Default)]
struct First(Option<(usize, Refused)>);

impl First {
    /// The item that is at place `at` among them stays, for `why`.
    fn refuse(&mut self, at: usize, why: Refused) {
        if self.0.as_ref().is_none_or(|(first, _)| at < *first) {
            self.0 = Some((at, why));
        }
    }

    fn said(self) -> Result<(), Refused> {
        self.0.map_or(Ok(()), |(_, why)| Err(why))
    }
}

/// An item a removal has out of the Trash, or left out of it.
struct Out {
    /// The folder beside the Trash's `files` it is in.
    stage: OsString,
    /// Its name there: none for all in that folder, where that can't be read.
    name: Option<OsString>,
    /// Which it is, its size and times: none where it can't be looked at.
    was: Option<Was>,
    /// Which time it was put in the Trash, or why that can't be said.
    visit: io::Result<Visit>,
    /// Whether what that goes by is out of the Trash with it, or it has no record: one in the
    /// Trash only can be another's ([`Trash::left_record`]).
    beside: bool,
}

impl Out {
    fn ident(&self) -> Option<Ident> {
        self.was.map(|((dev, ino), _)| Ident { dev, ino })
    }

    /// The refusal of an item that is out of the Trash still, with why it couldn't be put back.
    fn is_out(&self, not_back: &NotBack) -> Refused {
        let why = not_back.out.get(&(self.stage.clone(), self.name.clone())).or_else(|| not_back.out.get(&(self.stage.clone(), None))).or(self.visit.as_ref().err());
        let busy = io::Error::from_raw_os_error(libc::EBUSY);
        let why = why.unwrap_or(&busy);
        Refused { code: "busy", ..self.name.as_ref().map_or_else(|| Refused::new("busy", super::ended(&why.to_string())), |name| not_removed(name, why)) }
    }
}

/// How an item with no record beside it was first seen out of the Trash.
#[derive(Clone, Copy)]
struct Sight {
    /// As it was: none where it was in the Trash when that was looked through, for its removal has
    /// changed it since.
    was: Option<Was>,
    /// The time it was put in the Trash by the record there that can be its own.
    record: Option<Visit>,
}

/// What removals had out of the Trash as Empty Trash began.
#[derive(Default)]
struct WereOut {
    /// The items with a record of their own.
    recorded: HashSet<(Ident, Visit)>,
    /// The others, by which each is and its name. How one was first seen stands, whatever has a
    /// record for its name since.
    bare: HashMap<Ident, HashMap<OsString, Sight>>,
    /// How those were that were seen out while it couldn't be said which record they have: one of
    /// them looked at again since is as it was only where it still is that, whatever record is beside
    /// it by then, which can have been written since.
    glimpsed: HashMap<(Ident, OsString), Was>,
    /// Those that couldn't be looked at, by the folder each is in and its name there, or by that folder
    /// alone where none in it could be: how one was isn't known, whatever is seen of it later.
    unknown: HashSet<(OsString, Option<OsString>)>,
    /// Those of them that aren't out any more, nor back in the Trash under the name they had, as
    /// far as is known here.
    lost: HashSet<Ident>,
    /// Why those that can't be told from one that came since can't be looked at: by which it is,
    /// by its name where that isn't known either, or by neither, for all in a folder.
    unseen: HashMap<Unseen, io::Error>,
    /// Those of these that the first look at what was out left.
    at_first: HashSet<Unseen>,
}

/// What is known of an item that couldn't be looked at, as [`WereOut::unseen`] has it.
type Unseen = (Option<Ident>, Option<OsString>);

impl WereOut {
    /// These too, looked at after the items in the Trash (`had`) were, those with no record among
    /// them being `there`.
    fn add(&mut self, out: Vec<Out>, there: &HashSet<(Ident, &OsStr)>, had: &HashMap<Asked, Since>) {
        // (Those before this look: one that can't be looked at now can be known by the one before.)
        let unknown = self.unknown.clone();
        for item in out {
            let ident = item.ident();
            let place = (item.stage, item.name);
            // (By which it is too: it can come back under another name.)
            if item.visit.is_ok()
                && let Some(name) = [place.1.clone(), None].into_iter().find(|name| unknown.contains(&(place.0.clone(), name.clone())))
                && let Some(error) = self.unseen.get(&(None, name)).map(same_error)
            {
                self.unseen.insert((ident, None), error);
                continue;
            }
            match (item.visit, item.was, place.1.clone()) {
                (Ok(visit), Some(was), Some(name)) => {
                    let ident = Ident { dev: was.0.0, ino: was.0.1 };
                    let record = visit.record.is_some().then_some(visit);
                    let own = item.beside || had.contains_key(&(None, ident, visit));
                    let glimpsed = self.glimpsed.get(&(ident, name.clone())).copied();
                    let first = self.bare.get(&ident).and_then(|names| names.get(&name));
                    if record.is_some() && own && glimpsed.is_none() && first.is_none_or(|first| first.record == record) {
                        self.recorded.insert((ident, visit));
                    } else if first.is_none() {
                        let was = (!there.contains(&(ident, name.as_os_str()))).then(|| glimpsed.unwrap_or(was));
                        self.bare.entry(ident).or_default().insert(name, Sight { was, record });
                    }
                }
                (Err(error), was, name) => {
                    if let (Some(ident), Some(was), Some(name)) = (ident, was, &name) {
                        self.glimpsed.entry((ident, name.clone())).or_insert(was);
                    } else {
                        self.unknown.insert(place);
                    }
                    self.unseen.insert((ident, name.filter(|_| ident.is_none())), error);
                }
                (Ok(_), ..) => {}
            }
        }
    }

    /// What giving them back has to note, and to know of them.
    fn to_give_back(&self) -> Linked {
        let bare = self.bare.iter().flat_map(|(ident, names)| names.iter().filter(|(_, first)| first.record.is_none()).map(|(name, _)| (*ident, name.clone())));
        Linked { names: self.bare.keys().map(|ident| (*ident, 1)).collect(), bare: bare.collect(), ..Linked::default() }
    }

    /// What was out is back, some of it under another name, as `given_back` says, and the items in
    /// the Trash are `now`, but for what is `not_back`.
    fn have_come_back(&mut self, given_back: &Linked, now: &[Item], not_back: &NotBack) {
        let there: HashSet<(Ident, &OsStr)> = now.iter().flatten().map(|(name, ident, _)| (*ident, name.as_os_str())).collect();
        for (ident, was, name) in given_back.renamed.take() {
            let Some(names) = self.bare.get_mut(&ident) else { continue };
            // (Another name of the file can be back under this one.)
            let first = if there.contains(&(ident, was.as_os_str())) { names.get(&was).copied() } else { names.remove(&was) };
            if let Some(first) = first {
                names.insert(name, first);
            }
        }
        let unsure: HashSet<&OsStr> = now.iter().filter_map(|item| Some(item.as_ref().err()?.0.as_os_str())).chain(not_back.out.keys().filter_map(|(_, name)| name.as_deref())).collect();
        let gone = |ident: &Ident, name: &OsString| !there.contains(&(*ident, name.as_os_str())) && !unsure.contains(name.as_os_str());
        self.lost = self.bare.iter().filter(|(ident, names)| names.keys().any(|name| gone(ident, name))).map(|(ident, _)| *ident).collect();
    }

    /// Why it isn't known whether item `name` (`ident`) was one of them, where it isn't.
    fn unseen(&self, name: &OsStr, ident: Ident) -> Option<&io::Error> {
        [(Some(ident), None), (None, Some(name.to_owned())), (None, None)].iter().find_map(|key| self.unseen.get(key))
    }

    /// Why it isn't known how an item (`ident`) that came to the Trash since the first look at what
    /// was out of it was there. Of one that can't be told by which it is, any can be that one: it can
    /// have come back under another name.
    fn unseen_at_first(&self, ident: Ident) -> Option<&io::Error> {
        let own = (Some(ident), None);
        self.at_first.get(&own).or_else(|| self.at_first.iter().find(|(of, _)| of.is_none())).and_then(|key| self.unseen.get(key))
    }
}

/// The items Empty Trash is asked for.
struct Only {
    items: HashSet<Asked>,
    /// Which each is.
    idents: HashSet<Ident>,
    /// Those with no record, by their names: that a removal takes one out of the Trash changes
    /// which time it was put there.
    bare: HashSet<(Ident, OsString)>,
    /// Those whose [`Visit`] couldn't be told: none of them goes.
    unread: HashSet<Ident>,
}

impl Only {
    fn of(asked: &[Trashed]) -> Only {
        let name = |item: &Trashed| item.raw.clone().map_or_else(|| OsString::from(&item.name), OsString::from_vec);
        let items = || asked.iter().filter_map(|item| Some((name(item), item.ident, item.visit?)));
        Only {
            items: items().map(|item| asked_for(&item)).collect(),
            idents: asked.iter().map(|item| item.ident).collect(),
            bare: items().filter(|(.., visit)| visit.record.is_none()).map(|(name, ident, _)| (ident, name)).collect(),
            unread: asked.iter().filter(|item| item.visit.is_none()).map(|item| item.ident).collect(),
        }
    }

    /// Whether `out` is one of these, or can be.
    fn may_be(&self, out: &Out) -> bool {
        match (&out.visit, out.ident(), &out.name) {
            (_, Some(ident), _) if self.unread.contains(&ident) => true,
            (Ok(visit), Some(ident), _) if visit.record.is_some() => self.items.contains(&(None, ident, *visit)),
            (Ok(_), Some(ident), Some(name)) => self.bare.contains(&(ident, name.clone())),
            (_, ident, _) => ident.is_none_or(|ident| self.idents.contains(&ident)),
        }
    }
}

/// What removals left that couldn't be made as it was, and why.
#[derive(Default)]
struct NotBack {
    /// Without a readable list of stages and their journals, a folder
    /// in the live Trash could still need its mode back.
    unreadable: Option<io::Error>,
    /// What is out of the Trash still: by the folder it is in and its name there, or by that folder
    /// alone where none in it could be looked at.
    out: HashMap<(OsString, Option<OsString>), io::Error>,
    /// The folders that can be in the Trash, by their inodes, opened up to be moved and without their
    /// own modes still.
    still_open: HashMap<u64, io::Error>,
}

/// What tells an item asked for from any other: which it is and which time it was put here.
/// Its name too, where it has no record: one with a record can have another since, for a
/// removal gives it back under the next free one where its own is taken.
type Asked = (Option<OsString>, Ident, Visit);

fn asked_for((name, ident, visit): &Here) -> Asked {
    (visit.record.is_none().then(|| name.clone()), *ident, *visit)
}

/// The Trash looked through with its turn held: where each item with a record is, by which it
/// is and which record it has.
pub(crate) struct Looked {
    _turn: Locked,
    slots: HashMap<(Ident, Ident), OsString>,
}

/// Asked now and then as something long is done: no ends it.
pub(super) type GoesOn<'a> = &'a dyn Fn() -> bool;

/// Whether to go on: not once `stop` is set.
pub(super) fn until(stop: &AtomicBool) -> impl Fn() -> bool {
    move || !stop.load(Ordering::Relaxed)
}

/// A file that nothing is written to: one held, or, where its disk holds none, one that still
/// reads as it did.
pub(super) enum Unwritten {
    Held(Quiet),
    /// The file, its SHA-256, and when it had last changed as it read so: none once it read
    /// otherwise.
    Read(File, [u8; 32], Cell<Option<i64>>),
}

impl Unwritten {
    /// File `name` of folder `dir` (held) from here on: `WouldBlock` where a program writes to
    /// it, `Interrupted` where `goes_on` says no before it is read, and why where it can't be
    /// read: then nothing would tell that it was written to. None where it isn't a file.
    pub(super) fn of(dir: &OwnedFd, name: &CStr, goes_on: GoesOn) -> io::Result<Option<Unwritten>> {
        if let Some(quiet) = hold(dir, name)? {
            return Ok(Some(Unwritten::Held(quiet)));
        }
        if !is_file(&stat_at(dir.as_raw_fd(), name)?) {
            return Ok(None);
        }
        let file = File::from(open_at(dir.as_raw_fd(), name, libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOCTTY)?);
        if !is_file(&stat_of(file.as_raw_fd())?) {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let (read, at) = read_whole(&file, goes_on)?;
        Ok(Some(Unwritten::Read(file, read, Cell::new(Some(at)))))
    }

    /// Whether nothing has been written to it since, or why that can't be said: it has to be read
    /// for that where it isn't held (`Interrupted` once `goes_on` says no). One that was written
    /// to is never said to be unwritten again.
    pub(super) fn still(&self, goes_on: GoesOn) -> io::Result<bool> {
        let (file, read, at) = match self {
            Unwritten::Held(quiet) => return Ok(quiet.unbroken()),
            Unwritten::Read(file, read, at) => (file, read, at),
        };
        let Some(then) = at.get() else { return Ok(false) };
        if changed_ns(&stat_of(file.as_raw_fd())?) == then {
            return Ok(true);
        }
        match read_whole(file, goes_on) {
            Ok((now, when)) => {
                at.set((now == *read).then_some(when));
                Ok(now == *read)
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Whether `now`, looked at a moment ago, is it, unchanged since it was last found so.
    fn is(&self, now: &libc::stat) -> bool {
        match self {
            Unwritten::Held(quiet) => quiet.unbroken() && quiet.stat().is_ok_and(|st| ident_of(&st) == ident_of(now)),
            Unwritten::Read(file, _, at) => at.get() == Some(changed_ns(now)) && stat_of(file.as_raw_fd()).is_ok_and(|st| ident_of(&st) == ident_of(now)),
        }
    }
}

fn is_file(st: &libc::stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFREG
}

fn is_folder(st: &libc::stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFDIR
}

/// The SHA-256 of `file`, and when it had last changed: `WouldBlock` where it changed as it was
/// read, `Interrupted` once `goes_on` says no.
fn read_whole(file: &File, goes_on: GoesOn) -> io::Result<([u8; 32], i64)> {
    before(DiskCall::Read, file, c"")?;
    let changed = || stat_of(file.as_raw_fd()).map(|st| changed_ns(&st));
    let (first, mut at, mut digest, mut buf) = (changed()?, 0, sha2::Sha256::new(), vec![0u8; 256 * 1024]);
    loop {
        if !goes_on() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        match file.read_at(&mut buf, at) {
            Ok(0) => break,
            Ok(n) => {
                digest.update(&buf[..n]);
                at += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    if changed()? == first { Ok((digest.finalize().into(), first)) } else { Err(io::ErrorKind::WouldBlock.into()) }
}

/// Files a name of each of which is an item here with no record: when such an item last changed is
/// all that says it is the one asked about, and a removal that takes it out of the Trash or gives
/// it back changes that, as does the removal of another of its names.
#[derive(Default)]
struct Linked {
    /// How many such items each is.
    names: HashMap<Ident, usize>,
    /// Those a removal has renamed or taken a name from: when each had last changed before the
    /// first of that, and once it was done.
    seen: RefCell<HashMap<Ident, (i64, i64)>>,
    /// Those first seen out of the Trash with no record that can be theirs, by the names they had:
    /// one in the Trash for such a name since is another's.
    bare: HashSet<(Ident, OsString)>,
    /// Those given back under another name than they had out of the Trash (the first of the two).
    renamed: RefCell<Vec<(Ident, OsString, OsString)>>,
}

impl Linked {
    /// This, where file `st` is one of those.
    fn of(&self, st: &libc::stat) -> Option<&Linked> {
        self.names.contains_key(&ident_of(st)).then_some(self)
    }

    /// An item with no record as it was asked for before removals did to its change time what is
    /// noted here.
    fn before(&self, (name, ident, visit): &Here) -> Option<Here> {
        let (first, last) = *self.seen.borrow().get(ident)?;
        (visit.record.is_none() && last == visit.at_ns).then(|| (name.clone(), *ident, Visit { record: None, at_ns: first }))
    }

    /// Whether `now`, a file, is what was `seen` as a removal began, but for what removals did to
    /// its change time since.
    fn only_ours(&self, now: &libc::stat, seen: &Was) -> bool {
        let then = last_changed(seen);
        same_but_name(now, seen) && self.seen.borrow().get(&ident_of(now)).is_some_and(|(first, last)| *last == changed_ns(now) && (*first..=*last).contains(&then))
    }
}

/// `act` done to item `name` of folder `dir` (held): what it does to its change time, which all the
/// names of a file show, is noted in `linked`, where that is asked for. Not for a file somebody else
/// writes to (`held`, or held here for that long), nor a folder that hasn't the same in it after, or
/// can't be asked: any program can give a folder the times it had. Not done once `stop` is set
/// (`Interrupted`).
fn noted(linked: Option<&Linked>, dir: &OwnedFd, name: &CStr, held: Option<&Unwritten>, stop: &AtomicBool, act: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    let Some(linked) = linked else { return act() };
    let own = match held {
        None => Unwritten::of(dir, name, &until(stop)),
        Some(_) => Ok(None),
    };
    let own = match own {
        Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(e),
        own => own,
    };
    let (Ok(own), Ok(file)) = (own, open_at(dir.as_raw_fd(), name, libc::O_PATH)) else { return act() };
    let Ok(st) = stat_of(file.as_raw_fd()) else { return act() };
    let inside = || if is_folder(&st) { all_in(&file, &until(stop)).map(Some) } else { Ok(None) };
    let within = match inside() {
        Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(e),
        within => within,
    };
    let changed = || stat_of(file.as_raw_fd()).ok().map(|st| changed_ns(&st));
    let before = changed();
    let done = act();
    if let (Some(before), Some(after)) = (before, changed())
        && held.or(own.as_ref()).is_none_or(|held| held.still(&until(stop)).unwrap_or(false))
        && within.is_ok_and(|within| inside().is_ok_and(|now| now == within))
    {
        let ident = ident_of(&st);
        let mut seen = linked.seen.borrow_mut();
        let first = seen.get(&ident).filter(|(_, last)| *last == before).map_or(before, |(first, _)| *first);
        seen.insert(ident, (first, after));
    }
    done
}

/// What is in folder `dir` (held), each as it is, but for what is in the folders among them.
fn all_in(dir: &OwnedFd, goes_on: GoesOn) -> io::Result<HashMap<OsString, Was>> {
    let mut all = HashMap::new();
    for name in read_names_while(dir, goes_on)? {
        if !goes_on() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let st = stat_at(dir.as_raw_fd(), &CString::new(name.as_bytes())?)?;
        all.insert(name, was(&st));
    }
    Ok(all)
}

/// What Tracker calls the folder an emptying moves the Trash's items to: `.emptying`,
/// `.emptying 2`, …
const EMPTYING: &str = ".emptying";

fn is_stage(name: &OsStr) -> bool {
    match name.to_str().and_then(|n| n.strip_prefix(EMPTYING)) {
        Some("") => true,
        Some(rest) => rest.strip_prefix(' ').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())),
        None => false,
    }
}

/// The folder the host's Trash ([`fo::TRASH`]) is in, from home, and the Trash's name there.
const SHARE: &str = ".local/share";
const TRASH_NAME: &str = "Trash";

/// Where in the host's Trash something is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Part {
    /// It is the Trash's own folder, or `files` or `info` in it.
    Own,
    /// It is an item in the Trash, directly in `files`.
    Item,
    /// It is in an item, at any depth.
    InItem,
    /// It is in `info`: a record, or something else there.
    Record,
    /// It is a folder that items are removed in, or in one: nothing there is acted on by its path.
    Removed,
    /// It is something of another program's beside those.
    Other,
}

impl Home {
    /// Where in the Trash the item is that was found at `parts` (from home, every link on the way
    /// followed): none where it isn't in it. The folder the Trash is in can be reached by a link
    /// inside home, so its own path is looked for each time. Where that can't be looked for it isn't
    /// known, and that is the error: nothing is changed then.
    pub(crate) fn in_trash(&self, parts: &[OsString]) -> Result<Option<Part>, Refused> {
        let Some(rest) = self.below_trash(parts).map_err(|why| refused_at(SHARE, why))? else { return Ok(None) };
        Ok(Some(match rest.iter().map(|part| part.as_bytes()).collect::<Vec<_>>()[..] {
            [] | [b"files"] | [b"info"] => Part::Own,
            [b"files", _] => Part::Item,
            [b"files", ..] => Part::InItem,
            [b"info", ..] => Part::Record,
            [first, ..] if is_stage(OsStr::from_bytes(first)) => Part::Removed,
            _ => Part::Other,
        }))
    }

    /// Whether what was found at `parts` is in the Trash at `path`, one from the Trash's own
    /// ([`fo::TRASH`]): the same names to the byte, so no link below the Trash led there.
    pub(crate) fn is_at_own_path(&self, parts: &[OsString], path: &str) -> Result<bool, Refused> {
        let rest = self.below_trash(parts).map_err(|why| refused_at(SHARE, why))?;
        let named = path.strip_prefix(fo::TRASH).and_then(|named| named.strip_prefix('/'));
        Ok(rest.zip(named).is_some_and(|(rest, named)| rest.iter().map(|part| part.as_bytes()).eq(named.split('/').map(str::as_bytes))))
    }

    /// What is after the Trash's own folder in `parts` ([`Self::in_trash`]).
    fn below_trash<'a>(&self, parts: &'a [OsString]) -> Result<Option<&'a [OsString]>, super::Unfound> {
        use super::Unfound;
        // (Nearly nothing that is found is below a folder of that name.)
        if !parts.iter().any(|part| part == TRASH_NAME) {
            return Ok(None);
        }
        let share = match self.find(SHARE, true) {
            Ok(share) => share,
            // (No folder of home's is there, so no Trash is.)
            Err(Unfound::Missing | Unfound::NotFolder | Unfound::Loop | Unfound::Out { .. }) => return Ok(None),
            Err(why) => return Err(why),
        };
        let below = parts.strip_prefix(share.parts.as_slice()).and_then(<[OsString]>::split_first);
        Ok(below.filter(|(own, _)| *own == TRASH_NAME).map(|(_, rest)| rest))
    }

    /// The path of what was found at `parts`, as the stream says it: in the Trash the one that every
    /// file manager knows it by ([`fo::TRASH`]), whatever links lead to it. Where it can't be told
    /// whether that is the Trash, its own.
    pub(crate) fn said_path(&self, parts: &[OsString]) -> String {
        let joined = |parts: &[OsString]| parts.iter().map(|part| part.to_string_lossy()).collect::<Vec<_>>().join("/");
        match self.below_trash(parts).ok().flatten() {
            Some([]) => fo::TRASH.to_owned(),
            Some(rest) => format!("{}/{}", fo::TRASH, joined(rest)),
            None => joined(parts),
        }
    }
}

/// What a removal cut short left in the host's Trash, put back in it as the daemon starts:
/// never while a program is removing (the turn is its own).
pub(crate) fn recover(home: &Home) {
    if let Ok(Some(trash)) = Trash::left(home, is_stage)
        && let Ok(Some((_turn, now))) = trash.turn()
    {
        now.give_back_left(&Rc::default(), &AtomicBool::new(false));
    }
}

/// Items on their way out of the Trash for good: a folder beside its `files`, which nobody
/// restores from, held with the turn ([`Trash::removing`]). What is still in it as it is
/// dropped stays for the next removal to put back.
pub(crate) struct Removing {
    trash: Trash,
    name: CString,
    stage: OwnedFd,
    files: OwnedFd,
    info: OwnedFd,
    linked: Rc<Linked>,
    /// The last item stayed because a folder's mode couldn't be noted ([`Self::widen`]).
    unnoted: Cell<bool>,
    /// A folder opened up in the last item, or to move it, couldn't have its own mode again.
    unshut: Cell<bool>,
    /// Where what is so of the file [`MODES`] ends, where lines that aren't are after it.
    torn: Cell<Option<u64>>,
    /// What is written there is wanted by the next removal, whatever is left here: a folder of the
    /// Trash's own hasn't its mode again, or that can't be read.
    wanted: Cell<bool>,
    /// The folders that have their modes again though that says otherwise.
    restored: RefCell<Restored>,
    /// The folder this is in is on the disk, and its own name there: whoever puts back what a crash
    /// left finds that.
    listed: Cell<bool>,
    /// The folders in the Trash that an earlier removal opened up and nobody could give their own modes
    /// since, by their inodes, and why: they stay.
    still_open: HashMap<u64, io::Error>,
    /// Held till this is dropped, where the caller doesn't hold it.
    _turn: Option<Locked>,
}

impl Removing {
    fn open(trash: &Trash, name: &CStr, stage: OwnedFd, linked: Rc<Linked>) -> io::Result<Removing> {
        let within = |name| open_at(stage.as_raw_fd(), name, libc::O_PATH | libc::O_DIRECTORY);
        let (files, info) = (within(c"files")?, within(c"info")?);
        Ok(Removing {
            trash: trash.clone(),
            name: name.to_owned(),
            stage,
            files,
            info,
            linked,
            unnoted: Cell::default(),
            unshut: Cell::default(),
            torn: Cell::default(),
            wanted: Cell::default(),
            restored: RefCell::default(),
            listed: Cell::default(),
            still_open: HashMap::new(),
            _turn: None,
        })
    }

    /// Item `name` of the Trash removed for good with its record, while it is still `ident`,
    /// there since `visit` where that is said: false where it isn't any more. It leaves the
    /// Trash first; where it can't all be removed, or Stop, what is left of it goes back, and one
    /// that can't be put back is refused with why.
    /// `gone` counts each item as it goes. Of a folder with no record, only what is in it now
    /// goes, as it is now, or as an earlier try had `seen` it.
    pub(crate) fn remove(&self, name: &OsStr, ident: Ident, visit: Option<&Visit>, seen: &mut Option<Tree>, stop: &AtomicBool, gone: &AtomicU64) -> Result<bool, Refused> {
        if stop.load(Ordering::Relaxed) {
            return Err(Refused::stopped());
        }
        let (slot, record) = (c(name)?, c(&record_name(name))?);
        let failed = |e: io::Error| removal_failed(name, &e);
        self.unshut.set(false);
        let Some(st) = there(&self.trash.files, &slot).map_err(failed)?.filter(|st| ident_of(st) == ident) else { return Ok(false) };
        if let Some(why) = self.still_open.get(&st.st_ino) {
            return Err(failed(same_error(why)));
        }
        // (Which record is its own: another program can write one for its name once it has left.)
        let own = match visit {
            Some(visit) => visit.record,
            None => there(&self.trash.info, &record).map_err(failed)?.map(|st| ident_of(&st)),
        };
        // (With no record to go by it is the item as it was: a file is held from here till it
        // goes, or read, and what a folder has in it noted. One a program writes to isn't.)
        let recordless = visit.is_some_and(|visit| visit.record.is_none());
        let folder = is_folder(&st);
        let again = seen.is_some();
        let as_it_was = (|| {
            if recordless && folder && !again {
                *seen = Tree::of_while(&self.trash.files, &slot, &mut until(stop))?;
            }
            if recordless { Unwritten::of(&self.trash.files, &slot, &until(stop)) } else { Ok(None) }
        })();
        let held = match as_it_was {
            Ok(held) => held,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => return Ok(false),
            Err(e) => return Err(failed(e)),
        };
        // (Not this one any more, or not known to be for a Stop. One that couldn't be put back is out
        // of the Trash still.)
        let stays = |stuck: Option<io::Error>| match stuck {
            _ if stop.load(Ordering::Relaxed) => Err(Refused::stopped()),
            Some(error) => Err(failed(error)),
            None => Ok(false),
        };
        let tree = seen.as_ref().filter(|_| recordless && folder);
        if recordless && folder && tree.is_none() {
            return stays(None);
        }
        if let Some(visit) = visit
            && !self.still_there(name, ident, visit).map_err(failed)?
        {
            return Ok(false);
        }
        match noted(self.linked.of(&st), &self.trash.files, &slot, held.as_ref(), stop, || self.rename((&self.trash.files, &slot), (&self.files, &slot))) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => {
                // (Out of the Trash all the same, without its own mode.)
                if self.unshut.get() {
                    self.back(name, own, stop);
                }
                return Err(failed(e));
            }
        }
        // (Another had its place just then, or it was put back and trashed again: it goes
        // back, to its own record. So does one that can't be looked at, which is said.)
        let own_record = |visit: &Visit| -> io::Result<bool> {
            let now = there(&self.trash.info, &record)?;
            Ok(now.map(|st| (ident_of(&st), written_ns(&st))) == visit.record.map(|own| (own, visit.at_ns)))
        };
        let same = || -> io::Result<bool> {
            Ok(there(&self.files, &slot)?.is_some_and(|now| ident_of(&now) == ident && (!recordless || folder || same_but_name(&now, &was(&st))))
                && held.as_ref().map_or(Ok(true), |held| held.still(&until(stop)))?
                // (An earlier try can have removed some of what is in a folder.)
                && tree.map_or(Ok(true), |tree| if again { nothing_newer(tree, &self.linked, (&self.files, &slot), b"", &until(stop)) } else { tree.compare(&self.files, &slot, true, &mut until(stop)) })?
                && visit.map_or(Ok(true), own_record)?)
        };
        match same() {
            Ok(true) => {}
            same => {
                let stuck = self.back(name, own, stop);
                return same.map_err(failed).and_then(|_| stays(stuck));
            }
        }
        if let Some(own) = own
            && let Err(e) = self.take_record(&record, own)
        {
            self.back(name, Some(own), stop);
            return Err(failed(e));
        }
        let by = Removal { dev: self.trash.dev, stop, gone, removing: Some(self), item: Some(ident), held: held.as_ref(), seen: tree, linked: Some(&self.linked) };
        if let Err(e) = remove_tree(&self.files, &slot, &by) {
            let stuck = self.back(name, own, stop);
            // (A file written to at the last moment isn't the one asked about, nor what is left of
            // a folder with something new in it.)
            return if (held.is_some() || tree.is_some()) && e.raw_os_error() == Some(libc::ESTALE) { stays(stuck) } else { Err(failed(e)) };
        }
        // (The item has gone. A record that can't is out of the Trash too, for the next removal to
        // clear.)
        if let Some(own) = own
            && let Err(error) = unlink_same(&self.info, &record, own)
        {
            tracing::warn!(%error, ?name, "the record of an item removed for good is left out of the Trash");
        }
        Ok(true)
    }

    /// The record `own` of an item just out of the Trash taken out of it too, and no other that has
    /// its name `record` by now: an error where its own can be in the Trash still.
    fn take_record(&self, record: &CStr, own: Ident) -> io::Result<()> {
        let is_own = |info: &OwnedFd| there(info, record).map(|st| st.is_some_and(|st| ident_of(&st) == own));
        if is_own(&self.trash.info)? && if_there(rename(&self.trash.info, record, &self.info, record))?.is_some() && !is_own(&self.info)? {
            rename(&self.info, record, &self.trash.info, record)?;
        }
        Ok(())
    }

    /// Item `from` of one folder moved to `to` of another (each held, one of them `files` and the
    /// other the Trash's), as [`rename`] does, a folder opened up for that only once its own mode is
    /// written down ([`Self::widen`]), which is so until it has that again. One that couldn't is here
    /// then, and why is the error: it has its mode before it leaves ([`Self::give_modes_back`]). Where
    /// it can't be here it is given it once more, and has it from the next removal where that fails.
    fn rename(&self, (from_dir, from): (&OwnedFd, &CStr), (to_dir, to): (&OwnedFd, &CStr)) -> io::Result<()> {
        let comes = std::ptr::eq(to_dir, &self.files);
        let (here, in_trash) = if comes { (to, from) } else { (from, to) };
        let [here, in_trash] = [here, in_trash].map(|name| OsStr::from_bytes(name.to_bytes()));
        let (noted, is_shut) = (Cell::new(None), Cell::new(false));
        let widen = |own: &OwnFolder| {
            noted.set(self.widen(here, Some(in_trash), own, TO_MOVE)?);
            Ok(noted.get().is_some())
        };
        let shut_again = |own: &OwnFolder| {
            shut(own, from_dir, from)?;
            is_shut.set(true);
            if let Some(Err(error)) = noted.get().map(|noted| self.unnote(noted, own)) {
                tracing::warn!(%error, ?here, "a folder’s own mode is written down still, though it has that again");
            }
            Ok(())
        };
        let unshut = match moving((from_dir, from), || renamed((from_dir, from), (to_dir, to)), widen, shut_again) {
            Ok(moved) => return moved,
            Err(unshut) => unshut,
        };
        let is_here = match (unshut.moved.is_ok(), comes) {
            (true, true) | (false, false) => true,
            (true, false) => matches!(unshut.own.is_at(to_dir.as_raw_fd(), to), Ok(true)) && renamed((to_dir, to), (from_dir, from)).is_ok(),
            (false, true) => false,
        };
        if is_here {
            self.unshut.set(true);
            return Err(unshut.error);
        }
        let done = unshut.undone((to_dir.as_raw_fd(), to), || Err(io::ErrorKind::Other.into()), shut_again);
        if !is_shut.get() {
            self.wanted.set(true);
        }
        done
    }

    /// Item `name`, which was to be removed, put back in the Trash with its record `own`, if it has
    /// one, or why it couldn't be. With a folder in it opened up that still can't have its own mode
    /// again it stays here with that written down, for the next removal to try; what is done of that
    /// isn't, by when an item that stays can have been given another mode.
    fn back(&self, name: &OsStr, own: Option<Ident>, stop: &AtomicBool) -> Option<io::Error> {
        let its_own = |unshut: Vec<Unshut>| unshut.into_iter().find(|unshut| unshut.item == name).map(|unshut| unshut.why);
        let unshut = if self.unshut.take() { self.give_modes_back(&|| true).map_or_else(Some, its_own) } else { None };
        unshut.or_else(|| self.give_back_or_say(name, Some(own), stop).inspect(|_| drop(self.give_modes_back(&|| true))))
    }

    /// Whether item `name` (`ident`) is in the Trash still since `visit`: its record is the same
    /// one, or, where it has none, nothing but this removal has changed the item.
    fn still_there(&self, name: &OsStr, ident: Ident, visit: &Visit) -> io::Result<bool> {
        let ours = |now: &Visit| now.record.is_none() && self.linked.seen.borrow().get(&ident) == Some(&(visit.at_ns, now.at_ns));
        Ok(self.trash.visit(name)?.is_some_and(|now| now.record == visit.record && (now.at_ns == visit.at_ns || ours(&now))))
    }

    /// Folder `own`, at `path` in `files`, opened up to be emptied ([`Self::widen`]).
    fn open_up(&self, path: &OsStr, own: &OwnFolder) -> io::Result<bool> {
        self.widen(path, None, own, 0o700).map(|noted| noted.is_some())
    }

    /// Folder `own`, at `path` in `files` or, as it is moved, `in_trash` in the Trash's, opened up by
    /// `bits` ([`OwnFolder::widen`]) with its mode written down first, for whoever puts back what a
    /// crash leaves: where that is, or none where it wasn't opened. One whose
    /// mode can't be written stays shut, and the item where it is. One given another mode meanwhile
    /// keeps that, and nothing here says otherwise.
    fn widen(&self, path: &OsStr, in_trash: Option<&OsStr>, own: &OwnFolder, bits: u32) -> io::Result<Option<Noted>> {
        let noted = self.note_mode(path, in_trash, own, bits).inspect_err(|_| self.unnoted.set(true))?;
        let opened = own.widen(bits);
        if !matches!(opened, Ok(true))
            && let Err(e) = self.mend(Some(noted.whole))
        {
            return opened.and(Err(e));
        }
        opened.map(|opened| opened.then_some(noted))
    }

    /// What was last written down, of folder `own`, taken out again once it has its own mode on the
    /// disk too: its owner can give it another from here on. Where the disk can't say it has, that
    /// stays, and is seen to as this ends.
    fn unnote(&self, noted: Noted, own: &OwnFolder) -> io::Result<()> {
        mode_written(own, &self.stage).inspect_err(|error| self.restored.borrow_mut().add(noted.mode, same_error(error)))?;
        self.mend(Some(noted.whole))
    }

    /// The file of the stage that says its folders' modes, made where it isn't there: written to at
    /// its end where `at_end`.
    fn modes(&self, at_end: bool) -> io::Result<File> {
        let name = CString::new(MODES)?;
        let how = if at_end { libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND } else { libc::O_RDWR };
        // SAFETY: a held folder and one name, never through a link.
        let fd = unsafe { libc::openat(self.stage.as_raw_fd(), name.as_ptr(), how | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC, 0o600) };
        // SAFETY: just opened, ours.
        if fd < 0 { Err(io::Error::last_os_error()) } else { Ok(unsafe { File::from_raw_fd(fd) }) }
    }

    /// The mode of folder `own`, about to be opened up as [`Self::widen`] says, written down there, on
    /// the disk.
    fn note_mode(&self, path: &OsStr, in_trash: Option<&OsStr>, own: &OwnFolder, bits: u32) -> io::Result<Noted> {
        self.mend(None)?;
        let mut modes = self.modes(true)?;
        let whole = modes.metadata()?.len();
        before(DiskCall::Sync, &self.stage, c"modes")?;
        let lines = olo_files::trash::mode_lines(path, in_trash, own, bits)?;
        // (Its name too, and that of the folder it is in: with either gone after a power cut nothing
        // would say the mode of a folder in the Trash.)
        let named = || if self.listed.get() { Ok(()) } else { [&self.stage, &*self.trash.top].into_iter().try_for_each(names_written) };
        // (Half a line would be read as the next one's start.)
        modes.write_all(&lines).and_then(|()| modes.sync_data()).and_then(|()| named()).inspect_err(|_| drop(self.mend(Some(whole))))?;
        self.listed.set(true);
        let first = lines.iter().position(|&b| b == b'\n').map_or(0, |end| end + 1);
        Ok(Noted { whole, mode: whole + first as u64 })
    }

    /// What isn't so of the folders' modes taken out of what says them: all after its first `whole`
    /// bytes, or after where an earlier failure to do that left it. Where that can't be cut off it is
    /// crossed out: whoever reads it next can be another program, or this one started again. Nothing
    /// more is written there till that is done and on the disk, nor gone by past that: where the disk
    /// couldn't say that it is cut, it is cut again.
    fn mend(&self, whole: Option<u64>) -> io::Result<()> {
        let Some(whole) = whole.or(self.torn.get()) else { return Ok(()) };
        self.torn.set(Some(whole));
        let modes = self.modes(false)?;
        match before(DiskCall::Cut, &self.stage, c"modes").and_then(|()| modes.set_len(whole)) {
            Ok(()) => before(DiskCall::Sync, &self.stage, c"modes").and_then(|()| modes.sync_data())?,
            Err(_) => before(DiskCall::Write, &self.stage, c"modes").and_then(|()| olo_files::trash::cross_out(&modes, whole))?,
        }
        self.torn.set(None);
        Ok(())
    }

    /// Folder `own`, `name` of folder `dir` (held), which [`Self::open_up`] opened up, given its own
    /// mode again. Where one couldn't be, those it is in stay open, for it to be reached by.
    fn shut(&self, own: &OwnFolder, dir: &OwnedFd, name: &CStr) {
        if !self.unshut.get()
            && let Err(error) = shut(own, dir, name)
        {
            tracing::warn!(%error, "a folder a removal opened up hasn’t its own mode again yet");
            self.unshut.set(true);
        }
    }

    /// The folders here a removal opened up, or in the Trash to move them, given their own modes
    /// again while `goes_on` says so, the deepest first, each reached from `files` without following a
    /// link: the items with one that couldn't be, and why. The folders such a one is in stay open, for
    /// it to be reached by. Those done that couldn't be taken out of what says them stay noted here, and
    /// the next call or the end of this sees to them. An error where what says the modes can't be read,
    /// or `goes_on` says no: then that is so of any item.
    fn give_modes_back(&self, goes_on: GoesOn) -> io::Result<Vec<Unshut>> {
        // (A line that isn't so and couldn't be taken out isn't gone by.)
        let whole = self.mend(None).err().and(self.torn.get());
        let modes = match open_at(self.stage.as_raw_fd(), c"modes", libc::O_RDWR | libc::O_NONBLOCK) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            modes => File::from(modes?),
        };
        // (Tracker empties all that is in the Trash at once, a folder this moves there too.)
        let mut elsewhere = self.trash.stages()?;
        elsewhere.insert(0, self.trash.files.try_clone()?);
        let mut restored = self.restored.borrow_mut();
        let unshut = olo_files::trash::give_modes_back(&modes, whole, (&self.files, &elsewhere), &mut Giving { removing: self, goes_on }, &mut restored);
        if let Some(error) = restored.left() {
            tracing::warn!(%error, "a folder’s own mode is written down still, though it has that again");
        }
        unshut
    }

    /// All that is here put back in the Trash: what couldn't be, and why, and the folders in the Trash
    /// that haven't their own modes again, by their inodes. Once `stop` is set the item
    /// on its way is the last, and the rest stays as it is.
    fn give_all_back(&self, stage: &OsStr, stop: &AtomicBool, not_back: &mut NotBack) {
        let goes_on = until(stop);
        let mut unshut = match self.give_modes_back(&goes_on) {
            Ok(unshut) => unshut,
            Err(error) => {
                self.wanted.set(true);
                tracing::warn!(%error, ?stage, "couldn’t read the modes of folders in the Trash");
                not_back.unreadable.get_or_insert(error);
                return;
            }
        };
        let returned = super::each_name(&self.files, &goes_on, |name| {
            // (With a folder that hasn't its own mode again it stays, with what says that.)
            let stays = unshut.extract_if(.., |unshut| unshut.item == name).last().map(|unshut| unshut.why);
            if let Some(error) = &stays {
                tracing::warn!(%error, ?name, "what a removal left can’t have its folders’ own modes again");
            }
            if let Some(error) = stays.or_else(|| self.give_back_or_say(name, None, stop)) {
                not_back.out.insert((stage.to_owned(), Some(name.to_owned())), error);
            }
            Ok(())
        });
        if let Err(error) = returned {
            self.wanted.set(true);
            not_back.out.insert((stage.to_owned(), None), error);
            return;
        }
        if !unshut.is_empty() {
            self.wanted.set(true);
            not_back.still_open.extend(unshut.into_iter().filter_map(|unshut| Some((unshut.moved?, unshut.why))));
        }
        let settled = super::each_name(&self.info, &goes_on, |name| {
            let Some(item) = name.as_bytes().strip_suffix(b".trashinfo").map(OsStr::from_bytes) else { return Ok(()) };
            if let (Ok(slot), Ok(record)) = (c(item), c(name))
                && matches!(there(&self.files, &slot), Ok(None))
                && let Err(error) = self.settle(item, &record)
            {
                tracing::warn!(%error, ?name, "a record with no item is left out of the Trash");
            }
            Ok(())
        });
        if let Err(error) = settled {
            self.wanted.set(true);
            not_back.out.insert((stage.to_owned(), None), error);
        }
    }

    /// Record `record` here, that of an item named `item` with none of that name here: that went before
    /// its record could, which goes too. Where it can be another program's, taken out of the Trash by
    /// its name just as that was put there, it goes back: what it is of can be in the Trash, as an item
    /// of that name there may be, or on its way there.
    fn settle(&self, item: &OsStr, record: &CStr) -> io::Result<()> {
        let Some(st) = there(&self.info, record)? else { return Ok(()) };
        if !self.trash.is_free(item)? || !olo_files::trash::has_gone_with_its_item((st.st_mtime, st.st_mtime_nsec), &self.stage) {
            match rename(&self.info, record, &self.trash.info, record) {
                // (The item of that name has a record.)
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                moved => return moved,
            }
        }
        unlink_same(&self.info, record, ident_of(&st))
    }

    /// [`Self::give_back`], and why it couldn't be, told the log too.
    fn give_back_or_say(&self, name: &OsStr, own: Option<Option<Ident>>, stop: &AtomicBool) -> Option<io::Error> {
        let error = self.give_back(name, own, stop).err()?;
        if error.kind() != io::ErrorKind::Interrupted {
            tracing::warn!(%error, ?name, "what a removal left can’t be put back in the Trash");
        }
        Some(error)
    }

    /// Item `name` here put back in the Trash with its record, under the first name both are
    /// free for. `own` is which record that is, or that it has none, whatever is here with its name;
    /// where neither is known it is the one here, or one in the Trash that has the item's name and can
    /// be its own ([`Trash::left_record`]). Then it is one left here by an earlier removal, which
    /// `stop` keeps there (`Interrupted`) until anything of it has moved.
    /// On a disk where a file has one name only it goes back under its own or stays.
    ///
    /// The record has its name in the Trash before the item comes, and the one it had till then:
    /// whatever ends this between the two, the next to put the item back finds the record.
    fn give_back(&self, name: &OsStr, own: Option<Option<Ident>>, stop: &AtomicBool) -> io::Result<()> {
        let goes_on = || own.is_some() || !stop.load(Ordering::Relaxed);
        let unless_stopped = || if goes_on() { Ok(()) } else { Err(io::Error::from(io::ErrorKind::Interrupted)) };
        let c = |name: &OsStr| CString::new(name.as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput));
        let (slot, record) = (c(name)?, c(&record_name(name))?);
        // (Both looked at before either moves: an item back without its record can't be put back
        // where it came from.)
        let beside = there(&self.info, &record)?;
        let Some(st) = there(&self.files, &slot)? else { return Err(io::ErrorKind::NotFound.into()) };
        let known = own.or_else(|| self.linked.bare.contains(&(ident_of(&st), name.to_owned())).then_some(None));
        let is_own = |record: &libc::stat| known.is_none_or(|known| known == Some(ident_of(record)));
        // (Another's, which came here by its name: it goes back first, to be that item's again. Where it
        // can't yet this item leaves it the name.)
        let mut kept_name = false;
        if beside.is_some_and(|beside| !is_own(&beside))
            && let Err(error) = rename(&self.info, &record, &self.trash.info, &record)
        {
            tracing::warn!(%error, ?name, "a record of another item than was removed is left out of the Trash");
            kept_name = true;
        }
        let (info, own) = match (beside.filter(is_own), known) {
            (Some(beside), _) => (&self.info, Some(beside)),
            (None, Some(_)) => (&*self.trash.info, there(&self.trash.info, &record)?.filter(is_own)),
            (None, None) => (&*self.trash.info, self.trash.left_record(&self.files, &st, (&slot, &record), &goes_on)?),
        };
        // (Those an earlier try gave the record a name for come first.)
        let kept = match &own {
            Some(own) if own.st_nlink > 1 => self.trash.slots_of(ident_of(own), &goes_on)?,
            _ => Vec::new(),
        };
        let own = own.as_ref().map(ident_of);
        for to in kept.iter().cloned().chain((1..=100_000).map(|n| olo_files::trash::trash_name(name, n))) {
            // (Looking for a free name can take long, and nothing has moved yet.)
            unless_stopped()?;
            let (to_c, to_record) = (c(&to)?, c(&record_name(&to))?);
            if kept_name && to == name || there(&self.trash.files, &to_c)?.is_some() {
                continue;
            }
            // (Its own record may be in the Trash already: it goes back to that, and to no other.)
            let already = there(&self.trash.info, &to_record)?.map(|st| ident_of(&st));
            if already.is_some() && already != own {
                continue;
            }
            unless_stopped()?;
            let linked = match own {
                Some(_) if already.is_none() => match self.link_record((info, &record), &to_record) {
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    linked => Some(linked?),
                },
                _ => None,
            };
            let back = || self.rename((&self.files, &slot), (&self.trash.files, &to_c));
            let moved = match noted(self.linked.of(&st), &self.files, &slot, None, stop, back) {
                // (It goes back whatever Stop says, once its record is there or it was this removal
                // that took it out.)
                Err(e) if e.kind() == io::ErrorKind::Interrupted && (goes_on() || linked.is_some()) => back(),
                moved => moved,
            };
            let came = moved.is_ok() || moved.as_ref().is_err_and(StillMoved::says);
            // (The record has the one name its item has, or those it had. An item that has another of
            // them by now may go by it: only the one this item left the Trash with is known not to be
            // that one's.)
            let settled = match (own, linked) {
                (Some(own), _) if came => {
                    let others = kept.iter().map(|slot| (&*self.trash.info, &**slot)).chain([(info, name)]);
                    let others = others.filter(|(dir, other)| !std::ptr::eq(*dir, &*self.trash.info) || *other != to);
                    let left = |dir: &OwnedFd, other: &OsStr| -> io::Result<()> {
                        let its_own = !std::ptr::eq(dir, &*self.trash.info) || (known.is_some() && other == name);
                        if its_own || self.trash.is_free(other)? { unlink_same(dir, &c(&record_name(other))?, own) } else { Ok(()) }
                    };
                    others.map(|(dir, other)| left(dir, other)).fold(Ok(()), Result::and)
                }
                (Some(own), Some(true)) => unlink_same(&self.trash.info, &to_record, own),
                (_, Some(false)) => rename(&self.trash.info, &to_record, info, &record),
                _ => Ok(()),
            };
            if let Err(error) = settled {
                tracing::warn!(%error, ?name, "a record in the Trash has a name that no item has");
            }
            if came && to != name {
                self.linked.renamed.borrow_mut().push((ident_of(&st), name.to_owned(), to));
            }
            match moved {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                moved => return moved,
            }
        }
        Err(io::ErrorKind::AlreadyExists.into())
    }

    /// The record `from` (a name in a folder held) given the name `to` in the Trash: whether it has
    /// the one it had still, as it does but on a disk where a file has one name only. There it is moved
    /// to the same name, and to no other: whatever ended this then, nothing would say which item it is
    /// of.
    fn link_record(&self, from: (&OwnedFd, &CStr), to: &CStr) -> io::Result<bool> {
        before(DiskCall::Rename, from.0, from.1)?;
        let linked = before(DiskCall::Link, from.0, from.1).and_then(|()| {
            // SAFETY: two held folders and a name in each; a link itself, never what it leads to.
            if unsafe { libc::linkat(from.0.as_raw_fd(), from.1.as_ptr(), self.trash.info.as_raw_fd(), to.as_ptr(), 0) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
        });
        match linked {
            Err(e) if to == from.1 && olo_files::trash::links_nothing(&e) => renamed(from, (&self.trash.info, to)).map(|()| false),
            linked => linked.map(|()| true),
        }
    }
}

/// Where a folder's mode was written down.
#[derive(Clone, Copy)]
struct Noted {
    /// How long what says them was before.
    whole: u64,
    /// Where in it the mode is.
    mode: u64,
}

/// What gives the folders of `removing` their own modes again, while `goes_on` says so.
struct Giving<'a> {
    removing: &'a Removing,
    goes_on: GoesOn<'a>,
}

impl GivesModes for Giving<'_> {
    fn goes_on(&self) -> bool {
        (self.goes_on)()
    }

    fn shut(&mut self, folder: &OpenedUp, own: &OwnFolder, (dir, name): (&OwnedFd, &CStr)) -> io::Result<()> {
        before(DiskCall::Shut, dir, name)?;
        // (That changes when an item itself last changed.)
        noted(self.removing.linked.of(&own.stat()?), dir, name, None, &AtomicBool::new(false), || folder.shut(own))
    }

    fn write_through(&mut self, modes: &File) -> io::Result<()> {
        before(DiskCall::SyncDisk, &self.removing.stage, c"modes")?;
        olo_files::trash::write_through(modes)
    }

    fn cross(&mut self, modes: &File, at: u64) -> io::Result<()> {
        before(DiskCall::Write, &self.removing.stage, c"modes")?;
        olo_files::trash::cross(modes, at)
    }
}

impl Drop for Removing {
    fn drop(&mut self) {
        if let Err(error) = self.mend(None) {
            tracing::warn!(%error, "a folder’s mode that isn’t so any more is written down still");
        }
        // (Tried once more: whatever keeps this folder, the next removal would undo what their owner
        // did to these since.)
        let all_shut = self.restored.get_mut().left().is_none() || self.give_modes_back(&|| true).is_ok_and(|unshut| unshut.is_empty());
        if !all_shut || self.restored.get_mut().are_wanted() {
            self.wanted.set(true);
        }
        // SAFETY: a held folder and one name; only an empty folder goes.
        let gone = |dir: &OwnedFd, name: &CStr, flags| unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), flags) } == 0;
        // (With items in it still it stays whole: the next removal puts them back.)
        if !self.wanted.get() && gone(&self.stage, c"files", libc::AT_REMOVEDIR) {
            gone(&self.stage, c"info", libc::AT_REMOVEDIR);
            gone(&self.stage, c"modes", 0);
            gone(&self.trash.top, &self.name, libc::AT_REMOVEDIR);
        }
    }
}

/// Why item `name` couldn't leave the Trash for where it was.
fn came_back_to(name: &OsStr) -> String {
    format!(/* words */ "There’s already an item named “{}” where it came from, so it was left in the Trash.", name.to_string_lossy())
}

fn not_put_back(name: &str, e: &io::Error) -> Refused {
    Refused::new("failed", format!(/* words */ "“{name}” couldn’t be put back: {e}."))
}

fn leaf(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Why a folder couldn't be listed ([`read_names_while`]).
fn unlisted(e: io::Error) -> Refused {
    if e.kind() == io::ErrorKind::Interrupted { Refused::stopped() } else { io_failed(e) }
}

/// `error` once more, for another to be told of it too.
fn same_error(error: &io::Error) -> io::Error {
    error.raw_os_error().map_or_else(|| io::Error::new(error.kind(), error.to_string()), io::Error::from_raw_os_error)
}

fn io_failed(e: io::Error) -> Refused {
    Refused::new("failed", super::ended(&e.to_string()))
}

fn not_removed(name: &OsStr, e: &io::Error) -> Refused {
    let name = name.to_string_lossy();
    let mut why = Refused::new("failed", format!(/* words */ "“{name}” couldn’t be removed: {e}."));
    why.removal = e.raw_os_error().map(|errno| fo::RemovalError { name: name.into_owned(), errno });
    why
}

fn removal_failed(name: &OsStr, e: &io::Error) -> Refused {
    match e.raw_os_error() {
        Some(libc::EXDEV) => Refused::new("other_disk", format!(/* words */ "“{}” holds another disk’s folder, so it isn’t removed from here.", name.to_string_lossy())),
        // (`remove_tree`'s own: folders nested deeper than it goes, a folder swapped.)
        Some(libc::EOVERFLOW) => Refused::new("too_deep", format!(/* words */ "“{}” holds folders nested more than 256 deep, so it isn’t removed from here.", name.to_string_lossy())),
        Some(libc::ESTALE) => Refused::changed(&name.to_string_lossy()),
        _ if e.kind() == io::ErrorKind::Interrupted => Refused::stopped(),
        _ => not_removed(name, e),
    }
}

/// `from` in folder `from_dir` moved to `to` in `to_dir` (both held), never over anything;
/// a folder of the person's own that isn't writable goes all the same, its mode kept. One that
/// couldn't have that again goes back where it was, which is the error; it is there without it
/// where the error says so ([`StillMoved`]).
pub(crate) fn rename(from_dir: &OwnedFd, from: &CStr, to_dir: &OwnedFd, to: &CStr) -> io::Result<()> {
    rename_by((from_dir, from), (to_dir, to), || renamed((from_dir, from), (to_dir, to)))
}

/// [`rename`] of the item that `is_it` says is meant, asked right before the call: `ESTALE` where
/// another has its name by then.
pub(crate) fn rename_it(from: (&OwnedFd, &CStr), to: (&OwnedFd, &CStr), is_it: impl Fn() -> bool) -> io::Result<()> {
    rename_by(from, to, || if is_it() { renamed(from, to) } else { Err(io::Error::from_raw_os_error(libc::ESTALE)) })
}

/// [`rename`], its call made by `call`.
fn rename_by(from: (&OwnedFd, &CStr), to: (&OwnedFd, &CStr), call: impl Fn() -> io::Result<()>) -> io::Result<()> {
    let shut_again = |own: &OwnFolder| shut(own, from.0, from.1);
    moving(from, call, |own| own.widen(TO_MOVE), shut_again).unwrap_or_else(|unshut| unshut.undone((to.0.as_raw_fd(), to.1), || renamed(to, from), shut_again))
}

/// Item `from` moved by `call`, as [`rename`] does, a folder that has to be opened up for it opened by
/// `widen` and given its own mode again by `shut`, and one that couldn't have that left as it is by
/// then.
pub(crate) fn moving(
    from: (&OwnedFd, &CStr),
    call: impl Fn() -> io::Result<()>,
    widen: impl FnOnce(&OwnFolder) -> io::Result<bool>,
    shut: impl FnOnce(&OwnFolder) -> io::Result<()>,
) -> Result<io::Result<()>, NotShut> {
    if let Err(e) = before(DiskCall::Rename, from.0, from.1) {
        return Ok(Err(e));
    }
    olo_files::file::moving_own_folder(from.0.as_raw_fd(), from.1, widen, call, shut)
}

/// The call of [`rename`].
pub(crate) fn renamed(from: (&OwnedFd, &CStr), to: (&OwnedFd, &CStr)) -> io::Result<()> {
    // SAFETY: two held folders and a name in each.
    if unsafe { libc::renameat2(from.0.as_raw_fd(), from.1.as_ptr(), to.0.as_raw_fd(), to.1.as_ptr(), libc::RENAME_NOREPLACE) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// The deepest a removal goes: a folder nested deeper is refused (each level holds a
/// descriptor, and one more for a folder whose mode keeps its owner out).
const MAX_DEPTH: usize = 256;

/// What a removal goes by.
pub(crate) struct Removal<'a> {
    /// The file system it keeps to.
    pub(crate) dev: u64,
    pub(crate) stop: &'a AtomicBool,
    /// Counts each item as it goes.
    pub(crate) gone: &'a AtomicU64,
    /// What the item is in, which keeps the modes of the folders opened up for this: none for one of
    /// the daemon's own, whose modes nobody misses.
    removing: Option<&'a Removing>,
    /// Which item it is, where that is known.
    item: Option<Ident>,
    /// The item, a file that goes only while nothing is written to it.
    held: Option<&'a Unwritten>,
    /// The item, a folder of which only this goes, while it is as it was.
    seen: Option<&'a Tree>,
    linked: Option<&'a Linked>,
}

impl<'a> Removal<'a> {
    /// The removal of a folder of the daemon's own, on file system `dev`, to its end.
    pub(crate) fn own(dev: u64, stop: &'a AtomicBool, gone: &'a AtomicU64) -> Removal<'a> {
        Removal { dev, stop, gone, removing: None, item: None, held: None, seen: None, linked: None }
    }

    /// Whether what is at path `at` of the item, `st` as it was looked at now, is to go.
    fn goes(&self, at: &[u8], st: &libc::stat) -> bool {
        match (self.seen, self.linked) {
            (Some(seen), Some(linked)) => as_seen(seen, linked, at, st),
            _ => !at.is_empty() || self.item.is_none_or(|item| item == ident_of(st)),
        }
    }
}

/// Whether `now`, at path `at` of a folder that was `seen` as its removal began, is what was
/// there: a folder is that one, whatever has gone from it, and anything else unchanged but by
/// removals.
fn as_seen(seen: &Tree, linked: &Linked, at: &[u8], now: &libc::stat) -> bool {
    seen.get(at).is_some_and(|then| kept::id_of(now) == then.0 && (is_folder(now) || was(now) == *then || linked.only_ours(now, then)))
}

/// Whether there is nothing in `item` (a name in a folder held; at path `at` of the one that was
/// `seen`) but what was there then, as it was, or why that can't be said. Some of that can have
/// gone.
fn nothing_newer(seen: &Tree, linked: &Linked, item: (&OwnedFd, &CStr), at: &[u8], goes_on: GoesOn) -> io::Result<bool> {
    let Some(st) = there(item.0, item.1)? else { return Ok(false) };
    if !goes_on() || !as_seen(seen, linked, at, &st) {
        return Ok(false);
    }
    if !is_folder(&st) {
        return Ok(true);
    }
    let inside = open_at(item.0.as_raw_fd(), item.1, libc::O_PATH | libc::O_DIRECTORY).and_then(|inside| Ok((read_names_while(&inside, goes_on)?, inside)));
    let inside = match inside {
        // (What couldn't be looked into then either isn't known: with anything in it, it stays.)
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Ok(!seen.saw(at)),
        inside => if_there(inside)?,
    };
    let Some((names, inside)) = inside else { return Ok(false) };
    for name in &names {
        if !nothing_newer(seen, linked, (&inside, &CString::new(name.as_bytes())?), &below(at, name), goes_on)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The path of `name` in the folder at path `at` of an item, as a [`Tree`] has it.
fn below(at: &[u8], name: &OsStr) -> Vec<u8> {
    [at, b"/", name.as_bytes()].concat()
}

/// Item `name` of folder `dir` (held) removed for good, and everything in it: a folder a
/// level at a time from descriptors opened without following a link, a link itself
/// rather than what it leads to, and never into a folder of another file system than its
/// own, or one with a disk mounted on it (refused, `EXDEV`). A folder of the person's own
/// that they can't change (a `0555` tree) goes too, and has its mode again where it stays.
/// What has a name in it when that goes is what was looked at under it (`ESTALE`).
pub(crate) fn remove_tree(dir: &OwnedFd, name: &CStr, by: &Removal) -> io::Result<()> {
    remove_below((dir, name), name, &[], by, 0)
}

/// [`remove_tree`] of what has a name in a folder held, at path `at` of `item`.
fn remove_below((dir, name): (&OwnedFd, &CStr), item: &CStr, at: &[u8], by: &Removal, depth: usize) -> io::Result<()> {
    let goes_on = || if by.stop.load(Ordering::Relaxed) { Err(io::Error::from(io::ErrorKind::Interrupted)) } else { Ok(()) };
    let changed = || io::Error::from_raw_os_error(libc::ESTALE);
    goes_on()?;
    let st = stat_at(dir.as_raw_fd(), name)?;
    if !by.goes(at, &st) {
        return Err(changed());
    }
    let is_it = || stat_at(dir.as_raw_fd(), name).and_then(|now| if ident_of(&now) == ident_of(&st) && by.goes(at, &now) { Ok(now) } else { Err(changed()) });
    // SAFETY: a held folder and one name: the entry itself goes, a folder only empty.
    let unlink = |flags| if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), flags) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) };
    if !is_folder(&st) {
        before(DiskCall::Remove, dir, name)?;
        // (What is in a folder with no record is held, or read, as such a file itself is, from here
        // till it has gone: one a program has open to write isn't what was seen, nor is one that
        // can't be read known to be.)
        let own = match by.seen.map(|_| Unwritten::of(dir, name, &until(by.stop))) {
            Some(Err(e)) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::NotFound) => return Err(changed()),
            own => own.transpose()?.flatten(),
        };
        let held = by.held.or(own.as_ref());
        if !held.map_or(Ok(true), |held| held.still(&until(by.stop)))? {
            return Err(changed());
        }
        let shared = by.linked.filter(|linked| linked.of(&st).is_some() || (by.seen.is_some() && st.st_nlink > 1));
        noted(shared, dir, name, held, by.stop, || {
            goes_on()?;
            let now = is_it()?;
            if held.is_some_and(|held| !held.is(&now)) {
                return Err(changed());
            }
            before(DiskCall::Unlink, dir, name)?;
            goes_on()?;
            unlink(0)
        })?;
        by.gone.fetch_add(1, Ordering::Relaxed);
        return Ok(());
    }
    if st.st_dev != by.dev {
        return Err(io::Error::from_raw_os_error(libc::EXDEV));
    }
    if depth >= MAX_DEPTH {
        return Err(io::Error::from_raw_os_error(libc::EOVERFLOW));
    }
    let own = OwnFolder::open_at(dir.as_raw_fd(), name).map_err(|e| match e.kind() {
        // (Another person's folder.)
        io::ErrorKind::PermissionDenied => io::Error::from_raw_os_error(libc::EACCES),
        _ => e,
    })?;
    if ident_of(&own.stat()?) != ident_of(&st) {
        return Err(changed());
    }
    if own.is_mount_root() {
        return Err(io::Error::from_raw_os_error(libc::EXDEV));
    }
    let opened = match by.removing.filter(|_| own.mode() & 0o700 != 0o700) {
        Some(removing) => removing.open_up(OsStr::from_bytes(&[item.to_bytes(), at].concat()), &own)?,
        None => own.widen(0o700)?,
    };
    // (Its owner has given it another mode just then.)
    if !opened {
        return Err(changed());
    }
    let listed = own.list();
    let opened_up = (own.mode() & 0o700 != 0o700).then_some(own);
    let removed = listed.and_then(|sub| {
        let names = read_names_while(&sub, &until(by.stop))?;
        if let Some(seen) = by.seen {
            // (Nobody could look into it as its removal began, so nothing tells what in it was
            // there then.)
            if !names.is_empty() && !seen.saw(at) {
                return Err(io::Error::from_raw_os_error(libc::EACCES));
            }
            if names.iter().any(|child| seen.get(&below(at, child)).is_none()) {
                return Err(changed());
            }
        }
        for child in names {
            let name = CString::new(child.as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
            // (Its path is only for whoever asks about one.)
            let path = if by.removing.is_some() || by.seen.is_some() { below(at, &child) } else { Vec::from(b"/") };
            remove_below((&sub, &name), item, &path, by, depth + 1)?;
        }
        is_it()?;
        goes_on()?;
        match unlink(libc::AT_REMOVEDIR) {
            // (Something came into it as the last of what was seen went.)
            Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty && by.seen.is_some() => Err(changed()),
            gone => gone,
        }
    });
    if let (Err(_), Some(own)) = (&removed, &opened_up) {
        by.removing.map_or_else(|| own.restore(), |removing| removing.shut(own, dir, name));
    }
    removed?;
    by.gone.fetch_add(1, Ordering::Relaxed);
    Ok(())
}
