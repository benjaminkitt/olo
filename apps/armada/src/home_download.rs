//! Downloads from a host's File Manager to this desktop (a drop or a paste of a host's
//! items into a desktop folder): the items asked on a FILES stream
//! (`olo_armada_proto::files::home_take`), their manifest checked as it comes, then
//! everything made under other names in the destination and moved into place whole, never
//! over anything.
//!
//! **One file arrives in sight.** It is written as `NAME.crdownload`, marked with the size
//! it will be, as a browser's download is: Tracker shows it by its name with how far along
//! it is. A folder, or several items, are made in a hidden folder first (`.olo-download-…`)
//! and appear whole.
//!
//! **A crash leaves nothing for good.** Each download keeps a record in the app's state
//! folder of what it makes ([`Record`]), locked while it runs. One whose lock is free is of
//! a download that never ended: what it names is removed when Armada starts and before the
//! next download ([`recover`]), and only that. What is made carries the record's own random
//! tag in an attribute ([`TAG`]), or is known by its inode and its birth where the disk
//! keeps no attributes. Something of the same name that is neither is the person's, and
//! stays. A record is gone with what it names only where that was looked for in the folder
//! the download was put in: a disk that isn't mounted leaves an empty folder of that path.
//!
//! **Replace takes the item asked about.** Which file has the name is noted as the person
//! is asked. That file goes to the Trash, from the folder held open since the download
//! began. Where another has the name by then it stays, and the download takes the next
//! free one. Where what came can't be put in place after all, that file is put back.
//!
//! **A Cut's originals go last.** They are let go of once every item is in place, this
//! computer's disk has them and each file read there is what the host sent ([`Originals`]), on
//! the stream they came on: the host moves to its Trash only what is still what it sent.
//!
//! **Nothing lands outside the destination.** A host is another computer, and what it
//! sends is checked, never trusted: the manifest is refused when any entry would sit
//! outside the item it belongs to, or inside something it listed as a link or a file
//! (`Manifest::add`), or is an item nobody asked for: a host asked for `report.pdf` can't
//! add a `.bash_profile` beside it. What is made is made a folder at a time from
//! descriptors opened without following a link (`O_NOFOLLOW | O_DIRECTORY`, every step),
//! and the links it lists are made last, with their words as they are, so nothing is ever
//! made through one.
//! A file comes with its SHA-256; one that doesn't match ends the download, and one the
//! host says changed as it was read is left out and said so. A host that says it is done
//! before every file it listed has come has not finished, and nothing is put in place.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, OsStr};
use std::fs::File;
use std::io::{self, BufRead as _, BufReader, Read as _, Write as _};
use std::os::fd::{AsRawFd, FromRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use olo_armada_proto::files::FileAnswer;
use olo_armada_proto::files::home_take::{self as wire, Ask, Entry, Kind, Manifest, Reply, Skip};
use olo_armada_proto::files::home_upload::{Choice, ROOM_KEPT};
use olo_armada_proto::folders::{Source, TrashReceipt};
use olo_files::kept::{self, Item, Locked, Tree, Written};
use olo_files::progress::Progress;
use olo_kit_base::files::{DOWNLOADING, Marked, clear_expected_size, set_expected_size};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// The name a download's own folder has in its destination while it is made: hidden, and
/// told from anything of the person's.
const STAGE_PREFIX: &str = ".olo-download-";

/// The longest record read back: a path, a name and a few numbers.
const MAX_RECORD: u64 = 64 * 1024;

/// The attribute what a download makes is marked with until it is in place: its record's
/// own random word.
const TAG: &CStr = c"user.olo.download";

/// A download: what of the host's home (paths from it) goes where.
pub(crate) struct Download<'a> {
    /// (One cut by its identity as it was then: the host sends that one, or refuses.)
    pub(crate) items: &'a [Source],
    pub(crate) dest: &'a Path,
    /// The folder it is recorded in while it runs.
    pub(crate) records: &'a Path,
    /// Its originals go to the host's Trash afterwards ([`Taken::originals`]).
    pub(crate) cut: bool,
    /// The host is this computer: an item cut and pasted where it is already stays as it is.
    pub(crate) here: bool,
}

/// What a download did.
#[derive(Default)]
pub(crate) struct Taken {
    /// Each item placed in the destination, by its path there.
    pub(crate) placed: Vec<PathBuf>,
    /// What the host passed over: a device, a socket, a pipe.
    pub(crate) skipped: Vec<String>,
    /// What it couldn't read.
    pub(crate) unread: Vec<String>,
    /// Files left out: they changed on the host as they were read.
    pub(crate) changed: Vec<String>,
    /// Why an item that came whole couldn't be put in place, those before it in
    /// `placed`.
    pub(crate) failed: Option<String>,
    /// Stopped with some items in place, those in `placed`.
    pub(crate) stopped: bool,
    /// Every item asked is where it was asked to go.
    pub(crate) whole: bool,
    /// A Cut's that came whole: its originals, still on the host.
    pub(crate) originals: Option<Originals>,
}

/// The originals of a Cut, every one of them in place here.
pub(crate) struct Originals {
    to: UnixStream,
    from: BufReader<UnixStream>,
    roots: Vec<Original>,
    /// The destination, and something in it, on whose disk the copies are.
    dest: File,
    disk: File,
    /// What the copies were written with.
    written: Written,
}

/// One of them: its number on the stream, its name there, and its copy: its name in the
/// destination, what it was right before it had that name, and what the host sent of it, each
/// item by its path there.
struct Original {
    at: usize,
    name: String,
    copy: CString,
    made: Tree,
    sent: HashMap<Vec<u8>, Sent>,
}

/// An item as the host sent it: a link's words, a file's SHA-256 (none: its bytes never came).
enum Sent {
    Folder,
    Link(Vec<u8>),
    File(Option<String>),
}

/// How letting go of a Cut's originals ended.
#[derive(Default)]
pub(crate) struct LetGo {
    /// The items moved to the host's Trash.
    pub(crate) went: Vec<TrashReceipt>,
    /// The names of those in its Trash that aren't what was copied: each changed as it went
    /// there, and couldn't go back where it was.
    pub(crate) newer: Vec<String>,
    /// The names of the others, and why the first of them that was asked for stayed.
    pub(crate) stayed: Vec<String>,
    pub(crate) why: Option<String>,
    /// The connection ended meanwhile: some may be in the Trash without a word of it here.
    pub(crate) lost: bool,
}

/// What came of one original.
enum Fate {
    Went(TrashReceipt),
    Newer,
    Stayed(String),
}

impl Originals {
    pub(crate) fn count(&self) -> usize {
        self.roots.len()
    }

    /// Each moved to the host's Trash that is still what was sent, once this computer's disk
    /// has the copies, and while its copy is there, as it was put in place and as the host
    /// sent it: one replaced or changed since keeps its original. `moved` told how many have
    /// gone. Stopped, those asked of the host by then are waited for, so it is known where
    /// every one is, and no more is read of the others.
    pub(crate) fn let_go(self, moved: &mut dyn FnMut(usize), cancel: &AtomicBool) -> LetGo {
        let Originals { mut to, mut from, roots, dest, disk, written } = self;
        let mut out = LetGo::default();
        let copies: Vec<&CStr> = roots.iter().map(|root| root.copy.as_c_str()).collect();
        let goes_on = || !cancel.load(Ordering::Relaxed);
        let write = || {
            // SAFETY: a descriptor held.
            if (written.through()? && kept::few_written(&dest, &copies, &[])?) || unsafe { libc::syncfs(disk.as_raw_fd()) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
        };
        // (Stopped by now, none is asked for, however long the disk would take.)
        let written = if goes_on() { write() } else { Ok(()) };
        // (It can be the one copy itself, which is read once nobody writes to it.)
        drop(disk);
        if let Err(e) = written {
            out.why = Some(olo_kit::tr!("It couldn’t be written ({}).", e));
            out.stayed = roots.into_iter().map(|root| root.name).collect();
            return out;
        }
        for some in roots.chunks(wire::LET_GO_AT_ONCE) {
            // (Each read again, which can take a while: all of them are looked at once more
            // right before the host is asked.)
            let read: Vec<(&Original, Tree)> = some.iter().filter(|_| !out.lost && goes_on()).filter_map(|root| Some((root, root.as_sent(&dest, cancel)?))).collect();
            let asked: Vec<usize> = read.iter().filter(|(root, read)| read.still(&dest, &root.copy, false, &mut || goes_on())).map(|(root, _)| root.at).collect();
            let silent = out.lost || !goes_on();
            out.lost |= !silent && !asked.is_empty() && say(&mut to, &Ask::LetGo { roots: asked.clone() }).is_err();
            for Original { at, name, .. } in some {
                let fate = match asked.contains(at) {
                    _ if silent || out.lost => None,
                    false => Some(Fate::Stayed(not_the_one(name))),
                    true => answer(&mut from, *at),
                };
                match fate {
                    Some(Fate::Went(receipt)) => {
                        out.went.push(receipt);
                        moved(out.went.len());
                    }
                    Some(Fate::Newer) => out.newer.push(name.clone()),
                    Some(Fate::Stayed(why)) => {
                        out.why.get_or_insert(why);
                        out.stayed.push(name.clone());
                    }
                    None => {
                        out.lost |= !silent;
                        out.stayed.push(name.clone());
                    }
                }
            }
        }
        out
    }
}

impl Original {
    /// Its copy in `dest` as it is now: what was put in place there, and all the host sent of it
    /// and nothing else, a folder as a folder, a link with its words and a file with its bytes.
    /// (What another program did to one before it had its name is in no comparison with what
    /// was put in place.) None where it is anything else, or `cancel` is set meanwhile.
    fn as_sent(&self, dest: &File, cancel: &AtomicBool) -> Option<Tree> {
        let mut is = |path: &[u8], item: Item| {
            meanwhile(At::Reading);
            Ok(!cancel.load(Ordering::Relaxed)
                && match (self.sent.get(path), item) {
                    (Some(Sent::Folder), Item::Folder) => true,
                    (Some(Sent::Link(words)), Item::Link(now)) => *words == now,
                    (Some(Sent::File(Some(sha256))), Item::File(file)) => reads_as(file, sha256, cancel),
                    _ => false,
                })
        };
        let read = Tree::read(dest, &self.copy, &mut is).ok()??;
        // (Each was one the host sent: as many are all of them.)
        let whole = read.len() == self.sent.len() && self.made.still(dest, &self.copy, true, &mut || !cancel.load(Ordering::Relaxed));
        whole.then_some(read)
    }
}

/// Whether `file` has the bytes whose SHA-256 is `sha256`. (Not, where `cancel` is set
/// meanwhile, or it can't be read.)
fn reads_as(mut file: File, sha256: &str, cancel: &AtomicBool) -> bool {
    let (mut digest, mut buf) = (Sha256::new(), vec![0; 256 * 1024]);
    while !cancel.load(Ordering::Relaxed) {
        match file.read(&mut buf) {
            Ok(0) => return olo_armada_proto::files::digest_hex(&digest.finalize()) == sha256,
            Ok(n) => digest.update(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    false
}

/// What the host says of original `at`, whose turn it is. None where it says nothing more of
/// it.
fn answer(from: &mut BufReader<UnixStream>, at: usize) -> Option<Fate> {
    loop {
        match frame::<Reply>(from).ok()? {
            Reply::StillAtIt => {}
            Reply::Went { root, receipt } if root == at => return Some(Fate::Went(receipt)),
            Reply::Stayed { root, code, .. } if root == at && code == wire::LEFT_IN_TRASH => return Some(Fate::Newer),
            Reply::Stayed { root, error, .. } if root == at => return Some(Fate::Stayed(olo_kit_base::words::of_said(&error))),
            _ => return None,
        }
    }
}

fn frame<T: serde::de::DeserializeOwned>(from: &mut BufReader<UnixStream>) -> Result<T, String> {
    let mut line = Vec::new();
    from.by_ref().take(wire::MAX_FRAME as u64 + 1).read_until(b'\n', &mut line).map_err(|_| gone_quiet())?;
    if line.len() > wire::MAX_FRAME || !line.ends_with(b"\n") {
        return Err(gone_quiet());
    }
    serde_json::from_slice(&line).map_err(|_| olo_kit::tr!("The host sent something a download can’t read.").to_owned())
}

fn say(to: &mut UnixStream, ask: &Ask) -> Result<(), String> {
    let mut line = serde_json::to_vec(ask).map_err(|e| e.to_string())?;
    line.push(b'\n');
    to.write_all(&line).map_err(|_| gone_quiet())
}

/// Why item `name` isn't taken, or let go of: what is there is another, or has changed.
pub(crate) fn not_the_one(name: &str) -> String {
    olo_kit::tr!("“{}” isn’t the item it was, so it was left as it is.", name)
}

/// Why the host's side ended early.
fn gone_quiet() -> String {
    olo_kit::tr!("The host stopped answering partway through the download.").to_owned()
}

/// Why folder `dest` here couldn't take the download, as Save All says it.
fn not_here(dest: &Path, e: &io::Error) -> String {
    let name = dest.file_name().unwrap_or(dest.as_os_str()).to_string_lossy();
    match e.kind() {
        io::ErrorKind::PermissionDenied => olo_kit::tr!("You don’t have permission to change “{}”.", name),
        io::ErrorKind::ReadOnlyFilesystem => olo_kit::tr!("“{}” is on a read-only disk.", name),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => olo_kit::tr!("Not enough room on this computer to download it.").to_owned(),
        _ => olo_kit::tr!("It couldn’t be written ({}).", e),
    }
}

fn c(name: &[u8]) -> io::Result<CString> {
    CString::new(name).map_err(|_| io::ErrorKind::InvalidInput.into())
}

fn open_at(dir: &impl AsRawFd, name: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
    // SAFETY: one name in a folder held; never through a link.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: just opened, ours alone.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn stat_at(dir: &File, name: &CStr) -> Option<libc::stat> {
    // SAFETY: a stat of one name in a folder held, never followed.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    (unsafe { libc::fstatat(dir.as_raw_fd(), name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } == 0).then_some(st)
}

/// The device and inode `name` has in folder `dir`, never followed: none where nothing is.
fn there(dir: &File, name: &CStr) -> Option<(u64, u64)> {
    stat_at(dir, name).map(|st| (st.st_dev, st.st_ino))
}

/// The item a name has, as the person was asked about it: another one, or this one
/// changed since, isn't it.
#[derive(Clone, Copy, PartialEq)]
struct Existing {
    id: (u64, u64),
    changed: (i64, i64),
}

impl Existing {
    fn at(dir: &File, name: &CStr) -> Option<Existing> {
        stat_at(dir, name).map(|st| Existing { id: (st.st_dev, st.st_ino), changed: (st.st_ctime, st.st_ctime_nsec) })
    }
}

fn exists_at(dir: &File, name: &CStr) -> bool {
    there(dir, name).is_some()
}

/// `name` made new in folder `dir` to write to: never over anything, nor through a link.
fn make_file(dir: &impl AsRawFd, name: &CStr, executable: u32) -> io::Result<File> {
    // SAFETY: a held folder and one name.
    let fd =
        unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC, libc::c_uint::from(0o666 | (executable & 0o111))) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: just opened, ours alone.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// `name` in folder `dir` taken away: whether it is gone.
fn unlink(dir: &File, name: &CStr) -> io::Result<()> {
    // SAFETY: a held folder and one name.
    if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } == 0 {
        return Ok(());
    }
    match io::Error::last_os_error() {
        e if e.kind() == io::ErrorKind::NotFound => Ok(()),
        e => Err(e),
    }
}

/// When a file was made, where its file system says: an inode's number can be another
/// file's later, its birth can't.
fn born(meta: &std::fs::Metadata) -> Option<(u64, u32)> {
    let since = meta.created().ok()?.duration_since(SystemTime::UNIX_EPOCH).ok()?;
    (!since.is_zero()).then(|| (since.as_secs(), since.subsec_nanos()))
}

/// The folder `path`'s parent is (its parts but the last, below `root`), opened a part at a
/// time with `O_NOFOLLOW | O_DIRECTORY`: never through a link, whatever is there now.
fn parent_of(root: &impl AsRawFd, path: &[u8]) -> io::Result<(OwnedFd, CString)> {
    let mut parts = path.split(|&b| b == b'/').peekable();
    let mut dir = open_at(root, c".", libc::O_PATH | libc::O_DIRECTORY)?;
    while let Some(part) = parts.next() {
        let name = c(part)?;
        if parts.peek().is_none() {
            return Ok((dir, name));
        }
        dir = open_at(&dir, &name, libc::O_PATH | libc::O_DIRECTORY)?;
    }
    Err(io::ErrorKind::InvalidInput.into())
}

/// The path of what a descriptor holds, wherever that is by now.
fn by_fd(fd: &impl AsRawFd) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()))
}

