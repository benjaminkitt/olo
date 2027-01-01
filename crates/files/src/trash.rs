//! The freedesktop Trash (`$XDG_DATA_HOME/Trash`): a place reserved for an
//! item, with its .trashinfo, that no other move can take; where one came
//! from; and putting one back. Shared by Tracker, DiskUsage, To-Do and Agent
//! Screens; moving across volumes is the caller's (Tracker's, with progress).

use std::{
    collections::HashSet,
    ffi::{CStr, CString, OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{self, Read as _, Write as _},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{
            ffi::{OsStrExt as _, OsStringExt as _},
            fs::{FileExt as _, MetadataExt as _, OpenOptionsExt as _},
        },
    },
    path::{Path, PathBuf},
};

use crate::file::{OwnFolder, rename_new};
use crate::kept::{Locked, id_of, open_at, stat_at, stat_of};

/// The longest a file name may be, in bytes.
const NAME_MAX: usize = 255;

/// The longest a record can be: a path's most (4096 bytes) with every byte
/// escaped (three), and the two lines around it.
pub const RECORD_MAX: u64 = 16 * 1024;

pub fn trash_dir() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/".into())).join(".local/share")).join("Trash")
}

pub fn trash_files() -> PathBuf {
    trash_dir().join("files")
}

pub fn trash_is_empty() -> bool {
    fs::read_dir(trash_files()).map(|mut d| d.next().is_none()).unwrap_or(true)
}

/// A name for something called `name` in `dir` that is free now: `name`, or
/// `name 2`, `name 3`, … where one is there. A name to try, not a
/// reservation: make it with something that itself refuses a name that is
/// there (`fs::create_dir`, `OpenOptions::new().create_new(true)`,
/// [`rename_new`]), and take the next if it is taken meanwhile.
pub fn unique(dir: &Path, name: impl AsRef<OsStr>) -> PathBuf {
    let name = name.as_ref();
    let p = dir.join(name);
    if !p.exists() && fs::symlink_metadata(&p).is_err() {
        return p;
    }
    let (stem, ext) = split(name.as_bytes());
    // Numbering starts at 2: "New Folder", "New Folder 2", …
    for i in 2.. {
        let p = dir.join(OsString::from_vec([stem, format!(" {i}").as_bytes(), ext].concat()));
        if fs::symlink_metadata(&p).is_err() {
            return p;
        }
    }
    unreachable!()
}

/// A name in two, its ending kept: "notes.txt" → ("notes", ".txt");
/// "Makefile" and ".bashrc" have no ending. By its bytes, as they are: a
/// name that isn't UTF-8 keeps every one of them (told as text it came back
/// with U+FFFD in it, at another path: BUG-26).
pub(crate) fn split(name: &[u8]) -> (&[u8], &[u8]) {
    match name.iter().rposition(|&b| b == b'.') {
        Some(dot) if dot > 0 => name.split_at(dot),
        _ => (name, &[]),
    }
}

/// What a path is called: its file name, or "" (a path with none).
fn leaf(p: &Path) -> &OsStr {
    p.file_name().unwrap_or_default()
}

/// `s` cut to `most` bytes at most, on a character's edge where it is
/// UTF-8 (never in the middle of one; bytes that aren't are cut where they
/// stand).
fn clamp_on_char(s: &[u8], most: usize) -> &[u8] {
    if s.len() <= most {
        return s;
    }
    let mut end = most;
    // (A UTF-8 character's later bytes are 10xxxxxx, three of them at most.)
    while end > 0 && most - end < 3 && s[end] & 0xC0 == 0x80 {
        end -= 1;
    }
    &s[..end]
}

/// `name` with ` n` after its stem where `n` is more than 1, its stem cut
/// short on a character's edge so that the whole is `most` bytes at most, its
/// ending kept where it fits (a name whose ending alone is too long is cut
/// whole, the ending being part of the name then).
fn numbered(name: &OsStr, n: u32, most: usize) -> OsString {
    let name = name.as_bytes();
    let suffix = if n == 1 { String::new() } else { format!(" {n}") };
    let room = most.saturating_sub(suffix.len());
    let (stem, ext) = split(name);
    // (Its ending kept only where the stem, cut to what is left, keeps a
    // character: a name that would be all ending — or a stem too narrow for its
    // first one, "é." — is cut whole, and never starts with the dot of a hidden
    // one.)
    let stem_room = room.saturating_sub(ext.len());
    let (stem, kept): (&[u8], &[u8]) = if ext.len() < room && !clamp_on_char(stem, stem_room).is_empty() { (stem, ext) } else { (name, &[]) };
    OsString::from_vec([clamp_on_char(stem, room - kept.len()), suffix.as_bytes(), kept].concat())
}

/// `name` as one file name, or an error: what the Trash's helpers take is a
/// name, not a path (a "/" or ".." in it would put the item somewhere else).
pub fn check_name<N: AsRef<OsStr> + ?Sized>(name: &N) -> io::Result<&OsStr> {
    let name = name.as_ref();
    let bytes = name.as_bytes();
    let one = !bytes.is_empty() && bytes != b"." && bytes != b".." && !bytes.contains(&b'/') && !bytes.contains(&0);
    if one { Ok(name) } else { Err(io::Error::new(io::ErrorKind::InvalidInput, format!("“{}” isn't a name an item can have", name.to_string_lossy()))) }
}

/// What a move into the Trash did, when it couldn't do all of it.
pub enum Moved {
    /// It is in the Trash, and this is what failed after that — the source a
    /// copy came from couldn't all be let go of, and is still (partly) there.
    /// Its record stays: without it nothing could put the item back.
    There(io::Error),
    /// It is where it was, and this is why.
    Nowhere(io::Error),
}

impl From<io::Error> for Moved {
    fn from(e: io::Error) -> Moved {
        Moved::Nowhere(e)
    }
}

impl From<Moved> for io::Error {
    fn from(m: Moved) -> io::Error {
        match m {
            Moved::There(e) | Moved::Nowhere(e) => e,
        }
    }
}

/// A place in the Trash for one item: where it is there, the record of where
/// it came from — still open, so the file this call made can't be taken for
/// another's — and that record as this call made it.
struct Slot {
    target: PathBuf,
    info: PathBuf,
    record: Reservation,
    made: (u64, u64),
    said: String,
    marked: bool,
}

/// Whether a slot's record is still the one it made.
enum Hold {
    /// The record this call wrote, where it wrote it.
    Ours,
    /// No record: the Trash was emptied as the item moved.
    Emptied,
    /// Another one, put there since.
    Taken,
    /// It couldn't be read (permissions, I/O): not one to say either way.
    Unreadable(io::Error),
}

impl Slot {
    fn published(&self) {
        if self.marked {
            // SAFETY: the descriptor remains open. Losing the optional
            // marker never affects the record or the move.
            unsafe { libc::fremovexattr(self.record.as_raw_fd(), RESERVED.as_ptr()) };
        }
    }

    fn hold(&self) -> Hold {
        match fs::symlink_metadata(&self.info) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Hold::Emptied,
            Err(e) => Hold::Unreadable(e),
            Ok(md) if (md.dev(), md.ino()) != self.made => Hold::Taken,
            // (The file itself, still open: what this call wrote in it, or
            // what another writer has since — one writing over it, as older
            // builds do, is the same file.)
            Ok(_) => match read_at(&self.record, self.said.len() + 1) {
                Ok(text) if text == self.said.as_bytes() => Hold::Ours,
                Ok(_) => Hold::Taken,
                Err(e) => Hold::Unreadable(e),
            },
        }
    }

    /// Let go of the place: its record removed if it is still this call's
    /// (another writer's is never touched).
    fn release(self) {
        if let Hold::Ours = self.hold() {
            let _ = fs::remove_file(&self.info);
        }
    }
}

/// Up to `most` bytes from the start of `f`, which can't block or be a
/// pipe: it is the file this call made.
fn read_at(f: &File, most: usize) -> io::Result<Vec<u8>> {
    use std::os::unix::fs::FileExt as _;
    let mut b = vec![0; most];
    let mut n = 0;
    while n < most {
        match f.read_at(&mut b[n..], n as u64) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    b.truncate(n);
    Ok(b)
}

// A freedesktop record alone can't distinguish an interrupted reservation
// from another program's record. With no marker, leave the name taken.
const RESERVED: &CStr = c"user.olo.trash_reservation";

/// A new record can still be published when the disk has no locks.
struct Reservation {
    file: File,
    locked: bool,
}

impl Reservation {
    fn new(file: File, hold: bool) -> Self {
        let locked = hold && file.try_lock().is_ok();
        Self { file, locked }
    }
}

impl std::ops::Deref for Reservation {
    type Target = File;
    fn deref(&self) -> &File {
        &self.file
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.locked {
            // A child between fork and exec can still have this file open.
            let _ = self.file.unlock();
        }
    }
}

/// The reservation belongs to this record at this name, for this
/// version of its source. The attribute holds only fixed-width numbers,
/// the date and one file name. The original path stays in the record.
fn reservation(record: &File, info: &Path, from: &Path, text: &str) -> Option<Vec<u8>> {
    let m = record.metadata().ok()?;
    let src = fs::symlink_metadata(from).ok()?;
    let name = info.file_name()?.as_bytes();
    let (_, date) = text.split_once("\nDeletionDate=")?;
    if !m.is_file() || m.nlink() != 1 || name.len() > NAME_MAX || date.len() != 20 {
        return None;
    }
    let mut tag = vec![1];
    for value in [m.dev(), m.ino(), m.len(), m.mtime() as u64, m.mtime_nsec() as u64, src.dev(), src.ino(), src.ctime() as u64, src.ctime_nsec() as u64] {
        tag.extend_from_slice(&value.to_le_bytes());
    }
    tag.extend_from_slice(date.as_bytes());
    tag.extend_from_slice(name);
    Some(tag)
}

fn mark_reservation(record: &File, info: &Path, from: &Path, text: &str) -> bool {
    let Some(tag) = reservation(record, info, from, text) else { return false };
    // SAFETY: tag supplies the indicated number of bytes.
    unsafe { libc::fsetxattr(record.as_raw_fd(), RESERVED.as_ptr(), tag.as_ptr().cast(), tag.len(), 0) == 0 }
}

/// Retry a move interrupted after it reserved a name. The folders are
/// already held. Lock the record too, then check both names again.
/// Reuse that descriptor so a replacement is never unlinked or rewritten.
fn interrupted_reservation(info: &Path, target: &Path, from: &Path, text: &str) -> Option<Reservation> {
    let pinned = File::options().read(true).custom_flags(libc::O_PATH | libc::O_NOFOLLOW).open(info).ok()?;
    if !pinned.metadata().ok()?.is_file() {
        return None;
    }
    let file = File::options().read(true).write(true).open(held_path(&pinned)).ok()?;
    let file = Reservation::new(file, true);
    if !file.locked {
        return None;
    }
    let mut tag = [0u8; 384];
    // SAFETY: the record is open and the buffer has the indicated size.
    let n = unsafe { libc::fgetxattr(file.as_raw_fd(), RESERVED.as_ptr(), tag.as_mut_ptr().cast(), tag.len()) };
    if n <= 0 {
        return None;
    }
    let old = read_at(&file, text.len() + 1).ok()?;
    let old = std::str::from_utf8(&old).ok()?;
    if old.len() != text.len()
        || old.split_once("\nDeletionDate=")?.0 != text.split_once("\nDeletionDate=")?.0
        || tag[..n as usize] != reservation(&file, info, from, old)?
        || !owns_file(&file, info)
        || !matches!(fs::symlink_metadata(target), Err(e) if e.kind() == io::ErrorKind::NotFound)
    {
        return None;
    }
    Some(file)
}

/// A place in `trash` for something called `name`, taken from `origin`: the
/// record made new (`O_EXCL`, as the Trash's specification asks), a name
/// taken passed over, and a name too long for its record cut short on a
/// character's edge. `next` is where the names tried go on from (1 at first),
/// so a move whose place is taken goes on rather than round again. `check` is
/// asked before each name, so a job stopped while names are passed over is
/// stopped here too, however many of them the Trash holds.
fn reserve(trash: &Path, name: &OsStr, origin: &Path, from: &Path, held: &FoldersHeld, next: &mut u32, check: &mut impl FnMut() -> io::Result<()>) -> io::Result<Slot> {
    let files = trash.join("files");
    let info = trash.join("info");
    fs::create_dir_all(&files)?;
    fs::create_dir_all(&info)?;
    let said = record_for(&std::path::absolute(origin)?)?;
    loop {
        check()?;
        let n = *next;
        *next = n.checked_add(1).ok_or_else(|| io::Error::other("no free place in the Trash"))?;
        // (Its name in the Trash is cut short so that the record's own name,
        // ".trashinfo" and all, is a file name's most.)
        let tname = numbered(name, n, NAME_MAX - ".trashinfo".len());
        let target = files.join(&tname);
        if fs::symlink_metadata(&target).is_ok() {
            continue;
        }
        let mut record_name = tname.clone();
        record_name.push(".trashinfo");
        let record_path = info.join(record_name);
        // (Read as well as written: what is in it is checked before it is
        // ever let go of.)
        let mut record = match OpenOptions::new().read(true).write(true).create_new(true).open(&record_path) {
            Ok(f) => Reservation::new(f, held._lock.is_some()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                if held._lock.is_none() {
                    continue;
                }
                let Some(retry) = interrupted_reservation(&record_path, &target, from, &said) else { continue };
                retry
            }
            Err(e) => return Err(e),
        };
        let md = record.metadata()?;
        let made = (md.dev(), md.ino());
        // (Written through before anything moves: after a power cut the item
        // in the Trash has the record that says where it came from, never an
        // empty one — BUG-25.)
        let mut marked = false;
        if let Err(e) = record.file.write_all(said.as_bytes()).and_then(|()| {
            marked = record.locked && mark_reservation(&record, &record_path, from, &said);
            record.sync_data()
        }) {
            // (Only its own name is let go of — the file this call made, where
            // it still is; the descriptor keeps that inode from being
            // another's.)
            if fs::symlink_metadata(&record_path).is_ok_and(|m| (m.dev(), m.ino()) == made) {
                let _ = fs::remove_file(&record_path);
            }
            return Err(e);
        }
        let slot = Slot { target, info: record_path, record, made, said: said.clone(), marked };
        // (Its place taken without a record meanwhile: let go of, and on to
        // the next.)
        if fs::symlink_metadata(&slot.target).is_ok() {
            slot.release();
            continue;
        }
        return Ok(slot);
    }
}

/// The record of an item taken from `origin` (a full path) into the Trash now,
/// as the Trash's specification has it: what Tracker writes, and the Armada
/// daemon in a host's Trash. A record its own reader would refuse is never
/// made: the writer must not make what may not be read back.
pub fn record_for(origin: &Path) -> io::Result<String> {
    let said = format!("[Trash Info]\nPath={}\nDeletionDate={}\n", percent_encode(origin), format_iso_now());
    if said.len() as u64 > RECORD_MAX {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("the record of where “{}” came from would be longer than one can be", leaf(origin).to_string_lossy())));
    }
    Ok(said)
}

