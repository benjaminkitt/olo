//! An item as it was, and everything in it, to be compared with what is there later. What a
//! copy, an upload or a download put in its place is taken away again only while nobody has
//! changed it, and an original goes only while it is what was sent or copied.
//!
//! A comparison alone leaves a moment between it and the act that follows. For a file,
//! [`Quiet`] closes it: held so, no program writes to it till the act is done.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt as _;
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use olo_sync::{Mutex, MutexGuard};

/// Which item one is: the device and inode of its entry (a link's own).
pub type Id = (u64, u64);
/// An item's size and times: what tells whether it changed.
pub type Stamp = [i64; 5];
/// Which item it was, its size and its times.
pub type Was = (Id, Stamp);

pub fn id_of(st: &libc::stat) -> Id {
    (st.st_dev, st.st_ino)
}

pub fn stamp(st: &libc::stat) -> Stamp {
    [st.st_size, st.st_mtime, st.st_mtime_nsec, st.st_ctime, st.st_ctime_nsec]
}

pub fn was(st: &libc::stat) -> Was {
    (id_of(st), stamp(st))
}

/// Whether `st` is that item unchanged, but for a name given to it since: a rename changes
/// an item's change time and nothing else of it. (So does an edit in place that keeps its
/// length and puts its time back: what must tell the two apart compares the change time
/// noted once it had its name, [`Tree::named`].)
pub fn same_but_name(st: &libc::stat, was: &Was) -> bool {
    id_of(st) == was.0 && stamp(st)[..3] == was.1[..3]
}

/// Name `name` of folder `dir` (held) looked at, never followed.
pub fn stat_at(dir: &impl AsRawFd, name: &CStr) -> io::Result<libc::stat> {
    // SAFETY: a plain old type, written by the call; one name in a folder held.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatat(dir.as_raw_fd(), name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } == 0 { Ok(st) } else { Err(io::Error::last_os_error()) }
}

pub(crate) fn stat_of(file: &impl AsRawFd) -> io::Result<libc::stat> {
    // SAFETY: a plain old type, written by the call; a descriptor held.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(file.as_raw_fd(), &mut st) } == 0 { Ok(st) } else { Err(io::Error::last_os_error()) }
}

pub(crate) fn open_at(dir: &impl AsRawFd, name: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
    // SAFETY: one name in a folder held; never through a link.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: just opened, ours alone.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The names in folder `dir` (held): `Interrupted` once `goes_on`, asked before each, says no.
fn names_in(dir: &OwnedFd, goes_on: &mut dyn FnMut() -> bool) -> io::Result<Vec<CString>> {
    let inside = std::fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()))?;
    let name = |entry: io::Result<std::fs::DirEntry>| {
        if goes_on() { CString::new(entry?.file_name().as_bytes()).map_err(|_| io::ErrorKind::InvalidInput.into()) } else { Err(io::ErrorKind::Interrupted.into()) }
    };
    inside.map(name).collect()
}

/// [`names_in`]: none where the person may not look at what is there.
fn names_seen(dir: &OwnedFd, goes_on: &mut dyn FnMut() -> bool) -> io::Result<Option<Vec<CString>>> {
    let shut = |e: &io::Error| e.kind() == io::ErrorKind::PermissionDenied;
    match names_in(dir, goes_on) {
        Err(e) if shut(&e) => Ok(None),
        Ok(_) if stat_at(dir, c".").is_err_and(|e| shut(&e)) => Ok(None),
        names => names.map(Some),
    }
}