/// What `fd` holds marked as the download's whose record's word is `tag`. (A disk that keeps
/// no attributes: it goes on without, known by its inode and its birth.)
fn set_tag(fd: &impl AsRawFd, tag: &str) {
    if let Ok(path) = c(by_fd(fd).as_os_str().as_bytes()) {
        // SAFETY: two C strings and a buffer of the length given, alive for the call.
        unsafe { libc::setxattr(path.as_ptr(), TAG.as_ptr(), tag.as_ptr().cast(), tag.len(), 0) };
    }
}

fn tag_of(fd: &impl AsRawFd) -> Option<String> {
    let path = c(by_fd(fd).as_os_str().as_bytes()).ok()?;
    let mut buf = [0u8; 64];
    // SAFETY: two C strings and a buffer of the length given, alive for the call.
    let n = unsafe { libc::getxattr(path.as_ptr(), TAG.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
    std::str::from_utf8(buf.get(..usize::try_from(n).ok()?)?).ok().map(str::to_owned)
}

/// `name` of folder `from` given the name `to` in folder `dir`, in one step and never over
/// anything (`AlreadyExists` where the name is taken).
fn move_new(from: &File, name: &CStr, dir: &File, to: &CStr) -> io::Result<()> {
    // SAFETY: two held folders and a name in each.
    if unsafe { libc::renameat2(from.as_raw_fd(), name.as_ptr(), dir.as_raw_fd(), to.as_ptr(), libc::RENAME_NOREPLACE) } == 0 {
        return Ok(());
    }
    match io::Error::last_os_error() {
        e if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)) => move_new_without(from, name, dir, to),
        e => Err(e),
    }
}

/// [`move_new`] on a disk with no such move (NFS, some FUSE ones): a file or a link is given
/// its second name, which a name taken refuses, then loses its first (and is there whether
/// or not that one can be taken away); a disk with no second names refuses. A folder has its
/// name kept for it by an empty one made there, which it then takes the place of whole, in
/// one step: nobody sees half of it, and one that another program put there meanwhile, with
/// something in it, refuses that.
fn move_new_without(from: &File, name: &CStr, dir: &File, to: &CStr) -> io::Result<()> {
    let ok = |done: libc::c_int| if done == 0 { Ok(()) } else { Err(io::Error::last_os_error()) };
    let mode = stat_at(from, name).ok_or(io::ErrorKind::NotFound)?.st_mode;
    if mode & libc::S_IFMT != libc::S_IFDIR {
        // SAFETY: two held folders and a name in each; a link is linked itself.
        ok(unsafe { libc::linkat(from.as_raw_fd(), name.as_ptr(), dir.as_raw_fd(), to.as_ptr(), 0) })?;
        if let Err(error) = unlink(from, name) {
            tracing::warn!(%error, "a download’s unfinished name stays beside it");
        }
        return Ok(());
    }
    // SAFETY: a held folder and one name.
    ok(unsafe { libc::mkdirat(dir.as_raw_fd(), to.as_ptr(), 0o700) })?;
    meanwhile(At::Kept);
    // (Its owner's alone, as it was just made, where this disk keeps that, as it did for the
    // download's own folder: any other is another program's, put there in that moment.)
    let private = |st: &libc::stat| st.st_mode & 0o077 == 0;
    let keeps_modes = stat_at(from, c".").is_some_and(|own| private(&own));
    let Some(made) = stat_at(dir, to).filter(|made| private(made) || !keeps_modes) else { return Err(io::ErrorKind::AlreadyExists.into()) };
    meanwhile(At::Taking);
    // SAFETY: two held folders and a name in each; only an empty folder's place is taken.
    ok(unsafe { libc::renameat(from.as_raw_fd(), name.as_ptr(), dir.as_raw_fd(), to.as_ptr()) }).map_err(|error| {
        if there(dir, to) == Some((made.st_dev, made.st_ino)) {
            // SAFETY: a held folder and one name; a folder with anything in it stays.
            unsafe { libc::unlinkat(dir.as_raw_fd(), to.as_ptr(), libc::AT_REMOVEDIR) };
        }
        if matches!(error.raw_os_error(), Some(libc::ENOTEMPTY | libc::EEXIST | libc::ENOTDIR)) { io::ErrorKind::AlreadyExists.into() } else { error }
    })
}

/// Where [`move_new_without`] is with a folder: its name is kept, or it is about to have it.
/// Or an item of a Cut's copy is about to be read ([`Original::as_sent`]).
#[derive(Clone, Copy, PartialEq)]
enum At {
    Kept,
    Taking,
    Reading,
}

#[cfg(not(test))]
fn meanwhile(_: At) {}

#[cfg(test)]
type Meanwhile = Box<dyn FnMut(At)>;

#[cfg(test)]
thread_local! {
    /// What another program does on this disk as a test's folder is put in place, or read.
    static MEANWHILE: std::cell::RefCell<Option<Meanwhile>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn meanwhile(at: At) {
    MEANWHILE.with_borrow_mut(|act| act.as_mut().map(|act| act(at)));
}

/// The folder a download is put in, held open: everything is made, named and removed there
/// by this descriptor, wherever its path leads by then.
struct Dest {
    fd: File,
    path: PathBuf,
}

impl Dest {
    fn open(path: &Path) -> io::Result<Dest> {
        kept::watch_starts();
        let fd = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_DIRECTORY).open(path)?;
        Ok(Dest { fd, path: path.to_owned() })
    }

    /// `name` in it, by the descriptor.
    fn at(&self, name: &[u8]) -> PathBuf {
        by_fd(&self.fd).join(OsStr::from_bytes(name))
    }

    /// `name` in it by its path now: the folder may have been moved or renamed since it was
    /// opened.
    fn path_of(&self, name: &[u8]) -> PathBuf {
        let id = |path: &Path| std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()));
        let ours = id(&by_fd(&self.fd));
        let moved = || std::fs::read_link(by_fd(&self.fd)).ok().filter(|path| id(path) == ours);
        let folder = if id(&self.path) == ours { self.path.clone() } else { moved().unwrap_or_else(|| self.path.clone()) };
        folder.join(OsStr::from_bytes(name))
    }

    /// `asked`, which had `name` as the person chose to replace it, put in the Trash: where
    /// it is there (none: it had gone).
    fn replace(&self, name: &[u8], asked: Existing) -> io::Result<Replaced> {
        let cname = c(name)?;
        let changed = std::cell::Cell::new(false);
        let another = || {
            changed.set(true);
            olo_files::trash::Moved::Nowhere(io::ErrorKind::NotFound.into())
        };
        if !exists_at(&self.fd, &cname) {
            return Ok(Replaced::Free(None));
        }
        let origin = self.path_of(name);
        let moved = olo_files::trash::move_to_trash_in(
            &olo_files::trash::trash_dir(),
            &self.at(name),
            OsStr::from_bytes(name),
            &origin,
            || Ok(()),
            |from, to| {
                if Existing::at(&self.fd, &cname) != Some(asked) {
                    return Err(another());
                }
                olo_files::file::rename_new(from, to).map_err(olo_files::trash::Moved::Nowhere)?;
                // (Another put there in that moment goes back.)
                if std::fs::symlink_metadata(to).is_ok_and(|m| (m.dev(), m.ino()) != asked.id) && olo_files::file::rename_new(to, from).is_ok() {
                    return Err(another());
                }
                Ok(())
            },
        );
        if changed.get() { Ok(Replaced::Another) } else { moved.map(|at| Replaced::Free(Some(at))) }
    }

    /// Whether it is the folder `record` was put in: the same one of the same disk, or, as a
    /// disk mounted again can have another number, one made at the same moment too. Another
    /// folder has its path while the disk is away, or once a person has moved it. Where that
    /// can't be told it isn't: what is in it can be the person's.
    fn is_of(&self, record: &Recorded) -> bool {
        let (Ok(meta), Some(was)) = (self.fd.metadata(), &record.place) else { return false };
        was.ino == meta.ino()
            && match (was.born, born(&meta)) {
                (Some(was), Some(born)) => was == born,
                _ => record.dev == Some(meta.dev()),
            }
    }
}