/// Where a record's text says its item came from: its `Path=`, decoded, a
/// relative one read from `top` (the Trash's top directory: a file system's,
/// for a `$topdir/.Trash-uid`). None where it says nowhere.
pub fn record_origin(text: &str, top: &Path) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let path = text.lines().find_map(|l| l.strip_prefix("Path="))?;
    let path = PathBuf::from(std::ffi::OsString::from_vec(percent_decode(path)));
    Some(if path.is_absolute() { path } else { top.join(path) })
}

/// The `n`th name to try for `name` in a folder where it is taken: `name`
/// itself, then "name 2", "name 3", … each a file name's most at most, its
/// ending kept where it fits (as [`unique`] names them, for a caller that
/// makes each by a descriptor and takes the next where one is there).
pub fn nth_name(name: &OsStr, n: u32) -> OsString {
    numbered(name, n, NAME_MAX)
}

/// Where an item in the Trash came from, by its .trashinfo (beside
/// Trash/files, in Trash/info), and that info file.
pub fn trash_origin(item: &Path) -> std::io::Result<(PathBuf, PathBuf)> {
    let name = item.file_name().ok_or_else(|| std::io::Error::other("not in the Trash"))?;
    let trash = item.parent().and_then(Path::parent).ok_or_else(|| std::io::Error::other("not in the Trash"))?;
    let mut info_name = name.to_os_string();
    info_name.push(".trashinfo");
    let info = trash.join("info").join(info_name);
    let text = record_text(&info).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => std::io::Error::other(format!("there’s no record of where “{}” came from", name.to_string_lossy())),
        _ => std::io::Error::other(format!("the record of where “{}” came from can’t be read: {e}", name.to_string_lossy())),
    })?;
    // Relative paths are relative to the Trash's top directory (the
    // file system's, for a $topdir/.Trash-uid); ours is the home one.
    let top = trash.parent().and_then(Path::parent).unwrap_or(Path::new("/"));
    let path = record_origin(&text, top).ok_or_else(|| std::io::Error::other(format!("the record of where “{}” came from is damaged", name.to_string_lossy())))?;
    Ok((path, info))
}

/// What a record says: read once, without following a link, never waiting on
/// anything (a pipe put there instead), and never more than a record can be.
fn record_text(p: &Path) -> io::Result<String> {
    let f = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(p)?;
    if !f.metadata()?.is_file() {
        return Err(io::Error::other("not a record"));
    }
    let mut b = Vec::new();
    (&f).take(RECORD_MAX + 1).read_to_end(&mut b)?;
    if b.len() as u64 > RECORD_MAX {
        return Err(io::Error::other("a record longer than one can be"));
    }
    String::from_utf8(b).map_err(|_| io::Error::other("a record that isn't text"))
}

fn percent_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(v) = s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}

/// URL-style escaping for .trashinfo paths, as the trash spec requires.
fn percent_encode(p: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut out = String::new();
    for &b in p.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn format_iso_now() -> String {
    // SAFETY: as in format_time.
    let tm = unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm
    };
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec)
}

/// `path` moved into the Trash: a rename, so the same volume only; where it
/// went. (Across volumes is the caller's to copy: Tracker's, with progress.)
pub fn move_to_trash(path: &Path) -> std::io::Result<PathBuf> {
    move_to_trash_in(&trash_dir(), path, leaf(path), path, || Ok(()), |from, to| rename_new(from, to).map_err(Moved::Nowhere))
}

/// [`move_to_trash`] in a Trash of one's own, `from` called `name` there and
/// taken from `origin` (what its record says), moved by `move_into` — which must
/// never replace anything, and says whether the item got there when it can't do
/// all of it. A place taken meanwhile is passed over for the next, the record is
/// let go of if nothing moved, and an item that lands where the Trash has been
/// emptied (or its record taken) as it moved stays where it landed: the error
/// says where it is, and that it can't be put back from there. `check` is asked
/// between places tried, so a job can be stopped while names are passed over.
pub fn move_to_trash_in(
    trash: &Path,
    from: &Path,
    name: impl AsRef<OsStr>,
    origin: &Path,
    check: impl FnMut() -> io::Result<()>,
    move_into: impl FnMut(&Path, &Path) -> Result<(), Moved>,
) -> io::Result<PathBuf> {
    place(trash, from, name.as_ref(), origin, check, move_into).map(|(slot, _, (), _held)| slot.target)
}

#[derive(Clone, Debug, PartialEq)]
struct Identity {
    dev: u64,
    ino: u64,
    created: Option<std::time::SystemTime>,
    changed: (i64, i64),
}

impl Identity {
    fn of(md: &fs::Metadata) -> Self {
        Self { dev: md.dev(), ino: md.ino(), created: md.created().ok(), changed: (md.ctime(), md.ctime_nsec()) }
    }