/// The words of link `name` in folder `dir` (held).
fn link_at(dir: RawFd, name: &CStr) -> io::Result<Vec<u8>> {
    let mut words = vec![0u8; libc::PATH_MAX as usize];
    // SAFETY: one name in a folder held, and room for as many bytes as are said.
    let n = unsafe { libc::readlinkat(dir, name.as_ptr(), words.as_mut_ptr().cast(), words.len()) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    words.truncate(n as usize);
    Ok(words)
}

fn is_folder(st: &libc::stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFDIR
}

/// The most items [`few_written`] writes to their disk one by one.
const FEW: usize = 64;

/// Files as they were written, each open since, till their disk has them. A write that failed
/// on its way there is told on the descriptor it was made by: one opened afterwards may hear
/// nothing of it. Of more than a few none is kept, and the whole disk is written.
#[derive(Default)]
pub struct Written {
    files: Vec<File>,
    many: bool,
}

impl Written {
    pub fn add(&mut self, file: File) {
        self.many |= self.files.len() == FEW;
        if self.many { self.files.clear() } else { self.files.push(file) }
    }

    /// Each on its disk, and closed: false where there are more than a few.
    pub fn through(self) -> io::Result<bool> {
        self.files.iter().try_for_each(File::sync_all)?;
        Ok(!self.many)
    }
}

/// Items `names` of folder `dir` (held) with everything in them, their names there, and the
/// names in folders `also` (held), written to their disk, and nothing else of it. (`syncfs`
/// also waits for all that every other program has written there: beside a build, most of a
/// minute for a file of four bytes.) Whether they were: false where there are more than a
/// few, or one can't be read, and the whole disk has to be written.
pub fn few_written(dir: &impl AsRawFd, names: &[&CStr], also: &[&OwnedFd]) -> io::Result<bool> {
    fn write(dir: &impl AsRawFd, name: &CStr, left: &mut usize) -> io::Result<bool> {
        let Ok(st) = stat_at(dir, name) else { return Ok(false) };
        let Some(less) = left.checked_sub(1) else { return Ok(false) };
        *left = less;
        // (A link, or any other item with nothing in it to write, is its name.)
        if !is_folder(&st) && st.st_mode & libc::S_IFMT != libc::S_IFREG {
            return Ok(true);
        }
        let Ok(item) = open_at(dir, name, libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOCTTY) else { return Ok(false) };
        if is_folder(&st) {
            let Ok(inside) = names_in(&item, &mut || true) else { return Ok(false) };
            for name in &inside {
                if !write(&item, name, left)? {
                    return Ok(false);
                }
            }
        }
        File::from(item).sync_all()?;
        Ok(true)
    }
    let mut left = FEW;
    for name in names {
        if !write(dir, name, &mut left)? {
            return Ok(false);
        }
    }
    let folder = |dir: RawFd| open_at(&dir, c".", libc::O_RDONLY | libc::O_DIRECTORY);
    for dir in std::iter::once(dir.as_raw_fd()).chain(also.iter().map(|dir| dir.as_raw_fd())) {
        let Ok(dir) = folder(dir) else { return Ok(false) };
        File::from(dir).sync_all()?;
    }
    Ok(true)
}

/// An item and everything in it, each by its path (the item's own first, whatever it is
/// called here).
#[derive(Default)]
pub struct Tree {
    items: BTreeMap<Vec<u8>, Was>,
    /// The folders among them that couldn't be looked into ([`Tree::saw`]).
    shut: BTreeSet<Vec<u8>>,
    /// The item is a file whose change time was noted ([`Tree::named`]) with nothing to keep
    /// a program from writing to it meanwhile.
    unsure: bool,
}

/// Asked of each item as a [`Tree`] is made: its path, the folder it is in and its name there,
/// and what it is. False ends that.
type Each<'a> = &'a mut dyn FnMut(&[u8], RawFd, &CStr, &libc::stat) -> io::Result<bool>;

/// The deepest a [`Tree`] goes: with a folder nested deeper there is none (`EOVERFLOW`; each
/// level holds a descriptor).
const MAX_DEPTH: usize = 256;

/// What an item is, as [`Tree::read`] asks about it: a file to be read, a link by its words.
pub enum Item {
    Folder,
    File(File),
    Link(Vec<u8>),
    Other,
}

impl Tree {
    /// Item `name` of folder `dir` (held) as it is now.
    pub fn of(dir: &impl AsRawFd, name: &CStr) -> io::Result<Tree> {
        Ok(Tree::of_while(dir, name, &mut || true)?.unwrap_or_default())
    }

    /// [`Tree::of`], for as long as `goes_on` says so at each item: none where it ended
    /// (`Interrupted` among a folder's names). What is in a folder that can't be read is left out
    /// ([`Tree::saw`]).
    pub fn of_while(dir: &impl AsRawFd, name: &CStr, goes_on: &mut dyn FnMut() -> bool) -> io::Result<Option<Tree>> {
        let mut tree = Tree::default();
        let whole = tree.take(dir.as_raw_fd(), name, Vec::new(), goes_on, &mut |_, _, _, _| Ok(true))?;
        Ok(whole.then_some(tree))
    }

    /// [`Tree::of`], `is` asked whether each item in it (told its path) is what it should be.
    /// None where one isn't, or is written to meanwhile.
    pub fn read(dir: &impl AsRawFd, name: &CStr, is: &mut dyn FnMut(&[u8], Item) -> io::Result<bool>) -> io::Result<Option<Tree>> {
        let mut tree = Tree::default();
        let whole = tree.take(dir.as_raw_fd(), name, Vec::new(), &mut || true, &mut |path, dir, name, st| {
            let same = || stat_at(&dir, name).is_ok_and(|now| was(&now) == was(st));
            match st.st_mode & libc::S_IFMT {
                libc::S_IFDIR => is(path, Item::Folder),
                libc::S_IFLNK => Ok(is(path, Item::Link(link_at(dir, name)?))? && same()),
                libc::S_IFREG => {
                    let Ok(_quiet) = Quiet::of(&dir, name) else { return Ok(false) };
                    let file = open_at(&dir, name, libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOCTTY)?;
                    Ok(same() && is(path, Item::File(File::from(file)))? && same())
                }
                _ => is(path, Item::Other),
            }
        })?;
        Ok(whole.then_some(tree))
    }

    fn take(&mut self, dir: RawFd, name: &CStr, path: Vec<u8>, goes_on: &mut dyn FnMut() -> bool, each: Each) -> io::Result<bool> {
        let st = stat_at(&dir, name)?;
        self.items.insert(path.clone(), was(&st));
        if !goes_on() || !each(&path, dir, name, &st)? {
            return Ok(false);
        }
        if !is_folder(&st) {
            return Ok(true);
        }
        if path.iter().filter(|&&b| b == b'/').count() >= MAX_DEPTH {
            return Err(io::Error::from_raw_os_error(libc::EOVERFLOW));
        }
        let sub = open_at(&dir, name, libc::O_PATH | libc::O_DIRECTORY)?;
        let names = names_seen(&sub, goes_on)?;
        if names.is_none() {
            self.shut.insert(path.clone());
        }
        for child in names.into_iter().flatten() {
            if !self.take(sub.as_raw_fd(), &child, below(&path, child.to_bytes()), goes_on, each)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn insert(&mut self, path: Vec<u8>, item: Was) {
        self.items.insert(path, item);
    }

    /// How many items it is, with what is in it.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn get(&self, path: &[u8]) -> Option<&Was> {
        self.items.get(path)
    }

    /// Whether what is in the folder at `path` was seen as this was made. Where it wasn't,
    /// nothing is known of it: that the folder itself hasn't changed only says that nothing
    /// came into it or left it since, not that nothing there was written to.
    pub fn saw(&self, path: &[u8]) -> bool {
        !self.shut.contains(path)
    }

    /// Whether what is at `path` hasn't been written to while it compares the same. Where it
    /// may have been, only reading it says.
    pub fn is_sure(&self, path: &[u8]) -> bool {
        !self.unsure || self.items.first_key_value().is_none_or(|(root, _)| root != path)
    }

    /// The item itself: the first of what is in it.
    pub fn root(&self) -> Option<&Was> {
        self.items.first_key_value().map(|(_, was)| was)
    }

    /// The item, `name` in folder `dir` (both held: `quiet`, as [`Quiet::of`] had it), given its
    /// name in folder `to` by `rename`, and its change time there noted: from here on it is
    /// compared whole. Where it wasn't what it was before that, or isn't by then, or a program
    /// has written to it or asked to (a file is held till its change time is known), nothing is
    /// noted and it compares as changed. A file that couldn't be held is noted all the same
    /// ([`Tree::is_sure`]).
    pub fn named(&mut self, quiet: io::Result<Option<Quiet>>, (dir, name): (&impl AsRawFd, &CStr), to: (&impl AsRawFd, &CStr), rename: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let same = quiet.is_ok() && stat_at(dir, name).is_ok_and(|st| self.root().is_some_and(|root| was(&st) == *root));
        rename()?;
        if same
            && let Some(mut root) = self.items.first_entry()
            && let Ok(st) = stat_at(to.0, to.1)
            && same_but_name(&st, root.get())
            && let Ok(quiet) = quiet
            && quiet.as_ref().is_none_or(Quiet::unbroken)
        {
            root.get_mut().1 = stamp(&st);
            self.unsure = quiet.is_none() && st.st_mode & libc::S_IFMT == libc::S_IFREG;
        }
        Ok(())
    }

    /// Whether item `name` of folder `dir` (held) is this, everything in it the same and
    /// nothing more: `renamed` where it was given another name since. `goes_on` is asked at
    /// every item looked at: once it says no, this does too.
    pub fn still(&self, dir: &impl AsRawFd, name: &CStr, renamed: bool, goes_on: &mut dyn FnMut() -> bool) -> bool {
        self.compare(dir, name, renamed, goes_on).unwrap_or(false)
    }

    /// [`Tree::still`], or why that can't be said: something there can't be looked at, or
    /// `goes_on` ended it among a folder's names (`Interrupted`).
    pub fn compare(&self, dir: &impl AsRawFd, name: &CStr, renamed: bool, goes_on: &mut dyn FnMut() -> bool) -> io::Result<bool> {
        let Some(root) = self.items.first_key_value().map(|(path, _)| path.clone()) else { return Ok(false) };
        let mut seen = 0;
        Ok(self.same(dir, name, root, renamed, &mut seen, goes_on)? && seen == self.items.len())
    }

    fn same(&self, dir: &impl AsRawFd, name: &CStr, path: Vec<u8>, renamed: bool, seen: &mut usize, goes_on: &mut dyn FnMut() -> bool) -> io::Result<bool> {
        if !goes_on() {
            return Ok(false);
        }
        let Some(st) = if_there(stat_at(dir, name))? else { return Ok(false) };
        if !self.items.get(&path).is_some_and(|item| if renamed { same_but_name(&st, item) } else { *item == was(&st) }) {
            return Ok(false);
        }
        *seen += 1;
        if !is_folder(&st) {
            return Ok(true);
        }
        let Some(sub) = if_there(open_at(dir, name, libc::O_PATH | libc::O_DIRECTORY))? else { return Ok(false) };
        if id_of(&stat_of(&sub)?) != id_of(&st) {
            return Ok(false);
        }
        // (One not seen before has nothing to compare.)
        let names = names_seen(&sub, goes_on)?;
        if names.is_some() != self.saw(&path) {
            return Ok(false);
        }
        for child in names.into_iter().flatten() {
            if !self.same(&sub, &child, below(&path, child.to_bytes()), false, seen, goes_on)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Where what this has at `path` is, of item `name` of folder `dir` (held): the folder it is
    /// in, held, and its name there. Never through a link, nor through another folder than those
    /// this has on the way (`ESTALE`).
    pub fn inside(&self, dir: &OwnedFd, name: &CStr, path: &[u8]) -> io::Result<(OwnedFd, CString)> {
        let mut at = (dir.try_clone()?, name.to_owned());
        for (end, _) in path.iter().enumerate().filter(|(_, b)| **b == b'/') {
            let folder = open_at(&at.0, &at.1, libc::O_PATH | libc::O_DIRECTORY)?;
            let id = id_of(&stat_of(&folder)?);
            if self.get(&path[..end]).is_none_or(|was| was.0 != id) {
                return Err(io::Error::from_raw_os_error(libc::ESTALE));
            }
            let child = path[end + 1..].split(|&b| b == b'/').next().unwrap_or_default();
            at = (folder, CString::new(child)?);
        }
        Ok(at)
    }
}

/// What was `asked` of an item: none where it isn't there any more, or something else is.
pub fn if_there<T>(asked: io::Result<T>) -> io::Result<Option<T>> {
    match asked {
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => Ok(None),
        asked => asked.map(Some),
    }
}

fn below(path: &[u8], child: &[u8]) -> Vec<u8> {
    [path, b"/", child].concat()
}

/// A file held so that nothing is written to it meanwhile: a read lease on it. A program
/// that opens it to write, or cuts it short, waits till this is dropped, and
/// [`Quiet::unbroken`] says so. It is for the moment of a check and the act after it: the
/// kernel lets that program go on by itself after 45 seconds.
pub struct Quiet(OwnedFd);

/// What `fcntl` calls the signal a lease's end is told by (the `libc` crate has no name for
/// it).
const F_SETSIG: libc::c_int = 10;

/// A lease of `kind` on `file`, told by a signal that does nothing to a program that is
/// running: the usual one, SIGIO, ends it.
fn lease(file: &impl AsRawFd, kind: libc::c_int) -> io::Result<()> {
    // SAFETY: a descriptor of ours.
    let had = unsafe { libc::fcntl(file.as_raw_fd(), F_SETSIG, libc::SIGCONT) == 0 && libc::fcntl(file.as_raw_fd(), libc::F_SETLEASE, kind) == 0 };
    if had { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// The programs this one is starting. Until it runs, such a program is a copy of this one
/// with all this one had open, so a file written and closed here a moment ago is still open
/// to write in it. It has `open` too: once that is closed here, `ran` hangs up when the last
/// program started till then runs.
struct Starts {
    open: io::PipeWriter,
    ran: Arc<io::PipeReader>,
    /// Those of earlier waits whose programs may not run yet.
    before: Vec<Arc<io::PipeReader>>,
}

static STARTS: Mutex<Option<Starts>> = Mutex::new(None);

/// The longest a program being started is waited for.
const START: Duration = Duration::from_secs(5);
/// Between two tries to hold a file.
const AGAIN: Duration = Duration::from_millis(5);

fn starts() -> MutexGuard<'static, Option<Starts>> {
    STARTS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Programs started from here on are known until they run ([`Quiet::of`] waits for them): to
/// be called before anything is written that is to be held.
pub fn watch_starts() {
    let mut starts = starts();
    if starts.is_none() {
        *starts = io::pipe().ok().map(|(ran, open)| Starts { open, ran: Arc::new(ran), before: Vec::new() });
    }
}

/// Every program being started now runs, or has been waited for for [`START`].
fn wait_for_starts() {
    let waited = {
        let mut starts = starts();
        let (Some(now), Ok((ran, open))) = (starts.as_mut(), io::pipe()) else { return };
        now.before.retain(|ran| !hung_up(ran, Duration::ZERO));
        now.open = open;
        now.before.push(std::mem::replace(&mut now.ran, Arc::new(ran)));
        now.before.clone()
    };
    let until = Instant::now() + START;
    for ran in waited {
        hung_up(&ran, until.saturating_duration_since(Instant::now()));
    }
}

/// Whether nobody has the other end of `pipe` any more, waited for for `most`.
fn hung_up(pipe: &io::PipeReader, most: Duration) -> bool {
    let until = Instant::now() + most;
    loop {
        let mut fd = libc::pollfd { fd: pipe.as_raw_fd(), events: 0, revents: 0 };
        let left = until.saturating_duration_since(Instant::now()).as_millis() as libc::c_int;
        // SAFETY: one descriptor of ours, and its answer.
        match unsafe { libc::poll(&mut fd, 1, left) } {
            0 => return false,
            -1 if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
            n => return n > 0,
        }
    }
}

/// A file locked until this is dropped, by this program alone or together with others. It is
/// unlocked then, and not only closed: a program being started has it open too until it runs, and
/// would keep the lock.
pub struct Locked(File);

impl Locked {
    /// Locked by this alone: `WouldBlock` where another has a lock on it.
    pub fn new(file: File) -> io::Result<Locked> {
        Locked::by(file, libc::LOCK_EX)
    }

    /// Locked together with others that do the same: `WouldBlock` where one has it alone.
    pub fn shared(file: File) -> io::Result<Locked> {
        Locked::by(file, libc::LOCK_SH)
    }

    fn by(file: File, how: libc::c_int) -> io::Result<Locked> {
        #[cfg(test)]
        crate::file::tests::before(crate::file::tests::Call::Lock)?;
        // SAFETY: a descriptor of ours.
        if unsafe { libc::flock(file.as_raw_fd(), how | libc::LOCK_NB) } == 0 { Ok(Locked(file)) } else { Err(io::Error::last_os_error()) }
    }
}

impl std::ops::Deref for Locked {
    type Target = File;
    fn deref(&self) -> &File {
        &self.0
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        // SAFETY: a descriptor of ours.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// New file `file` held while it is written, or until it is closed: a program that opens it
/// waits, for 45 seconds at most. `WouldBlock` where another has it open already, false on a
/// disk that holds none.
pub fn hold_new(file: &File) -> io::Result<bool> {
    match lease(file, libc::F_WRLCK) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Err(e),
        Err(_) => Ok(false),
    }
}

/// New file `file`, `held` by [`hold_new`], written and let go of: whether nobody else has
/// asked to write to it by then.
pub fn written_alone(file: &File, held: bool) -> bool {
    // SAFETY: a descriptor of ours.
    !held || unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLEASE) != libc::F_UNLCK && libc::fcntl(file.as_raw_fd(), libc::F_SETLEASE, libc::F_UNLCK) == 0 }
}

impl Quiet {
    /// File `name` of folder `dir` (held), held: `WouldBlock` where a program has it open to
    /// write. None where it isn't a file, isn't the person's to hold or to read, or is on a
    /// disk that can't (NFS, most FUSE ones): then a comparison is all there is.
    pub fn of(dir: &impl AsRawFd, name: &CStr) -> io::Result<Option<Quiet>> {
        if stat_at(dir, name)?.st_mode & libc::S_IFMT != libc::S_IFREG {
            return Ok(None);
        }
        let Ok(file) = open_at(dir, name, libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOCTTY) else { return Ok(None) };
        // (One written and closed here can be open in a program being started. That is waited
        // for, and up to a second more: as it runs, the kernel closes what it had one by one,
        // in an order of its own. A file that hasn't changed lately isn't one of those.)
        let lately = stat_of(&file).is_ok_and(|st| SystemTime::UNIX_EPOCH.elapsed().is_ok_and(|now| now.as_secs().abs_diff(st.st_ctime as u64) <= START.as_secs()));
        let (mut starting, mut again) = (true, if lately { 200 } else { 3 });
        loop {
            match lease(&file, libc::F_RDLCK) {
                Ok(()) => return Ok(Some(Quiet(file))),
                Err(e) if e.kind() != io::ErrorKind::WouldBlock => return Ok(None),
                Err(_) if std::mem::take(&mut starting) => wait_for_starts(),
                Err(e) if again == 0 => return Err(e),
                Err(_) => {
                    again -= 1;
                    std::thread::sleep(AGAIN);
                }
            }
        }
    }

    /// Whether no program has asked to write to it since it was held.
    pub fn unbroken(&self) -> bool {
        // SAFETY: a descriptor of ours.
        unsafe { libc::fcntl(self.0.as_raw_fd(), libc::F_GETLEASE) == libc::F_RDLCK }
    }

    /// The file as it is now, whatever its name is.
    pub fn stat(&self) -> io::Result<libc::stat> {
        stat_of(&self.0)
    }
}

impl Drop for Quiet {
    /// It is let go of, and not only closed: a program being started has it open too until it
    /// runs, and whoever waits to write to the file would wait for that.
    fn drop(&mut self) {
        // SAFETY: a descriptor of ours.
        unsafe { libc::fcntl(self.0.as_raw_fd(), libc::F_SETLEASE, libc::F_UNLCK) };
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::os::unix::process::CommandExt as _;

    use super::*;

    /// A program that is being started, with all this process has open, until the pipe's writer
    /// is written to.
    fn being_started() -> (io::PipeWriter, std::thread::JoinHandle<io::Result<std::process::ExitStatus>>) {
        let ((mut copied, copy), (gate, runs)) = (io::pipe().unwrap(), io::pipe().unwrap());
        let starting = std::thread::spawn(move || {
            let mut program = std::process::Command::new("/bin/true");
            // SAFETY: between fork and exec, system calls alone.
            unsafe { program.pre_exec(move || (&copy).write_all(&[1]).and_then(|()| (&gate).read_exact(&mut [0]))) };
            program.status()
        });
        copied.read_exact(&mut [0]).unwrap();
        (runs, starting)
    }

    /// A file let go of can be written to at once, though a program is being started, which has
    /// it held too until it runs. (Fault: whoever wrote to it waited for that program.)
    #[test]
    fn a_file_let_go_of_can_be_written_to_while_a_program_is_being_started() {
        watch_starts();
        let dir = crate::test_dir::new("kept-");
        std::fs::write(dir.path().join("note"), "note").unwrap();
        let held = Quiet::of(&File::open(dir.path()).unwrap(), c"note").unwrap();
        let (mut runs, starting) = being_started();
        let held = held.map(drop);
        let written = std::fs::OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(dir.path().join("note"));
        runs.write_all(&[1]).unwrap();
        starting.join().unwrap().unwrap();
        assert!(held.is_some() && written.is_ok(), "{written:?}");
    }

    /// A file written and closed here is held though a program is being started, which has it
    /// open to write until it runs, however long that takes. (Fault: it was refused after
    /// 15 ms, so on a busy host a failed upload left a file it had put in place, and Empty
    /// Trash left items in the Trash.)
    #[test]
    fn a_file_written_here_is_held_once_a_program_being_started_runs() {
        watch_starts();
        let dir = crate::test_dir::new("kept-");
        let file = File::create(dir.path().join("note")).unwrap();
        let (mut runs, starting) = being_started();
        drop(file);
        let folder = File::open(dir.path()).unwrap();
        let holding = std::thread::spawn(move || Quiet::of(&folder, c"note"));
        let guard = Instant::now() + Duration::from_secs(75);
        while !holding.is_finished() && starts().as_ref().unwrap().before.is_empty() {
            assert!(Instant::now() < guard, "the file was neither held nor refused");
            std::thread::sleep(Duration::from_millis(1));
        }
        let refused = holding.is_finished();
        runs.write_all(&[1]).unwrap();
        let held = holding.join().unwrap();
        starting.join().unwrap().unwrap();
        assert!(!refused && held.is_ok_and(|held| held.is_some()), "refused while the program was being started");
    }
}