/// What came of making way for a download in the destination.
enum Replaced {
    /// The name is free: what had it is in the Trash, here.
    Free(Option<PathBuf>),
    /// Another item has the name now, and stays.
    Another,
}

/// What a download makes in its destination until it is whole.
#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Made {
    /// A hidden folder of its own ([`STAGE_PREFIX`]).
    Folder,
    /// `NAME.crdownload`.
    File,
}

/// A record's first line: a folder's is written before it is made.
#[derive(Serialize, Deserialize)]
struct Recorded {
    /// The destination's path, its disk's number then, and which folder it was.
    folder: Vec<u8>,
    #[serde(default)]
    dev: Option<u64>,
    #[serde(default)]
    place: Option<Known>,
    name: Vec<u8>,
    made: Made,
    /// The word it is marked with ([`TAG`]).
    tag: String,
}

/// A record's second line, once it is made: which inode that is.
#[derive(Serialize, Deserialize)]
struct Known {
    ino: u64,
    born: Option<(u64, u32)>,
}

impl Known {
    fn of(fd: &impl AsRawFd) -> io::Result<Known> {
        let meta = std::fs::metadata(by_fd(fd))?;
        Ok(Known { ino: meta.ino(), born: born(&meta) })
    }
}

/// The record of a download under way, in the app's state folder: locked while the download
/// runs, and removed as it ends. The lock ends with the process however it ends, so a record
/// left unlocked is one of a crash.
struct Record {
    path: PathBuf,
    tag: String,
    file: Locked,
    kept: bool,
}

impl Record {
    /// (None, and logged, where it can't be written: a download isn't stopped for it.)
    fn of(records: &Path, dest: &Dest, name: &[u8], made: Made) -> Option<Record> {
        let (dev, place) = (dest.fd.metadata().ok().map(|meta| meta.dev()), Known::of(&dest.fd).ok());
        let record = Recorded { folder: dest.path.as_os_str().as_bytes().to_vec(), dev, place, name: name.to_vec(), made, tag: olo_armada_proto::new_id() };
        Record::write(records, record).inspect_err(|error| tracing::warn!(%error, "couldn’t record a download, so a crash would leave its unfinished files")).ok()
    }

    fn write(records: &Path, recorded: Recorded) -> io::Result<Record> {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(records)?;
        let mut text = serde_json::to_vec(&recorded)?;
        text.push(b'\n');
        // (A sweep of another download's can take a new record's lock before it does, and
        // remove it as one never written: another is made then.)
        for _ in 0..3 {
            let path = records.join(format!("{}.json", olo_armada_proto::new_id()));
            let file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?;
            match Locked::new(file) {
                Ok(file) if file.metadata()?.nlink() > 0 => {
                    let record = Record { path, tag: recorded.tag.clone(), file, kept: false };
                    (&*record.file).write_all(&text)?;
                    return Ok(record);
                }
                _ => drop(std::fs::remove_file(&path)),
            }
        }
        Err(io::Error::other("its record can’t be locked"))
    }

    /// What it is of is made, and is what `fd` holds: marked, and known by its inode.
    fn made(&mut self, fd: &impl AsRawFd) {
        set_tag(fd, &self.tag);
        let known = Known::of(fd).and_then(|known| Ok(serde_json::to_vec(&known)?)).and_then(|mut line| {
            line.push(b'\n');
            (&*self.file).write_all(&line)
        });
        if let Err(error) = known {
            tracing::warn!(%error, "couldn’t record which file a download made");
        }
    }

    /// What it names is still there (its disk gone, or read-only now): kept for the next sweep.
    fn keep(mut self) {
        self.kept = true;
    }
}