    fn at(&self, path: &Path, linked: Option<&LinkedFile>) -> io::Result<bool> {
        match fs::symlink_metadata(path) {
            Ok(md) => Ok(match linked {
                Some(original) => self.dev == md.dev() && self.ino == md.ino() && self.created.is_some() && self.created == md.created().ok() && *original == LinkedFile::of(&md),
                None => *self == Self::of(&md),
            }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct LinkedFile {
    mode: u32,
    uid: u32,
    gid: u32,
    links: u64,
    size: u64,
    modified: (i64, i64),
}

impl LinkedFile {
    fn of(md: &fs::Metadata) -> Self {
        Self { mode: md.mode(), uid: md.uid(), gid: md.gid(), links: md.nlink(), size: md.size(), modified: (md.mtime(), md.mtime_nsec()) }
    }
}

/// What Tracker needs to undo one move. Keeping metadata instead of open
/// files lets Empty Trash free the space even while the step is in history.
#[derive(Clone, Debug, PartialEq)]
pub struct Receipt {
    pub origin: PathBuf,
    pub at: PathBuf,
    info: PathBuf,
    item: Identity,
    record: Identity,
    linked: Option<Box<LinkedFile>>,
}

/// The exact item and record held for one move into or out of an
/// Empty Trash stage. These descriptors never go into Undo history.
pub struct ReceiptMove {
    previous: Receipt,
    item: (File, LinkedFile),
    record: (File, LinkedFile),
}

impl ReceiptMove {
    /// While one name moves, the other must still have its original stamp.
    pub fn item_unchanged(&self) -> bool {
        self.item.0.metadata().is_ok_and(|m| Identity::of(&m) == self.previous.item)
    }

    pub fn record_unchanged(&self) -> bool {
        self.record.0.metadata().is_ok_and(|m| Identity::of(&m) == self.previous.record)
    }

    /// Only the move's change times and slot names may differ. Both
    /// names must still identify the held files after publication.
    pub fn arrived(self, at: &Path) -> Option<Receipt> {
        let stamp = |(file, before): &(File, LinkedFile), previous: &Identity| {
            let m = file.metadata().ok()?;
            let current = Identity::of(&m);
            (previous.dev == current.dev && previous.ino == current.ino && previous.created == current.created && LinkedFile::of(&m) == *before).then_some(current)
        };
        let item = stamp(&self.item, &self.previous.item)?;
        let record = stamp(&self.record, &self.previous.record)?;
        if !item.at(at, None).ok()? {
            return None;
        }
        // Keep the record open while reading it. Release the item first
        // so a move needs at most two extra descriptors.
        drop(self.item);
        let (origin, info) = trash_origin(at).ok()?;
        if origin.as_os_str() != self.previous.origin.as_os_str() || !item.at(at, None).ok()? || !record.at(&info, None).ok()? {
            return None;
        }
        Some(Receipt { at: at.to_owned(), info, item, record, ..self.previous })
    }
}

impl Receipt {
    /// A folder swap changes the parent path but leaves the two entries
    /// alone. Check both stamps, including change time, before moving either.
    pub fn hold_for_move(&self, at: &Path) -> Option<ReceiptMove> {
        let hold = |path: &Path, expected: &Identity| {
            let file = OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_NOFOLLOW).open(path).ok()?;
            let m = file.metadata().ok()?;
            (Identity::of(&m) == *expected).then(|| (file, LinkedFile::of(&m)))
        };
        if at.file_name()? != self.at.file_name()? {
            return None;
        }
        let item = hold(at, &self.item)?;
        let info = at.parent()?.parent()?.join("info").join(self.info.file_name()?);
        let record = hold(&info, &self.record)?;
        if record.1.links != 1 || record.1.mode & libc::S_IFMT != libc::S_IFREG {
            return None;
        }
        Some(ReceiptMove { previous: self.clone(), item, record })
    }

    /// Claim only the pair we moved. A missing or replaced entry ends
    /// this Undo step. A busy lock or an I/O error can be tried again.
    pub fn claim(&self) -> io::Result<Option<Claim>> {
        self.claim_with(None)
    }

    /// Moving another hard link in DiskUsage changes ctime for every name.
    /// For a multiply linked regular file with a known birth time, check
    /// the other file attributes instead. The record must still match exactly.
    pub fn claim_after_link_rename(&self) -> io::Result<Option<Claim>> {
        self.claim_with(self.linked.as_deref())
    }

    fn claim_with(&self, linked: Option<&LinkedFile>) -> io::Result<Option<Claim>> {
        if !self.item.at(&self.at, linked)? || !self.record.at(&self.info, None)? {
            return Ok(None);
        }
        let held = claim(&self.at)?;
        if held.origin().as_os_str() != self.origin.as_os_str() || Identity::of(&held.record.metadata()?) != self.record || !self.item.at(&self.at, linked)? {
            return Ok(None);
        }
        Ok(Some(held))
    }
}

/// Like [`move_to_trash_in`], but for Undo. The mover opens the item
/// before publishing it (the staged copy on a different volume). Compare
/// it with the file that arrived while both it and the record are open.
///
/// The Trash's folders are kept from the record to the receipt
/// ([`hold_folders`]): an emptying that had taken the item with them would
/// give it back changed, and nothing would find it by its receipt. `check`
/// is asked while an emptying has them.
pub fn move_to_trash_recorded(trash: &Path, from: &Path, origin: &Path, check: impl FnMut() -> io::Result<()>, move_into: impl FnMut(&Path, &Path) -> Result<File, Moved>) -> io::Result<Receipt> {
    let name = origin.file_name().unwrap_or_default();
    let origin = std::path::absolute(origin)?;
    let (slot, there, published, _held) = place(trash, from, name, &origin, check, move_into)?;
    let metadata = published.metadata()?;
    let item = Identity::of(&metadata);
    if item != Identity::of(&there) {
        return Err(io::Error::new(io::ErrorKind::NotFound, "the item moved to the Trash is gone"));
    }
    let linked = (metadata.is_file() && metadata.nlink() > 1 && item.created.is_some()).then(|| Box::new(LinkedFile::of(&metadata)));
    Ok(Receipt { origin, at: slot.target, info: slot.info, item, record: Identity::of(&slot.record.metadata()?), linked })
}

fn place<T>(
    trash: &Path,
    from: &Path,
    name: &OsStr,
    origin: &Path,
    mut check: impl FnMut() -> io::Result<()>,
    mut move_into: impl FnMut(&Path, &Path) -> Result<T, Moved>,
) -> io::Result<(Slot, fs::Metadata, T, FoldersHeld)> {
    let name = check_name(name)?;
    check()?;
    // Every writer needs the same folders from reservation through
    // publication. Keep the hold for callers that also issue a receipt.
    fs::create_dir_all(trash.join("info"))?;
    let held = hold_folders(&File::open(trash)?, Folders::Stay, &mut check)?;
    // (As a person reads it, in what is said of it.)
    let said = name.to_string_lossy();
    let mut next = 1;
    loop {
        let slot = reserve(trash, name, origin, from, &held, &mut next, &mut check)?;
        let moved = move_into(from, &slot.target);
        if !matches!(moved, Err(Moved::Nowhere(_))) {
            slot.published();
        }
        match moved {
            Ok(published) => {
                // (It is there only if nothing has taken it, or its record,
                // meanwhile: nothing is ever moved back over what another
                // writer has put there.)
                // (A record gone for a moment is an emptying's two swaps
                // with this move between them: it gives the record back to
                // what landed after its first, at once. Asked again, briefly.)
                let mut hold = slot.hold();
                for _ in 0..6 {
                    if !matches!(hold, Hold::Emptied) {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    hold = slot.hold();
                }
                match hold {
                    Hold::Ours => match fs::symlink_metadata(&slot.target) {
                        Ok(there) => return Ok((slot, there, published, held)),
                        // (Nothing there is not the same as nothing to be seen:
                        // a lookup that fails for another reason is said as it
                        // is, never taken for the item having gone.)
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {
                            return Err(io::Error::other(format!(
                                "“{said}” was published in the Trash at “{}”, but it isn't there now: its record, “{}”, is left as it is",
                                slot.target.display(),
                                slot.info.display()
                            )));
                        }
                        Err(e) => {
                            return Err(io::Error::other(format!("“{said}” was published in the Trash at “{}”, but whether it is still there couldn't be checked: {e}", slot.target.display())));
                        }
                    },
                    Hold::Unreadable(e) => {
                        return Err(io::Error::other(format!("“{said}” was published in the Trash at “{}”, but whether its record is still its own couldn't be checked: {e}", slot.target.display())));
                    }
                    // (What is at that place now may be another's file: it is
                    // said where this call put it, and that nothing there can be
                    // verified as its own — never to take what is there.)
                    Hold::Emptied => {
                        return Err(io::Error::other(format!(
                            "“{said}” was published in the Trash at “{}”, but the Trash was emptied as it went there: what is at that place now can't be verified as its own, so it can't be put back from there",
                            slot.target.display()
                        )));
                    }
                    Hold::Taken => {
                        return Err(io::Error::other(format!(
                            "“{said}” was published in the Trash at “{}”, but another writer has its record now: what is at that place now can't be verified as its own, so it can't be put back from there",
                            slot.target.display()
                        )));
                    }
                }
            }
            // (Its place taken by something that isn't following the record's
            // rule: the next place.)
            Err(Moved::Nowhere(e)) if taken(&e) => slot.release(),
            Err(Moved::Nowhere(e)) => {
                slot.release();
                return Err(e);
            }
            // (It is there: the record stays, or nothing could put it back.)
            Err(Moved::There(e)) => {
                return Err(match slot.hold() {
                    Hold::Ours => e,
                    _ => io::Error::other(format!("{e}. The Trash record for “{said}” can no longer be verified.")),
                });
            }
        }
    }
}

/// `name` as the Trash would call its `n`th of that name (itself, "name
/// 2", …), cut so that its record's own name, ".trashinfo" and all, is a
/// file name's most.
pub fn trash_name(name: &OsStr, n: u32) -> OsString {
    numbered(name, n, NAME_MAX - ".trashinfo".len())
}

/// Whether an error says the name it was going to is taken.
fn taken(e: &io::Error) -> bool {
    e.raw_os_error() == Some(libc::EEXIST)
}

/// `from` moved into `dir` as `name`, or the next numbered name where one is
/// there ("name 2", …), by `move_into`; where it went. (Numbering goes on as
/// far as names go, each one budgeted whole so it is a file name's most.)
pub fn move_into_free(dir: &Path, name: impl AsRef<OsStr>, from: &Path, mut move_into: impl FnMut(&Path, &Path) -> Result<(), Moved>) -> std::io::Result<PathBuf> {
    let name = check_name(name.as_ref())?;
    let mut n = 1;
    loop {
        let to = dir.join(numbered(name, n, NAME_MAX));
        match move_into(from, &to) {
            Ok(()) => return Ok(to),
            Err(Moved::Nowhere(e)) if taken(&e) => {}
            Err(m) => return Err(m.into()),
        }
        n = n.checked_add(1).ok_or_else(|| io::Error::other("no free name beside it"))?;
    }
}

/// Something new called `name` in `dir`, or the next numbered name where
/// one is there ("name 2", …), made by `make`, which must itself refuse a
/// name that is there (an exclusive create, [`rename_new`]): where it was
/// made, and what `make` gave. A name is never chosen by looking and then
/// written over: what took it meanwhile (another window, another program,
/// a sync) was replaced, and gone (BUG-16).
fn made_free<T>(dir: &Path, name: &OsStr, mut make: impl FnMut(&Path) -> io::Result<T>) -> io::Result<(PathBuf, T)> {
    let name = check_name(name)?;
    let mut n = 1;
    loop {
        let to = dir.join(numbered(name, n, NAME_MAX));
        match make(&to) {
            Ok(made) => return Ok((to, made)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        n = n.checked_add(1).ok_or_else(|| io::Error::other("no free name beside it"))?;
    }
}

/// A clipping can take the next free name. A copy whose caller already
/// chose its path must report a collision there.
pub(crate) enum Collision {
    Number,
    Refuse,
}

#[cfg(test)]
thread_local! {
    static NAMED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Finish the file privately on the destination volume. No failed
/// writer ever unlinks the final name, which another file can take.
pub(crate) fn save_new(dir: &Path, name: &OsStr, collision: Collision, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<PathBuf> {
    save_new_recorded(dir, name, collision, write).map(|(path, _)| path)
}

/// Keep the metadata from the final check while the output file is still open.
/// A later lookup by name could identify a replacement instead.
pub(crate) fn save_new_recorded(dir: &Path, name: &OsStr, collision: Collision, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<(PathBuf, fs::Metadata)> {
    let name = check_name(name)?;
    let parent = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
    let destination = File::options().read(true).custom_flags(libc::O_PATH | libc::O_DIRECTORY).open(parent)?;
    let base = held_path(&destination);
    if matches!(collision, Collision::Refuse) && fs::symlink_metadata(base.join(name)).is_ok() {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    let finish = |file: &mut File, stage: Option<&Path>| {
        write(file)?;
        if !same_file(&destination, &fs::metadata(parent)?) {
            return Err(io::Error::other("the destination folder was replaced"));
        }
        let publish = |to: &Path| {
            if let Some(from) = stage {
                if !owns_file(file, from) {
                    return Err(io::Error::other("the temporary file was replaced"));
                }
                return crate::file::publish_new(from, to).map(|_| ());
            }
            let from = CString::new(held_path(file).as_os_str().as_bytes())?;
            let leaf = CString::new(leaf(to).as_bytes())?;
            // SAFETY: both names are terminated. The file and destination
            // descriptors remain held until the link is made.
            if unsafe { libc::linkat(libc::AT_FDCWD, from.as_ptr(), destination.as_raw_fd(), leaf.as_ptr(), libc::AT_SYMLINK_FOLLOW) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
        };
        let to = match collision {
            Collision::Number => made_free(&base, name, publish)?.0,
            Collision::Refuse => {
                let to = base.join(name);
                publish(&to)?;
                to
            }
        };
        let saved = dir.join(leaf(&to));
        let metadata = owned_metadata(file, &saved).ok_or_else(|| io::Error::other("the new file was moved or replaced"))?;
        Ok((saved, metadata))
    };
    let unnamed = File::options().write(true).custom_flags(libc::O_TMPFILE).mode(0o666).open(&base);
    #[cfg(test)]
    let unnamed = if NAMED.get() { Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP)) } else { unnamed };
    match unnamed {
        Ok(mut file) => finish(&mut file, None),
        Err(e) if matches!(e.raw_os_error(), Some(libc::EOPNOTSUPP | libc::EISDIR | libc::EINVAL)) => in_private_folder(&base, |file, from| finish(file, Some(from))),
        Err(e) => Err(e),
    }
}

fn held_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn checked_metadata(file: &File, m: &fs::Metadata) -> Option<fs::Metadata> {
    file.metadata().ok().filter(|ours| (ours.dev(), ours.ino()) == (m.dev(), m.ino()))
}

fn same_file(file: &File, m: &fs::Metadata) -> bool {
    checked_metadata(file, m).is_some()
}

fn owned_metadata(file: &File, path: &Path) -> Option<fs::Metadata> {
    checked_metadata(file, &fs::symlink_metadata(path).ok()?)
}

fn owns_file(file: &File, path: &Path) -> bool {
    owned_metadata(file, path).is_some()
}

/// On a volume without unnamed files, keep the file in a directory
/// only this user can open. Use the held folder for cleanup too.
fn in_private_folder<T>(base: &Path, finish: impl FnOnce(&mut File, &Path) -> io::Result<T>) -> io::Result<T> {
    use std::{
        os::unix::fs::DirBuilderExt as _,
        sync::atomic::{AtomicU64, Ordering},
    };

    static NEXT: AtomicU64 = AtomicU64::new(0);
    let tmp = format!(".olo-save-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
    let (path, ()) = made_free(base, OsStr::new(&tmp), |p| fs::DirBuilder::new().mode(0o700).create(p))?;
    let made = fs::symlink_metadata(&path)?;
    let stage = match File::options().read(true).custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW).open(&path) {
        Ok(stage) if same_file(&stage, &made) => stage,
        Ok(_) => return Err(io::Error::other("the temporary folder was replaced")),
        Err(error) => {
            if fs::symlink_metadata(&path).is_ok_and(|m| (m.dev(), m.ino()) == (made.dev(), made.ino())) {
                let _ = fs::remove_dir(path);
            }
            return Err(error);
        }
    };
    // Verify the permissions a volume actually applied before writing.
    // SAFETY: geteuid takes no argument.
    if made.mode() & 0o077 != 0 || made.uid() != unsafe { libc::geteuid() } {
        if owns_file(&stage, &path) {
            let _ = fs::remove_dir(path);
        }
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let from = held_path(&stage).join("item");
    let result = File::options().write(true).create_new(true).open(&from).and_then(|mut file| {
        let result = finish(&mut file, &from);
        if owns_file(&file, &from) {
            let _ = fs::remove_file(&from);
        }
        result
    });
    if owns_file(&stage, &path) {
        let _ = fs::remove_dir(path);
    }
    result
}

/// Write the bytes to a new file, numbering its name if taken.
pub fn write_new(dir: &Path, name: impl AsRef<OsStr>, bytes: &[u8]) -> io::Result<PathBuf> {
    save_new(dir, name.as_ref(), Collision::Number, |file| file.write_all(bytes))
}

/// Like [`write_new`], with the metadata of the file actually written for Undo.
pub fn write_new_recorded(dir: &Path, name: impl AsRef<OsStr>, bytes: &[u8]) -> io::Result<(PathBuf, fs::Metadata)> {
    save_new_recorded(dir, name.as_ref(), Collision::Number, |file| file.write_all(bytes))
}

/// A copy of the file `from` as a new file called `name` in `dir`, or the
/// next free numbered name, with its permissions: never over a file that
/// is there, or comes to be as this copies. Where it is.
pub fn copy_new(from: &Path, dir: &Path, name: impl AsRef<OsStr>) -> io::Result<PathBuf> {
    let mut source = fs::File::open(from)?;
    let permissions = source.metadata()?.permissions();
    save_new(dir, name.as_ref(), Collision::Number, |file| {
        io::copy(&mut source, file)?;
        file.set_permissions(permissions)
    })
}

/// Put `item` (in the Trash) back where it came from, by its .trashinfo: its
/// folder made again if it has gone, and a number added to its name if
/// something new has it now — never over that. Where it went.
pub fn put_back(item: &Path) -> std::io::Result<PathBuf> {
    let claim = claim(item)?;
    let origin = claim.origin().to_owned();
    let dir = origin.parent().ok_or_else(|| std::io::Error::other("no folder to put it back in"))?;
    fs::create_dir_all(dir)?;
    let target = move_into_free(dir, leaf(&origin), item, |from, to| rename_new(from, to).map_err(Moved::Nowhere))?;
    claim.done();
    Ok(target)
}

/// An item in the Trash taken for putting back, by one restorer alone: its
/// record held (an exclusive lock on the record's own file, let go when
/// this is dropped, or when its process ends) and read. While it is held
/// the item at that place is the record's own: no other restorer has it,
/// and nothing new can be given its name. Without it two restorers of one
/// item both read its record; the first moved it and removed the record,
/// something newly deleted took the place, and the second moved *that* to
/// the first one's origin and removed its record. (BUG-24.)
pub struct Claim {
    info: PathBuf,
    record: Locked,
    origin: PathBuf,
    /// Empty Trash can swap a folder even with a locked record in it.
    _folders: FoldersHeld,
}

/// [`Claim`] `item` (a path in a Trash's `files`): an error where it isn't
/// there, has no record, or another restorer has it.
pub fn claim(item: &Path) -> io::Result<Claim> {
    let said = item.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let gone = || io::Error::other(format!("“{said}” isn't in the Trash any more"));
    let trash = item.parent().and_then(Path::parent).ok_or_else(gone)?;
    let folders = hold_folders(&File::open(trash)?, Folders::Stay, &mut || Err(io::Error::new(io::ErrorKind::WouldBlock, "the Trash is being emptied")))?;
    if fs::symlink_metadata(item).is_err() {
        return Err(gone());
    }
    // (Its record's words, and where the record is: read once for its
    // place, and again below once it is held.)
    let (_, info) = trash_origin(item)?;
    let record = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&info).map_err(|_| gone())?;
    let record = Locked::new(record).map_err(|e| if e.kind() == io::ErrorKind::WouldBlock { io::Error::other(format!("“{said}” is being put back already")) } else { e })?;
    let held = Claim { info, record, origin: PathBuf::new(), _folders: folders };
    // (The record that is there now, and the item still under it: one that
    // was put back between the look and the lock is another's, or gone.)
    if !held.is_there() || fs::symlink_metadata(item).is_err() {
        return Err(gone());
    }
    let (origin, _) = trash_origin(item)?;
    if !held.is_there() {
        return Err(gone());
    }
    Ok(Claim { origin, ..held })
}

impl Claim {
    /// Where the item came from, by its record.
    pub fn origin(&self) -> &Path {
        &self.origin
    }

    /// Whether the record held is still the one at its place.
    fn is_there(&self) -> bool {
        match (self.record.metadata(), fs::symlink_metadata(&self.info)) {
            (Ok(held), Ok(there)) => (held.dev(), held.ino()) == (there.dev(), there.ino()),
            _ => false,
        }
    }

    /// The item has been put back: its record goes (only this one: never
    /// one that has its place since).
    pub fn done(self) {
        if self.is_there() {
            let _ = fs::remove_file(&self.info);
        }
    }
}

/// Who may change which folders have the names `files` and `info` in a Trash.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Folders {
    /// They stay as they are, for a program that opens the two and moves items in or out of them.
    /// Any number of programs can have this at once.
    Stay,
    /// They are about to be others, or emptied one item after another. Nobody else has either then.
    Change,
}

/// [`hold_folders`]' hold, let go as it is dropped.
pub struct FoldersHeld {
    _lock: Option<Locked>,
}

/// The folders `files` and `info` of the Trash `trash` (its own folder, held) kept as `how` says,
/// waited for while another program has them otherwise: `wait` is asked meanwhile, and its error
/// ends that.
///
/// Empty Trash gives both names to empty folders, one after the other, and deletes what is in the
/// two that had them. A program that has those open, as a host's daemon does, would put an item
/// where it is about to be deleted, or take one out while that is being done to it. The lock is on
/// the folder that has the name `info`, which changes last. Once it is locked its name is looked at
/// again: where another folder has that by then, this waits for that one. So a program opens the two
/// folders after this returns, not before.
///
/// This is apart from the turn of an emptying (a lock on the Trash's own folder, held until the last
/// item has gone). A program that holds the turn waits for this, so one that holds this must never
/// wait for the turn.
///
/// Where the lock can't be had, for `info` can't be opened to lock it or the disk fails to, that is
/// the error, and nothing may be moved or swapped: another program can have it. Only on a disk
/// that has no locks at all do the folders [`Folders::Stay`] without one, since no emptying can have
/// its turn there.
pub fn hold_folders(trash: &impl AsRawFd, how: Folders, wait: &mut dyn FnMut() -> io::Result<()>) -> io::Result<FoldersHeld> {
    let mut waited = false;
    loop {
        let info = File::from(open_at(trash, c"info", libc::O_RDONLY | libc::O_DIRECTORY)?);
        let id = id_of(&stat_of(&info)?);
        let lock = if how == Folders::Stay { Locked::shared(info) } else { Locked::new(info) };
        match lock {
            Ok(lock) if id_of(&stat_at(trash, c"info")?) == id => {
                // (A Stop since it was last asked.)
                if waited {
                    wait()?;
                }
                return Ok(FoldersHeld { _lock: Some(lock) });
            }
            Ok(_) => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if how == Folders::Stay && matches!(e.raw_os_error(), Some(libc::ENOSYS | libc::EOPNOTSUPP)) => return Ok(FoldersHeld { _lock: None }),
            Err(e) => return Err(e),
        }
        wait()?;
        waited = true;
        // (A lock has nothing to wait on and a Stop.)
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// The file, in a folder items are removed in (a stage: a folder beside the Trash's
/// `files`, with a `files` and an `info` of its own), that keeps the own modes of the
/// folders a removal opened up, to empty them or to move them there or back, so that what a
/// crash left of it is put back with them.
pub const MODES: &str = "modes";

/// A folder that [`MODES`] says was opened up.
pub struct OpenedUp {
    /// Where it is under the stage's `files`.
    pub path: PathBuf,
    /// Its own mode.
    mode: u32,
    /// Its inode there, and the mode it was opened up to: none where an earlier release of
    /// Tracker wrote the line.
    was: Option<(u64, u32)>,
    /// Its name in the Trash's own `files`, where it was opened up to be moved from there or to
    /// there: it can be in either.
    in_trash: Option<PathBuf>,
    /// Where in [`MODES`] the line with its mode is.
    at: u64,
    /// It has had its own mode back since that line was read first ([`Restored`]).
    restored: bool,
}

impl OpenedUp {
    /// Its own mode given back to folder `own`, which has its path now: only where that is the
    /// one opened up, and nobody has given it another mode since. One that has had it back is given
    /// it once more only while it has it still: written again, as its disk couldn't say it was.
    pub fn shut(&self, own: &OwnFolder) -> io::Result<()> {
        match self.was {
            Some((ino, _)) if own.stat()?.st_ino != ino => Ok(()),
            _ if self.restored => own.shut_from(self.mode, self.mode),
            Some((_, opened)) => own.shut_from(opened, self.mode),
            None => own.shut_from(own.opened_from(self.mode)?, self.mode),
        }
    }
}

/// The lines of [`MODES`] for folder `own`, about to be opened up by `bits`
/// ([`OwnFolder::widen`]), at `path` under the stage's `files`: `is`, its inode, the mode that will
/// leave it with and, where it is to be moved from the Trash's own `files` or to there, its name in
/// that one (`in_trash`), which an earlier release of Tracker passes over; then its own mode in
/// octal, a tab, and the path (a `%`, a line feed or a carriage return in either as `%25`, `%0A`,
/// `%0D`).
pub fn mode_lines(path: &OsStr, in_trash: Option<&OsStr>, own: &OwnFolder, bits: u32) -> io::Result<Vec<u8>> {
    let add = |line: &mut Vec<u8>, path: &OsStr| {
        for &b in path.as_bytes() {
            match b {
                b'%' | b'\n' | b'\r' => line.extend(format!("%{b:02X}").bytes()),
                _ => line.push(b),
            }
        }
    };
    let mut line = format!("is\t{}\t{:o}", own.stat()?.st_ino, own.opens_to(bits)?).into_bytes();
    if let Some(name) = in_trash {
        line.push(b'\t');
        add(&mut line, name);
    }
    line.extend(format!("\n{:o}\t", own.mode()).bytes());
    add(&mut line, path);
    line.push(b'\n');
    Ok(line)
}

/// A path as [`mode_lines`] has it: only one that stays in the folder it is told from.
fn path_in(mut rest: &[u8]) -> Option<PathBuf> {
    let mut path = Vec::with_capacity(rest.len());
    while let Some((&b, after)) = rest.split_first() {
        match (b, after.get(..2).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok())) {
            (b'%', Some(byte)) => {
                path.push(byte);
                rest = &after[2..];
            }
            _ => {
                path.push(b);
                rest = after;
            }
        }
    }
    let path = PathBuf::from(OsString::from_vec(path));
    let inside = !path.as_os_str().is_empty() && path.components().all(|c| matches!(c, std::path::Component::Normal(_)));
    inside.then_some(path)
}

/// The folders [`MODES`] says the modes of, the deepest first: each is reached through the
/// ones above it, which still have the bits the removal gave them. Only what is under the
/// stage's own files, never a path that climbs out of it.
pub fn modes_in(text: &[u8]) -> impl Iterator<Item = OpenedUp> + '_ {
    let was = |line: &[u8]| {
        let mut parts = line.strip_prefix(b"is\t")?.splitn(3, |&b| b == b'\t');
        let mut number = || std::str::from_utf8(parts.next()?).ok();
        let was = (number()?.parse().ok()?, u32::from_str_radix(number()?, 8).ok()?);
        Some((was, parts.next().and_then(path_in)))
    };
    let mut lines = text.split(|&b| b == b'\n').rev().peekable();
    std::iter::from_fn(move || lines.next().map(|line| (line, lines.peek().and_then(|before| was(before))))).filter_map(|(line, was)| {
        let tab = line.iter().position(|&b| b == b'\t')?;
        let mode = u32::from_str_radix(std::str::from_utf8(&line[..tab]).ok()?, 8).ok()?;
        let path = path_in(&line[tab + 1..])?;
        let (was, in_trash) = was.unzip();
        // (`line` is part of `text`.)
        let at = (line.as_ptr() as usize - text.as_ptr() as usize) as u64;
        Some(OpenedUp { path, mode, was, in_trash: in_trash.flatten(), at, restored: false })
    })
}

/// Whoever gives the folders of a stage their own modes again ([`give_modes_back`]), and what it
/// does to the disk for that.
pub trait GivesModes {
    /// Whether to go on: asked before each folder is looked for.
    fn goes_on(&self) -> bool {
        true
    }

    /// Folder `own`, `at` a name in a folder held, given the mode that `folder` says is its own
    /// ([`OpenedUp::shut`]).
    fn shut(&mut self, folder: &OpenedUp, own: &OwnFolder, _at: (&OwnedFd, &CStr)) -> io::Result<()> {
        folder.shut(own)
    }

    /// All that was done on the disk of `modes`, the file [`MODES`], since that was opened, written
    /// to it.
    fn write_through(&mut self, modes: &File) -> io::Result<()> {
        write_through(modes)
    }

    /// The mode at `at` in `modes` crossed out: no release reads it as one.
    fn cross(&mut self, modes: &File, at: u64) -> io::Result<()> {
        cross(modes, at)
    }
}

/// [`GivesModes::write_through`] as it is done.
pub fn write_through(modes: &File) -> io::Result<()> {
    #[cfg(test)]
    crate::file::tests::before(crate::file::tests::Call::Sync)?;
    // SAFETY: a descriptor of ours.
    if unsafe { libc::syncfs(modes.as_raw_fd()) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// [`GivesModes::cross`] as it is done.
pub fn cross(modes: &File, at: u64) -> io::Result<()> {
    #[cfg(test)]
    crate::file::tests::before(crate::file::tests::Call::Cross)?;
    modes.write_all_at(CROSSED, at)
}

/// The folders that have their own modes again though [`MODES`] says otherwise, by where it does:
/// kept from one [`give_modes_back`] to the next by whoever has the stage, till that is crossed out.
/// Their owner can give them another mode from the first one on.
#[derive(Default)]
pub struct Restored {
    lines: HashSet<u64>,
    /// Why the last try left some.
    why: Option<io::Error>,
    /// Those modes may not be on the disk: then the lines are all that says them.
    unwritten: bool,
}

impl Restored {
    /// The folder whose mode is at `at` in [`MODES`] has that again, though the disk couldn't say
    /// that it has it too.
    pub fn add(&mut self, at: u64, why: io::Error) {
        self.lines.insert(at);
        (self.why, self.unwritten) = (Some(why), true);
    }

    /// Why some are crossed out no more than that: none where all are.
    pub fn left(&self) -> Option<&io::Error> {
        self.why.as_ref().filter(|_| !self.lines.is_empty())
    }

    /// Whether what says the modes has to stay for them, whatever else is done with the stage.
    pub fn are_wanted(&self) -> bool {
        self.unwritten && !self.lines.is_empty()
    }

    /// All of them crossed out in `modes`, once their modes are on the disk: each by itself, so one
    /// that can't be keeps none of the others.
    fn cross_out(&mut self, modes: &File, by: &mut dyn GivesModes) {
        self.why = None;
        if self.lines.is_empty() {
            return;
        }
        let written = by.write_through(modes);
        self.unwritten = written.is_err();
        let mut crossed = Vec::new();
        let done = written.and_then(|()| {
            for &at in &self.lines {
                match by.cross(modes, at) {
                    Ok(()) => crossed.push(at),
                    Err(error) => self.why = Some(error),
                }
            }
            modes.sync_data()
        });
        match done {
            Ok(()) => {
                for at in crossed {
                    self.lines.remove(&at);
                }
            }
            Err(error) => self.why = Some(error),
        }
    }
}

/// An item with a folder that couldn't have its own mode again ([`give_modes_back`]).
pub struct Unshut {
    /// Its name under the stage's `files`.
    pub item: OsString,
    /// The folder's inode, where it was opened up to be moved to the Trash's own `files` or from
    /// there: it is the item, and can be there.
    pub moved: Option<u64>,
    pub why: io::Error,
}

/// The folders that `modes`, the file [`MODES`] of a stage (opened to be read and written), says a
/// removal opened up given their own modes again by `by`, the deepest first, each reached from the
/// stage's `files` and never through a link: the items with one that couldn't be, and why. One opened
/// up to be moved is looked for in the folders `elsewhere` too, by which it is: the Trash's own
/// `files` and those of its other stages, for an emptying can have taken all that is in the Trash
/// out of it since (all held). The folders one that couldn't be is in stay open, for it to be
/// reached by the next time. Those done are crossed out for that time, by which their owner can have
/// given them another mode, and are in `restored` where they can't be.
///
/// Only the first `whole` bytes are gone by, where that is said. An error where they can't be read,
/// or aren't a file to read, or `by` doesn't go on (`Interrupted`; those done by then are crossed out,
/// and the others are as they were): then nothing is known of any item.
pub fn give_modes_back(modes: &File, whole: Option<u64>, (files, elsewhere): (&OwnedFd, &[OwnedFd]), by: &mut dyn GivesModes, restored: &mut Restored) -> io::Result<Vec<Unshut>> {
    if !modes.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut text = Vec::new();
    modes.take(whole.unwrap_or(u64::MAX)).read_to_end(&mut text)?;
    let dev = stat_of(files)?.st_dev;
    // (With its inode, looked at once: asked again, the disk could fail.)
    let within = |files: &OwnedFd, path: &Path| -> io::Result<Option<(OwnFolder, u64, OwnedFd, CString)>> {
        let mut parts = path.iter().map(|part| Ok(CString::new(part.as_bytes())?)).collect::<io::Result<Vec<_>>>()?;
        let Some(name) = parts.pop() else { return Ok(None) };
        let mut dir = open_at(files, c".", libc::O_PATH | libc::O_DIRECTORY)?;
        for part in parts {
            dir = open_at(&dir, &part, libc::O_PATH | libc::O_DIRECTORY)?;
        }
        let own = OwnFolder::open_at(dir.as_raw_fd(), &name)?;
        let st = own.stat()?;
        Ok((st.st_dev == dev).then_some((own, st.st_ino, dir, name)))
    };
    // (One that went, isn't the person's own folder any more, or is in one that lets nobody in since,
    // has no mode to have.)
    let there = |files: &OwnedFd, path: &Path| match within(files, path) {
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory | io::ErrorKind::PermissionDenied) => Ok(None),
        found => found,
    };
    let find = |folder: &OpenedUp| {
        let Some(name) = &folder.in_trash else { return there(files, &folder.path) };
        let mut unseen = None;
        for (files, path) in std::iter::once((files, &folder.path)).chain(elsewhere.iter().map(|files| (files, name))) {
            match there(files, path) {
                Ok(Some(found)) if folder.was.is_some_and(|(ino, _)| found.1 == ino) => return Ok(Some(found)),
                Ok(_) => {}
                Err(error) => unseen = Some(error),
            }
        }
        unseen.map_or(Ok(None), Err)
    };
    // (Those that one that couldn't be is reached through, itself among them.)
    let (mut unshut, mut ways, mut goes_on) = (Vec::new(), HashSet::new(), true);
    for mut folder in modes_in(&text) {
        if ways.contains(&folder.path) {
            continue;
        }
        goes_on = by.goes_on();
        if !goes_on {
            break;
        }
        folder.restored = restored.lines.contains(&folder.at);
        let shut = match find(&folder) {
            Ok(Some((own, _, dir, name))) => by.shut(&folder, &own, (&dir, &name)),
            Ok(None) => continue,
            Err(error) => Err(error),
        };
        match shut {
            Ok(()) => {
                restored.lines.insert(folder.at);
            }
            Err(why) => {
                restored.lines.remove(&folder.at);
                ways.extend(folder.path.ancestors().map(Path::to_owned));
                let item = folder.path.iter().next().unwrap_or_default().to_owned();
                unshut.push(Unshut { item, moved: folder.in_trash.and(folder.was).map(|(ino, _)| ino), why });
            }
        }
    }
    // (Also where all are done: the item can have to stay for something else.)
    restored.cross_out(modes, by);
    if goes_on { Ok(unshut) } else { Err(io::ErrorKind::Interrupted.into()) }
}

/// Over the first digit of a mode in [`MODES`]: no release reads that as one.
const CROSSED: &[u8] = b"x";

/// The modes that `modes`, the file [`MODES`] of a stage (opened to be read and written), says after
/// its first `whole` bytes crossed out, on the disk: what to do where that can't be cut off. What
/// says which folder each is of stays: with that gone and the mode there, whatever ended this
/// between the two, any folder with the path would be given it. It ends in a line's end after, also
/// where a line was cut short there.
pub fn cross_out(modes: &File, whole: u64) -> io::Result<()> {
    let mut left = vec![0; usize::try_from(modes.metadata()?.len().saturating_sub(whole)).map_err(io::Error::other)?];
    modes.read_exact_at(&mut left, whole)?;
    let mut at = whole;
    for line in left.split_inclusive(|&b| b == b'\n') {
        if line[0].is_ascii_digit() {
            modes.write_all_at(CROSSED, at)?;
        }
        at += line.len() as u64;
    }
    if left.last().is_some_and(|&b| b != b'\n') {
        modes.write_all_at(b"\n", at - 1)?;
    }
    modes.sync_data()
}

/// Whether a record left in a stage with no item of its name there, `written` then (in seconds and
/// nanoseconds since 1970), is that of an item that
/// has gone for good: it was written before the stage was made. One written since is another
/// program's, which put it in the Trash as a removal took what had its name there. Where the disk
/// doesn't say when the stage was made (`stage`, held) that isn't known, and it isn't said.
pub fn has_gone_with_its_item(written: (i64, i64), stage: &impl AsRawFd) -> bool {
    // SAFETY: a plain old type, written by the call.
    let mut made: libc::statx = unsafe { std::mem::zeroed() };
    // SAFETY: a descriptor of the caller's, an empty path, and `made` is ours.
    let looked = unsafe { libc::statx(stage.as_raw_fd(), c"".as_ptr(), libc::AT_EMPTY_PATH, libc::STATX_BTIME, &mut made) } == 0;
    let made_at = (made.stx_btime.tv_sec, i64::from(made.stx_btime.tv_nsec));
    looked && made.stx_mask & libc::STATX_BTIME != 0 && written < made_at
}

/// The items' names in a Trash that a record is there for, among the `names` in its `info`: those of
/// the records that `is_it` says are that one. More than one where putting its item back in the
/// Trash was cut short: the record has the name it is to have there before the item comes, and the
/// one it had till then ([`links_nothing`] says where it can't).
pub fn slots_of(names: Vec<OsString>, mut is_it: impl FnMut(&OsStr) -> io::Result<bool>) -> io::Result<Vec<OsString>> {
    let mut slots = Vec::new();
    for name in names {
        if let Some(slot) = name.as_bytes().strip_suffix(b".trashinfo")
            && is_it(&name)?
        {
            slots.push(OsStr::from_bytes(slot).to_owned());
        }
    }
    Ok(slots)
}

/// Whether `error`, of giving a file a second name, says that its disk has one name for each only.
pub fn links_nothing(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::EPERM | libc::EOPNOTSUPP | libc::ENOSYS | libc::EMLINK))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file::tests::{Call, failing, failing_as, looks};
    use std::{sync::Arc, time::Duration};

    /// A Trash and a stage beside it with `folders`, each `0500` of its own and opened up as it left
    /// the one for the other.
    fn opened_up(folders: &[&str]) -> tempfile::TempDir {
        let scratch = crate::test_dir::new("modes-");
        for dir in ["files", "stage/files"] {
            std::fs::create_dir_all(scratch.path().join(dir)).unwrap();
        }
        let mut modes = Vec::new();
        for name in folders {
            let folder = scratch.path().join("stage/files").join(name);
            std::fs::create_dir(&folder).unwrap();
            given(&folder, 0o500);
            let own = OwnFolder::open(&folder).unwrap();
            modes.extend(mode_lines(name.as_ref(), Some(name.as_ref()), &own, 0o200).unwrap());
            given(&folder, 0o700);
        }
        std::fs::write(scratch.path().join("stage/modes"), modes).unwrap();
        scratch
    }

    fn given(folder: &Path, mode: u32) {
        std::fs::set_permissions(folder, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
    }

    fn mode_of(folder: &Path) -> u32 {
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(folder).unwrap().permissions()) & 0o7777
    }

    // (How they are asked for.)
    #[derive(Default)]
    struct Kept(Restored);

    /// The folders of [`opened_up`]'s stage given their own modes again, and Stop pressed once `stops`
    /// of them have theirs: the items that couldn't be.
    fn give_back(scratch: &Path, kept: &mut Kept, stops: usize) -> io::Result<Vec<OsString>> {
        struct Stops(usize);
        impl GivesModes for Stops {
            fn goes_on(&self) -> bool {
                self.0 > 0
            }

            fn shut(&mut self, folder: &OpenedUp, own: &OwnFolder, _: (&OwnedFd, &CStr)) -> io::Result<()> {
                folder.shut(own).inspect(|()| self.0 -= 1)
            }
        }
        let modes = File::options().read(true).write(true).open(scratch.join("stage/modes")).unwrap();
        let [files, trash] = ["stage/files", "files"].map(|dir| OwnedFd::from(File::open(scratch.join(dir)).unwrap()));
        Ok(give_modes_back(&modes, None, (&files, &[trash]), &mut Stops(stops), &mut kept.0)?.into_iter().map(|unshut| unshut.item).collect())
    }
    // (To here.)

    /// A folder opened up to be moved has its own mode again, or is said not to and has it the next
    /// time, whichever look at it the disk fails. (Fault: one that failed once it was found was taken
    /// for a folder that isn't there: it was open for good, and nothing said what it had.)
    #[test]
    fn a_folder_that_cannot_be_looked_at_has_its_mode_the_next_time() {
        let (mut nth, mut ends) = (0, Vec::new());
        loop {
            let scratch = opened_up(&["locked"]);
            let locked = scratch.path().join("stage/files/locked");
            let (said, failed) = failing(Call::Stat, nth, || give_back(scratch.path(), &mut Kept::default(), 9));
            let is_known = mode_of(&locked) == 0o500 || said.is_ok_and(|unshut| unshut == ["locked"]);
            give_back(scratch.path(), &mut Kept::default(), 9).unwrap();
            if !failed {
                break;
            }
            ends.push((is_known, mode_of(&locked)));
            nth += 1;
        }
        assert!(!ends.is_empty() && ends.iter().all(|end| *end == (true, 0o500)), "{ends:?}");
    }

    /// Stop while many folders have their own modes given back ends that at the next one: those that
    /// have theirs keep what their owner gives them since, and the others have theirs the next time.
    /// (Fault: each of the others was still looked for, however many.)
    #[test]
    fn a_stop_ends_the_giving_back_of_modes() {
        let names = ["one", "two", "three", "four", "five"];
        let (alone, scratch) = (opened_up(&["one"]), opened_up(&names));
        let once = looks(|| drop(give_back(alone.path(), &mut Kept::default(), 1)));
        let mut said = None;
        let looked = looks(|| said = give_back(scratch.path(), &mut Kept::default(), 1).err().map(|e| e.kind()));
        assert_eq!((looked, said), (once, Some(io::ErrorKind::Interrupted)));
        let modes = || names.map(|name| mode_of(&scratch.path().join("stage/files").join(name)));
        // (The last written down is the first.)
        assert_eq!(modes(), [0o700, 0o700, 0o700, 0o700, 0o500]);
        given(&scratch.path().join("stage/files/five"), 0o700);
        assert!(give_back(scratch.path(), &mut Kept::default(), 9).unwrap().is_empty());
        assert_eq!(modes(), [0o500, 0o500, 0o500, 0o500, 0o700]);
    }

    /// The folders that have their own modes again keep what their owner gives them since, though the
    /// disk fails as that is to be said: whoever has the stage tries once more, and the next removal
    /// finds nothing left to do. (Fault: nobody heard that it had failed, nor tried the others, and
    /// each had its own mode again at the next removal.)
    #[test]
    fn a_mode_given_back_is_given_once_though_the_disk_fails() {
        for fails in [Call::Sync, Call::Cross] {
            let names = ["one", "two", "three"];
            let scratch = opened_up(&names);
            let folders = names.map(|name| scratch.path().join("stage/files").join(name));
            let mut kept = Kept::default();
            let (said, failed) = failing(fails, 0, || give_back(scratch.path(), &mut kept, 9));
            assert!(failed && said.unwrap().is_empty());
            assert_eq!(folders.each_ref().map(|folder| mode_of(folder)), [0o500; 3]);
            folders.iter().for_each(|folder| given(folder, 0o700));
            give_back(scratch.path(), &mut kept, 9).unwrap();
            give_back(scratch.path(), &mut Kept::default(), 9).unwrap();
            assert_eq!(folders.each_ref().map(|folder| mode_of(folder)), [0o700; 3], "{fails:?}");
        }
    }

    #[test]
    fn empty_trash_cannot_swap_the_folders_during_an_ordinary_delete() {
        let scratch = crate::test_dir::new("trash-swap-");
        let trash = scratch.path().join("Trash");
        let note = scratch.path().join("Notes");
        fs::write(&note, "notes").unwrap();
        let swap = || hold_folders(&File::open(&trash).unwrap(), Folders::Change, &mut || Err(io::ErrorKind::WouldBlock.into())).map(drop);
        let moved = move_to_trash_in(
            &trash,
            &note,
            "Notes",
            &note,
            || Ok(()),
            |from, to| {
                // The record is present. Empty Trash must not be allowed
                // to take it away before the file lands beside it.
                assert_eq!(swap().unwrap_err().kind(), io::ErrorKind::WouldBlock);
                rename_new(from, to).map_err(Moved::Nowhere)
            },
        )
        .unwrap();
        swap().unwrap();
        assert_eq!(put_back(&moved).unwrap(), note);
        assert_eq!(fs::read(note).unwrap(), b"notes");
    }

    #[test]
    fn empty_trash_waits_for_every_item_being_put_back() {
        let s = Scratch::new("trash-restore-lock-");
        let trash = s.trash();
        let (one, two) = (s.path("one"), s.path("two"));
        fs::write(&one, "one").unwrap();
        fs::write(&two, "two").unwrap();
        let (a, b) = (s.trash_it(&one).unwrap(), s.trash_it(&two).unwrap());
        let swap = || hold_folders(&File::open(&trash).unwrap(), Folders::Change, &mut || Err(io::ErrorKind::WouldBlock.into()));
        let emptying = swap().unwrap();
        assert!(matches!(claim(&a), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
        drop(emptying);
        // Restorers may hold several items at once. Only an emptying
        // needs to wait for all of them.
        let first = claim(&a).unwrap();
        let second = claim(&b).unwrap();
        drop(first);
        assert!(matches!(swap(), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
        drop(second);
        drop(swap().unwrap());
        assert_eq!(put_back(&a).unwrap(), one);
        assert_eq!(put_back(&b).unwrap(), two);
    }

    /// Where the lock on a Trash's folders can't be had nobody is told that they stay as they are, nor
    /// that they may be swapped. Only a disk with no locks at all lets an item be moved without one: no
    /// emptying can have its turn there. (Fault: whatever failed, both went on with no lock, and an
    /// emptying deleted what another program was moving to the Trash.)
    #[test]
    fn a_trash_that_cannot_be_locked_is_not_held() {
        let scratch = crate::test_dir::new("unlocked-");
        std::fs::create_dir(scratch.path().join("info")).unwrap();
        let trash = File::open(scratch.path()).unwrap();
        let held = [libc::ENOLCK, libc::EIO, libc::EOPNOTSUPP].map(|how| {
            [Folders::Stay, Folders::Change].map(|who| {
                let (held, failed) = failing_as(Call::Lock, 0, how, || hold_folders(&trash, who, &mut || panic!("nobody has them")));
                assert!(failed);
                held.map(drop).map_err(|e| e.raw_os_error())
            })
        });
        let refused = |how| Err(Some(how));
        assert_eq!(held, [[refused(libc::ENOLCK); 2], [refused(libc::EIO); 2], [Ok(()), refused(libc::EOPNOTSUPP)]]);
    }

    /// A Stop that comes just before another program lets go of the folders ends the wait for them, as
    /// one before does. (Fault: it was asked for only while they were taken, so the emptying or the
    /// Restore stopped went on.)
    #[test]
    fn a_stop_as_the_folders_come_free_ends_the_wait() {
        let scratch = crate::test_dir::new("stopped-");
        std::fs::create_dir(scratch.path().join("info")).unwrap();
        let trash = File::open(scratch.path()).unwrap();
        for (theirs, ours) in [(Folders::Stay, Folders::Change), (Folders::Change, Folders::Stay)] {
            let mut other = Some(hold_folders(&trash, theirs, &mut || panic!("nobody has them")).unwrap());
            let said = hold_folders(&trash, ours, &mut || if other.take().is_some() { Ok(()) } else { Err(io::ErrorKind::Interrupted.into()) });
            assert_eq!(said.map(drop).map_err(|e| e.kind()), Err(io::ErrorKind::Interrupted));
        }
    }

    /// Whatever ends a mode's being crossed out partway, no other folder at that path by then is given
    /// the mode. (Fault: which folder it was of went first, so any at the path was shut.)
    #[test]
    fn a_mode_partly_crossed_out_is_given_to_no_other_folder() {
        let scratch = opened_up(&["locked"]);
        let (modes, locked) = (scratch.path().join("stage/modes"), scratch.path().join("stage/files/locked"));
        let was = std::fs::read(&modes).unwrap();
        cross_out(&File::options().read(true).write(true).open(&modes).unwrap(), 0).unwrap();
        let crossed = std::fs::read(&modes).unwrap();
        assert_ne!(crossed, was);
        std::fs::rename(&locked, scratch.path().join("moved")).unwrap();
        std::fs::create_dir(&locked).unwrap();
        given(&locked, 0o700);
        for done in 0..=was.len() {
            std::fs::write(&modes, [&crossed[..done], &was[done..]].concat()).unwrap();
            give_back(scratch.path(), &mut Kept::default(), 9).unwrap();
            assert_eq!(mode_of(&locked), 0o700, "{done} of {} bytes", was.len());
        }
    }

    #[test]
    fn a_file_taking_the_name_during_a_copy_keeps_its_bytes_and_gets_no_receipt() {
        let scratch = crate::test_dir::new("clipping-copy-");
        let dir = scratch.path().to_owned();
        let expected = dir.join("Notes.txt");
        let replacement = dir.join("other");
        fs::write(&replacement, "Someone else's notes").unwrap();
        let (saved, body) = crate::copy::tests::during_copy(
            move |from| {
                // Exercise the fallback for volumes without O_TMPFILE.
                NAMED.set(true);
                copy_new(from, &dir, "Notes.txt")
            },
            || fs::rename(replacement, &expected).unwrap(),
        );
        let saved = saved.unwrap();
        assert_eq!(fs::read_to_string(&expected).unwrap(), "Someone else's notes");
        assert_eq!(saved, scratch.path().join("Notes 2.txt"));
        assert_eq!(fs::read(saved).unwrap(), body);
        assert_eq!(fs::read_dir(scratch.path()).unwrap().count(), 2);
    }

    #[test]
    fn a_partial_move_reports_when_its_trash_record_has_been_replaced() {
        let s = Scratch::new("trash-partial-record-");
        let from = s.path("Notes");
        let record = s.trash().join("info/Notes.trashinfo");
        fs::write(&from, "ours").unwrap();
        let problem = move_to_trash_in(
            &s.trash(),
            &from,
            "Notes",
            &from,
            || Ok(()),
            |f, to| {
                fs::copy(f, to)?;
                fs::remove_file(&record)?;
                fs::write(&record, "another writer")?;
                Err(Moved::There(io::Error::other("the source stayed")))
            },
        )
        .unwrap_err()
        .to_string();
        assert!(problem.contains("the source stayed") && problem.contains("record") && problem.contains("Notes"), "{problem}");
        assert_eq!(fs::read(&record).unwrap(), b"another writer");
        assert_eq!(fs::read(&from).unwrap(), b"ours");
        assert_eq!(fs::read(s.trash().join("files/Notes")).unwrap(), b"ours");
    }

    #[test]
    fn a_late_retry_never_reclaims_a_different_item_or_an_edited_record() {
        for change in ["source", "record", "payload"] {
            let s = Scratch::new("trash-replaced-");
            let from = s.path("Notes");
            fs::write(&from, "first").unwrap();
            let trash = s.trash();
            let at = trash.join("files/Notes");
            let record = trash.join("info/Notes.trashinfo");
            let stopped = std::panic::catch_unwind(|| move_to_trash_in(&trash, &from, "Notes", &from, || Ok(()), |_, _| panic!("interrupted before publication")));
            assert!(stopped.is_err());
            match change {
                "source" => {
                    fs::rename(&from, s.path("before")).unwrap();
                    fs::write(&from, "second").unwrap();
                }
                "record" => fs::write(&record, record_for(&s.path("Other")).unwrap()).unwrap(),
                _ => fs::write(&at, "already here").unwrap(),
            }
            let previous = fs::read(&record).unwrap();
            let second = s.trash_it(&from).unwrap();
            assert_eq!(second, trash.join("files/Notes 2"), "{change}");
            assert_eq!(fs::read(&record).unwrap(), previous, "{change}");
            if change == "payload" {
                assert_eq!(fs::read(at).unwrap(), b"already here");
            }
        }
    }

    #[test]
    fn a_retry_can_reclaim_its_interrupted_trash_reservation_only() {
        let s = Scratch::new("trash-interrupted-");
        let source = s.path("Notes");
        let trash = s.trash();
        let target = trash.join("files/Notes");
        let record = trash.join("info/Notes.trashinfo");
        fs::write(&source, "first").unwrap();
        // End this operation once the record is durable, before the
        // move. Closing the descriptors leaves no owner of either lock.
        let interrupted = std::panic::catch_unwind(|| move_to_trash_in(&trash, &source, "Notes", &source, || Ok(()), |_, _| panic!("interrupted before the move")));
        assert!(interrupted.is_err());
        let original = fs::read(&record).unwrap();
        let held = File::open(&record).unwrap();
        // A writer still at work on this same file must keep its slot.
        let busy = Locked::new(held).unwrap();
        let _ = move_to_trash_in(
            &trash,
            &source,
            "Notes",
            &source,
            || Ok(()),
            |_, taken| {
                assert_eq!(taken, trash.join("files/Notes 2"));
                Err(Moved::Nowhere(io::ErrorKind::Interrupted.into()))
            },
        )
        .unwrap_err();
        assert_eq!(fs::read(&record).unwrap(), original);
        drop(busy);
        let saved = s.trash_it(&source).unwrap();
        assert_eq!(saved, target);
        assert_eq!(fs::read(&target).unwrap(), b"first");
        assert_eq!(trash_origin(&saved).unwrap().0, source);
        // Published records and compatible records written elsewhere
        // retain their places even if their payload has moved on.
        fs::rename(&saved, &source).unwrap();
        let foreign = trash.join("info/Notes 2.trashinfo");
        fs::write(&foreign, &original).unwrap();
        assert_eq!(s.trash_it(&source).unwrap(), trash.join("files/Notes 3"));
        assert_eq!(fs::read(&foreign).unwrap(), original);
        assert!(record.exists());
    }

    /// Several writers of one name at one moment each keep their own file:
    /// none is written over another's (a name found free and then written
    /// replaced what took it between: two drops of "notes.txt" at once, a
    /// download and a paste, left one file where there were two). And a
    /// copy keeps its permissions. (BUG-16.)
    #[test]
    fn writers_of_one_name_at_once_each_keep_their_file() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let scratch = crate::test_dir::new("new-");
        let dir = scratch.path();
        let source = dir.join("source.bin");
        fs::write(&source, b"copied").unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o640)).unwrap();
        let into = dir.join("into");
        fs::create_dir(&into).unwrap();
        let (writers, each) = (4, 40);
        let made: Vec<PathBuf> = std::thread::scope(|s| {
            let threads: Vec<_> = (0..writers)
                .map(|w| {
                    let (into, source) = (&into, &source);
                    s.spawn(move || {
                        // Exercise both publication paths while other writers take names.
                        NAMED.set(w % 2 == 0);
                        (0..each)
                            .map(|i| {
                                if i % 2 == 1 {
                                    return copy_new(source, into, "notes.txt").unwrap();
                                }
                                let bytes = format!("{w}:{i}");
                                if i % 4 == 2 {
                                    return write_new(into, "notes.txt", bytes.as_bytes()).unwrap();
                                }
                                let (path, saved) = write_new_recorded(into, "notes.txt", bytes.as_bytes()).unwrap();
                                let found = fs::symlink_metadata(&path).unwrap();
                                assert_eq!((saved.dev(), saved.ino()), (found.dev(), found.ino()), "Undo must identify this writer's numbered file");
                                assert_eq!(fs::read(&path).unwrap(), bytes.as_bytes());
                                path
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            threads.into_iter().flat_map(|t| t.join().unwrap()).collect()
        });
        let names: std::collections::HashSet<&PathBuf> = made.iter().collect();
        assert_eq!(names.len(), writers * each, "each has a name of its own");
        assert_eq!(fs::read_dir(&into).unwrap().count(), writers * each);
        let (mut written, mut copied) = (std::collections::HashSet::new(), 0);
        for p in &made {
            match fs::read(p).unwrap().as_slice() {
                b"copied" => {
                    copied += 1;
                    assert_eq!(fs::metadata(p).unwrap().permissions().mode() & 0o777, 0o640, "a copy keeps its permissions");
                }
                other => assert!(written.insert(other.to_vec()), "one writer's file, whole, once"),
            }
        }
        assert_eq!((written.len(), copied), (writers * each / 2, writers * each / 2));
    }

    /// How many rounds two Deletes starting at once are tried.
    const ROUNDS: u32 = 200;

    struct Scratch(tempfile::TempDir);

    impl Scratch {
        fn new(what: &str) -> Scratch {
            Scratch(crate::test_dir::new(what))
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.path().join(name)
        }

        fn trash(&self) -> PathBuf {
            self.0.path().join("Trash")
        }

        /// `from` moved into this Trash, as a caller does: a rename only.
        fn trash_it(&self, from: &Path) -> io::Result<PathBuf> {
            move_to_trash_in(&self.trash(), from, leaf(from), from, || Ok(()), |f, t| rename_new(f, t).map_err(Moved::Nowhere))
        }

        /// What is in one of the Trash's folders, sorted (nothing where the
        /// folder isn't there; a folder that can't be read is a failure, not
        /// an empty one).
        fn names(&self, folder: &str) -> Vec<String> {
            let path = self.trash().join(folder);
            let mut v: Vec<String> = match fs::read_dir(&path) {
                // (An entry that can't be read is a failure, never an empty
                // folder: an assertion must not pass on an error.)
                Ok(d) => d.map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned())).collect::<io::Result<Vec<_>>>().unwrap_or_else(|e| panic!("{}: {e}", path.display())),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
                Err(e) => panic!("{}: {e}", path.display()),
            };
            v.sort();
            v
        }
    }

    /// A folder of a test's own on /dev/shm (another file system here), made
    /// new; None where it is missing or is this one, said.
    fn on_another_volume(prefix: &str, here: &Path) -> Option<tempfile::TempDir> {
        use std::os::unix::fs::MetadataExt as _;
        let shm = Path::new("/dev/shm");
        match (fs::metadata(shm), fs::metadata(here)) {
            (Ok(a), Ok(b)) if a.dev() != b.dev() => {}
            _ => {
                eprintln!("{prefix}: skipped, /dev/shm is not another file system here");
                return None;
            }
        }
        Some(crate::test_dir::create(shm, prefix, 6))
    }

    /// How long a test waits for a thread to reach its mark before saying so.
    const WAIT: Duration = Duration::from_secs(20);

    /// Two Deletes of files of one name at once, every round for many rounds —
    /// and of folders, as To-Do and Agent Screens delete them: both are kept,
    /// each record names its own origin, and both go back to their own folder
    /// with their own contents. (The fault: one move takes the other's place
    /// and record, so a file is lost for good.) A race by repetition, so it
    /// runs when it is asked for (`tools/dev/race-tests`); what it leaves is
    /// had deterministically by `a_held_delete_leaves_the_next_its_own_place`,
    /// which stays in the default run.
    #[ignore = "race: two Deletes of one name at once, by repetition"]
    #[test]
    fn two_deletes_of_one_name_at_once_keep_both() {
        for folder in [false, true] {
            let s = Arc::new(Scratch::new(if folder { "race-folder" } else { "race-file" }));
            let (one, two) = (s.path("one/shots"), s.path("two/shots"));
            for round in 0..ROUNDS {
                for (dir, what) in [(&one, "one"), (&two, "two")] {
                    fs::create_dir_all(dir.parent().unwrap()).unwrap();
                    if folder {
                        fs::create_dir_all(dir).unwrap();
                        fs::write(dir.join("inside.txt"), what).unwrap();
                    } else {
                        fs::write(dir, what).unwrap();
                    }
                }
                // (Two threads, each saying it is ready and waiting for the
                // go — a deadline on every wait, so a test that can't start or
                // finish says so instead of waiting for ever.)
                let (ready_tx, ready_rx) = std::sync::mpsc::channel();
                let (done_tx, done_rx) = std::sync::mpsc::channel();
                let mut gos = Vec::new();
                for dir in [one.clone(), two.clone()] {
                    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
                    gos.push(go_tx);
                    let (s, ready_tx, done_tx) = (Arc::clone(&s), ready_tx.clone(), done_tx.clone());
                    std::thread::spawn(move || {
                        ready_tx.send(()).unwrap();
                        go_rx.recv_timeout(WAIT).expect("the go to start a Delete");
                        let r = s.trash_it(&dir);
                        done_tx.send(r).unwrap();
                    });
                }
                for _ in 0..2 {
                    ready_rx.recv_timeout(WAIT).unwrap_or_else(|_| panic!("round {round}: waiting for both Deletes to be ready"));
                }
                for go in gos {
                    go.send(()).unwrap();
                }
                let mut at = Vec::new();
                for _ in 0..2 {
                    match done_rx.recv_timeout(WAIT) {
                        Ok(r) => at.push(r.unwrap_or_else(|e| panic!("round {round}: {e}"))),
                        Err(_) => panic!("round {round}: waiting for both Deletes to finish"),
                    }
                }
                let names = s.names("files");
                assert_eq!(names.len(), 2, "round {round}: {names:?}");
                assert_ne!(names[0], names[1], "round {round}: {names:?}");
                for at in &at {
                    let (origin, _) = trash_origin(at).unwrap();
                    let what = if origin == one {
                        "one"
                    } else if origin == two {
                        "two"
                    } else {
                        panic!("round {round}: its record says {origin:?}")
                    };
                    let held = if folder { fs::read(at.join("inside.txt")).unwrap() } else { fs::read(at).unwrap() };
                    assert_eq!(held, what.as_bytes(), "round {round}: its own contents");
                    // Both back where they were, with what they held.
                    assert_eq!(put_back(at).unwrap(), origin, "round {round}");
                    let back = if folder { fs::read(origin.join("inside.txt")).unwrap() } else { fs::read(&origin).unwrap() };
                    assert_eq!(back, what.as_bytes(), "round {round}");
                }
                assert_eq!(s.names("files"), Vec::<String>::new(), "round {round}");
                assert_eq!(s.names("info"), Vec::<String>::new(), "round {round}");
            }
        }
    }

    /// A Delete held inside its move while another of the same name finishes:
    /// the second takes a place of its own (the first's record is there, its
    /// file not yet), and both are kept, each with its own record and bytes.
    /// (The fault: the second taking the first's place and record, one file
    /// lost for good.)
    #[test]
    fn a_held_delete_leaves_the_next_its_own_place() {
        use std::sync::mpsc;
        let s = Arc::new(Scratch::new("held"));
        let (one, two) = (s.path("one/shots"), s.path("two/shots"));
        for (dir, what) in [(&one, "one"), (&two, "two")] {
            fs::create_dir_all(dir.parent().unwrap()).unwrap();
            fs::write(dir, what).unwrap();
        }
        let (in_it, in_it_rx) = mpsc::channel();
        let (go, go_rx) = mpsc::channel::<()>();
        let (done, done_rx) = mpsc::channel();
        let (s1, one1) = (Arc::clone(&s), one.clone());
        std::thread::spawn(move || {
            let r = move_to_trash_in(
                &s1.trash(),
                &one1,
                "shots",
                &one1,
                || Ok(()),
                |from: &Path, to: &Path| {
                    in_it.send(()).unwrap();
                    go_rx.recv_timeout(WAIT).expect("the go on to its move");
                    rename_new(from, to).map_err(Moved::Nowhere)
                },
            );
            done.send(r).unwrap();
        });
        in_it_rx.recv_timeout(WAIT).expect("the first Delete in its move");
        // (Its record is there; its file is not.)
        assert_eq!(s.names("files"), Vec::<String>::new());
        // (The second Delete on a worker of its own, its answer timed.)
        let (second_tx, second_rx) = mpsc::channel();
        let (s2, two2) = (Arc::clone(&s), two.clone());
        std::thread::spawn(move || {
            let _ = second_tx.send(s2.trash_it(&two2));
        });
        let second = second_rx.recv_timeout(WAIT).expect("the second Delete to finish").expect("the second Delete");
        assert_eq!(second.file_name().unwrap(), "shots 2", "a place of its own");
        go.send(()).unwrap();
        let first = done_rx.recv_timeout(WAIT).expect("the first Delete to finish").expect("the first Delete");
        assert_eq!(first.file_name().unwrap(), "shots");
        for (at, dir) in [(&first, &one), (&second, &two)] {
            assert_eq!(trash_origin(at).unwrap().0, *dir, "its own record");
            assert_eq!(fs::read(at).unwrap(), if dir == &one { b"one" } else { b"two" });
        }
        for (at, dir) in [(&first, &one), (&second, &two)] {
            assert_eq!(put_back(at).unwrap(), *dir);
        }
        assert_eq!(s.names("files"), Vec::<String>::new());
        assert_eq!(s.names("info"), Vec::<String>::new());
    }

    #[test]
    fn an_inherited_record_cannot_delay_put_back() {
        let s = Scratch::new("inherited-record");
        let origin = s.path("Notes");
        fs::write(&origin, b"mine").unwrap();
        let (slot, _, (), folders) = place(&s.trash(), &origin, OsStr::new("Notes"), &origin, || Ok(()), |from, to| rename_new(from, to).map_err(Moved::Nowhere)).unwrap();
        let at = slot.target.clone();

        // A child starting during the move has the same open file
        // description. A second child starts during a cancelled restore.
        let writer = slot.record.try_clone().unwrap();
        assert!(claim(&at).is_err());
        drop((slot, folders));
        let restoring = claim(&at).unwrap();
        let reader = restoring.record.try_clone().unwrap();
        drop(restoring);
        assert_eq!(put_back(&at).unwrap(), origin);
        assert_eq!(fs::read(&origin).unwrap(), b"mine");
        drop((writer, reader));
    }

    /// One restorer has an item at a time, and none ever takes what has its
    /// place since: while one holds it a second is refused and moves
    /// nothing; and a restorer whose item went and whose place was taken by
    /// something newly deleted leaves that item, and its record, alone.
    /// (Two restorers both read the record; the second moved the newly
    /// deleted item to the first one's origin and removed its record:
    /// BUG-24.)
    #[test]
    fn one_restorer_has_an_item_and_none_takes_its_successor() {
        let s = Scratch::new("claim");
        fs::create_dir_all(s.path("docs")).unwrap();
        let origin = s.path("docs/notes.txt");
        fs::write(&origin, b"first").unwrap();
        let at = s.trash_it(&origin).unwrap();

        let held = claim(&at).unwrap();
        assert_eq!(held.origin(), origin);
        let second = put_back(&at).unwrap_err().to_string();
        assert!(second.contains("is being put back already"), "{second}");
        assert!(at.exists() && !origin.exists(), "the second moved nothing");

        // (The first puts it back by hand, and before it lets go, another
        // "notes.txt" from elsewhere is deleted and takes the place.)
        fs::rename(&at, &origin).unwrap();
        fs::remove_file(s.trash().join("info/notes.txt.trashinfo")).unwrap();
        fs::create_dir_all(s.path("other")).unwrap();
        let newer = s.path("other/notes.txt");
        fs::write(&newer, b"newer").unwrap();
        assert_eq!(s.trash_it(&newer).unwrap(), at, "the place is taken again");
        held.done();
        assert_eq!(s.names("info"), ["notes.txt.trashinfo"], "the newer one's record is its own still");
        assert_eq!(trash_origin(&at).unwrap().0, newer);
        assert_eq!(put_back(&at).unwrap(), newer, "and it goes back where it came from");
        assert_eq!((fs::read(&origin).unwrap(), fs::read(&newer).unwrap()), (b"first".to_vec(), b"newer".to_vec()));
    }

    /// A file made at the origin while an item goes back keeps its name, and
    /// the item gets the next: both are there, and the record is gone. (The
    /// fault: the file the person just made is silently replaced by the Put
    /// Back.)
    #[test]
    fn put_back_never_replaces_what_came_since() {
        let s = Scratch::new("put-back");
        fs::create_dir_all(s.path("docs")).unwrap();
        let origin = s.path("docs/notes.txt");
        fs::write(&origin, b"old").unwrap();
        let at = s.trash_it(&origin).unwrap();
        // (Something new at the origin meanwhile.)
        fs::write(&origin, b"new").unwrap();
        let back = put_back(&at).unwrap();
        assert_eq!(back, s.path("docs/notes 2.txt"));
        assert_eq!(fs::read(&origin).unwrap(), b"new");
        assert_eq!(fs::read(&back).unwrap(), b"old");
        assert_eq!(s.names("info"), Vec::<String>::new(), "its record is gone");
        // A name taken as it moves: the move itself takes the next.
        let from = s.path("from.txt");
        fs::write(&from, b"mine").unwrap();
        let taken = s.path("taken.txt");
        let mut first = true;
        let moved = move_into_free(s.0.path(), "taken.txt", &from, |f: &Path, t: &Path| {
            if first {
                first = false;
                fs::write(&taken, b"theirs").unwrap();
            }
            rename_new(f, t).map_err(Moved::Nowhere)
        })
        .unwrap();
        assert_eq!(moved, s.path("taken 2.txt"));
        assert_eq!(fs::read(&taken).unwrap(), b"theirs");
        assert_eq!(fs::read(&moved).unwrap(), b"mine");
    }

    /// A file that is in the way of a move — put there by something that
    /// doesn't write the record, an older build or another program — is left
    /// alone: the move takes the next name, and the record it reserved in
    /// passing is let go of. (The fault: that file is replaced by the move,
    /// and lost.)
    #[test]
    fn a_place_taken_as_it_moves_goes_to_the_next() {
        let s = Scratch::new("taken");
        let from = s.path("shot.png");
        fs::write(&from, b"mine").unwrap();
        let files = s.trash().join("files");
        fs::create_dir_all(&files).unwrap();
        let mut first = true;
        let at = move_to_trash_in(
            &s.trash(),
            &from,
            "shot.png",
            &from,
            || Ok(()),
            |f: &Path, t: &Path| {
                if first {
                    first = false;
                    fs::write(t, b"theirs").unwrap();
                }
                rename_new(f, t).map_err(Moved::Nowhere)
            },
        )
        .unwrap();
        assert_eq!(at.file_name().unwrap(), "shot 2.png");
        assert_eq!(fs::read(files.join("shot.png")).unwrap(), b"theirs");
        assert_eq!(fs::read(&at).unwrap(), b"mine");
        assert_eq!(s.names("info"), ["shot 2.png.trashinfo"], "the place passed over left no record");
        assert_eq!(s.names("files"), ["shot 2.png", "shot.png"]);
    }

    /// A record another writer has put in our place is never removed: a move
    /// that fails lets go of only the record it made — the same file, with
    /// what it wrote in it, so one of the same length and other bytes is
    /// another's too. (The fault: another entry's record deleted, so that
    /// file can never be restored — Tracker says "there’s no record of where
    /// … came from".)
    #[test]
    fn a_record_replaced_by_another_writer_is_never_removed() {
        let s = Scratch::new("record");
        let from = s.path("notes.txt");
        fs::write(&from, b"mine").unwrap();
        let record = s.trash().join("info/notes.txt.trashinfo");
        let mut first = true;
        let mut theirs = Vec::new();
        let e = move_to_trash_in(
            &s.trash(),
            &from,
            "notes.txt",
            &from,
            || Ok(()),
            |f: &Path, t: &Path| {
                if first {
                    first = false;
                    // (Another writer takes the place: its record over ours, of
                    // the same length, other bytes — so only its text can tell
                    // that it isn't this call's.)
                    let ours = fs::read(&record).unwrap();
                    theirs = ours.clone();
                    let i = theirs.iter().position(|b| *b == b'/').unwrap();
                    theirs[i + 1] = if theirs[i + 1] == b'x' { b'y' } else { b'x' };
                    fs::write(&record, &theirs).unwrap();
                    return Err(Moved::Nowhere(io::Error::other("the disk went away")));
                }
                rename_new(f, t).map_err(Moved::Nowhere)
            },
        )
        .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Other);
        assert_eq!(fs::read(&record).unwrap(), theirs, "its record is left as it is");
        assert_eq!(fs::read(&from).unwrap(), b"mine", "the file stays where it was");
    }

    /// A Delete that lands while its record goes, or is taken, keeps the item
    /// where it landed and says where: never a reverse move over what another
    /// writer has put at the origin. (The faults: a rollback moving another
    /// writer's payload, and one over a file made at the origin while the item
    /// was away.)
    #[test]
    fn a_delete_that_loses_its_record_keeps_the_item_where_it_is() {
        for taken in [false, true] {
            let s = Scratch::new(if taken { "kept-taken" } else { "kept-emptied" });
            fs::create_dir_all(s.path("docs")).unwrap();
            let from = s.path("docs/notes.txt");
            fs::write(&from, b"mine").unwrap();
            let record = s.trash().join("info/notes.txt.trashinfo");
            let mut first = true;
            let e = move_to_trash_in(
                &s.trash(),
                &from,
                "notes.txt",
                &from,
                || Ok(()),
                |f: &Path, t: &Path| {
                    if first {
                        first = false;
                        if taken {
                            // (Another writer's record, of the same length and other
                            // bytes, put where this call's was.)
                            let mut theirs = fs::read(&record).unwrap();
                            let i = theirs.iter().position(|b| *b == b'/').unwrap();
                            theirs[i + 1] = if theirs[i + 1] == b'x' { b'y' } else { b'x' };
                            fs::write(&record, &theirs).unwrap();
                        } else {
                            // (An Empty Trash: the records swapped away as it moves.)
                            let info = t.parent().and_then(Path::parent).unwrap().join("info");
                            fs::remove_dir_all(&info).unwrap();
                            fs::create_dir_all(&info).unwrap();
                        }
                        let moved = rename_new(f, t).map_err(Moved::Nowhere);
                        // (Something new takes the name it came from.)
                        fs::write(&from, b"new").unwrap();
                        return moved;
                    }
                    rename_new(f, t).map_err(Moved::Nowhere)
                },
            )
            .unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::Other, "taken: {taken}: {e}");
            // (It is in the Trash, whole, and the error says where.)
            let at = s.trash().join("files/notes.txt");
            assert_eq!(fs::read(&at).unwrap(), b"mine", "taken: {taken}");
            assert!(e.to_string().contains(&at.display().to_string()), "taken: {taken}: {e}");
            assert!(e.to_string().contains("can't be put back from there"), "taken: {taken}: {e}");
            // (Nothing moved back over what came since.)
            assert_eq!(fs::read(&from).unwrap(), b"new", "taken: {taken}");
            assert!(!s.path("docs/notes 2.txt").exists(), "taken: {taken}: no reverse move");
            if taken {
                assert!(record.exists(), "taken: {taken}: another writer's record is left as it is");
            }
        }
    }

    /// Stop is asked inside the place's own search: a Trash whose first names
    /// are taken is stopped before the whole of it is walked. (The fault: with
    /// thousands of occupied names one Delete walks them all before the worker
    /// is asked anything.)
    #[test]
    fn a_stop_is_asked_between_every_place_tried() {
        let s = Scratch::new("stop-in-reserve");
        fs::create_dir_all(s.path("docs")).unwrap();
        let from = s.path("docs/notes.txt");
        fs::write(&from, b"mine").unwrap();
        // (Its name taken in both folders: the search has to go on.)
        fs::create_dir_all(s.trash().join("files")).unwrap();
        fs::write(s.trash().join("files/notes.txt"), b"theirs").unwrap();
        fs::create_dir_all(s.trash().join("info")).unwrap();
        fs::write(s.trash().join("info/notes.txt.trashinfo"), b"[Trash Info]").unwrap();
        let asked = std::cell::Cell::new(0);
        let e = move_to_trash_in(
            &s.trash(),
            &from,
            "notes.txt",
            &from,
            || {
                asked.set(asked.get() + 1);
                if asked.get() >= 2 { Err(io::Error::other("stopped")) } else { Ok(()) }
            },
            |f: &Path, t: &Path| rename_new(f, t).map_err(Moved::Nowhere),
        )
        .unwrap_err();
        assert_eq!(e.to_string(), "stopped");
        assert_eq!(asked.get(), 2, "asked again inside the search, not only once a place");
        assert_eq!(fs::read(&from).unwrap(), b"mine", "nothing moved");
        assert_eq!(s.names("files"), ["notes.txt"], "the Trash as it was");
        assert_eq!(s.names("info"), ["notes.txt.trashinfo"]);
    }

    /// A name too long to fit beside its record (255 bytes is a file name's
    /// most) can be trashed — cut short on a character's edge there — and Put
    /// Back gives it back its own name; and one whose ending alone is too long
    /// for its record is cut whole. (The fault: today such files can't be
    /// trashed at all — writing `NAME.trashinfo` fails with ENAMETOOLONG — and
    /// a shortened name in the Trash must never change the name it goes back
    /// to.)
    #[test]
    fn a_name_too_long_to_trash_today() {
        let s = Scratch::new("long");
        fs::create_dir_all(s.path("docs")).unwrap();
        let most = NAME_MAX - ".trashinfo".len();
        // (255 bytes, the most a name may be, cut where a character is two.)
        let name = format!("a{}.png", "é".repeat(125));
        assert_eq!(name.len(), 255);
        let origin = s.path("docs").join(&name);
        fs::write(&origin, b"long").unwrap();
        let at = s.trash_it(&origin).unwrap();
        let there = at.file_name().unwrap().to_string_lossy().into_owned();
        assert!(there.len() <= most && there.ends_with(".png"), "{there}");
        assert!(there.len() < name.len(), "cut short to fit its record: {there}");
        assert_eq!(s.names("info"), [format!("{there}.trashinfo")]);
        assert_eq!(put_back(&at).unwrap(), origin, "back under its own name");
        assert_eq!(fs::read(&origin).unwrap(), b"long");
        // (An ending alone too long for its record: the name is cut whole.)
        let odd = format!("a.{}", "b".repeat(253));
        assert_eq!(odd.len(), 255);
        let odd_origin = s.path("docs").join(&odd);
        fs::write(&odd_origin, b"odd").unwrap();
        let at = s.trash_it(&odd_origin).unwrap();
        let there = at.file_name().unwrap().to_string_lossy().into_owned();
        assert!(there.len() <= most, "{there}");
        assert_eq!(s.names("info"), [format!("{there}.trashinfo")], "a record of its own");
        assert_eq!(put_back(&at).unwrap(), odd_origin, "back under its own name");
        assert_eq!(fs::read(&odd_origin).unwrap(), b"odd");
        // (An ending that fits, but a stem with no room for its first
        // character: cut whole, and never a name starting with a dot.)
        let accented = format!("é.{}", "b".repeat(243));
        assert_eq!(accented.len(), 246);
        let accented_origin = s.path("docs").join(&accented);
        fs::write(&accented_origin, b"accented").unwrap();
        let at = s.trash_it(&accented_origin).unwrap();
        let there = at.file_name().unwrap().to_string_lossy().into_owned();
        assert!(there.len() <= most, "{there}");
        assert!(!there.starts_with('.'), "a name a person can see: {there}");
        assert_eq!(s.names("info"), [format!("{there}.trashinfo")], "a record of its own");
        assert_eq!(put_back(&at).unwrap(), accented_origin, "back under its own name");
        assert_eq!(fs::read(&accented_origin).unwrap(), b"accented");
        // (Back beside its own name taken: a number that is still a name.)
        let at = s.trash_it(&odd_origin).unwrap();
        fs::write(&odd_origin, b"new").unwrap();
        let back = put_back(&at).unwrap();
        assert_ne!(back, odd_origin);
        assert!(back.file_name().unwrap().to_string_lossy().len() <= NAME_MAX, "{}", back.display());
        assert_eq!(fs::read(&odd_origin).unwrap(), b"new", "what came since is left alone");
        assert_eq!(fs::read(&back).unwrap(), b"odd");
    }

    /// Across file systems: a Trash on this one refuses a file on another —
    /// a rename is the same volume only, as Disk Usage says — the source
    /// where it was and nothing left in the Trash. (The fault: Disk Usage's
    /// refusal turning into a move, or a record left behind.) A caller that
    /// copies across is Tracker's, with progress: its own test.
    #[test]
    fn across_file_systems() {
        let s = Scratch::new("exdev");
        let Some(other) = on_another_volume("trash-", s.0.path()) else { return };
        let from = other.path().join("across.txt");
        fs::write(&from, b"across").unwrap();
        let e = s.trash_it(&from).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EXDEV), "{e}");
        assert_eq!(fs::read(&from).unwrap(), b"across");
        assert_eq!(s.names("files"), Vec::<String>::new());
        assert_eq!(s.names("info"), Vec::<String>::new(), "no record left behind");
    }

    /// A name is a name, not a path: one with a "/" in it (or none at all) is
    /// refused before anything is made anywhere. (The fault: a place made
    /// outside the Trash, the item moved out of it.)
    #[test]
    fn a_name_is_not_a_path() {
        let s = Scratch::new("component");
        let from = s.path("notes.txt");
        fs::write(&from, b"x").unwrap();
        for name in ["../outside", "a/b", "", ".", ".."] {
            let e = move_to_trash_in(&s.trash(), &from, name, &from, || Ok(()), |f: &Path, t: &Path| rename_new(f, t).map_err(Moved::Nowhere)).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{name}: {e}");
        }
        assert_eq!(fs::read(&from).unwrap(), b"x", "the file is where it was");
        assert!(!s.trash().join("outside").exists() && !s.trash().join("a").exists(), "nothing made outside the Trash's folders");
    }

    /// A record that isn't one is refused at once, never waited on (a pipe put
    /// in its place waits for a writer for ever) and never read past what one
    /// can be. (The fault: a Delete or a Restore hanging on a pipe where the
    /// record should be, with Stop unable to wake it.)
    #[test]
    fn a_record_that_is_not_one_is_refused() {
        use std::os::unix::ffi::OsStrExt as _;
        let s = Scratch::new("record-edge");
        let (files, info) = (s.trash().join("files"), s.trash().join("info"));
        fs::create_dir_all(&files).unwrap();
        fs::create_dir_all(&info).unwrap();
        let item = files.join("notes.txt");
        fs::write(&item, b"x").unwrap();
        // (A pipe where the record should be.)
        let fifo = info.join("notes.txt.trashinfo");
        let c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0, "a pipe made");
        let (tx, rx) = std::sync::mpsc::channel();
        let (moved, fifo_path) = (item.clone(), fifo.clone());
        std::thread::spawn(move || {
            let _ = tx.send(trash_origin(&moved).is_err());
        });
        match rx.recv_timeout(WAIT) {
            Ok(refused) => assert!(refused, "a pipe is not a record"),
            Err(_) => panic!("reading a pipe's record didn't come back within {WAIT:?}"),
        }
        // (A record padded just under the limit is read; over it, it is refused
        // for its size — it is otherwise a record, with its Path= where it goes.)
        fs::remove_file(&fifo_path).unwrap();
        let record = |n: usize| format!("[Trash Info]\nPath=/{}\nDeletionDate=2026-11-30T10:00:00\n", "x".repeat(n));
        fs::write(&fifo_path, record(RECORD_MAX as usize - 100)).unwrap();
        assert!(trash_origin(&item).is_ok(), "a record just under the limit is read");
        fs::write(&fifo_path, record(RECORD_MAX as usize)).unwrap();
        assert!(trash_origin(&item).is_err(), "a record over the limit is refused");
    }

    #[test]
    fn trashinfo_paths_are_escaped() {
        assert_eq!(percent_encode(Path::new("/home/a b&c.txt")), "/home/a%20b%26c.txt");
        assert_eq!(percent_encode(Path::new("/tmp/é")), "/tmp/%C3%A9");
        assert_eq!(percent_decode("/home/a%20b%26c.txt"), b"/home/a b&c.txt");
        assert_eq!(percent_decode("/tmp/%C3%A9%"), "/tmp/é%".as_bytes());
    }
}