impl Drop for Record {
    fn drop(&mut self) {
        if !self.kept {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Whether `name` is one a record has: an id of ours and `.json`.
fn is_record(name: &OsStr) -> bool {
    let id = name.as_bytes().strip_suffix(b".json");
    id.is_some_and(|id| id.len() == 36 && id.iter().enumerate().all(|(at, b)| if matches!(at, 8 | 13 | 18 | 23) { *b == b'-' } else { b.is_ascii_hexdigit() }))
}

/// What downloads that never ended left (Armada crashed, was killed, or the power went):
/// each record of `records` whose lock is free is of one, and what it names is removed, if
/// it is still what the download made. A record of a disk that isn't here is kept for when
/// it is. Anything else in the folder stays.
pub(crate) fn recover(records: &Path) {
    for entry in std::fs::read_dir(records).into_iter().flatten().flatten().filter(|entry| is_record(&entry.file_name())) {
        if let Err(error) = recover_one(&entry.path()) {
            tracing::warn!(%error, "couldn’t remove what an unfinished download left");
        }
    }
}

fn recover_one(path: &Path) -> io::Result<()> {
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
    if !file.metadata()?.is_file() {
        return Ok(());
    }
    let Ok(file) = Locked::new(file) else { return Ok(()) };
    let mut text = Vec::new();
    (&*file).take(MAX_RECORD).read_to_end(&mut text)?;
    // (One left empty is of a download that ended before it made anything.)
    if !text.is_empty() {
        let mut lines = text.split_inclusive(|&b| b == b'\n').filter(|line| line.ends_with(b"\n"));
        let Some(record) = lines.next().and_then(|line| serde_json::from_slice::<Recorded>(line).ok()) else { return Ok(()) };
        let known = lines.next().and_then(|line| serde_json::from_slice::<Known>(line).ok());
        let dest = match Dest::open(Path::new(OsStr::from_bytes(&record.folder))) {
            Ok(dest) => dest,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        // (Another folder has its path: its disk isn't here, or a person moved it. What has the
        // name in this one isn't the download's, though it can be the same file by a hard link.)
        if !dest.is_of(&record) {
            return Ok(());
        }
        record.remove(known.as_ref(), &dest)?;
    }
    std::fs::remove_file(path)
}

impl Recorded {
    /// Taken away from `dest`, if it is there still: what carries the record's own mark, or,
    /// with none on it, what has the inode and the birth recorded. Anything else of that name
    /// is the person's, and stays.
    fn remove(&self, known: Option<&Known>, dest: &Dest) -> io::Result<()> {
        let (name, folder) = (&self.name[..], self.made == Made::Folder);
        let named = if folder { name.starts_with(STAGE_PREFIX.as_bytes()) } else { name.ends_with(DOWNLOADING.as_bytes()) };
        if !named || name.contains(&b'/') {
            return Ok(());
        }
        let held: File = match open_at(&dest.fd, &c(name)?, libc::O_PATH | if folder { libc::O_DIRECTORY } else { 0 }) {
            Ok(fd) => fd.into(),
            Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => return Ok(()),
            Err(e) => return Err(e),
        };
        let meta = held.metadata()?;
        let ours = match tag_of(&held) {
            Some(tag) => tag == self.tag && known.is_none_or(|known| known.ino == meta.ino()),
            None => known.is_some_and(|known| known.ino == meta.ino() && known.born.is_some() && known.born == born(&meta)),
        };
        match (ours, folder) {
            (true, true) => remove_stage(dest, name, &held),
            (true, false) if meta.is_file() => unlink(&dest.fd, &c(name)?),
            _ => Ok(()),
        }
    }
}

/// A download's own folder, held as `fd`, removed: what is in it, wherever it is by now, then
/// the folder itself while `name` in `dest` is still it.
fn remove_stage(dest: &Dest, name: &[u8], fd: &File) -> io::Result<()> {
    for entry in std::fs::read_dir(by_fd(fd))? {
        let entry = entry?;
        // (std's removal never follows a link in what it removes.)
        if entry.file_type()?.is_dir() { std::fs::remove_dir_all(entry.path())? } else { std::fs::remove_file(entry.path())? }
    }
    let (name, meta) = (c(name)?, fd.metadata()?);
    if there(&dest.fd, &name) == Some((meta.dev(), meta.ino())) {
        // SAFETY: a held folder and one name; a folder with anything in it stays.
        if unsafe { libc::unlinkat(dest.fd.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// A download's own folder in its destination, removed with what is left in it when
/// dropped.
struct Stage<'a> {
    dest: &'a Dest,
    name: String,
    fd: File,
    record: Option<Record>,
}

impl<'a> Stage<'a> {
    fn make(dest: &'a Dest, records: &Path) -> io::Result<Stage<'a>> {
        let name = format!("{STAGE_PREFIX}{}", olo_armada_proto::new_id());
        let mut record = Record::of(records, dest, name.as_bytes(), Made::Folder);
        let cname = c(name.as_bytes())?;
        // SAFETY: a held folder and one name.
        if unsafe { libc::mkdirat(dest.fd.as_raw_fd(), cname.as_ptr(), 0o700) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let fd: File = open_at(&dest.fd, &cname, libc::O_PATH | libc::O_DIRECTORY)?.into();
        if let Some(record) = &mut record {
            record.made(&fd);
        }
        Ok(Stage { dest, name, fd, record })
    }
}

impl Drop for Stage<'_> {
    fn drop(&mut self) {
        if remove_stage(self.dest, self.name.as_bytes(), &self.fd).is_err()
            && let Some(record) = self.record.take()
        {
            record.keep();
        }
    }
}

/// A file on its own as it arrives, in sight in its destination: `NAME.crdownload`, marked
/// with the size it will be. Removed when dropped, unless it was put in place.
struct Arriving<'a> {
    dest: &'a Dest,
    name: Vec<u8>,
    file: File,
    marked: Option<Marked>,
    record: Option<Record>,
    placed: bool,
}

impl<'a> Arriving<'a> {
    /// `root`'s file begun, `size` bytes to come. Where one is arriving under its name
    /// already (another download's, a browser's) both take the next name free, so neither
    /// is written over; a file that replaces another keeps its own name, and only arrives
    /// under the next. None where the name is too long for its ending: it is made in a
    /// hidden folder then.
    fn begin(dest: &'a Dest, root: &mut Root, size: u64, executable: u32, records: &Path) -> io::Result<Option<Arriving<'a>>> {
        for n in 1..=10_000u32 {
            let name = if n == 1 { root.name.clone() } else { olo_files::trash::nth_name(OsStr::from_bytes(&root.own), n).as_bytes().to_vec() };
            if n > 1 && (name == root.name || exists_at(&dest.fd, &c(&name)?)) {
                continue;
            }
            let arriving = [&name[..], DOWNLOADING.as_bytes()].concat();
            if arriving.len() > libc::NAME_MAX as usize {
                return Ok(None);
            }
            let file = match make_file(&dest.fd, &c(&arriving)?, executable) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                file => file?,
            };
            if root.replace.is_none() {
                root.name = name;
            }
            let record = Record::of(records, dest, &arriving, Made::File);
            let mut begun = Arriving { dest, name: arriving, file, marked: None, record, placed: false };
            if let Some(record) = &mut begun.record {
                record.made(&begun.file);
            }
            begun.mark(size);
            return Ok(Some(begun));
        }
        Err(io::Error::other("no free name"))
    }

    /// Marked with the size it will be (a file system that keeps no such mark: it goes on
    /// without, and Tracker shows it as downloading alone).
    fn mark(&mut self, size: u64) {
        if size > 0 {
            self.marked = set_expected_size(&self.dest.at(&self.name), size).or(self.marked);
        }
    }

    /// Whether its name still holds it: the person can see it, and move it or delete it.
    fn is_ours(&self) -> bool {
        self.file.metadata().is_ok_and(|m| c(&self.name).is_ok_and(|name| there(&self.dest.fd, &name) == Some((m.dev(), m.ino()))))
    }

    /// Whole: put in place by `root`'s name.
    fn finish(&mut self, root: &Root, made: Option<&mut Tree>) -> Result<PathBuf, String> {
        if !self.is_ours() {
            return Err(olo_kit::tr!("“{}” couldn’t be put in place: {}.", String::from_utf8_lossy(&root.name), io::Error::from_raw_os_error(libc::ENOENT)));
        }
        if let Some(marked) = self.marked.take() {
            clear_expected_size(&self.dest.at(&self.name), marked);
        }
        // SAFETY: an open descriptor and a C string, alive for the call.
        unsafe { libc::fremovexattr(self.file.as_raw_fd(), TAG.as_ptr()) };
        let path = place(self.dest, &self.dest.fd, &self.name, root, &HashSet::new(), made)?;
        self.placed = true;
        // (In place, and its unfinished name with it where that couldn't be taken away: left
        // to the next sweep.)
        if self.is_ours()
            && let Some(record) = self.record.take()
        {
            record.keep();
        }
        Ok(path)
    }
}

impl Drop for Arriving<'_> {
    fn drop(&mut self) {
        if !self.placed
            && self.is_ours()
            && c(&self.name).is_ok_and(|name| unlink(&self.dest.fd, &name).is_err())
            && let Some(record) = self.record.take()
        {
            record.keep();
        }
    }
}

/// A root of the download as taken: its name on the host and in the destination, and what
/// it replaces there.
struct Root {
    own: Vec<u8>,
    name: Vec<u8>,
    replace: Option<Existing>,
}

/// Where `entry` is made in the download's own folder: its item by its number there (two
/// items asked from two folders can share a name), what is in it by the names below.
fn staged(entry: &Entry) -> Vec<u8> {
    [entry.root.to_string().as_bytes(), below_root(entry)].concat()
}

/// Where `entry` is in its item: nothing for the item itself.
fn below_root(entry: &Entry) -> &[u8] {
    entry.path.iter().position(|&b| b == b'/').map_or(&[], |at| &entry.path[at..])
}

/// Whether `bytes` more fit where `dest` is, as an upload keeps room on a host.
fn room(dest: &Path, bytes: u64) -> Result<(), String> {
    match olo_folder_view::fs::fs_space(dest) {
        Some((free, _)) if bytes.saturating_add(ROOM_KEPT) > free => Err(olo_kit::tr!("Not enough room on this computer to download it.").to_owned()),
        _ => Ok(()),
    }
}

/// `items` without those inside another of them: a folder comes with what is in it.
fn outermost(items: &[Source]) -> Vec<Source> {
    let all: HashSet<&str> = items.iter().map(|item| item.path.as_str()).collect();
    let mut seen = HashSet::new();
    items.iter().filter(|item| !item.path.match_indices('/').any(|(at, _)| all.contains(&item.path[..at])) && seen.insert(item.path.as_str())).cloned().collect()
}

/// Download `what` run over `stream` (a FILES stream that asked `HomeTake`): `conflicts`
/// asked once with the names taken in the destination, and its answer kept to; `progress`
/// moved as it goes (`tick` called as it is; counting till the host has listed everything,
/// its items so far), and `cancel` heeded. What a download recorded in the same folder left
/// when it never ended is removed first.
pub(crate) fn take(stream: UnixStream, what: &Download, conflicts: impl FnOnce(&[String]) -> Choice, progress: &Progress, tick: &mut dyn FnMut(), cancel: &AtomicBool) -> Result<Taken, String> {
    let items = outermost(what.items);
    let (dest, records) = (what.dest, what.records);
    recover(records);
    let mut to = stream.try_clone().map_err(|e| e.to_string())?;
    let mut from = BufReader::new(stream);
    let first: FileAnswer = frame(&mut from)?;
    if !first.ok {
        return Err(first.why());
    }
    for item in &items {
        say(&mut to, &Ask::Item { path: item.path.clone(), ident: item.ident })?;
    }
    say(&mut to, &Ask::EndItems { cut: what.cut })?;
    progress.counting.store(true, Ordering::Relaxed);
    // (The manifest, checked an entry at a time as it comes: nothing is made from one
    // that isn't whole and sound.)
    let mut manifest = Manifest::default();
    let mut entries: Vec<Entry> = Vec::new();
    let mut taken = Taken::default();
    let said = |why: &'static str| olo_kit::words::tr(why).to_owned();
    // (An item listed, or passed over, is the one asked by its number.)
    let was_asked = |root: usize, path: &[u8]| path.contains(&b'/') || items.get(root).is_some_and(|asked| asked.path.rsplit('/').next().unwrap_or(&asked.path).as_bytes() == path);
    loop {
        match frame::<Reply>(&mut from)? {
            Reply::Entry(entry) => {
                manifest.add(&entry).map_err(said)?;
                if !was_asked(entry.root, &entry.path) {
                    return Err(said(wire::BAD_LIST));
                }
                // (A Cut's original goes to the Trash: only the one the person cut.)
                if what.cut && !entry.path.contains(&b'/') && entry.ident.is_none_or(|sent| items[entry.root].ident != Some(sent)) {
                    return Err(not_the_one(&String::from_utf8_lossy(&entry.path)));
                }
                entries.push(entry);
                progress.total_items.store(entries.len() as u64, Ordering::Relaxed);
                tick();
            }
            Reply::Skipped { root, path, why } => {
                manifest.skip(root, &path).map_err(said)?;
                if !was_asked(root, &path) {
                    return Err(said(wire::BAD_LIST));
                }
                let over = if why == Skip::NotAFile { &mut taken.skipped } else { &mut taken.unread };
                over.push(String::from_utf8_lossy(&path).into_owned());
            }
            // (One it says nothing of didn't come, and mustn't be taken to have.)
            Reply::EndManifest if manifest.roots() == items.len() => break,
            Reply::EndManifest => return Err(said(wire::BAD_LIST)),
            Reply::Refused { error, .. } => return Err(olo_kit_base::words::of_said(&error)),
            _ => return Err(olo_kit::tr!("The host sent something a download can’t read.").to_owned()),
        }
    }
    let held = Dest::open(dest).map_err(|e| not_here(dest, &e))?;
    let make_stage = || Stage::make(&held, records).map(Some).map_err(|e| not_here(dest, &e));
    let alone = match &entries[..] {
        [Entry { kind: Kind::File { size, executable }, .. }] if items.len() == 1 => Some((*size, *executable)),
        _ => None,
    };
    let mut stage = if alone.is_some() { None } else { make_stage()? };
    // (Each root's name in the destination: those taken there asked about once, for all.)
    let mut roots: Vec<Option<Root>> = items.iter().map(|_| None).collect();
    let mut has_name: Vec<Option<Existing>> = vec![None; items.len()];
    let mut in_place = 0;
    let listed: Vec<&Entry> = entries.iter().filter(|e| !e.path.contains(&b'/')).collect();
    for entry in &listed {
        let existing = c(&entry.path).ok().and_then(|name| Existing::at(&held.fd, &name));
        // (Cut and pasted where it is: moved there already.)
        if what.cut && what.here && existing.zip(entry.ident).is_some_and(|(there, own)| there.id == (own.dev, own.ino)) {
            in_place += 1;
            continue;
        }
        has_name[entry.root] = existing;
        roots[entry.root] = Some(Root { own: entry.path.clone(), name: entry.path.clone(), replace: None });
    }
    let choice = if has_name.iter().any(Option::is_some) {
        let names: Vec<String> = roots.iter().zip(&has_name).filter(|(_, there)| there.is_some()).filter_map(|(r, _)| r.as_ref()).map(|r| String::from_utf8_lossy(&r.own).into_owned()).collect();
        conflicts(&names)
    } else {
        Choice::KeepBoth
    };
    if choice == Choice::Stop {
        let _ = say(&mut to, &Ask::Stop);
        return Ok(taken);
    }
    let mut used: HashSet<Vec<u8>> = HashSet::new();
    for (root, existing) in roots.iter_mut().zip(has_name) {
        if existing.is_some() && choice == Choice::Skip {
            *root = None;
        }
        let Some(r) = root else { continue };
        r.replace = existing.filter(|_| choice == Choice::Replace);
        // (An item of the same name before it, from another folder, has that name.)
        if used.contains(&r.name) || existing.is_some() && r.replace.is_none() {
            r.replace = None;
            r.name = free_name(&held.fd, &r.own, &used).map_err(|e| not_here(dest, &e))?;
        }
        used.insert(r.name.clone());
    }
    let skip: Vec<usize> = listed.iter().map(|e| e.root).filter(|&at| roots[at].is_none()).collect();
    let made = |e: &Entry| roots.get(e.root).is_some_and(Option::is_some);
    // (What is still to come: every file of a root taken.)
    let mut waiting: HashSet<usize> = entries.iter().enumerate().filter(|(_, e)| made(e) && matches!(e.kind, Kind::File { .. })).map(|(at, _)| at).collect();
    let bytes = waiting.iter().map(|at| listed_size(&entries[*at])).fold(0, u64::saturating_add);
    room(dest, bytes)?;
    progress.total_bytes.store(bytes, Ordering::Relaxed);
    progress.total_items.store(waiting.len() as u64, Ordering::Relaxed);
    progress.counting.store(false, Ordering::Relaxed);
    let mut arriving = match (alone, roots.first_mut()) {
        // (Its one item is there already, or was to be skipped.)
        (Some(_), Some(None)) => {
            let _ = say(&mut to, &Ask::Stop);
            taken.whole = in_place == items.len();
            return Ok(taken);
        }
        (Some((size, executable)), Some(Some(root))) => Arriving::begin(&held, root, size, executable, records).map_err(|e| not_here(dest, &e))?,
        _ => None,
    };
    if arriving.is_none() && stage.is_none() {
        stage = make_stage()?;
    }
    let made = |e: &Entry| roots.get(e.root).is_some_and(Option::is_some);
    let staged_at = |entry: &Entry| {
        let stage = stage.as_ref().ok_or_else(|| io::Error::from(io::ErrorKind::NotFound));
        stage.and_then(|s| parent_of(&s.fd, &staged(entry))).map_err(|e| not_here(dest, &e))
    };
    // (Folders first, each in one made before it.)
    for entry in entries.iter().filter(|e| made(e) && e.kind == Kind::Folder) {
        let (parent, name) = staged_at(entry)?;
        // SAFETY: a held folder and one name.
        if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o777) } != 0 {
            return Err(not_here(dest, &io::Error::last_os_error()));
        }
    }
    // (A Cut's copies are written through to this disk before an original goes: held before
    // the first byte, so a write that failed since is told. A few are asked about by what they
    // were written with, and each is read again: its SHA-256 is kept.)
    let disk = match (&arriving, &stage) {
        (Some(arriving), _) => arriving.file.try_clone(),
        (None, Some(stage)) => open_at(&stage.fd, c".", libc::O_RDONLY | libc::O_DIRECTORY).map(File::from),
        (None, None) => Err(io::ErrorKind::NotFound.into()),
    };
    let disk = disk.map_err(|e| not_here(dest, &e))?;
    let folder = held.fd.try_clone().map_err(|e| not_here(dest, &e))?;
    let batch = wire::SKIPPED_AT_ONCE;
    #[cfg(test)]
    let batch = crate::home_ops::tests::batch_limit(batch, crate::home_ops::tests::SKIP_ROOTS);
    for roots in skip.chunks(batch) {
        say(&mut to, &Ask::Skip { roots: roots.to_vec() })?;
    }
    say(&mut to, &Ask::Start)?;
    // (Files asked for by themselves that changed as they were read: nothing to put in place.)
    let mut gone: HashSet<usize> = HashSet::new();
    let (mut written, mut digests) = (Written::default(), HashMap::new());
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        match frame::<Reply>(&mut from)? {
            Reply::File { entry, size } => {
                if !waiting.remove(&entry) {
                    return Err(unlisted());
                }
                let listed = &entries[entry];
                let Kind::File { executable, size: said } = listed.kind else { return Err(unlisted()) };
                // (Larger than the host listed it: it grew, or the host isn't to be believed.)
                if size > said {
                    room(dest, size)?;
                }
                let path = String::from_utf8_lossy(&listed.path).into_owned();
                progress.current.lock().unwrap_or_else(|e| e.into_inner()).clone_from(&path);
                tick();
                let (mut file, in_stage) = match &mut arriving {
                    Some(arriving) => {
                        if size != said {
                            arriving.mark(size);
                        }
                        (arriving.file.try_clone().map_err(|e| not_here(dest, &e))?, None)
                    }
                    None => {
                        let (parent, name) = staged_at(listed)?;
                        (make_file(&parent, &name, executable).map_err(|e| not_here(dest, &e))?, Some((parent, name)))
                    }
                };
                let mut digest = Sha256::new();
                let mut left = size;
                while left > 0 {
                    let want = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
                    from.read_exact(&mut buf[..want]).map_err(|_| gone_quiet())?;
                    digest.update(&buf[..want]);
                    file.write_all(&buf[..want]).map_err(|e| not_here(dest, &e))?;
                    left -= want as u64;
                    progress.done_bytes.fetch_add(want as u64, Ordering::Relaxed);
                    tick();
                }
                match frame::<Reply>(&mut from)? {
                    Reply::Digest { sha256 } if sha256 == olo_armada_proto::files::digest_hex(&digest.finalize()) => {
                        progress.done_items.fetch_add(1, Ordering::Relaxed);
                        if what.cut {
                            written.add(file);
                            digests.insert(entry, sha256);
                        }
                    }
                    Reply::Changed { .. } => {
                        // (Half a file: where it can't be taken away, nothing is put in place.)
                        if let Some((parent, name)) = in_stage {
                            unlink(&parent.into(), &name).map_err(|e| not_here(dest, &e))?;
                        }
                        if !listed.path.contains(&b'/') {
                            gone.insert(listed.root);
                        }
                        taken.changed.push(path);
                    }
                    _ => return Err(olo_kit::tr!("A file’s SHA-256 didn’t match what the host sent. Nothing was downloaded.").to_owned()),
                }
            }
            Reply::Changed { entry } if waiting.remove(&entry) => {
                let listed = &entries[entry];
                if !listed.path.contains(&b'/') {
                    gone.insert(listed.root);
                }
                taken.changed.push(String::from_utf8_lossy(&listed.path).into_owned());
            }
            Reply::Done if waiting.is_empty() => break,
            Reply::Done => return Err(gone_quiet()),
            Reply::Refused { error, .. } => return Err(olo_kit_base::words::of_said(&error)),
            _ => return Err(olo_kit::tr!("The host sent something a download can’t read.").to_owned()),
        }
    }
    // (Links last, with their words as they are: nothing above was made through one.)
    for entry in entries.iter().filter(|e| made(e)) {
        if let Kind::Link { target } = &entry.kind {
            tick();
            if cancel.load(Ordering::Relaxed) {
                return Err("cancelled".into());
            }
            let (parent, name) = staged_at(entry)?;
            let target = c(target).map_err(|e| not_here(dest, &e))?;
            // SAFETY: the link's words, a held folder and one name; nothing is followed.
            if unsafe { libc::symlinkat(target.as_ptr(), parent.as_raw_fd(), name.as_ptr()) } != 0 {
                return Err(not_here(dest, &io::Error::last_os_error()));
            }
        }
    }
    // (Each root moved into place whole; one that can't be ends it, and is said. What a Cut
    // puts there is noted: an original goes only while its copy is still that.)
    let mut originals = Vec::new();
    let mut sent: Vec<HashMap<Vec<u8>, Sent>> = items.iter().map(|_| HashMap::new()).collect();
    for (at, entry) in entries.iter().enumerate().filter(|_| what.cut) {
        let item = match &entry.kind {
            Kind::Folder => Sent::Folder,
            Kind::Link { target } => Sent::Link(target.clone()),
            Kind::File { .. } => Sent::File(digests.remove(&at)),
        };
        sent[entry.root].insert(below_root(entry).to_vec(), item);
    }
    for (at, root) in roots.iter().enumerate() {
        let Some(root) = root.as_ref().filter(|_| !gone.contains(&at)) else { continue };
        tick();
        if cancel.load(Ordering::Relaxed) {
            taken.stopped = true;
            break;
        }
        let mut made = what.cut.then(Tree::default);
        let put = match (&mut arriving, &stage) {
            (Some(arriving), _) => arriving.finish(root, made.as_mut()),
            (None, Some(stage)) => place(&held, &stage.fd, at.to_string().as_bytes(), root, &used, made.as_mut()),
            (None, None) => continue,
        };
        match put {
            Ok(path) => {
                if let (Some(made), Some(Ok(copy))) = (made, path.file_name().map(|name| c(name.as_bytes()))) {
                    originals.push(Original { at, name: String::from_utf8_lossy(&root.own).into_owned(), copy, made, sent: std::mem::take(&mut sent[at]) });
                }
                taken.placed.push(path);
            }
            Err(why) => {
                taken.failed = Some(why);
                break;
            }
        }
    }
    let left_out = taken.skipped.len() + taken.unread.len() + taken.changed.len();
    taken.whole = taken.placed.len() + in_place == items.len() && left_out == 0;
    if what.cut && taken.whole {
        taken.originals = Some(Originals { to, from, roots: originals, dest: folder, disk, written });
    }
    Ok(taken)
}

fn listed_size(entry: &Entry) -> u64 {
    if let Kind::File { size, .. } = entry.kind { size } else { 0 }
}

fn unlisted() -> String {
    olo_kit::tr!("The host sent a file it didn’t list.").to_owned()
}

/// `root`, whole as `name` in folder `from`, put in the destination by its name there, never
/// over anything: what it replaces goes to the Trash first, and where another item has the
/// name by now it takes the next free one. `made` is told what it is, before anyone sees it.
fn place(dest: &Dest, from: &File, name: &[u8], root: &Root, used: &HashSet<Vec<u8>>, mut made: Option<&mut Tree>) -> Result<PathBuf, String> {
    let shown = String::from_utf8_lossy(&root.name);
    let replaced = match root.replace {
        Some(asked) => dest.replace(&root.name, asked).map_err(|e| olo_kit::tr!("“{}” couldn’t be replaced: {}", shown, format!("{e}.")))?,
        None => Replaced::Free(None),
    };
    let free = matches!(replaced, Replaced::Free(_));
    let mut put = || -> io::Result<PathBuf> {
        let next = || free_name(&dest.fd, &root.own, used);
        let mut to = if free { root.name.clone() } else { next()? };
        let name = c(name)?;
        if let Some(made) = &mut made {
            **made = Tree::of(from, &name)?;
        }
        loop {
            let named = c(&to)?;
            match move_new(from, &name, &dest.fd, &named) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => to = next()?,
                moved => return moved.map(|()| dest.path_of(&to)),
            }
        }
    };
    put().map_err(|e| {
        // (Nothing took the place of what had the name: it has it again.)
        if let Replaced::Free(Some(at)) = replaced
            && let Err(error) = olo_files::trash::put_back(&at)
        {
            tracing::warn!(%error, "what a download was to replace stays in the Trash");
        }
        olo_kit::tr!("“{}” couldn’t be put in place: {}.", shown, e)
    })
}

/// A name in folder `dir` free for `name`: "name 2", "name 3", …, passing over those
/// this download has taken.
fn free_name(dir: &File, name: &[u8], used: &HashSet<Vec<u8>>) -> io::Result<Vec<u8>> {
    for n in 2..=10_000u32 {
        let next = olo_files::trash::nth_name(OsStr::from_bytes(name), n).as_bytes().to_vec();
        if used.contains(&next) || exists_at(dir, &c(&next)?) {
            continue;
        }
        return Ok(next);
    }
    Err(io::Error::other("no free name"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_armada_proto::folders::Ident;
    use std::os::unix::fs::symlink;

    /// A host that lists `manifest`, then sends `files` (each file's bytes `bytes`) if the
    /// app asks for them, and puts each original asked for in its Trash; its thread ends once
    /// the app lets go, saying whether it asked for the files.
    fn host(manifest: Vec<Reply>, files: Vec<Reply>, bytes: &'static [u8]) -> (UnixStream, std::thread::JoinHandle<bool>) {
        host_that(manifest, files, bytes, |_| {})
    }

    /// [`host`], `before` called with each reply after its list before it is sent.
    fn host_that(manifest: Vec<Reply>, files: Vec<Reply>, bytes: &'static [u8], mut before: impl FnMut(&Reply) + Send + 'static) -> (UnixStream, std::thread::JoinHandle<bool>) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_read_timeout(Some(std::time::Duration::from_secs(75))).unwrap();
        let thread = std::thread::spawn(move || {
            let mut out = theirs.try_clone().unwrap();
            let mut asks = BufReader::new(theirs).lines().map_while(Result::ok).map(|line| serde_json::from_str::<Ask>(&line).unwrap());
            // (Nobody there to hear it: the app let go, as `asks` then says.)
            let _ = writeln!(out, "{}", serde_json::to_string(&FileAnswer::go_on()).unwrap());
            assert!(asks.any(|ask| matches!(ask, Ask::EndItems { .. })));
            for reply in manifest.iter().chain([&Reply::EndManifest]) {
                let _ = writeln!(out, "{}", serde_json::to_string(reply).unwrap());
            }
            let asked = asks.any(|ask| matches!(ask, Ask::Start));
            if asked {
                for reply in &files {
                    before(reply);
                    let _ = writeln!(out, "{}", serde_json::to_string(reply).unwrap());
                    if matches!(reply, Reply::File { .. }) {
                        let _ = out.write_all(bytes);
                    }
                }
            }
            for ask in asks {
                let Ask::LetGo { roots } = ask else { continue };
                for root in roots {
                    let (item, record) = (Ident { dev: 1, ino: root as u64 }, Ident { dev: 1, ino: 0 });
                    let went = Reply::Went { root, receipt: TrashReceipt { origin: root.to_string(), slot: root.to_string(), item, record, at_ns: 0 } };
                    before(&went);
                    let _ = writeln!(out, "{}", serde_json::to_string(&went).unwrap());
                }
            }
            asked
        });
        (ours, thread)
    }

    /// `items` downloaded into `dest` from [`host`], and whether the app asked for the files.
    fn download(items: &[&str], dest: &Path, choice: Choice, manifest: Vec<Reply>, files: Vec<Reply>, bytes: &'static [u8]) -> (Result<Taken, String>, bool) {
        watched(items, dest, choice, manifest, files, bytes, &|_| {})
    }

    /// [`download`], with `watch` called as each file starts to come, as more of it has and
    /// before each item is put in place, given what stops it. (Its records are beside `dest`.)
    fn watched(items: &[&str], dest: &Path, choice: Choice, manifest: Vec<Reply>, files: Vec<Reply>, bytes: &'static [u8], watch: &dyn Fn(&AtomicBool)) -> (Result<Taken, String>, bool) {
        let (stream, thread) = host(manifest, files, bytes);
        let items: Vec<Source> = items.iter().map(|&i| Source::at(i)).collect();
        let stop = AtomicBool::new(false);
        let progress = Progress::default();
        let mut tick = || {
            if !progress.counting.load(Ordering::Relaxed) {
                watch(&stop);
            }
        };
        let what = Download { items: &items, dest, records: &records_of(dest), cut: false, here: false };
        let said = take(stream, &what, |_| choice, &progress, &mut tick, &stop);
        (said, thread.join().unwrap())
    }

    fn records_of(dest: &Path) -> PathBuf {
        dest.with_file_name("records")
    }

    /// The names in folder `dir`, in order.
    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir).into_iter().flatten().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    /// A file sent whole: entry `entry`, whose bytes are `bytes`.
    fn sent(entry: usize, bytes: &[u8]) -> [Reply; 2] {
        [Reply::File { entry, size: bytes.len() as u64 }, Reply::Digest { sha256: olo_armada_proto::files::digest_hex(&Sha256::digest(bytes)) }]
    }

    fn sends(files: &[usize], bytes: &[u8]) -> Vec<Reply> {
        files.iter().flat_map(|&at| sent(at, bytes)).chain([Reply::Done]).collect()
    }

    fn entry(root: usize, path: &str, kind: Kind) -> Reply {
        Reply::Entry(Entry { root, path: path.as_bytes().to_vec(), kind, ident: None })
    }

    /// A hostile host lists a link to a folder outside the destination and then a file
    /// "in" it, or a name that climbs out, or an item nobody asked for: refused on its list
    /// alone, before a byte is asked for or anything is made, so nothing is written outside
    /// (and nothing left in the destination either).
    #[test]
    fn a_hostile_manifest_writes_nothing_outside_the_destination() {
        let scratch = crate::test_dir::TestDir::new("download");
        let (dest, outside) = (scratch.join("dest"), scratch.join("outside"));
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let link = Kind::Link { target: outside.as_os_str().as_bytes().to_vec() };
        let file = Kind::File { size: 4, executable: 0 };
        for (pwn, manifest) in [
            (2, vec![entry(0, "a", Kind::Folder), entry(0, "a/evil", link.clone()), entry(0, "a/evil/pwn", file.clone())]),
            (1, vec![entry(0, "a", link.clone()), entry(0, "a/pwn", file.clone())]),
            (1, vec![entry(0, "a", Kind::Folder), entry(0, "a/../../outside/pwn", file.clone())]),
            (3, vec![entry(0, "a", Kind::Folder), entry(0, "a/evil", link.clone()), entry(0, "a/evil", Kind::Folder), entry(0, "a/evil/pwn", file.clone())]),
            (2, vec![entry(0, "a", Kind::Folder), entry(0, "a/note", file.clone()), entry(1, ".bash_profile", file.clone())]),
        ] {
            let listed = format!("{manifest:?}");
            let (said, asked) = download(&["a"], &dest, Choice::Replace, manifest, sends(&[pwn], b"pwnd"), b"pwnd");
            assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0, "written outside the destination: {listed}");
            assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0, "left something in the destination: {listed}");
            assert!(said.is_err() && !asked, "a hostile manifest was taken: {listed}");
        }
        // (A sound one: its link made as a link with its words, never followed.)
        let (said, _) = download(&["a"], &dest, Choice::Replace, vec![entry(0, "a", Kind::Folder), entry(0, "a/to-outside", link), entry(0, "a/note", file.clone())], sends(&[2], b"note"), b"note");
        assert_eq!(said.unwrap().placed, [dest.join("a")]);
        assert_eq!(std::fs::read_link(dest.join("a/to-outside")).unwrap(), outside);
        assert_eq!(std::fs::read(dest.join("a/note")).unwrap(), b"note");
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        // (A link the person has in the destination where the download's own folder goes is
        // never gone through: the item lands beside it.)
        symlink(&outside, dest.join("b")).unwrap();
        let (said, _) = download(&["b"], &dest, Choice::KeepBoth, vec![entry(0, "b", Kind::Folder), entry(0, "b/x", file)], sends(&[1], b"xxxx"), b"xxxx");
        assert_eq!(said.unwrap().placed, [dest.join("b 2")]);
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    }

    /// A host that ends before every file it listed has come has nothing put in place (a
    /// cut would otherwise put its originals in the Trash); and two items of one name,
    /// from two folders, both land.
    #[test]
    fn a_download_cut_short_places_nothing_and_two_of_a_name_both_land() {
        let scratch = crate::test_dir::TestDir::new("download-whole");
        let dest = scratch.join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        let file = Kind::File { size: 4, executable: 0 };
        let run = |files: &[usize]| download(&["a/note", "b/note"], &dest, Choice::Stop, vec![entry(0, "note", file.clone()), entry(1, "note", file.clone())], sends(files, b"note"), b"note");
        let (said, asked) = run(&[0]);
        assert!(asked && said.is_err(), "half a download was taken");
        assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0);
        assert_eq!(run(&[0, 1]).0.unwrap().placed, [dest.join("note"), dest.join("note 2")]);
    }

    /// One file arrives in sight: `NAME.crdownload`, marked with the size it will be, then
    /// whole under its name with no mark. Another file arriving under that name already is
    /// left as it is, and a link there isn't gone through: the next free name is taken.
    /// Stopped, or not what the host said it sent, it leaves nothing.
    #[test]
    fn one_file_arrives_in_sight_and_never_over_anything() {
        let scratch = crate::test_dir::TestDir::new("download-one");
        let (dest, outside) = (scratch.join("dest"), scratch.join("outside.txt"));
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(&outside, "theirs").unwrap();
        std::fs::write(dest.join("film.mkv.crdownload"), "another’s").unwrap();
        symlink(&outside, dest.join("film 2.mkv.crdownload")).unwrap();
        let before = names(&dest);
        let run = |files: Vec<Reply>, watch: &dyn Fn(&AtomicBool)| {
            watched(&["films/film.mkv"], &dest, Choice::Stop, vec![entry(0, "film.mkv", Kind::File { size: 4, executable: 0 })], files, b"film", watch).0
        };

        assert!(run(sends(&[0], b"film"), &|stop| stop.store(true, Ordering::Relaxed)).is_err());
        assert_eq!(names(&dest), before, "a download stopped left something");
        let other = vec![Reply::File { entry: 0, size: 4 }, Reply::Digest { sha256: olo_armada_proto::files::digest_hex(&Sha256::digest(b"other")) }, Reply::Done];
        assert!(run(other, &|_| {}).is_err_and(|why| why.contains("SHA-256")));
        assert_eq!(names(&dest), before, "a file that isn’t what the host sent was left");

        let arriving = dest.join("film 3.mkv.crdownload");
        let seen = std::cell::RefCell::new(Vec::new());
        let taken = run(sends(&[0], b"film"), &|_| seen.borrow_mut().push((std::fs::read(&arriving).ok(), olo_kit_base::files::expected_size(&arriving)))).unwrap();
        seen.borrow_mut().dedup();
        assert_eq!(seen.into_inner(), [(Some(b"".to_vec()), Some(4)), (Some(b"film".to_vec()), Some(4))]);
        assert_eq!(taken.placed, [dest.join("film 3.mkv")]);
        assert_eq!(names(&dest), ["film 2.mkv.crdownload", "film 3.mkv", "film.mkv.crdownload"]);
        assert_eq!((std::fs::read(&taken.placed[0]).unwrap(), olo_kit_base::files::expected_size(&taken.placed[0])), (b"film".to_vec(), None));
        assert_eq!((std::fs::read_to_string(dest.join("film.mkv.crdownload")).unwrap(), std::fs::read_to_string(&outside).unwrap()), ("another’s".to_owned(), "theirs".to_owned()));
        assert_eq!(names(&records_of(&dest)), [""; 0], "a download that ended left its record");
    }

    /// What a download left when Armada ended partway through it is removed by the next one
    /// (and as Armada starts), and nothing else is: not what is arriving now, not a partial
    /// file the person renamed, nor one of theirs under the name it had. On a disk that isn't
    /// here it is removed once the disk is, whether its folder is gone meanwhile or is the
    /// one the disk is mounted on. (Fault: that one was taken for the folder with nothing
    /// left in it, so what the disk has was never removed.)
    #[test]
    fn what_a_crash_left_of_a_download_is_removed_and_nothing_else() {
        const CRASH_IN: &str = "OLO_TEST_DOWNLOAD_ENDS_IN";
        const TEST: &str = "home_download::tests::what_a_crash_left_of_a_download_is_removed_and_nothing_else";
        let invocation = crate::test_invocation::Invocation { marker: "OLO_TEST_DOWNLOAD_PARENT", test: TEST, args: &["--exact", TEST] };
        let begin = |item: &str, kind: Kind, dest: &Path, watch: &dyn Fn(&AtomicBool)| {
            let file = Kind::File { size: 4, executable: 0 };
            let (manifest, at) = if kind == Kind::Folder { (vec![entry(0, item, kind), entry(0, &format!("{item}/a"), file)], 1) } else { (vec![entry(0, item, kind)], 0) };
            watched(&[item], dest, Choice::Stop, manifest, sends(&[at], b"film"), b"film", watch).0
        };
        let file = || Kind::File { size: 4, executable: 0 };
        // (The process that ends partway: nothing of it is dropped.)
        if invocation.is_child() {
            let item = std::env::var("OLO_TEST_DOWNLOAD_ITEM").unwrap();
            let dest = std::env::var_os(CRASH_IN).unwrap();
            let _ = begin(&item, if item == "trip" { Kind::Folder } else { file() }, Path::new(&dest), &|_| std::process::exit(7));
            panic!("the download ended by itself");
        }
        let crash = |item: &str, dest: &Path| {
            let ended = invocation.prepare(&mut std::process::Command::new(std::env::current_exe().unwrap())).env("OLO_TEST_DOWNLOAD_ITEM", item).env(CRASH_IN, dest).output().unwrap();
            assert_eq!(ended.status.code(), Some(7), "{ended:?}");
        };
        let scratch = crate::test_dir::TestDir::new("download-crash");
        let (dest, disk) = (scratch.join("dest"), scratch.join("disk"));
        let records = records_of(&dest);
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::create_dir_all(&disk).unwrap();
        crash("far.mkv", &disk);
        std::fs::rename(&disk, scratch.join("away")).unwrap();
        crash("photo.jpg", &dest);
        std::fs::rename(dest.join("photo.jpg.crdownload"), dest.join("mine.jpg")).unwrap();
        std::fs::write(dest.join("photo.jpg.crdownload"), "a browser’s").unwrap();
        // (A folder arrives in a hidden one of its own, which the download after it removes.)
        crash("trip", &dest);
        assert!(names(&dest).iter().any(|name| name.starts_with(STAGE_PREFIX)), "{:?}", names(&dest));
        crash("film.mkv", &dest);
        assert_eq!(names(&dest), ["film.mkv.crdownload", "mine.jpg", "photo.jpg.crdownload"]);

        // (Another Armada starting while this one downloads.)
        let taken = begin("film.mkv", file(), &dest, &|_| {
            recover(&records);
            assert!(dest.join("film.mkv.crdownload").exists(), "a download under way was taken for one that crashed");
        });
        assert_eq!(taken.unwrap().placed, [dest.join("film.mkv")]);
        assert_eq!(names(&dest), ["film.mkv", "mine.jpg", "photo.jpg.crdownload"]);
        assert_eq!(std::fs::read(dest.join("photo.jpg.crdownload")).unwrap(), "a browser’s".as_bytes());

        assert_eq!(names(&records).len(), 1, "the record of the disk that isn’t here");
        // (Another disk's folder at its path, as the one under a mount is, or another of this
        // one.)
        std::os::unix::fs::symlink("/proc", &disk).unwrap();
        recover(&records);
        assert_eq!(names(&records).len(), 1, "the record of the disk that isn’t mounted");
        std::fs::remove_file(&disk).unwrap();
        std::fs::create_dir(&disk).unwrap();
        recover(&records);
        assert_eq!(names(&records).len(), 1, "the record of a folder that another has the place of");
        // (The very file, by a name of the person's own there.)
        std::fs::hard_link(scratch.join("away/far.mkv.crdownload"), disk.join("far.mkv.crdownload")).unwrap();
        recover(&records);
        assert_eq!((names(&disk).len(), names(&records).len()), (1, 1), "a name in a folder the download never used");
        // (Nor where the record couldn't say which folder it was: all that is known is its disk.)
        let record = records.join(&names(&records)[0]);
        let written = std::fs::read_to_string(&record).unwrap();
        let (first, made) = written.split_once('\n').unwrap();
        let mut unplaced: serde_json::Value = serde_json::from_str(first).unwrap();
        unplaced["place"] = serde_json::Value::Null;
        std::fs::write(&record, format!("{unplaced}\n{made}")).unwrap();
        recover(&records);
        assert_eq!((names(&disk).len(), names(&records).len()), (1, 1), "a name in a folder that isn’t known to be the download’s");
        std::fs::write(&record, written).unwrap();
        std::fs::remove_dir_all(&disk).unwrap();
        std::fs::rename(scratch.join("away"), &disk).unwrap();
        assert_eq!(names(&disk), ["far.mkv.crdownload"]);
        recover(&records);
        assert_eq!((names(&disk).len(), names(&records).len()), (0, 0));
    }

    /// Another folder of the name a download's own has, put there partway (or before the
    /// next Armada clears up after a crash): it stays with what is in it. (Fault: what a
    /// download stopped or never ended was removed by its name alone.)
    #[test]
    fn a_folder_that_has_a_downloads_name_now_is_left() {
        const CRASH_IN: &str = "OLO_TEST_STAGE_ENDS_IN";
        const TEST: &str = "home_download::tests::a_folder_that_has_a_downloads_name_now_is_left";
        let invocation = crate::test_invocation::Invocation { marker: "OLO_TEST_STAGE_PARENT", test: TEST, args: &["--exact", TEST] };
        let trip = |dest: &Path, watch: &dyn Fn(&AtomicBool)| {
            let manifest = vec![entry(0, "trip", Kind::Folder), entry(0, "trip/a", Kind::File { size: 4, executable: 0 })];
            watched(&["trip"], dest, Choice::Stop, manifest, sends(&[1], b"film"), b"film", watch).0
        };
        if invocation.is_child() {
            let dest = std::env::var_os(CRASH_IN).unwrap();
            let _ = trip(Path::new(&dest), &|_| std::process::exit(7));
            panic!("the download ended by itself");
        }
        let scratch = crate::test_dir::TestDir::new("download-stage");
        // (The download's folder moved away, and one of the person's under its name.)
        let swap = |dest: &Path| {
            let stage = names(dest).into_iter().find(|name| name.starts_with(STAGE_PREFIX))?;
            std::fs::rename(dest.join(&stage), scratch.join(format!("{}-moved", dest.file_name()?.to_str()?))).unwrap();
            std::fs::create_dir(dest.join(&stage)).unwrap();
            std::fs::write(dest.join(&stage).join("mine"), "not to lose").unwrap();
            Some(stage)
        };
        let kept = |dest: &Path| names(dest).iter().filter_map(|name| std::fs::read_to_string(dest.join(name).join("mine")).ok()).collect::<Vec<_>>();

        let stopped = scratch.join("stopped");
        std::fs::create_dir_all(&stopped).unwrap();
        let said = trip(&stopped, &|stop| {
            if !stop.swap(true, Ordering::Relaxed) {
                swap(&stopped).expect("the download’s own folder");
            }
        });
        assert!(said.is_err());
        assert_eq!(kept(&stopped), ["not to lose"], "as it was stopped");

        let crashed = scratch.join("crashed");
        std::fs::create_dir_all(&crashed).unwrap();
        let ended = invocation.prepare(&mut std::process::Command::new(std::env::current_exe().unwrap())).env(CRASH_IN, &crashed).output().unwrap();
        assert_eq!(ended.status.code(), Some(7), "{ended:?}");
        swap(&crashed).expect("the download’s own folder");
        recover(&records_of(&crashed));
        assert_eq!(kept(&crashed), ["not to lose"], "after a crash");
    }

    /// Clearing up after a crash reads the records and nothing else: a file of another name
    /// there, or one that isn't a record, stays.
    #[test]
    fn only_a_downloads_own_records_are_cleared() {
        let scratch = crate::test_dir::TestDir::new("download-records");
        for name in ["notes.txt", "todo.json"] {
            std::fs::write(scratch.join(name), "mine").unwrap();
        }
        recover(&scratch);
        assert_eq!(names(&scratch), ["notes.txt", "todo.json"]);
    }

    /// Replace takes the very file the person was asked about, in the very folder: the folder
    /// renamed as the file arrives, the one now under its path is left alone; the file there
    /// changed for another since, that one stays and the download has the next free name.
    /// Where the download then can't be put in place, the file is there as it was. (Faults:
    /// whatever was at the path by then went to the Trash; the file stayed in the Trash with
    /// nothing in its place.)
    #[test]
    fn replace_takes_only_the_file_asked_about() {
        let run = crate::test_dir::TestDir::new("download-replace");
        if !crate::projects::test_host::alone_with("en", "home_download::tests::replace_takes_only_the_file_asked_about", |child| {
            child.env("XDG_DATA_HOME", run.join("data"));
        }) {
            return;
        }
        let scratch = crate::test_dir::TestDir::new("download-replace");
        let trashed = || names(&olo_files::trash::trash_files());
        let get = |dest: &Path, watch: &dyn Fn()| {
            let once = AtomicBool::new(false);
            let watch = |_: &AtomicBool| {
                if !once.swap(true, Ordering::Relaxed) {
                    watch();
                }
            };
            watched(&["film.mkv"], dest, Choice::Replace, vec![entry(0, "film.mkv", Kind::File { size: 4, executable: 0 })], sends(&[0], b"film"), b"film", &watch).0.unwrap()
        };
        let read = |path: PathBuf| std::fs::read_to_string(path).ok();
        let (dest, away) = (scratch.join("dest"), scratch.join("dest-old"));
        std::fs::create_dir(&dest).unwrap();
        std::fs::write(dest.join("film.mkv"), "asked about").unwrap();
        get(&dest, &|| {
            std::fs::rename(&dest, &away).unwrap();
            std::fs::create_dir(&dest).unwrap();
            std::fs::write(dest.join("film.mkv"), "another").unwrap();
        });
        assert_eq!((read(dest.join("film.mkv")), read(away.join("film.mkv"))), (Some("another".into()), Some("film".into())));
        assert_eq!(trashed(), ["film.mkv"]);

        let taken = get(&away, &|| {
            std::fs::write(away.join("new"), "saved since").unwrap();
            std::fs::rename(away.join("new"), away.join("film.mkv")).unwrap();
        });
        assert_eq!((read(away.join("film.mkv")), read(away.join("film 2.mkv"))), (Some("saved since".into()), Some("film".into())));
        assert_eq!((taken.placed, trashed()), (vec![away.join("film 2.mkv")], vec!["film.mkv".to_owned()]));

        let lost = |_: &AtomicBool| {
            for name in names(&away).iter().filter(|name| name.starts_with(STAGE_PREFIX)) {
                let _ = std::fs::remove_file(away.join(name).join("0"));
            }
        };
        let link = vec![entry(0, "film.mkv", Kind::Link { target: b"elsewhere".to_vec() })];
        let taken = watched(&["film.mkv"], &away, Choice::Replace, link, vec![Reply::Done], b"", &lost).0;
        assert!(!taken.is_ok_and(|taken| !taken.placed.is_empty()), "what had gone was put in place");
        assert_eq!((read(away.join("film.mkv")), trashed()), (Some("saved since".into()), vec!["film.mkv".to_owned()]));
    }

    /// Files cut on a host and pasted here: an original goes to the host's Trash only while
    /// its copy is here as it came, so one replaced or written to before this computer's disk
    /// had it stays there; and where the host lists another item than the one cut, nothing
    /// comes. (Faults: all of them went, and that other item with them.)
    #[test]
    fn a_cut_lets_go_only_of_what_was_cut_and_is_here() {
        let scratch = crate::test_dir::TestDir::new("download-cut");
        let dest = scratch.join("dest");
        std::fs::create_dir(&dest).unwrap();
        let names = ["kept", "replaced", "written to"];
        let ident = |ino| Some(Ident { dev: 1, ino });
        let items: Vec<Source> = names.iter().zip(1..).map(|(&name, ino)| Source { ident: ident(ino), ..Source::at(name) }).collect();
        let cut = |listed: [Option<Ident>; 3]| {
            let kind = Kind::File { size: 4, executable: 0 };
            let entries = names.iter().zip(listed).enumerate().map(|(root, (name, ident))| Reply::Entry(Entry { root, path: name.as_bytes().to_vec(), kind: kind.clone(), ident }));
            let (stream, thread) = host(entries.collect(), sends(&[0, 1, 2], b"text"), b"text");
            let what = Download { items: &items, dest: &dest, records: &records_of(&dest), cut: true, here: false };
            (take(stream, &what, |_| Choice::Stop, &Progress::default(), &mut || {}, &AtomicBool::new(false)), thread)
        };
        for another in [ident(9), None] {
            let (said, thread) = cut([ident(1), another, ident(3)]);
            assert_eq!(said.err().as_deref(), Some("“replaced” isn’t the item it was, so it was left as it is."));
            assert!(!thread.join().unwrap(), "another item was asked for");
        }
        let (said, thread) = cut([ident(1), ident(2), ident(3)]);
        let originals = said.unwrap().originals.expect("none of the originals can go");
        // (Each still open as it was written, which alone hears of every write that failed.)
        let written_with = || {
            let to_write = |fd: &std::ffi::OsStr| {
                let info = std::fs::read_to_string(Path::new("/proc/self/fdinfo").join(fd)).unwrap_or_default();
                info.lines().find_map(|line| i32::from_str_radix(line.strip_prefix("flags:")?.trim(), 8).ok()).is_some_and(|flags| flags & libc::O_ACCMODE != libc::O_RDONLY)
            };
            std::fs::read_dir("/proc/self/fd").unwrap().flatten().filter(|fd| std::fs::read_link(fd.path()).is_ok_and(|to| to.starts_with(&dest)) && to_write(&fd.file_name())).count()
        };
        assert_eq!(written_with(), 3);
        std::fs::write(scratch.join("another"), "mine").unwrap();
        std::fs::rename(scratch.join("another"), dest.join("replaced")).unwrap();
        let written = dest.join("written to");
        let when = std::fs::metadata(&written).unwrap().modified().unwrap();
        std::fs::write(&written, "mine").unwrap();
        std::fs::File::options().write(true).open(&written).unwrap().set_modified(when).unwrap();
        let ended = originals.let_go(&mut |_| {}, &AtomicBool::new(false));
        thread.join().unwrap();
        assert_eq!(ended.went.iter().map(|receipt| receipt.slot.as_str()).collect::<Vec<_>>(), ["0"]);
        assert_eq!((ended.stayed, ended.lost), (vec!["replaced".to_owned(), "written to".into()], false));
    }

    /// `count` files cut on [`host_that`] and downloaded into `dest`, each asked for by its
    /// number, whose replies `before` sees.
    fn cut_from(count: usize, dest: &Path, before: impl FnMut(&Reply) + Send + 'static) -> (Originals, std::thread::JoinHandle<bool>) {
        let ident = |root: usize| Some(Ident { dev: 1, ino: root as u64 });
        let items: Vec<Source> = (0..count).map(|root| Source { ident: ident(root), ..Source::at(format!("{root}.txt")) }).collect();
        let entry = |root| Reply::Entry(Entry { root, path: format!("{root}.txt").into_bytes(), kind: Kind::File { size: 4, executable: 0 }, ident: ident(root) });
        let (stream, thread) = host_that((0..count).map(entry).collect(), sends(&(0..count).collect::<Vec<_>>(), b"text"), b"text", before);
        let what = Download { items: &items, dest, records: &records_of(dest), cut: true, here: false };
        let taken = take(stream, &what, |_| Choice::Stop, &Progress::default(), &mut || {}, &AtomicBool::new(false)).unwrap();
        (taken.originals.expect("none of the originals can go"), thread)
    }

    /// A Cut's copies are looked at again as each lot of originals is about to go: one
    /// replaced while the host was still at the lot before keeps its original. (Fault: all of
    /// them had been looked at before the first went.)
    #[test]
    fn a_cut_looks_at_each_copy_as_its_original_goes() {
        let scratch = crate::test_dir::TestDir::new("download-lots");
        let dest = scratch.join("dest");
        std::fs::create_dir(&dest).unwrap();
        let last = dest.join(format!("{}.txt", wire::LET_GO_AT_ONCE));
        let (originals, thread) = cut_from(wire::LET_GO_AT_ONCE + 1, &dest, move |reply| {
            if matches!(reply, Reply::Went { root: 0, .. }) {
                std::fs::write(last.with_file_name("another"), "mine").unwrap();
                std::fs::rename(last.with_file_name("another"), &last).unwrap();
            }
        });
        let ended = originals.let_go(&mut |_| {}, &AtomicBool::new(false));
        thread.join().unwrap();
        assert_eq!((ended.went.len(), ended.stayed, ended.lost), (wire::LET_GO_AT_ONCE, vec![format!("{}.txt", wire::LET_GO_AT_ONCE)], false));
    }

    /// Every copy the host is about to be asked for is looked at once more when all of them
    /// have been read: one edited while another was read keeps its original. (Fault: each was
    /// looked at only as it was read itself.)
    #[test]
    fn a_cut_keeps_the_original_of_a_copy_edited_while_another_is_read() {
        let scratch = crate::test_dir::TestDir::new("download-read");
        let dest = scratch.join("dest");
        std::fs::create_dir(&dest).unwrap();
        let (originals, thread) = cut_from(2, &dest, |_| {});
        let (first, mut read) = (dest.join("0.txt"), 0);
        MEANWHILE.set(Some(Box::new(move |_| {
            read += 1;
            if read == 2 {
                std::fs::write(&first, "mine").unwrap();
            }
        })));
        let ended = originals.let_go(&mut |_| {}, &AtomicBool::new(false));
        MEANWHILE.set(None);
        thread.join().unwrap();
        let went: Vec<_> = ended.went.iter().map(|receipt| receipt.slot.as_str()).collect();
        assert_eq!((went, ended.stayed, ended.lost), (vec!["1"], vec!["0.txt".to_owned()], false));
    }

    /// Stop as a Cut's originals go: those the host has been asked for go, and the copies of
    /// the others aren't read any more, however many they are. (Fault: every one was read to
    /// its end before Stop was heard.)
    #[test]
    fn a_cut_stopped_as_it_lets_go_reads_no_more_copies() {
        let scratch = crate::test_dir::TestDir::new("download-let-go-stopped");
        let dest = scratch.join("dest");
        std::fs::create_dir(&dest).unwrap();
        let (originals, thread) = cut_from(wire::LET_GO_AT_ONCE + 2, &dest, |_| {});
        let read = std::rc::Rc::new(std::cell::Cell::new(0));
        let reads = read.clone();
        MEANWHILE.set(Some(Box::new(move |_| reads.set(reads.get() + 1))));
        let stop = AtomicBool::new(false);
        let ended = originals.let_go(&mut |_| stop.store(true, Ordering::Relaxed), &stop);
        MEANWHILE.set(None);
        thread.join().unwrap();
        let stay = [0, 1].map(|n| format!("{}.txt", wire::LET_GO_AT_ONCE + n));
        assert_eq!((read.get(), ended.went.len(), ended.stayed, ended.lost), (wire::LET_GO_AT_ONCE, wire::LET_GO_AT_ONCE, stay.to_vec(), false));
    }

    /// A folder cut on a host goes only while its copy is all that was sent: with a file or a
    /// folder in it that another program replaced by something else before it was put in place,
    /// or a link made to lead elsewhere, the original stays. (Fault: only what was a file here
    /// was compared with what was sent, so an empty folder in a file's place was missed by
    /// nobody, and the file was gone.)
    #[test]
    fn a_cut_keeps_the_original_of_a_folder_that_is_not_as_it_was_sent() {
        let mut stayed = Vec::new();
        for swapped in ["", "file", "folder", "link"] {
            let scratch = crate::test_dir::TestDir::new("download-swapped");
            let dest = scratch.join("dest");
            std::fs::create_dir(&dest).unwrap();
            let ident = Some(Ident { dev: 1, ino: 1 });
            let listed = |path: &str, kind| Reply::Entry(Entry { root: 0, path: path.into(), kind, ident: ident.filter(|_| path == "trip") });
            let manifest = vec![
                listed("trip", Kind::Folder),
                listed("trip/file", Kind::File { size: 4, executable: 0 }),
                listed("trip/folder", Kind::Folder),
                listed("trip/link", Kind::Link { target: b"file".to_vec() }),
            ];
            let (stream, thread) = host(manifest, sends(&[1], b"text"), b"text");
            let what = Download { items: &[Source { ident, ..Source::at("trip") }], dest: &dest, records: &records_of(&dest), cut: true, here: false };
            // (Once it is all there, the link last, and before it has its place.)
            let mut left = !swapped.is_empty();
            let mut swap = || {
                let Some(stage) = names(&dest).into_iter().find(|name| name.starts_with(STAGE_PREFIX)) else { return };
                let staged = dest.join(stage).join("0");
                if !left || staged.join("link").symlink_metadata().is_err() {
                    return;
                }
                left = false;
                let at = staged.join(swapped);
                match swapped {
                    "folder" => std::fs::remove_dir(&at).and_then(|()| symlink("file", &at)),
                    "link" => std::fs::remove_file(&at).and_then(|()| symlink("elsewhere", &at)),
                    _ => std::fs::remove_file(&at).and_then(|()| std::fs::create_dir(&at)),
                }
                .unwrap();
            };
            let taken = take(stream, &what, |_| Choice::Stop, &Progress::default(), &mut swap, &AtomicBool::new(false)).unwrap();
            let ended = taken.originals.expect("the original can’t go").let_go(&mut |_| {}, &AtomicBool::new(false));
            thread.join().unwrap();
            assert_eq!((ended.went.len() + ended.stayed.len(), ended.lost), (1, false), "{swapped:?}");
            stayed.extend((!ended.stayed.is_empty()).then_some(swapped));
        }
        assert_eq!(stayed, ["file", "folder", "link"]);
    }

    /// A Cut's file that another program cut short or wrote to as it arrived, in sight, is not
    /// what the host sent: it is put in place as it is and its original stays. (Fault: what it
    /// was by then was all it was compared with, and the only whole one went.)
    #[test]
    fn a_cut_keeps_the_original_of_a_copy_edited_as_it_arrived() {
        for edit in ["", "TEXT", "text"] {
            let scratch = crate::test_dir::TestDir::new("download-edited");
            let dest = scratch.join("dest");
            std::fs::create_dir(&dest).unwrap();
            let arriving = dest.join("0.txt.crdownload");
            let (originals, thread) = cut_from(1, &dest, move |reply| {
                if matches!(reply, Reply::Done) {
                    let until = std::time::Instant::now() + std::time::Duration::from_secs(75);
                    while std::fs::read(&arriving).unwrap() != b"text" {
                        assert!(std::time::Instant::now() < until, "it never arrived");
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                    std::fs::write(&arriving, edit).unwrap();
                }
            });
            let ended = originals.let_go(&mut |_| {}, &AtomicBool::new(false));
            thread.join().unwrap();
            let stays = if edit == "text" { vec![] } else { vec!["0.txt".to_owned()] };
            assert_eq!((ended.went.len(), ended.stayed, ended.lost), (1 - stays.len(), stays, false), "{edit:?}");
            assert_eq!(std::fs::read_to_string(dest.join("0.txt")).unwrap(), edit);
        }
    }

    /// Stopped as its items are put in place: the one placed is said, the rest aren't
    /// placed, and nothing else is left. (Fault: Stop was heard only while bytes came, so
    /// items without any, such as links, all came after it.)
    #[test]
    fn a_download_stopped_between_items_places_no_more() {
        let scratch = crate::test_dir::TestDir::new("download-stopped");
        let dest = scratch.join("dest");
        std::fs::create_dir(&dest).unwrap();
        let link = |root, name| entry(root, name, Kind::Link { target: b"elsewhere".to_vec() });
        let watch = |stop: &AtomicBool| stop.store(dest.join("a").symlink_metadata().is_ok(), Ordering::Relaxed);
        let taken = watched(&["a", "b"], &dest, Choice::Stop, vec![link(0, "a"), link(1, "b")], vec![Reply::Done], b"", &watch).0.unwrap();
        assert_eq!((taken.placed, taken.stopped, names(&dest)), (vec![dest.join("a")], true, vec!["a".to_owned()]));
    }

    /// On a disk with no move that refuses to replace (NFS, some FUSE ones) an item is put in
    /// place all the same, and never over another: a folder with all that is in it and its
    /// permissions, and a file whose unfinished name can't be taken away. (No disk the tests
    /// have is one, so its steps are asked for by themselves. Fault: that file was said not
    /// to have come, though it had.)
    #[test]
    fn a_disk_without_a_move_that_refuses_to_replace_loses_nothing() {
        use std::os::unix::fs::PermissionsExt as _;
        let scratch = crate::test_dir::TestDir::new("download-no-move");
        let (from, to) = (scratch.join("from"), scratch.join("to"));
        std::fs::DirBuilder::new().mode(0o700).create(&from).unwrap();
        std::fs::create_dir_all(from.join("trip/day 1")).unwrap();
        std::fs::set_permissions(from.join("trip/day 1"), std::fs::Permissions::from_mode(0o750)).unwrap();
        std::fs::create_dir_all(to.join("full")).unwrap();
        std::fs::create_dir(to.join("empty")).unwrap();
        for (path, text) in [(from.join("trip/a"), "a"), (from.join("trip/day 1/b"), "b"), (from.join("film"), "film"), (to.join("full/mine"), "mine"), (to.join("note"), "mine")] {
            std::fs::write(path, text).unwrap();
        }
        let (held, dir) = (File::open(&from).unwrap(), File::open(&to).unwrap());
        let put = |name: &str, at: &str| move_new_without(&held, &c(name.as_bytes()).unwrap(), &dir, &c(at.as_bytes()).unwrap()).map_err(|e| e.kind());
        for name in ["trip", "film"] {
            for taken in ["full", "empty", "note"] {
                assert_eq!(put(name, taken), Err(io::ErrorKind::AlreadyExists), "{name} over {taken}");
            }
            assert_eq!(put(name, name), Ok(()), "{name}");
        }
        assert_eq!((names(&from), names(&to)), (vec![], ["empty", "film", "full", "note", "trip"].map(str::to_owned).to_vec()));
        assert_eq!((names(&to.join("trip")), names(&to.join("full")), names(&to.join("empty"))), (vec!["a".to_owned(), "day 1".into()], vec!["mine".to_owned()], vec![]));
        assert_eq!((names(&to.join("trip/day 1")), std::fs::metadata(to.join("trip/day 1")).unwrap().permissions().mode() & 0o777), (vec!["b".to_owned()], 0o750));

        // SAFETY: no arguments, no failure. (Root can take any name away.)
        if unsafe { libc::geteuid() } != 0 {
            std::fs::write(from.join("last"), "last").unwrap();
            std::fs::set_permissions(&from, std::fs::Permissions::from_mode(0o500)).unwrap();
            let done = put("last", "last");
            std::fs::set_permissions(&from, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!((done, std::fs::read_to_string(to.join("last")).ok().as_deref()), (Ok(()), Some("last")));
        }
    }

    /// On such a disk a folder is seen whole or not at all, and never goes into one that
    /// another program put at its name meanwhile: that stays as it is. (Faults: its items were
    /// moved in one by one, so that one a person had edited by then was deleted when a later
    /// one couldn't be; and they went into the other's folder.)
    #[test]
    fn a_folder_put_in_place_on_such_a_disk_is_whole_or_not_there() {
        use std::os::unix::fs::PermissionsExt as _;
        for (swap, file) in [(None, None), (Some(At::Kept), None), (Some(At::Kept), Some("mine")), (Some(At::Taking), Some("mine"))] {
            let scratch = crate::test_dir::TestDir::new("download-no-move-swap");
            let (from, to) = (scratch.join("from"), scratch.join("to"));
            std::fs::DirBuilder::new().mode(0o700).create(&from).unwrap();
            for dir in [from.join("trip"), to.clone()] {
                std::fs::create_dir(dir).unwrap();
            }
            for name in ["a", "b"] {
                std::fs::write(from.join("trip").join(name), name).unwrap();
            }
            let trip = to.join("trip");
            MEANWHILE.set(Some(Box::new(move |at| {
                assert_eq!(names(&trip), Vec::<String>::new(), "seen half there");
                if swap == Some(at) {
                    std::fs::remove_dir(&trip).unwrap();
                    std::fs::create_dir(&trip).unwrap();
                    // (Anyone's to read, whatever the umask is: not one the download made.)
                    std::fs::set_permissions(&trip, std::fs::Permissions::from_mode(0o755)).unwrap();
                    if let Some(file) = file {
                        std::fs::write(trip.join(file), file).unwrap();
                    }
                }
            })));
            let done = move_new_without(&File::open(&from).unwrap(), c"trip", &File::open(&to).unwrap(), c"trip").map_err(|e| e.kind());
            MEANWHILE.set(None);
            let whole = vec!["a".to_owned(), "b".to_owned()];
            if swap.is_none() {
                assert_eq!((done, names(&from), names(&to.join("trip"))), (Ok(()), vec![], whole));
            } else {
                let theirs: Vec<String> = file.map(str::to_owned).into_iter().collect();
                assert_eq!((done, names(&from.join("trip")), names(&to.join("trip"))), (Err(io::ErrorKind::AlreadyExists), whole, theirs));
            }
        }
    }

    /// A file that changed as it was read and can't be taken away again is never put in place
    /// half there: its folder isn't either.
    #[test]
    fn a_folder_with_half_a_file_in_it_is_not_put_in_place() {
        use std::os::unix::fs::PermissionsExt as _;
        let scratch = crate::test_dir::TestDir::new("download-half");
        let dest = scratch.join("dest");
        std::fs::create_dir(&dest).unwrap();
        let mode = |mode| {
            for name in names(&dest) {
                let _ = std::fs::set_permissions(dest.join(name).join("0"), std::fs::Permissions::from_mode(mode));
            }
        };
        let files = vec![Reply::File { entry: 1, size: 4 }, Reply::Changed { entry: 1 }, Reply::Done];
        let manifest = vec![entry(0, "trip", Kind::Folder), entry(0, "trip/a", Kind::File { size: 4, executable: 0 })];
        // (Once its bytes have come: nothing can be taken out of its folder from then.)
        let told = std::cell::Cell::new(0);
        let watch = |_: &AtomicBool| {
            told.set(told.get() + 1);
            if told.get() == 2 {
                mode(0o500);
            }
        };
        let said = watched(&["trip"], &dest, Choice::Stop, manifest, files, b"half", &watch).0.err();
        mode(0o700);
        assert!(!dest.join("trip").exists(), "half a file was put in place: {said:?}");
    }
}
