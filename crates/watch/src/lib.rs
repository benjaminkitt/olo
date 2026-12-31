//! Follow files and folders as they change, from the kernel's events
//! (inotify), never by looking again on a timer: whatever shows what is
//! on disk (a folder's items, a document, a state file another program
//! writes, the list of agent screens) changes the moment the disk does.
//! One thread serves the whole app; it sleeps in `poll` until the kernel
//! or a new watch wakes it, and gathers a burst of events (a big copy, an
//! editor's save) for a few milliseconds into one call.
//!
//! [`watch`] follows paths, files or folders, whether or not they exist
//! yet: a file saved by renaming another over it (as editors do), a
//! folder deleted and made again, one whose parent appears later. A path
//! that's there is watched itself (a file's writes and its own going or
//! being replaced: renamed over, its link count drops; a folder's items
//! and its own going), never its folder: a watch of a folder wakes for
//! every change in it, and the runtime folder changes several times a
//! second (Token Manager's meters, the supervisor's state), each a wake for
//! nothing (2026-11-15: Deskbar woke 1 to 3 times a second idle so). A
//! path that isn't is watched for in the nearest folder above it that
//! is, until it comes. (A folder above one that's there renamed isn't
//! seen, as one further up never was.) A link is heard when it's
//! pointed at another file and when the file it names comes or goes
//! (one link deep): from the link's folder and, while it names nothing,
//! from the nearest folder there on the way to that file. Paths are
//! watched as given, so a relative one has no folder above it to watch
//! for it coming, and neither does a link named by one: a caller makes
//! its paths absolute (`std::path::absolute`). Dropping the [`Watch`]
//! stops it. Tracker keeps its own watcher
//! (`crates/folder-view/src/watch.rs`), which also reads what changed for its
//! windows.
//!
//! What a change costs follows the change, not how much is followed (the
//! command palette follows every folder of a home, ~37,000): a folder
//! that comes or goes has the paths at and under it looked at again (the
//! paths are kept in order, so those are a range), each folder watched is
//! counted by the paths that want it, and a path's call is found from the
//! paths touched. A [`Watch`] grows and shrinks by what changed in it
//! ([`Watch::add`], [`Watch::remove`]); [`Watch::set`] looks only at what
//! differs from what it followed.

mod saves;
pub use saves::follow_saves;

use olo_sync::Mutex;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::{CString, OsStr},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

/// How long a burst of events is gathered before it is handed on.
const GATHER: Duration = Duration::from_millis(25);

/// Events that say a file's contents changed, or that it went or was
/// replaced (its link count dropping: a rename over it).
const FILE_MASK: u32 = libc::IN_MODIFY | libc::IN_ATTRIB | libc::IN_CLOSE_WRITE | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF;

const ENTRY_CHANGES: u32 = libc::IN_CREATE | libc::IN_DELETE | libc::IN_MOVED_FROM | libc::IN_MOVED_TO;

/// Events that say a folder's items (or a file's contents) changed.
const MASK: u32 = ENTRY_CHANGES | libc::IN_MODIFY | libc::IN_ATTRIB | libc::IN_CLOSE_WRITE | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_ONLYDIR | libc::IN_EXCL_UNLINK;

/// A missing path can appear when a name or permissions change. Writes
/// to other files in the same folder needn't wake the reader.
const WAITING: u32 = MASK & !(libc::IN_MODIFY | libc::IN_CLOSE_WRITE);

type Changed = Arc<dyn Fn(&[PathBuf]) + Send + Sync>;

/// Paths being followed; stops when dropped (but for a call on its way
/// then, [`watch`]).
pub struct Watch {
    id: u64,
    parents: bool,
}

impl Watch {
    /// Follow `paths` from now on instead (a file panel gone to another
    /// folder). Only what differs from before is looked at.
    pub fn set(&self, paths: impl IntoIterator<Item = PathBuf>) {
        let new = Places::of(paths);
        self.change(|st, id| {
            let Some(w) = st.watchers.get_mut(&id) else { return };
            let old = std::mem::replace(&mut w.paths, new);
            let (old, new) = (&old, &st.watchers[&id].paths);
            let gone: Vec<PathBuf> = old.list.iter().filter(|p| !new.at.contains_key(*p)).cloned().collect();
            let came: Vec<PathBuf> = new.list.iter().filter(|p| !old.at.contains_key(*p)).cloned().collect();
            for p in &came {
                st.follow(p, self.parents);
            }
            for p in &gone {
                st.unfollow(p, self.parents);
            }
        });
    }

    /// Follow `paths` too.
    pub fn add(&self, paths: impl IntoIterator<Item = PathBuf>) {
        let paths: Vec<PathBuf> = paths.into_iter().collect();
        self.change(|st, id| {
            for p in paths {
                let Some(w) = st.watchers.get_mut(&id) else { return };
                if w.paths.push(&p) {
                    st.follow(&p, self.parents);
                }
            }
        });
    }

    /// Whether `path` is covered by kernel watches: followed by this
    /// watcher now, and all it needs watched is (`State::covered`), as
    /// its followers were last told, so a change of it comes as a call.
    /// False when the kernel refused a watch (a directory that can't be
    /// read, or all watches in use), which [`watch`] cannot tell by
    /// returning `None`.
    pub fn covers(&self, path: &Path) -> bool {
        let Some(s) = service() else { return false };
        let st = s.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(w) = st.watchers.get(&self.id) else { return false };
        if !w.paths.at.contains_key(path) {
            return false;
        }
        let covered = |p: &Path| st.paths.get(p).is_some_and(|f| f.told.covered);
        covered(path) && (!self.parents || path.parent().is_none_or(covered))
    }

    /// Those of `paths` with no kernel watch of their own: the kernel refused it (every
    /// watch in use, a folder that can't be read), or nothing is there. Something new in
    /// such a folder isn't told, though [`Watch::covers`] counts the watch on the folder
    /// above, which says when it comes or goes.
    pub fn unwatched<'a>(&self, paths: impl IntoIterator<Item = &'a PathBuf>) -> Vec<PathBuf> {
        let mut paths = paths.into_iter();
        let Some(s) = service() else { return paths.cloned().collect() };
        let st = s.state.lock().unwrap_or_else(|e| e.into_inner());
        paths.by_ref().filter(|p| st.dirs.get(*p).is_none_or(|dir| dir.wd.is_none())).cloned().collect()
    }

    /// Follow `paths` no more.
    pub fn remove(&self, paths: impl IntoIterator<Item = PathBuf>) {
        let paths: Vec<PathBuf> = paths.into_iter().collect();
        self.change(|st, id| {
            for p in paths {
                let Some(w) = st.watchers.get_mut(&id) else { return };
                if w.paths.take(&p) {
                    st.unfollow(&p, self.parents);
                }
            }
        });
    }

    /// Runs `f` under the lock. The caller's paths are gone through
    /// before it: an iterator of theirs that ended another watch, whose
    /// drop takes the lock, would wait for ever.
    fn change(&self, f: impl FnOnce(&mut State, u64)) {
        let Some(s) = service() else { return };
        let mut st = s.state.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut st, self.id);
        drop(st);
        s.wake();
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let Some(s) = service() else { return };
        let mut st = s.state.lock().unwrap_or_else(|e| e.into_inner());
        let gone = st.watchers.remove(&self.id);
        for p in gone.iter().flat_map(|w| &w.paths.list) {
            st.unfollow(p, self.parents);
        }
        // (The lock is let go before the call is dropped: a call may own
        // another watch, whose own drop takes the lock, and the program
        // hung.)
        let pending = st.owed();
        drop(st);
        if pending {
            s.wake();
        }
        drop(gone);
    }
}

/// Call `changed` (on the watch thread: keep it short, such as a message
/// to the app) with those of `paths` that changed, whenever any do: a
/// file written, replaced, made or removed, a folder's items coming,
/// going or changing; for a folder, the items in it that changed come
/// too (after it), so a caller can pass over what isn't its business. A
/// folder that comes alone is to be looked at whole: it came, went or was
/// made again, or the kernel lost count of what changed.
/// A call on its way as the [`Watch`] is dropped still comes, once, just
/// after. A `changed` that panics is reported as any panic is, and the
/// program's other watches are still told. None if the kernel has no
/// inotify to give.
pub fn watch(paths: impl IntoIterator<Item = PathBuf>, changed: impl Fn(&[PathBuf]) + Send + Sync + 'static) -> Option<Watch> {
    watch_with(paths, None, false, Arc::new(changed))
}

/// Have `read` read `paths` now, before this returns, and those of them that
/// change whenever they do, as [`watch`] says it. They are watched from
/// before the first read, so what is written meanwhile isn't missed; and one
/// read is made at a time, so what `read` passed on last is what it read
/// last. None if they can't be watched: read once then.
pub fn follow(paths: impl IntoIterator<Item = PathBuf>, read: impl Fn(&[PathBuf]) + Send + Sync + 'static) -> Option<Watch> {
    follow_with(paths, false, read)
}

/// Like [`follow`] for a few files. Also notice when their parent folder
/// moves away with its files still in it. Only changes to the requested
/// files and their parents reach the caller. Keep the directory itself
/// out of `paths` so the watch can skip writes to other files. A link
/// or an inaccessible file can still need a directory's content events.
pub fn follow_files(paths: impl IntoIterator<Item = PathBuf>, read: impl Fn(&[PathBuf]) + Send + Sync + 'static) -> Option<Watch> {
    follow_with(paths, true, read)
}

fn follow_with(paths: impl IntoIterator<Item = PathBuf>, parents: bool, read: impl Fn(&[PathBuf]) + Send + Sync + 'static) -> Option<Watch> {
    let paths: Vec<PathBuf> = paths.into_iter().collect();
    let one = Mutex::new(());
    let read = Arc::new(move |changed: &[PathBuf]| {
        let _one = one.lock().unwrap_or_else(|e| e.into_inner());
        read(changed);
    });
    let watch = watch_with(paths.iter().cloned(), None, parents, read.clone());
    read(&paths);
    watch
}

/// Follow directories for entries appearing, disappearing or changing names.
/// A write to one of `content_files` (such as a file of ignore rules) also
/// reports its directory. A lost event reports every watched directory.
pub fn watch_dir_entries(paths: impl IntoIterator<Item = PathBuf>, content_files: &'static [&'static str], changed: impl Fn(&[PathBuf]) + Send + Sync + 'static) -> Option<Watch> {
    watch_with(paths, Some(content_files), false, Arc::new(changed))
}

fn watch_with(paths: impl IntoIterator<Item = PathBuf>, entry_files: Option<&'static [&'static str]>, parents: bool, changed: Changed) -> Option<Watch> {
    let s = service()?;
    // (Before the lock, as in `Watch::change`.)
    let paths = Places::of(paths);
    let mut st = s.state.lock().unwrap_or_else(|e| e.into_inner());
    st.next += 1;
    let id = st.next;
    for p in &paths.list {
        st.follow(p, parents);
    }
    st.watchers.insert(id, Watcher { paths, changed, entry_files, parents });
    drop(st);
    s.wake();
    Some(Watch { id, parents })
}

/// Removing a path can move another into its slot. Keep the order
/// callers gave us separately so removal stays constant time.
#[derive(Default)]
struct Places {
    list: Vec<PathBuf>,
    /// Each path's delivery order and current slot in `list`.
    at: HashMap<PathBuf, (u64, usize)>,
    next: u64,
}

impl Places {
    fn of(paths: impl IntoIterator<Item = PathBuf>) -> Places {
        let mut places = Places::default();
        for p in paths {
            places.push(&p);
        }
        places
    }

    /// False if it's there already.
    fn push(&mut self, p: &Path) -> bool {
        if self.at.contains_key(p) {
            return false;
        }
        self.at.insert(p.to_owned(), (self.next, self.list.len()));
        self.next += 1;
        self.list.push(p.to_owned());
        true
    }

    /// False if it wasn't there.
    fn take(&mut self, p: &Path) -> bool {
        let Some((_, i)) = self.at.remove(p) else { return false };
        self.list.swap_remove(i);
        if let Some(moved) = self.list.get(i) {
            self.at.get_mut(moved).unwrap().1 = i;
        }
        true
    }
}

struct Watcher {
    paths: Places,
    parents: bool,
    entry_files: Option<&'static [&'static str]>,
    changed: Changed,
}

/// A path followed, by one watcher or more.
struct Followed {
    users: usize,
    /// How many users follow this folder only for the files under it.
    parents: usize,
    /// Whether the current placement requests content events.
    writes: bool,
    told: Told,
    /// What's watched for it: itself while it's there (a file or a
    /// folder); while it isn't, the nearest folder above it that is (for
    /// it coming). For a link, its folder too, and while it names
    /// nothing, the folder above what it names.
    dirs: [Option<PathBuf>; 2],
    /// What it names, where it's a link (one link, not a link's link).
    target: Option<PathBuf>,
}

/// What a path's followers were last told of it. It is set as the path
/// is first followed, and changed only by `State::again`, whose change
/// they're told of. (A change made unseen, worked out again at a look,
/// was never told: by then a watch it had may be lost already, or what
/// it named moved, so it read as never covered.)
#[derive(Clone, Copy, PartialEq)]
struct Told {
    /// Whether it was there.
    there: bool,
    /// Whether it was covered (`State::covered`): what `Watch::covers`
    /// says.
    covered: bool,
    /// The watches that heard it, in the order of `Followed::dirs`; none
    /// while it wasn't there. If another watch hears it now, that is a
    /// change to tell: what the old one had heard, and wasn't read yet,
    /// names nothing once it's let go. (A file written while its folder
    /// heard it by name went untold when the folder was then swapped.)
    /// The kernel gives each watch a number of its own.
    heard_by: [Option<i32>; 2],
}

#[cfg(test)]
thread_local! {
    /// What a test has happen on this thread between the look at a path that isn't there and
    /// the watch of the folder above it: another program making it just then.
    static MEANWHILE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

/// The nearest folder above `p` that's there.
fn above(p: &Path) -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(act) = MEANWHILE.take() {
        act();
    }
    let mut up = p.parent();
    while let Some(d) = up {
        if d.is_dir() {
            return Some(d.to_owned());
        }
        up = d.parent();
    }
    None
}

/// Whether a path is there, what to watch for it, and what it names.
type Look = (bool, [Option<PathBuf>; 2], Option<PathBuf>);

/// When a test changes what a path names, as another program might just
/// then ([`BETWEEN`]).
#[cfg(test)]
#[derive(PartialEq)]
enum When {
    /// After the first look at the path followed.
    Looked,
    /// After the watch for this path is wanted, as the path followed is.
    Wanted(PathBuf),
    /// While the path's watch is made: its file found, not yet watched.
    Watching,
}

/// What a test does once while a path is followed or watched: the path,
/// when, and what.
#[cfg(test)]
type Between = Vec<(PathBuf, When, Box<dyn FnOnce()>)>;

#[cfg(test)]
thread_local! {
    /// A path is followed on the thread that asks (`watch`), so these are
    /// the test's own, and end with it.
    static BETWEEN: std::cell::RefCell<Between> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Runs what a test set for `p` at `when` ([`BETWEEN`]).
#[cfg(test)]
fn step(p: &Path, when: When) {
    let set = BETWEEN.with_borrow_mut(|b| b.iter().position(|(on, at, _)| on == p && *at == when).map(|i| b.remove(i).2));
    if let Some(f) = set {
        f();
    }
}

/// Whether `p` is there, what to watch for it, and what it names if it's
/// a link: itself (the file a link names), and for a link its folder
/// too, which hears the link pointed at another file; a link that names
/// nothing for now, the folder above what it names too, which hears that
/// come (logrotate's `app.log -> current`, `current` moved away and made
/// again). (A watch made through a link is on the file it named then,
/// which nothing changed, and from the link's folder the file it names
/// came under another name: both went unheard.)
fn look(p: &Path) -> Look {
    let target = std::fs::read_link(p).ok().map(|t| p.parent().map_or_else(|| t.clone(), |d| d.join(&t)));
    let there = std::fs::metadata(p).is_ok();
    let dirs = match (&target, there) {
        (None, true) => [Some(p.to_owned()), None],
        (Some(_), true) => [Some(p.to_owned()), above(p)],
        (Some(t), false) => {
            let up = above(p);
            [above(t).filter(|d| Some(d) != up.as_ref()), up]
        }
        (None, false) => [None, above(p)],
    };
    (there, dirs, target)
}

/// The file `p` names now: its device and inode (0s if none). (The
/// inode alone is another file's on another file system: a link moved
/// between two such kept the watch on the first.)
fn inode(p: &Path) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(p).map_or((0, 0), |m| (m.dev(), m.ino()))
}

/// A file or folder watched: its watch (None while it can't be: gone, or
/// the kernel refused), which one that watches, and how many paths want
/// it.
struct Dir {
    wd: Option<i32>,
    /// The device and inode of the file under the watch; None where
    /// that isn't known (a watch made by path: [`add_watch`]).
    ino: Option<(u64, u64)>,
    wanted: usize,
    /// How many of those paths also need writes to the folder's items.
    writes: usize,
}

struct State {
    fd: OwnedFd,
    next: u64,
    watchers: HashMap<u64, Watcher>,
    /// Every path followed, in order: what's under a folder is a range.
    paths: BTreeMap<PathBuf, Followed>,
    dirs: HashMap<PathBuf, Dir>,
    /// Each watch's folder: its names (two paths can name one folder,
    /// by a link, and share its watch).
    by_wd: HashMap<i32, Vec<PathBuf>>,
    /// What each followed link names, and the links that name it, in
    /// order: what's under a folder that came or went is a range. (A
    /// burst looks up what it moved here, not every path followed.)
    targets: BTreeMap<PathBuf, Vec<PathBuf>>,
    /// Folders and files that paths rest on whose watch was made, lost
    /// or let go for another since the last burst read its events: the
    /// next burst looks at what rests on them, as though they moved, and
    /// tells what that finds changed (`Told`). (A watch repaired went
    /// untold, and so did a folder's move that only the old watch heard.)
    to_look: Vec<PathBuf>,
    /// Paths whose followers weren't told of a change `again` made off
    /// the watch thread (a second follower joining): the next burst
    /// tells them.
    to_tell: HashSet<PathBuf>,
    /// Report these folders without item names until the next delivery.
    /// A new watch can miss the first files, including when another
    /// listener installed it before the watch thread read the events.
    relist: HashSet<PathBuf>,
}

/// What a burst of events said.
#[derive(Default)]
struct Burst {
    /// Directories whose entries or own identity changed.
    listings: HashSet<PathBuf>,
    /// What was touched: a folder's item, or the folder itself.
    touched: HashSet<PathBuf>,
    /// Folders that came or went (made, removed, moved in or out).
    moved: Vec<PathBuf>,
    /// The kernel lost count: everything may have changed.
    overflow: bool,
}

/// The first path in the range tells us whether a change to this name
/// can affect anything we follow, even when only a descendant is listed.
fn at_or_under<'a, T>(paths: &'a BTreeMap<PathBuf, T>, item: &Path) -> Option<&'a Path> {
    use std::ops::Bound::{Included, Unbounded};
    let (first, _) = paths.range::<Path, _>((Included(item), Unbounded)).next()?;
    first.starts_with(item).then_some(first.as_path())
}

impl State {
    /// One more watcher follows `p`.
    fn follow(&mut self, p: &Path, parent: bool) {
        if parent && let Some(dir) = p.parent() {
            // Treat the parent like a named path. The same checks cover
            // a missing folder, a link and a move during registration.
            self.subscribe(dir, true, true);
        }
        self.subscribe(p, false, parent);
    }

    fn subscribe(&mut self, p: &Path, as_parent: bool, check: bool) {
        if let Some(f) = self.paths.get(p) {
            let covered = f.told.covered && self.covered(p, f.told.there, &f.dirs, f.target.as_deref());
            let broaden = !as_parent && !f.writes;
            if let Some(f) = self.paths.get_mut(p) {
                f.users += 1;
                f.parents += usize::from(as_parent);
            }
            // Retry a refused watch and widen a shared folder when a
            // caller asks for writes. Recheck a file when the parent
            // joins. It may still be watched in a folder moved aside.
            if (check || broaden || !covered) && self.again(p) {
                self.to_tell.insert(p.to_owned());
            }
            return;
        }
        let writes = !as_parent;
        let (there, dirs, target) = self.place(p, writes);
        self.name_target(p, None, target.as_deref());
        let told = self.told(p, there, &dirs, target.as_deref());
        self.paths.insert(p.to_owned(), Followed { users: 1, parents: usize::from(as_parent), writes, told, dirs, target });
    }

    /// What there is to tell of `p`, placed so ([`State::place`]).
    fn told(&self, p: &Path, there: bool, dirs: &[Option<PathBuf>; 2], target: Option<&Path>) -> Told {
        let wd = |d: &Option<PathBuf>| d.as_ref().and_then(|d| self.dirs.get(d)?.wd);
        let heard_by = if there { [wd(&dirs[0]), wd(&dirs[1])] } else { [None; 2] };
        Told { there, covered: self.covered(p, there, dirs, target), heard_by }
    }

    /// Whether all `p` (placed so) needs is watched, so what it's
    /// told of is all that happens to it: something is placed, each
    /// folder or file placed has a watch, and a link or a folder that's
    /// there has its own (a link's folder hears it pointed elsewhere, not
    /// its file written; a folder's folder hears it come or go, not what
    /// is made in it). Its own is left out only where a link names
    /// nothing in its own folder, which hears the file come, and where a
    /// file that can't be watched itself is heard by name from its
    /// folder. The folder misses writes through another hard link.
    fn covered(&self, p: &Path, there: bool, dirs: &[Option<PathBuf>; 2], target: Option<&Path>) -> bool {
        use std::os::unix::fs::MetadataExt as _;
        let placed = || dirs.iter().flatten();
        let own = || dirs[0].is_some() || !there && target.and_then(above) == dirs[1];
        let whole = || dirs[0].is_some() || !there || std::fs::metadata(p).is_ok_and(|m| !m.is_dir() && m.nlink() == 1);
        placed().next().is_some() && placed().all(|d| self.dirs.get(d).is_some_and(|dir| dir.wd.is_some())) && if target.is_some() { own() } else { whole() }
    }

    /// Link `p` names `new` now, where it named `old`: `targets` kept so.
    fn name_target(&mut self, p: &Path, old: Option<&Path>, new: Option<&Path>) {
        if old == new {
            return;
        }
        if let Some(o) = old
            && let Some(links) = self.targets.get_mut(o)
        {
            links.retain(|l| l != p);
            if links.is_empty() {
                self.targets.remove(o);
            }
        }
        if let Some(n) = new {
            self.targets.entry(n.to_owned()).or_default().push(p.to_owned());
        }
    }

    /// What's to be watched for `p`, wanted: itself if it's there (a
    /// link's folder too), the folder above if it isn't (or can't be
    /// watched itself). Looked at again once the watches are made, and
    /// placed again, twice at most, the new wanted before the old let go,
    /// where that differs or a watch isn't on the file its path names
    /// now: a link's file moved away before its watch was made, or made
    /// before its folder's, its folder's watch failed and the folder made
    /// again, or the link pointed away and back, went unheard.
    fn place(&mut self, p: &Path, writes: bool) -> Look {
        let looked = look(p);
        #[cfg(test)]
        step(p, When::Looked);
        let mut placed = self.place_as(p, looked, writes);
        for _ in 0..2 {
            let now = look(p);
            if now == placed && placed.1.iter().flatten().all(|d| self.dirs.get(d).is_some_and(|w| w.wd.is_some() && w.ino == Some(inode(d)))) {
                break;
            }
            let old = std::mem::replace(&mut placed, self.place_as(p, now, writes));
            self.unplace(old, writes);
        }
        placed
    }

    /// Wants the watches `looked` gives for `p`, or the folder above
    /// where `p` can't be watched itself, and says which it wanted.
    fn place_as(&mut self, p: &Path, looked: Look, writes: bool) -> Look {
        let (there, dirs, target) = looked;
        // (A link's folder before the link: what it names changed after
        // that is heard there, and its watch made again.)
        for d in dirs.iter().rev().flatten() {
            self.want(d, writes && (there || target.is_some()));
            #[cfg(test)]
            step(p, When::Wanted(d.clone()));
        }
        if there && self.dirs.get(p).is_none_or(|d| d.wd.is_none()) {
            self.unwant(p, writes);
            // (A link's folder is wanted already.)
            let exists = p.exists();
            let up = dirs[1].clone().or_else(|| {
                let up = above(p);
                if let Some(u) = &up {
                    self.want(u, writes && (exists || target.is_some()));
                }
                up
            });
            return (exists, [None, up], target);
        }
        (there, dirs, target)
    }

    fn unplace(&mut self, (there, dirs, target): Look, writes: bool) {
        for d in dirs.iter().flatten() {
            self.unwant(d, writes && (there || target.is_some()));
        }
    }

    /// One less does.
    fn unfollow(&mut self, p: &Path, parent: bool) {
        self.unsubscribe(p, false);
        if parent && let Some(dir) = p.parent() {
            self.unsubscribe(dir, true);
        }
    }

    fn unsubscribe(&mut self, p: &Path, as_parent: bool) {
        let Some(f) = self.paths.get_mut(p) else { return };
        f.users -= 1;
        f.parents -= usize::from(as_parent);
        if f.users != 0 {
            // Only the files in this folder are followed now.
            if f.writes && f.users == f.parents && self.again(p) {
                self.to_tell.insert(p.to_owned());
            }
        } else if let Some(f) = self.paths.remove(p) {
            // (A call owed to those it had isn't for one following it next.)
            self.to_tell.remove(p);
            self.relist.remove(p);
            self.name_target(p, f.target.as_deref(), None);
            self.unplace((f.told.there, f.dirs, f.target), f.writes);
        }
    }

    /// Looks at `p` again (a folder came or went at or above it), and
    /// says whether what its followers were told changed, which they're
    /// to be told: it came or went, or it's covered and wasn't, or the
    /// other way (a watch it needs refused or lost: Logs waited the rest
    /// of half a minute for what it could no longer hear; or made, after
    /// a follower polling for it last read), or another watch hears it
    /// (`Told::heard_by`).
    fn again(&mut self, p: &Path) -> bool {
        let Some(file) = self.paths.get(p) else { return false };
        let writes = file.users != file.parents;
        // (The new wanted before the old let go: what's in both keeps its
        // watch, or has it made again if it was lost or now names another.)
        let (there, dirs, target) = self.place(p, writes);
        let now = self.told(p, there, &dirs, target.as_deref());
        let Some(f) = self.paths.get_mut(p) else { return false };
        let old_writes = std::mem::replace(&mut f.writes, writes);
        let was = std::mem::replace(&mut f.told, now);
        let named = std::mem::replace(&mut f.target, target.clone());
        let old = std::mem::replace(&mut f.dirs, dirs);
        self.name_target(p, named.as_deref(), target.as_deref());
        self.unplace((was.there, old, named), old_writes);
        // Only the first watch hears the items. A link's containing
        // folder can change while its target stays the same.
        if was.heard_by[0] != now.heard_by[0] {
            self.relist.insert(p.to_owned());
        }
        now != was
    }

    /// Looks again at every path at or under `dir`; those with a change
    /// to tell go into `flipped`.
    fn again_under(&mut self, dir: &Path, flipped: &mut HashSet<PathBuf>) {
        let under: Vec<PathBuf> = self.paths.range(dir.to_owned()..).map(|(p, _)| p).take_while(|p| p.starts_with(dir)).cloned().collect();
        for p in under {
            if self.again(&p) {
                flipped.insert(p);
            }
        }
    }

    /// One more wants `d` watched: it is, where it wasn't, its name is
    /// now another file's (a file renamed over it, a link pointed
    /// elsewhere), or which file it's on isn't known (made by path, so
    /// made again at each change that concerns it, the same watch where
    /// the file is the same). The new watch is made before the old is let
    /// go, so nothing written between goes unheard, and one of the same
    /// file, the same watch, isn't removed. Where others wanted it and
    /// its watch changes (to another, to none, or from none), what rests
    /// on it is looked at again (`to_look`).
    fn want(&mut self, d: &Path, writes: bool) {
        let (old, shared, writes) = match self.dirs.get_mut(d) {
            Some(dir) => {
                dir.wanted += 1;
                let broaden = writes && dir.writes == 0;
                dir.writes += usize::from(writes);
                if !broaden && dir.wd.is_some() && dir.ino == Some(inode(d)) {
                    return;
                }
                (dir.wd, true, dir.writes != 0)
            }
            None => {
                self.dirs.insert(d.to_owned(), Dir { wd: None, ino: None, wanted: 1, writes: usize::from(writes) });
                (None, false, writes)
            }
        };
        let made = add_watch(&self.fd, d, writes);
        let new = made.map(|(wd, _)| wd);
        if new != old {
            if let Some(wd) = old {
                self.forget(wd, d);
            }
            if let Some(wd) = new {
                self.by_wd.entry(wd).or_default().push(d.to_owned());
            }
            if shared {
                self.to_look.push(d.to_owned());
            }
        }
        if let Some(dir) = self.dirs.get_mut(d) {
            (dir.wd, dir.ino) = (new, made.and_then(|(_, ino)| ino));
        }
    }

    /// Name `d` is no longer watch `wd`'s: the watch removed with its last
    /// name.
    fn forget(&mut self, wd: i32, d: &Path) {
        if let Some(names) = self.by_wd.get_mut(&wd) {
            names.retain(|n| n != d);
            if names.is_empty() {
                self.by_wd.remove(&wd);
                // SAFETY: valid fd; a stale wd just fails.
                unsafe { libc::inotify_rm_watch(self.fd.as_raw_fd(), wd) };
            } else {
                self.wait_for_names(wd);
            }
        }
    }

    /// The last observer of a folder's contents left. Other names may
    /// share this watch, so narrow it only on the same, pinned directory
    /// and only if every remaining listener is waiting for a name.
    fn wait_for_names(&self, wd: i32) {
        use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
        let Some(names) = self.by_wd.get(&wd) else { return };
        if names.iter().any(|name| self.dirs[name].writes != 0) {
            return;
        }
        let Some((path, ino)) = names.iter().find_map(|p| Some((p, self.dirs[p].ino?))) else { return };
        let Ok(file) = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_PATH).open(path) else { return };
        if !file.metadata().is_ok_and(|m| (m.dev(), m.ino()) == ino) {
            return;
        }
        let pin = PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
        // A deleted directory's inode can be reused before we read the
        // deletion. Verify the watch number without dropping any events.
        let Ok(current) = set_watch(&self.fd, &pin, WAITING | libc::IN_MASK_ADD) else { return };
        if current == wd {
            let _ = set_watch(&self.fd, &pin, WAITING);
        } else if !self.by_wd.contains_key(&current) {
            // SAFETY: this new watch has no users.
            unsafe { libc::inotify_rm_watch(self.fd.as_raw_fd(), current) };
        }
    }

    fn unwant(&mut self, d: &Path, writes: bool) {
        let Some(dir) = self.dirs.get_mut(d) else { return };
        dir.wanted -= 1;
        dir.writes -= usize::from(writes);
        if dir.wanted > 0 {
            if writes
                && dir.writes == 0
                && let Some(wd) = dir.wd
            {
                self.wait_for_names(wd);
            }
            return;
        }
        let wd = dir.wd;
        self.dirs.remove(d);
        if let Some(wd) = wd {
            self.forget(wd, d);
        }
    }

    /// The watch `wd` is no more (its folder removed, or moved away):
    /// its folders are unwatched until looked at again.
    fn lost(&mut self, wd: i32) -> Vec<PathBuf> {
        let names = self.by_wd.remove(&wd).unwrap_or_default();
        for n in &names {
            // (Not one already watching what has its name now.)
            if let Some(dir) = self.dirs.get_mut(n)
                && dir.wd == Some(wd)
            {
                dir.wd = None;
            }
        }
        names
    }

    /// Whether a look or a call is owed for what changed off a burst.
    fn owed(&self) -> bool {
        !self.to_look.is_empty() || !self.to_tell.is_empty()
    }

    /// Read every event waiting into `burst`.
    fn read(&mut self, burst: &mut Burst) {
        let track_entries = self.watchers.values().any(|w| w.entry_files.is_some());
        let mut buf = [0u8; 16 * 1024];
        loop {
            // SAFETY: reading into our own buffer from a non-blocking fd.
            let n = unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                return;
            }
            let mut at = 0;
            while at + std::mem::size_of::<libc::inotify_event>() <= n as usize {
                // SAFETY: the kernel writes whole events; read_unaligned
                // copes with where they fall.
                let ev: libc::inotify_event = unsafe { std::ptr::read_unaligned(buf[at..].as_ptr().cast()) };
                let name_at = at + std::mem::size_of::<libc::inotify_event>();
                let raw = &buf[name_at..name_at + ev.len as usize];
                let name = &raw[..raw.iter().position(|&b| b == 0).unwrap_or(raw.len())];
                at = name_at + ev.len as usize;
                if ev.mask & libc::IN_Q_OVERFLOW != 0 {
                    burst.overflow = true;
                    continue;
                }
                if ev.mask & (libc::IN_IGNORED | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 {
                    // The folder itself went (or was swapped for another):
                    // what has its path now, if anything, is looked at.
                    let names = if ev.mask & (libc::IN_IGNORED | libc::IN_MOVE_SELF) != 0 {
                        if ev.mask & libc::IN_MOVE_SELF != 0 {
                            // (Moved, its watch would follow it elsewhere.)
                            // SAFETY: valid fd; a gone wd just fails.
                            unsafe { libc::inotify_rm_watch(self.fd.as_raw_fd(), ev.wd) };
                        }
                        self.lost(ev.wd)
                    } else {
                        self.by_wd.get(&ev.wd).cloned().unwrap_or_default()
                    };
                    for n in names {
                        if track_entries {
                            burst.listings.insert(n.clone());
                        }
                        burst.touched.insert(n.clone());
                        self.relist.insert(n.clone());
                        burst.moved.push(n);
                    }
                    continue;
                }
                let Some(names) = self.by_wd.get(&ev.wd) else { continue };
                for dir in names {
                    // (A file watched itself: its contents, or its link
                    // count dropping as a file is renamed over it, which is
                    // looked at again.)
                    if name.is_empty() {
                        burst.touched.insert(dir.clone());
                        if ev.mask & libc::IN_ATTRIB != 0 {
                            if track_entries {
                                burst.listings.insert(dir.clone());
                            }
                            burst.moved.push(dir.clone());
                        }
                        continue;
                    }
                    let item = dir.join(OsStr::from_bytes(name));
                    if ev.mask & ENTRY_CHANGES != 0 {
                        if track_entries {
                            burst.listings.insert(dir.clone());
                        }
                        // A new symlink to a folder lacks IN_ISDIR. It
                        // can still bring every path under it into view.
                        let followed = at_or_under(&self.paths, &item);
                        if track_entries && followed == Some(item.as_path()) {
                            burst.listings.insert(item.clone());
                        }
                        if followed.is_some() || at_or_under(&self.targets, &item).is_some() {
                            burst.moved.push(item.clone());
                        }
                    } else if ev.mask & libc::IN_ATTRIB != 0 && self.paths.get(&item).is_some_and(|f| f.dirs[0].is_none()) {
                        // A permission change can let us watch the file
                        // itself again, including writes via other names.
                        burst.moved.push(item.clone());
                    }
                    burst.touched.insert(item);
                    burst.touched.insert(dir.clone());
                }
            }
        }
    }

    /// What a burst changed, for each watcher: its paths touched (written,
    /// replaced, an item in it changed) or come or gone, in its order, and
    /// then the items that changed in its folders.
    fn calls(&mut self, burst: Burst) -> Vec<(Changed, Vec<PathBuf>)> {
        let Burst { mut touched, mut moved, overflow, listings } = burst;
        // (What changed since the last burst read: the told only where
        // still followed, which a watcher's own paths say below.)
        let mut flipped = std::mem::take(&mut self.to_tell);
        moved.append(&mut self.to_look);
        if overflow {
            // A lost IN_IGNORED can leave us with a watch number the
            // kernel has retired. Check every watch again even if the
            // replacement file got the same inode number.
            for dir in self.dirs.values_mut() {
                dir.ino = None;
            }
            let all: Vec<PathBuf> = self.paths.keys().cloned().collect();
            for p in &all {
                self.again(p);
            }
            touched.extend(all);
            moved.clear();
        }
        moved.sort();
        moved.dedup();
        // (A folder under another that moved is looked at with it.)
        moved.dedup_by(|b, a| b.starts_with(&*a));
        for m in &moved {
            self.again_under(m, &mut flipped);
            // And the links that name it or what's under it.
            let links: Vec<PathBuf> = self.targets.range(m.clone()..).take_while(|(t, _)| t.starts_with(m)).flat_map(|(_, links)| links.iter().cloned()).collect();
            for l in links {
                if self.paths.get(&l).is_some_and(|f| f.parents != 0) {
                    self.again_under(&l, &mut flipped);
                } else if self.again(&l) {
                    flipped.insert(l);
                }
            }
        }
        // A file touched may have come or gone without a folder moving:
        // watched itself as it comes, from above as it goes.
        let came_or_went: Vec<PathBuf> = touched.iter().filter(|p| self.paths.get(*p).is_some_and(|f| f.told.there != p.exists())).cloned().collect();
        for p in came_or_went {
            self.again(&p);
            flipped.insert(p);
        }
        let relist = std::mem::take(&mut self.relist);
        let mut out = Vec::new();
        for w in self.watchers.values() {
            let selected = if w.entry_files.is_some() && !overflow { &listings } else { &touched };
            let mut hit: Vec<_> = selected.iter().chain(&flipped).filter_map(|p| w.paths.at.get(p).copied()).collect();
            if w.parents && !flipped.is_empty() {
                // A replacement or a repaired watch on the parent affects
                // every requested file in it. A sibling write does not.
                hit.extend(w.paths.list.iter().filter(|p| p.parent().is_some_and(|d| flipped.contains(d))).map(|p| w.paths.at[p]));
            }
            if let Some(files) = w.entry_files {
                for p in &touched {
                    if p.file_name().and_then(OsStr::to_str).is_some_and(|n| files.contains(&n))
                        && let Some(i) = p.parent().and_then(|d| w.paths.at.get(d))
                    {
                        hit.push(*i);
                    }
                }
            }
            if hit.is_empty() {
                continue;
            }
            hit.sort_unstable();
            hit.dedup();
            let mut paths: Vec<PathBuf> = hit.into_iter().map(|(_, i)| w.paths.list[i].clone()).collect();
            // Supply item names only when the folder watch saw the whole burst.
            if w.entry_files.is_none() && !overflow {
                paths.extend(touched.iter().filter(|t| t.parent().is_some_and(|d| w.paths.at.contains_key(d) && !relist.contains(d)) && !w.paths.at.contains_key(*t)).cloned());
            }
            out.push((w.changed.clone(), paths));
        }
        out
    }
}

fn set_watch(fd: &OwnedFd, path: &Path, mask: u32) -> std::io::Result<i32> {
    let c = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: valid fd and NUL-terminated path.
    let wd = unsafe { libc::inotify_add_watch(fd.as_raw_fd(), c.as_ptr(), mask) };
    if wd < 0 { Err(std::io::Error::last_os_error()) } else { Ok(wd) }
}

/// Watches the file `d` names now, and says the watch and that file's
/// device and inode. The watch is made through a handle to the file
/// (O_PATH, `/proc/self/fd/N`), so the inode said is the file watched:
/// looked up by a `stat` and again by the watch, a path swapped between
/// (or away and back) left the watch on one file and the inode of
/// another. With no handle (every descriptor in use), or no /proc,
/// `d` is watched by path, which needs none, and no inode is said.
fn add_watch(fd: &OwnedFd, d: &Path, writes: bool) -> Option<(i32, Option<(u64, u64)>)> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    // A directory reached by another name can already have a listener
    // for writes. Never replace its mask with a narrower one here.
    let directory = if writes { MASK } else { WAITING };
    let by_path = || {
        let mask = if d.is_dir() { directory } else { FILE_MASK };
        #[cfg(test)]
        step(d, When::Watching);
        // (Added to what a watch of the same file has: `d` named another
        // file just now, perhaps, a folder watched for another path,
        // whose items went unheard once its mask was a file's.)
        set_watch(fd, d, mask | libc::IN_MASK_ADD).map(|wd| (wd, None))
    };
    let made = match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_PATH).open(d) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(e),
        Err(_) => by_path(),
        Ok(file) => file.metadata().and_then(|m| {
            let mask = if m.is_dir() { directory } else { FILE_MASK };
            #[cfg(test)]
            step(d, When::Watching);
            match set_watch(fd, Path::new(&format!("/proc/self/fd/{}", file.as_raw_fd())), mask | libc::IN_MASK_ADD) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => by_path(),
                wd => wd.map(|wd| (wd, Some((m.dev(), m.ino())))),
            }
        }),
    };
    made.inspect_err(|e| tracing::debug!("can't watch {}: {e}", d.display())).ok()
}

struct Service {
    state: Mutex<State>,
    /// Writing here wakes the thread (a watch added or changed).
    wake: OwnedFd,
}

impl Service {
    fn wake(&self) {
        // SAFETY: one byte to our own non-blocking pipe.
        unsafe { libc::write(self.wake.as_raw_fd(), [1u8].as_ptr().cast(), 1) };
    }
}

/// The program's one inotify instance and its thread, made by the first
/// watch. A refusal isn't kept: the next watch tries again (a program
/// started while the account's instances were all in use, the kernel's
/// 128, never followed a file for the rest of its life, 2026-11-18).
fn service() -> Option<&'static Service> {
    static SERVICE: OnceLock<Arc<Service>> = OnceLock::new();
    static MAKING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    if let Some(s) = SERVICE.get() {
        return Some(s);
    }
    let _one = MAKING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(s) = SERVICE.get() {
        return Some(s);
    }
    let s = make_service()?;
    Some(SERVICE.get_or_init(|| s).as_ref())
}

fn make_service() -> Option<Arc<Service>> {
    // SAFETY: plain syscalls; the fds are owned from here on.
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::EMFILE) {
            tracing::warn!(
                "can't follow files as they change ({e}): this account's inotify instances are all in use (fs.inotify.max_user_instances: Olo Doctor raises it), or this program's open files; the next watch tries again"
            );
        } else {
            tracing::warn!("inotify unavailable: {e}");
        }
        return None;
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut pipe = [0; 2];
    if unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
        return None;
    }
    let (woken, wake) = unsafe { (OwnedFd::from_raw_fd(pipe[0]), OwnedFd::from_raw_fd(pipe[1])) };
    let ino = fd.as_raw_fd();
    let s = Arc::new(Service {
        state: Mutex::new(State {
            fd,
            next: 0,
            watchers: HashMap::new(),
            paths: BTreeMap::new(),
            dirs: HashMap::new(),
            by_wd: HashMap::new(),
            targets: BTreeMap::new(),
            to_look: Vec::new(),
            to_tell: HashSet::new(),
            relist: HashSet::new(),
        }),
        wake,
    });
    // A refused spawn drops both owners and closes all three descriptors.
    let worker = s.clone();
    std::thread::Builder::new().name("kit-watch".into()).spawn(move || run(&worker, ino, woken)).ok()?;
    Some(s)
}

fn run(s: &Service, ino: i32, woken: OwnedFd) {
    let mut since: Option<Instant> = None;
    loop {
        // Idle: asleep until the kernel has an event (or a watch is
        // added). Gathering: asleep for the rest of the moment, the burst
        // read whole at its end (one wakeup, not one per event).
        let mut fds = [libc::pollfd { fd: woken.as_raw_fd(), events: libc::POLLIN, revents: 0 }, libc::pollfd { fd: ino, events: libc::POLLIN, revents: 0 }];
        match since {
            // (Rounded up: a timeout of 0 for the last fraction of a
            // millisecond would spin.)
            Some(t) => unsafe { libc::poll(fds.as_mut_ptr(), 1, GATHER.saturating_sub(t.elapsed()).as_micros().div_ceil(1000) as i32) },
            // SAFETY: polling our own fds.
            None => unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) },
        };
        if fds[0].revents != 0 {
            let mut b = [0u8; 64];
            // SAFETY: draining our own pipe.
            while unsafe { libc::read(woken.as_raw_fd(), b.as_mut_ptr().cast(), b.len()) } > 0 {}
            // (Drained before looking: what's owed after this is woken
            // for again, as callers wake once they let the lock go.)
            if since.is_none() && s.state.lock().unwrap_or_else(|e| e.into_inner()).owed() {
                since = Some(Instant::now());
                continue;
            }
        }
        if since.is_none() && fds[1].revents != 0 {
            since = Some(Instant::now());
            continue;
        }
        if since.is_some_and(|t| t.elapsed() >= GATHER) {
            since = None;
            let (calls, owed) = {
                let mut st = s.state.lock().unwrap_or_else(|e| e.into_inner());
                let mut burst = Burst::default();
                st.read(&mut burst);
                let calls = st.calls(burst);
                (calls, st.owed())
            };
            // (Owed by this burst's own looks: a watch they changed that
            // other paths rest on.)
            if owed {
                since = Some(Instant::now());
            }
            for (changed, paths) in calls {
                // (This thread tells every watch of the program: ended by
                // one call's panic, all its file watching stopped unseen.)
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| changed(&paths)));
            }
        }
    }
}

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// What a watch tells, sent to its test: nowhere once the test has ended. (A call under
    /// way as the watch is dropped comes after it. One that panicked would end the thread
    /// every other test here is told by.)
    fn told(tx: mpsc::Sender<Vec<PathBuf>>) -> impl Fn(&[PathBuf]) + Send + Sync + 'static {
        move |paths| drop(tx.send(paths.to_vec()))
    }

    /// The next call, waited for (or none, after a guard only a hung test
    /// meets: at two seconds, calls that came later than that on a busy
    /// computer failed three tests at once).
    fn next(rx: &mpsc::Receiver<Vec<PathBuf>>) -> Vec<PathBuf> {
        rx.recv_timeout(Duration::from_secs(60)).unwrap_or_default()
    }

    #[test]
    fn directory_entries_and_ignore_rules() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().to_path_buf();
        let file = dir.join("item");
        let rules = dir.join(".gitignore");
        std::fs::write(&file, "first").unwrap();
        std::fs::write(&rules, "").unwrap();
        let (tx, entries) = mpsc::channel();
        let _entries = watch_dir_entries([dir.clone()], &[".gitignore"], told(tx)).unwrap();
        let (tx, files) = mpsc::channel();
        let _files = watch([file.clone()], told(tx)).unwrap();

        std::fs::write(&file, "second").unwrap();
        assert_eq!(next(&files), std::slice::from_ref(&file));
        assert!(entries.recv_timeout(Duration::from_millis(150)).is_err());
        std::fs::write(&rules, "ignored").unwrap();
        assert_eq!(next(&entries), std::slice::from_ref(&dir));
        std::fs::rename(&file, dir.join("renamed")).unwrap();
        assert_eq!(next(&entries), std::slice::from_ref(&dir));
        std::fs::remove_file(dir.join("renamed")).unwrap();
        assert_eq!(next(&entries), std::slice::from_ref(&dir));
        std::fs::write(&file, "new").unwrap();
        assert_eq!(next(&entries), std::slice::from_ref(&dir));

        drop((_files, _entries));
    }

    /// A file saved again right after the first read of it, or while that
    /// read takes its time: the new contents are read, and passed on last.
    #[test]
    fn a_change_during_the_first_read_is_read_after_it() {
        let scratch = tempfile::tempdir().unwrap();
        let file = scratch.path().join("settings.json");
        std::fs::write(&file, "before").unwrap();
        let (tx, passed_on) = mpsc::channel();
        let first = std::sync::Once::new();
        let of = file.clone();
        let _watch = follow([file.clone()], move |_| {
            let read = std::fs::read_to_string(&of).unwrap();
            first.call_once(|| std::fs::write(&of, "after").unwrap());
            tx.send(read).unwrap();
        });
        assert_eq!(passed_on.recv().unwrap(), "before");
        assert_eq!(passed_on.recv_timeout(Duration::from_secs(60)).unwrap(), "after");
    }

    #[test]
    fn a_new_directory_symlink_brings_the_file_below_it_into_view() {
        let root = tempfile::tempdir().unwrap();
        let logs = root.path().join("logs");
        let link = root.path().join("current");
        let file = link.join("app.log");
        std::fs::create_dir(&logs).unwrap();
        std::fs::write(logs.join("app.log"), "first").unwrap();
        let (tx, rx) = mpsc::channel();
        let w = watch([file.clone()], told(tx)).unwrap();
        assert!(w.covers(&file));
        std::os::unix::fs::symlink(&logs, &link).unwrap();
        let heard = || caught_up(&w, &rx, root.path()).unwrap().into_iter().flatten().any(|p| p == file);
        assert!(heard(), "missed the file when its parent appeared");
        std::fs::write(logs.join("app.log"), "second").unwrap();
        assert!(heard(), "missed a write through the original path");
    }

    #[test]
    fn files_and_folders_as_they_change() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().to_path_buf();
        let (file, folder) = (dir.join("state.json"), dir.join("later/sub"));
        let (tx, rx) = mpsc::channel();
        let w = watch([file.clone(), folder.clone()], told(tx)).unwrap();
        // A file written, then replaced by a rename (an editor's save).
        std::fs::write(&file, "1").unwrap();
        assert_eq!(next(&rx), std::slice::from_ref(&file));
        caught_up(&w, &rx, &dir).unwrap();
        std::fs::write(dir.join("new"), "2").unwrap();
        std::fs::rename(dir.join("new"), &file).unwrap();
        assert_eq!(next(&rx), std::slice::from_ref(&file));
        // A folder whose parent doesn't exist yet: made, then an item in it.
        caught_up(&w, &rx, &dir).unwrap();
        std::fs::create_dir_all(&folder).unwrap();
        let seen = next(&rx);
        assert!(seen.contains(&folder), "{seen:?}");
        caught_up(&w, &rx, &dir).unwrap();
        std::fs::write(folder.join("x"), "x").unwrap();
        assert_eq!(next(&rx), [folder.clone(), folder.join("x")]);
        // Swapped for an empty one (as Empty Trash does): still followed.
        caught_up(&w, &rx, &dir).unwrap();
        std::fs::create_dir_all(dir.join("empty")).unwrap();
        std::fs::rename(&folder, dir.join("old")).unwrap();
        std::fs::rename(dir.join("empty"), &folder).unwrap();
        caught_up(&w, &rx, &dir).unwrap();
        std::fs::write(folder.join("y"), "y").unwrap();
        assert_eq!(next(&rx), [folder.clone(), folder.join("y")]);
        // Dropped: nothing more.
        caught_up(&w, &rx, &dir).unwrap();
        drop(w);
        std::fs::write(&file, "3").unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
    }

    /// A file that's there is watched itself, not its folder: others
    /// written beside it (atomically, as Token Manager's meters are, several
    /// a second in the runtime folder) aren't heard; it replaced, written,
    /// removed and made again is.
    #[test]
    fn a_file_there_is_watched_itself_not_its_folder() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().to_path_buf();
        let file = dir.join("state.json");
        std::fs::write(&file, "1").unwrap();
        let (tx, rx) = mpsc::channel();
        let w = watch([file.clone()], told(tx)).unwrap();
        let watched = |p: &Path| service().unwrap().state.lock().unwrap().dirs.get(p).is_some_and(|d| d.wd.is_some());
        assert!(watched(&file) && !watched(&dir));
        for i in 0..5 {
            std::fs::write(dir.join("other.json.part"), format!("{i}")).unwrap();
            std::fs::rename(dir.join("other.json.part"), dir.join("other.json")).unwrap();
        }
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err(), "others' writes not heard");
        // Replaced as they are, then written in place: heard each time.
        std::fs::write(dir.join("state.json.new"), "2").unwrap();
        std::fs::rename(dir.join("state.json.new"), &file).unwrap();
        assert_eq!(next(&rx), std::slice::from_ref(&file));
        let again: Vec<_> = caught_up(&w, &rx, &dir).unwrap().into_iter().filter(|c| c.contains(&file)).collect();
        assert!(again.is_empty(), "replaced, told again: {again:?}");
        // The same held open, as a reader following it holds it: kept, so
        // its watch is let go for the new file's by the look of the burst
        // that told it, and not told again a burst later (an editor's every
        // save came twice).
        // (Whatever else the program watches, a folder for its items too.)
        let apart = dir.join("apart");
        std::fs::create_dir(&apart).unwrap();
        let entries = watch_dir_entries([apart], &[], |_| {}).unwrap();
        let held = std::fs::File::open(&file).unwrap();
        std::fs::write(dir.join("state.json.new"), "2b").unwrap();
        std::fs::rename(dir.join("state.json.new"), &file).unwrap();
        assert_eq!(next(&rx), std::slice::from_ref(&file));
        let again: Vec<_> = caught_up(&w, &rx, &dir).unwrap().into_iter().filter(|c| c.contains(&file)).collect();
        assert!(again.is_empty(), "replaced while held open, told again: {again:?}");
        drop((held, entries));
        std::fs::write(&file, "3").unwrap();
        assert_eq!(next(&rx), std::slice::from_ref(&file), "its new self watched");
        // Gone: watched for from its folder; back, heard, and itself again.
        while rx.recv_timeout(Duration::from_millis(100)).is_ok() {}
        std::fs::remove_file(&file).unwrap();
        assert_eq!(next(&rx), std::slice::from_ref(&file));
        assert!(watched(&dir) && !watched(&file));
        std::fs::write(&file, "4").unwrap();
        assert_eq!(next(&rx), std::slice::from_ref(&file));
        assert!(watched(&file) && !watched(&dir));
        drop(w);
    }

    /// A link watched is heard when it's pointed at another file (a new
    /// link renamed over it), then that file's writes and not the first
    /// one's; a file put in its place is watched itself, the link's
    /// folder let go of; a link again, whose file is moved away and made
    /// again (logrotate's), is heard both times; and a link into a folder
    /// not made yet, once the folder and then its file are made. The watch
    /// was on the file the link named first, so the link's being pointed
    /// elsewhere went unheard, and so did its file made again, under its
    /// own name, and a file made where the folder watched for it wasn't.
    #[test]
    fn a_link_is_heard_as_what_it_names_changes() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().to_path_buf();
        let (a, b, link) = (dir.join("current-a.log"), dir.join("current-b.log"), dir.join("app.log"));
        std::fs::write(&a, "1").unwrap();
        std::fs::write(&b, "1").unwrap();
        std::os::unix::fs::symlink(&a, &link).unwrap();
        let (tx, rx) = mpsc::channel();
        let w = watch([link.clone()], move |p| tx.send(p.to_vec()).unwrap()).unwrap();
        let watched = |p: &Path| service().unwrap().state.lock().unwrap().dirs.get(p).is_some_and(|d| d.wd.is_some());
        std::os::unix::fs::symlink(&b, dir.join("app.log.new")).unwrap();
        std::fs::rename(dir.join("app.log.new"), &link).unwrap();
        assert_eq!(next(&rx), std::slice::from_ref(&link), "pointed at another file");
        caught_up(&w, &rx, &dir).unwrap();
        std::fs::write(&b, "2").unwrap();
        assert_eq!(next(&rx), std::slice::from_ref(&link), "the file it names now, written");
        caught_up(&w, &rx, &dir).unwrap();
        std::fs::write(&a, "2").unwrap();
        let told = caught_up(&w, &rx, &dir).unwrap();
        assert!(told.iter().all(|c| !c.contains(&link)), "the file it named, written: {told:?}");
        std::fs::write(dir.join("plain.new"), "3").unwrap();
        std::fs::rename(dir.join("plain.new"), &link).unwrap();
        assert_eq!(next(&rx), std::slice::from_ref(&link), "a file in its place");
        assert!(watched(&link) && !watched(&dir), "a file is watched itself, not its folder");
        caught_up(&w, &rx, &dir).unwrap();
        std::os::unix::fs::symlink("current-a.log", dir.join("app.log.new")).unwrap();
        std::fs::rename(dir.join("app.log.new"), &link).unwrap();
        assert_eq!(next(&rx), std::slice::from_ref(&link), "a link again");
        caught_up(&w, &rx, &dir).unwrap();
        std::fs::rename(&a, dir.join("current-a.log.1")).unwrap();
        assert_eq!(next(&rx), std::slice::from_ref(&link), "its file moved away");
        caught_up(&w, &rx, &dir).unwrap();
        std::fs::write(&a, "fresh").unwrap();
        assert_eq!(next(&rx), std::slice::from_ref(&link), "its file made again");
        drop(w);
        let logs = dir.join("logs");
        std::fs::create_dir(&logs).unwrap();
        let link = logs.join("app.log");
        std::os::unix::fs::symlink("../archive/current", &link).unwrap();
        let (tx, rx) = mpsc::channel();
        let w = watch([link.clone()], move |p| tx.send(p.to_vec()).unwrap()).unwrap();
        std::fs::create_dir(dir.join("archive")).unwrap();
        caught_up(&w, &rx, &dir).unwrap();
        std::fs::write(dir.join("archive/current"), "1").unwrap();
        assert_eq!(next(&rx), std::slice::from_ref(&link), "its file made in a folder made since");
        caught_up(&w, &rx, &dir).unwrap();
        std::fs::write(dir.join("archive/current"), "2").unwrap();
        assert_eq!(next(&rx), std::slice::from_ref(&link), "that file written");
        drop(w);
    }

    /// Has `f` run once while this thread follows or watches `p`, `when`.
    fn between(p: &Path, when: When, f: impl FnOnce() + 'static) {
        BETWEEN.with_borrow_mut(|b| b.push((p.to_owned(), when, Box::new(f))));
    }

    /// Points `link` at `at`, as logrotate does: a new link renamed over
    /// it (no descriptor needed).
    fn point(link: &Path, at: &Path) {
        let new = link.with_extension("new");
        std::os::unix::fs::symlink(at, &new).unwrap();
        std::fs::rename(&new, link).unwrap();
    }

    /// Waits until every change made so far has been told to `w`'s
    /// calls: a mark made in `dir`, followed meanwhile, comes after them
    /// in the kernel's queue, so its call comes with or after theirs, and
    /// the next call is what's done next. (A call of a step before, late
    /// or in two, was taken for the next step's by a wait for a quiet
    /// moment.) Says the calls passed over, the mark's last, without the
    /// mark. Err: the mark, not told within a guard only a hung test
    /// meets.
    fn caught_up(w: &Watch, rx: &mpsc::Receiver<Vec<PathBuf>>, dir: &Path) -> Result<Vec<Vec<PathBuf>>, PathBuf> {
        static MARKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let mark = dir.join(format!("mark.{}", MARKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        w.add([mark.clone()]);
        std::os::unix::fs::symlink("mark", &mark).unwrap();
        let mut passed = Vec::new();
        let told = loop {
            match rx.recv_timeout(Duration::from_secs(60)) {
                Ok(call) if call.contains(&mark) => {
                    passed.push(call.into_iter().filter(|p| *p != mark).collect());
                    break Ok(passed);
                }
                Ok(call) => passed.push(call),
                Err(_) => break Err(mark.clone()),
            }
        };
        w.remove([mark]);
        told
    }

    /// A followed link whose file is swapped for another, with the folder
    /// the file is in, is told once. The folder's move names no link, so
    /// the look of that burst finds the swap, and the same burst tells it.
    /// A link that burst tells anyway isn't told again: its file was
    /// written just before, or the new one can't be watched, so the link
    /// is covered no more.
    #[test]
    fn a_links_file_swapped_with_its_folder_is_told_once() {
        use std::os::unix::fs::PermissionsExt as _;
        // SAFETY: no arguments.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("a_links_file_swapped_with_its_folder_is_told_once: as root, every file can be watched; not run");
            return;
        }
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().to_path_buf();
        let (link, sub, apart) = (dir.join("app.log"), dir.join("sub"), dir.join("apart"));
        let steps = ["as it was", "written just before", "for one that can't be read"];
        for folder in [sub.clone(), dir.join("new.0"), dir.join("new.1"), dir.join("new.2")] {
            std::fs::create_dir(&folder).unwrap();
            std::fs::write(folder.join("current"), "1").unwrap();
        }
        std::fs::set_permissions(dir.join("new.2/current"), std::fs::Permissions::from_mode(0o000)).unwrap();
        std::os::unix::fs::symlink("sub/current", &link).unwrap();
        std::fs::create_dir(&apart).unwrap();
        let entries = watch_dir_entries([apart], &[], |_| {}).unwrap();
        let (tx, rx) = mpsc::channel();
        let w = watch([link.clone()], move |p| tx.send(p.to_vec()).unwrap()).unwrap();
        let mut wrong = Vec::new();
        for (i, step) in steps.iter().enumerate() {
            caught_up(&w, &rx, &dir).unwrap();
            {
                // (All in one burst: the watch thread held off meanwhile.)
                let _held = service().unwrap().state.lock().unwrap();
                if i == 1 {
                    std::fs::write(sub.join("current"), "2").unwrap();
                }
                std::fs::rename(&sub, dir.join(format!("old.{i}"))).unwrap();
                std::fs::rename(dir.join(format!("new.{i}")), &sub).unwrap();
            }
            let told = next(&rx);
            let again: Vec<_> = caught_up(&w, &rx, &dir).unwrap().into_iter().filter(|c| c.contains(&link)).collect();
            let covered = w.covers(&link);
            if told != [link.clone()] || !again.is_empty() || covered != (i != 2) {
                wrong.push(format!("swapped {step}: told {told:?}, again {again:?}, covered {covered}"));
            }
        }
        drop((w, entries));
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Follows `link`, changed meanwhile as [`between`] says, then does
    /// `then` once all that was told ([`caught_up`]): whether every
    /// change set was made, and what was heard. (A mark never told:
    /// heard is the mark.)
    fn heard_after(link: &Path, then: impl FnOnce()) -> (bool, Vec<PathBuf>) {
        let (tx, rx) = mpsc::channel();
        let w = watch([link.to_owned()], move |p| tx.send(p.to_vec()).unwrap()).unwrap();
        let made = BETWEEN.with_borrow(Vec::is_empty);
        if let Err(mark) = caught_up(&w, &rx, link.parent().unwrap()) {
            return (made, vec![mark]);
        }
        then();
        let heard = next(&rx);
        drop(w);
        (made, heard)
    }

    /// A link changed while it is followed, between the look at it and
    /// its watches (logrotate's, or another program's), is heard as what
    /// it names changes after:
    /// - its file moved away, then made again;
    /// - its file made, then written;
    /// - its file's folder moved away, and made again empty after that
    ///   folder's watch failed, then its file made there;
    /// - the link pointed at another file, and back once its own watch
    ///   was made, then its file written;
    /// - the link pointed at another file as its watch was made (its file
    ///   found, not yet watched), and back after, then its file written.
    ///
    /// Each went unheard: the watches stayed as made for what the look
    /// saw (the link's folder alone; the folders alone; a folder not
    /// watched; the other file), and in the last, the inode kept was from
    /// a look before the watch, the first file's, so the watch on the
    /// other was taken as right.
    #[test]
    fn a_link_changed_as_it_is_followed_is_heard() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().to_path_buf();
        let (a, b, c) = (dir.join("a"), dir.join("b"), dir.join("c"));
        for d in [&a, &b, &c] {
            std::fs::create_dir(d).unwrap();
        }
        let mut wrong = Vec::new();
        let mut check = |what: &str, link: &Path, got: (bool, Vec<PathBuf>)| {
            if got != (true, vec![link.to_owned()]) {
                wrong.push(format!("{what}: changes made, heard {got:?}"));
            }
        };

        let (link, file) = (a.join("moved.log"), b.join("moved"));
        std::fs::write(&file, "1").unwrap();
        point(&link, &file);
        let away = (file.clone(), dir.join("moved.1"));
        between(&link, When::Looked, move || std::fs::rename(&away.0, &away.1).unwrap());
        check("its file moved away, then made again", &link, heard_after(&link, || std::fs::write(&file, "2").unwrap()));

        let (link, file) = (a.join("made.log"), b.join("made"));
        point(&link, &file);
        let made = file.clone();
        between(&link, When::Looked, move || std::fs::write(&made, "1").unwrap());
        check("its file made, then written", &link, heard_after(&link, || std::fs::write(&file, "2").unwrap()));

        let (link, file) = (a.join("folder.log"), c.join("current"));
        point(&link, &file);
        let away = (c.clone(), dir.join("c.1"));
        between(&link, When::Looked, move || std::fs::rename(&away.0, &away.1).unwrap());
        let again = c.clone();
        between(&link, When::Wanted(c.clone()), move || std::fs::create_dir(&again).unwrap());
        check("its folder moved away and made again, then its file made", &link, heard_after(&link, || std::fs::write(&file, "1").unwrap()));

        let (link, one, two) = (a.join("back.log"), b.join("one"), b.join("two"));
        std::fs::write(&one, "1").unwrap();
        std::fs::write(&two, "1").unwrap();
        point(&link, &one);
        let (to, away) = ((link.clone(), two.clone()), (link.clone(), one.clone()));
        between(&link, When::Looked, move || point(&to.0, &to.1));
        between(&link, When::Wanted(link.clone()), move || point(&away.0, &away.1));
        check("pointed at another file and back, then its file written", &link, heard_after(&link, || std::fs::write(&one, "2").unwrap()));

        let link = a.join("during.log");
        point(&link, &one);
        let (to, away) = ((link.clone(), two.clone()), (link.clone(), one.clone()));
        between(&link, When::Watching, move || point(&to.0, &to.1));
        between(&link, When::Wanted(link.clone()), move || point(&away.0, &away.1));
        check("pointed at another file as its watch was made and back, then its file written", &link, heard_after(&link, || std::fs::write(&one, "3").unwrap()));
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// What `covers` says is what's heard. A link whose file can't be
    /// watched (mode 000: found, but its watch refused) isn't covered,
    /// though its folder is watched, which hears it pointed elsewhere but
    /// not its file written. A file in a folder that can't be read isn't;
    /// once the folder can be, a second watch of it while the first lives
    /// is, and both hear it written. The same of a folder that can't be
    /// read itself, whose own folder hears it come or go but not what's
    /// made in it. A link whose file's folder is made where it can't be
    /// watched is no longer covered, and its watch is told so; and a file
    /// whose folder is swapped for one that can't be watched. The link
    /// and the folder were said covered, the second watch joined the
    /// first as it was placed, neither hearing the file or the item, and
    /// the last two watches weren't told, so Logs waited half a minute.
    #[test]
    fn covers_says_what_is_heard() {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        // SAFETY: no arguments.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("covers_says_what_is_heard: as root, every file can be watched; not run");
            return;
        }
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().to_path_buf();
        let (closed, shut, locked) = (dir.join("closed"), dir.join("shut"), dir.join("locked"));
        let (file, logs, spool) = (shut.join("file"), dir.join("logs"), dir.join("spool"));
        std::fs::write(&closed, "1").unwrap();
        std::fs::create_dir(&shut).unwrap();
        std::fs::write(&file, "1").unwrap();
        std::fs::create_dir(&spool).unwrap();
        let _open = Open(vec![closed.clone(), shut.clone(), locked.clone(), logs.clone(), spool.clone()]);
        for p in [&closed, &shut] {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        let mut wrong = Vec::new();
        let link = dir.join("app.log");
        std::os::unix::fs::symlink(&closed, &link).unwrap();
        let w = watch([link.clone()], |_| {}).unwrap();
        if w.covers(&link) {
            wrong.push("a link whose file can't be watched: covered".to_owned());
        }
        drop(w);
        // The parent hears chmod on this name, but a write through a
        // second name in a different folder reaches only the file watch.
        let alias = spool.join("alias");
        std::fs::hard_link(&closed, &alias).unwrap();
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o200)).unwrap();
        let (tx, rx) = mpsc::channel();
        let w = watch([closed.clone()], told(tx)).unwrap();
        let before = w.covers(&closed);
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o600)).unwrap();
        caught_up(&w, &rx, &dir).unwrap();
        std::fs::write(&alias, "second").unwrap();
        let heard = caught_up(&w, &rx, &dir).unwrap();
        if before || !w.covers(&closed) || !heard.iter().flatten().any(|p| p == &closed) {
            wrong.push(format!("hard link covered before {before}, after {}, heard {heard:?}", w.covers(&closed)));
        }
        drop(w);
        let (tx, first_rx) = mpsc::channel();
        let first = watch([file.clone()], move |p| tx.send(p.to_vec()).unwrap()).unwrap();
        if first.covers(&file) {
            wrong.push("a file in a folder that can't be read: covered".to_owned());
        }
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o700)).unwrap();
        let (tx, second_rx) = mpsc::channel();
        let second = watch([file.clone()], move |p| tx.send(p.to_vec()).unwrap()).unwrap();
        let covered = (first.covers(&file), second.covers(&file));
        caught_up(&first, &first_rx, &dir).unwrap();
        caught_up(&second, &second_rx, &dir).unwrap();
        std::fs::write(&file, "2").unwrap();
        let heard = (next(&first_rx), next(&second_rx));
        if covered != (true, true) || heard != (vec![file.clone()], vec![file.clone()]) {
            wrong.push(format!("its folder readable, a second watch: covered {covered:?}, heard {heard:?}"));
        }
        drop((first, second));
        // A folder that can't be read (mode 0300: its items can be made).
        std::fs::DirBuilder::new().mode(0o300).create(&locked).unwrap();
        let (tx, first_rx) = mpsc::channel();
        let first = watch([locked.clone()], move |p| tx.send(p.to_vec()).unwrap()).unwrap();
        if first.covers(&locked) {
            wrong.push("a folder that can't be read: covered".to_owned());
        }
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        let (tx, second_rx) = mpsc::channel();
        let second = watch([locked.clone()], move |p| tx.send(p.to_vec()).unwrap()).unwrap();
        let covered = (first.covers(&locked), second.covers(&locked));
        caught_up(&first, &first_rx, &dir).unwrap();
        caught_up(&second, &second_rx, &dir).unwrap();
        std::fs::write(locked.join("item"), "1").unwrap();
        let heard = (next(&first_rx), next(&second_rx));
        let item = vec![locked.clone(), locked.join("item")];
        if covered != (true, true) || heard != (item.clone(), item) {
            wrong.push(format!("the folder readable, a second watch: covered {covered:?}, heard {heard:?}"));
        }
        drop((first, second));
        // A link to a file whose folder isn't there yet, heard from the
        // link's own folder; that folder made where it can't be watched.
        let rotated = dir.join("rotated.log");
        std::os::unix::fs::symlink("logs/current", &rotated).unwrap();
        let (tx, rx) = mpsc::channel();
        let w = watch([rotated.clone()], move |p| tx.send(p.to_vec()).unwrap()).unwrap();
        let before = w.covers(&rotated);
        caught_up(&w, &rx, &dir).unwrap();
        std::fs::DirBuilder::new().mode(0o300).create(&logs).unwrap();
        let told = next(&rx);
        if !before || told != [rotated.clone()] || w.covers(&rotated) {
            wrong.push(format!("its file's folder made unreadable: covered before {before}, told {told:?}, covered after {}", w.covers(&rotated)));
        }
        drop(w);
        // A file not there yet, heard from its folder; the folder moved
        // away and one that can't be watched put in its place, both in
        // one burst (the watch thread held off meanwhile), so its watch
        // is lost before it's looked at again.
        let current = spool.join("current");
        let (tx, rx) = mpsc::channel();
        let w = watch([current.clone()], move |p| tx.send(p.to_vec()).unwrap()).unwrap();
        let before = w.covers(&current);
        caught_up(&w, &rx, &dir).unwrap();
        {
            let _held = service().unwrap().state.lock().unwrap();
            std::fs::rename(&spool, dir.join("spool.old")).unwrap();
            std::fs::DirBuilder::new().mode(0o300).create(&spool).unwrap();
        }
        let told = next(&rx);
        if !before || told != [current.clone()] || w.covers(&current) {
            wrong.push(format!("its folder swapped for one that can't be read: covered before {before}, told {told:?}, covered after {}", w.covers(&current)));
        }
        drop(w);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Modes put back, so a test's folder can be removed whatever happens.
    struct Open(Vec<PathBuf>);

    impl Drop for Open {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt as _;
            for p in &self.0 {
                let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700));
            }
        }
    }

    /// What a second watch changes as it follows a path, the folder a
    /// path rests on swapped or made then, is told to the watch following
    /// before it. A folder swapped for one that can't be watched as
    /// another path in it is followed: told, and no longer covered (its
    /// old watch let go, the move's event named nothing). A link's file
    /// made as a second watch joins: told (the join's look kept it come,
    /// so the burst found nothing new). A folder that couldn't be watched
    /// made watchable, and watched for another path in it: told it's
    /// covered; then swapped for one that can't be: told (it read as
    /// never covered, though `covers` had said it was). A folder followed
    /// itself, and for its items, swapped for another as a path in it is
    /// followed: told to both (its old watch let go, its move named
    /// nothing). Each went untold: Logs waited half a minute, and a
    /// window listing the folder kept the old one's items. A file that
    /// can't be read, heard by name from its folder, is told once when
    /// the folder is swapped: as another path in it is followed, the file
    /// written just before (and once it is moved into the new folder
    /// itself), or in one burst for a folder whose file can't be read
    /// either; and so is a link whose folder is swapped for one with a
    /// link to the same file. Its followers weren't told, and it read as
    /// covered.
    #[test]
    fn a_change_made_as_another_path_is_followed_is_told() {
        use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
        // SAFETY: no arguments.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("a_change_made_as_another_path_is_followed_is_told: as root, every file can be watched; not run");
            return;
        }
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().to_path_buf();
        let (queue, tail, pool) = (dir.join("queue"), dir.join("tail"), dir.join("pool"));
        let _open = Open(vec![queue.clone(), pool.clone()]);
        let swap = |folder: &Path, to: &Path| {
            std::fs::rename(folder, to).unwrap();
            std::fs::DirBuilder::new().mode(0o300).create(folder).unwrap();
        };
        let mut wrong = Vec::new();
        // A folder swapped as another path in it is followed (the change
        // made then, by the watch thread's lock, before it can look).
        std::fs::create_dir(&queue).unwrap();
        let current = queue.join("current");
        let (tx, rx) = mpsc::channel();
        let w = watch([current.clone()], move |p| tx.send(p.to_vec()).unwrap()).unwrap();
        let before = w.covers(&current);
        caught_up(&w, &rx, &dir).unwrap();
        let (folder, to) = (queue.clone(), dir.join("queue.old"));
        between(&queue.join("other"), When::Looked, move || swap(&folder, &to));
        let other = watch([queue.join("other")], |_| {}).unwrap();
        let told = next(&rx);
        if !before || told != [current.clone()] || w.covers(&current) {
            wrong.push(format!("its folder swapped as another path in it was followed: covered before {before}, told {told:?}, covered after {}", w.covers(&current)));
        }
        drop((w, other));
        // A link's file made as a second watch joins it.
        let rolled = dir.join("rolled.log");
        std::os::unix::fs::symlink("tail/current", &rolled).unwrap();
        let (tx, rx) = mpsc::channel();
        let w = watch([rolled.clone()], move |p| tx.send(p.to_vec()).unwrap()).unwrap();
        caught_up(&w, &rx, &dir).unwrap();
        let made = tail.clone();
        between(&dir.join("trigger"), When::Looked, move || {
            std::fs::create_dir(&made).unwrap();
            std::fs::write(made.join("current"), "1").unwrap();
        });
        let second = watch([dir.join("trigger"), rolled.clone()], |_| {}).unwrap();
        let told = next(&rx);
        if told != [rolled.clone()] || !w.covers(&rolled) {
            wrong.push(format!("its file made as a second watch joined: told {told:?}, covered {}", w.covers(&rolled)));
        }
        drop((w, second));
        // A folder made watchable, watched for another path in it, then
        // swapped for one that can't be.
        std::fs::DirBuilder::new().mode(0o300).create(&pool).unwrap();
        let current = pool.join("current");
        let (tx, rx) = mpsc::channel();
        let w = watch([current.clone()], move |p| tx.send(p.to_vec()).unwrap()).unwrap();
        let first = w.covers(&current);
        std::fs::set_permissions(&pool, std::fs::Permissions::from_mode(0o700)).unwrap();
        let other = watch([pool.join("other")], |_| {}).unwrap();
        let gained = next(&rx);
        let before = w.covers(&current);
        swap(&pool, &dir.join("pool.old"));
        let told = next(&rx);
        if first || gained != [current.clone()] || !before || told != [current.clone()] || w.covers(&current) {
            wrong.push(format!(
                "its folder watched for another path, then swapped: covered at first {first}, told {gained:?} as watched, covered then {before}, told {told:?} as swapped, covered after {}",
                w.covers(&current)
            ));
        }
        drop((w, other));
        // A folder followed itself, and for its items, swapped for another
        // that can be watched as a path in it is followed.
        let inbox = dir.join("inbox");
        std::fs::create_dir(&inbox).unwrap();
        let (tx, rx) = mpsc::channel();
        let w = watch([inbox.clone()], move |p| tx.send(p.to_vec()).unwrap()).unwrap();
        let (tx, entries_rx) = mpsc::channel();
        let entries = watch_dir_entries([inbox.clone()], &[], move |p| tx.send(p.to_vec()).unwrap()).unwrap();
        let (folder, to) = (inbox.clone(), dir.join("inbox.old"));
        between(&inbox.join("other"), When::Looked, move || {
            std::fs::rename(&folder, &to).unwrap();
            std::fs::create_dir(&folder).unwrap();
            std::fs::write(folder.join("item"), "1").unwrap();
        });
        let other = watch([inbox.join("other")], |_| {}).unwrap();
        let told = (next(&rx), next(&entries_rx));
        if told != (vec![inbox.clone()], vec![inbox.clone()]) {
            wrong.push(format!("a folder followed itself and for its items, swapped as a path in it was followed: told {told:?}"));
        }
        drop((w, entries, other));
        // A path heard by name from its folder, the folder swapped.
        std::fs::write(dir.join("shared"), "1").unwrap();
        let steps = ["its file written, as another path in it was followed", "its file written and moved into the new one", "in one burst", "a link in each to the same file"];
        for (i, step) in steps.iter().enumerate() {
            let (tray, new, old) = (dir.join(format!("tray.{i}")), dir.join(format!("new.{i}")), dir.join(format!("old.{i}")));
            let current = tray.join("current");
            for folder in [&tray, &new] {
                let file = folder.join("current");
                std::fs::create_dir(folder).unwrap();
                match i {
                    3 => std::os::unix::fs::symlink("../shared", &file).unwrap(),
                    1 if folder == &new => {}
                    _ => std::fs::OpenOptions::new().write(true).create_new(true).mode(0o200).open(&file).map(drop).unwrap(),
                }
            }
            let (tx, rx) = mpsc::channel();
            let w = watch([current.clone()], move |p| tx.send(p.to_vec()).unwrap()).unwrap();
            let before = w.covers(&current);
            caught_up(&w, &rx, &dir).unwrap();
            let file = current.clone();
            let swap = move || {
                if i < 2 {
                    std::fs::write(&file, "2").unwrap();
                }
                std::fs::rename(file.parent().unwrap(), &old).unwrap();
                if i == 1 {
                    std::fs::rename(old.join("current"), new.join("current")).unwrap();
                }
                std::fs::rename(&new, file.parent().unwrap()).unwrap();
            };
            let other = if i == 2 {
                let _held = service().unwrap().state.lock().unwrap();
                swap();
                None
            } else {
                between(&tray.join("other"), When::Looked, swap);
                watch([tray.join("other")], |_| {})
            };
            // (Twice, as a second call would come a burst after the first.)
            let told: Vec<_> = (0..2).flat_map(|_| caught_up(&w, &rx, &dir).unwrap()).filter(|c| c.contains(&current)).collect();
            if !before || told != [[current.clone()]] || !w.covers(&current) {
                wrong.push(format!("its folder swapped, {step}: covered before {before}, told {told:?}, covered after {}", w.covers(&current)));
            }
            drop((w, other));
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A call owed to the watches following a path, all stopped before
    /// it was made, isn't made to the watch following it next: told of a
    /// change it never saw (covered, as it was when it began; or its
    /// folder swapped for the one it began with). A path in that folder
    /// still followed is told what came with the new one. Run alone in a
    /// process of its own, as it holds the watch thread.
    #[test]
    fn a_change_owed_to_watches_gone_isnt_told_to_the_next() {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        const NAME: &str = "a_change_owed_to_watches_gone_isnt_told_to_the_next";
        // SAFETY: no arguments.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("{NAME}: as root, every file can be watched; not run");
            return;
        }
        if alone(NAME) {
            return;
        }
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().to_path_buf();
        let (pool, hold) = (dir.join("pool"), dir.join("hold"));
        let current = pool.join("current");
        let _open = Open(vec![pool.clone()]);
        // The watch thread held in a call until let go, so nothing owed is
        // made meanwhile.
        let (held_tx, held) = mpsc::channel();
        let (go, go_rx) = mpsc::channel::<()>();
        let go_rx = std::sync::Mutex::new(go_rx);
        let holder = watch([hold.clone()], move |_| {
            let _ = held_tx.send(());
            let _ = go_rx.lock().unwrap().recv();
        })
        .unwrap();
        std::fs::write(&hold, "1").unwrap();
        held.recv_timeout(Duration::from_secs(60)).expect("the watch thread held");
        std::fs::DirBuilder::new().mode(0o300).create(&pool).unwrap();
        let first = watch([current.clone()], |_| {}).unwrap();
        std::fs::set_permissions(&pool, std::fs::Permissions::from_mode(0o700)).unwrap();
        let second = watch([current.clone()], |_| {}).unwrap();
        let owed = second.covers(&current);
        drop((first, second));
        let (tx, rx) = mpsc::channel();
        let then = watch([current.clone()], move |p| tx.send(p.to_vec()).unwrap()).unwrap();
        // A folder swapped, and a path in it followed, so its watch is
        // made again and the old one's events name nothing: all who
        // followed it stopped, or one who follows another path in it not.
        let (inbox, tray) = (dir.join("inbox"), dir.join("tray"));
        let (tx, came_rx) = mpsc::channel();
        let mut kept = None;
        for folder in [&inbox, &tray] {
            std::fs::create_dir(folder).unwrap();
            let first = watch([folder.clone()], |_| {}).unwrap();
            if folder == &tray {
                let tx = tx.clone();
                kept = watch([tray.join("came")], move |p| tx.send(p.to_vec()).unwrap());
            }
            std::fs::rename(folder, folder.with_extension("old")).unwrap();
            std::fs::create_dir(folder).unwrap();
            std::fs::write(folder.join("came"), "1").unwrap();
            let second = watch([folder.join("other")], |_| {}).unwrap();
            drop((first, second));
        }
        let fresh = [&inbox, &tray].map(|folder| {
            let (tx, rx) = mpsc::channel();
            (folder, watch([folder.clone()], move |p| tx.send(p.to_vec()).unwrap()).unwrap(), rx)
        });
        drop(go);
        let told: Vec<_> = caught_up(&then, &rx, &dir).unwrap().into_iter().filter(|c| c.contains(&current)).collect();
        let mut wrong = Vec::new();
        if !owed || !told.is_empty() {
            wrong.push(format!("a gain owed to watches gone: owed {owed}, told the next {told:?}"));
        }
        for (folder, w, rx) in &fresh {
            let told: Vec<_> = caught_up(w, rx, &dir).unwrap().into_iter().filter(|c| c.contains(folder)).collect();
            if !told.is_empty() {
                wrong.push(format!("{} swapped before it was followed: told {told:?}", folder.display()));
            }
        }
        let came = caught_up(kept.as_ref().unwrap(), &came_rx, &dir).unwrap().concat();
        if came != [tray.join("came")] {
            wrong.push(format!("a file that came with its folder: told {came:?}"));
        }
        drop((then, holder, fresh, kept));
        assert!(wrong.is_empty(), "{wrong:#?}");
        println!("{NAME}: ran alone");
    }

    /// Runs the test `name` alone, in a process of its own, as what it
    /// does reaches every watch of the process (what it can open, the
    /// watch thread): false in that process (its parent named in
    /// `OLO_WATCH_TEST_ALONE`, and its arguments those it was given);
    /// else true, once it has run there, passed and said so.
    fn alone(name: &str) -> bool {
        const ALONE: &str = "OLO_WATCH_TEST_ALONE";
        // SAFETY: no arguments.
        let parent = unsafe { libc::getppid() };
        let args = ["--exact", &format!("tests::{name}"), "--nocapture", "--test-threads", "1"].map(String::from);
        // (Both, so a mark a test runner passes on never runs it among
        // the others.)
        if std::env::var(ALONE).is_ok_and(|v| v == format!("{name} {parent}")) && std::env::args().skip(1).eq(args.iter().cloned()) {
            return false;
        }
        let (exe, mark) = (std::env::current_exe().unwrap(), format!("{name} {}", std::process::id()));
        // Started from a thread whose descriptors are stdio alone (a table
        // of its own, the rest not copied): started from this process's,
        // it held the files other tests had open until it began, and
        // their closes came late, heard by their watches as changes.
        let out = std::thread::spawn(move || {
            // SAFETY: gives this thread a table of its own; no other's
            // descriptors are closed.
            assert_eq!(unsafe { libc::close_range(3, u32::MAX, libc::CLOSE_RANGE_UNSHARE as i32) }, 0);
            std::process::Command::new(exe).args(&args).env(ALONE, mark).output()
        })
        .join()
        .unwrap()
        .unwrap();
        let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success() && said.contains("1 passed;") && said.contains(&format!("{name}: ran alone")), "{name}: {said}");
        true
    }

    /// With every descriptor in use, a path is still watched, by path
    /// (which needs none): a file followed is covered and heard written,
    /// and a link pointed at another file as its watch is made and back
    /// after is heard as its file is written, as the inode of a watch
    /// made by path isn't known, so isn't trusted. Each watch needed a
    /// descriptor of its own for a moment, and with none, nothing was
    /// watched. A folder watched for another path keeps hearing its items
    /// when a link watched by path named it for that moment: the link's
    /// watch, a file's, had replaced what the folder's heard. Run alone in
    /// a process of its own.
    #[test]
    fn with_no_descriptor_left_a_path_is_still_watched() {
        const NAME: &str = "with_no_descriptor_left_a_path_is_still_watched";
        if alone(NAME) {
            return;
        }
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().to_path_buf();
        let (a, b) = (dir.join("a"), dir.join("b"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        let (plain, link, one, two) = (a.join("plain.log"), a.join("during.log"), b.join("one"), b.join("two"));
        let (shared, folder) = (a.join("shared.log"), b.join("folder"));
        for f in [&plain, &one, &two] {
            std::fs::write(f, "1").unwrap();
        }
        std::fs::create_dir(&folder).unwrap();
        point(&link, &one);
        point(&shared, &one);
        // A folder watched while a descriptor is free.
        let (tx, folder_rx) = mpsc::channel();
        let folder_w = watch([folder.clone()], move |p| tx.send(p.to_vec()).unwrap()).unwrap();
        // The service begun, then every descriptor taken (at most 256).
        drop(watch([dir.clone()], |_| {}).unwrap());
        let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: a valid rlimit to fill, then to set.
        unsafe {
            assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit), 0);
            limit.rlim_cur = limit.rlim_cur.min(256);
            assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &limit), 0);
        }
        let mut held = Vec::new();
        let take = |held: &mut Vec<std::fs::File>| {
            while let Ok(f) = std::fs::File::open("/dev/null") {
                held.push(f);
            }
        };
        take(&mut held);
        let mut wrong = Vec::new();
        let (tx, rx) = mpsc::channel();
        let w = watch([plain.clone()], move |p| tx.send(p.to_vec()).unwrap()).unwrap();
        let covered = w.covers(&plain);
        held.pop();
        std::fs::write(&plain, "2").unwrap();
        let heard = next(&rx);
        drop(w);
        if !covered || heard != [plain.clone()] {
            wrong.push(format!("a file: covered {covered}, heard {heard:?}"));
        }
        take(&mut held);
        let (to, away) = ((link.clone(), two.clone()), (link.clone(), one.clone()));
        between(&link, When::Watching, move || point(&to.0, &to.1));
        between(&link, When::Wanted(link.clone()), move || point(&away.0, &away.1));
        let got = heard_after(&link, || {
            held.pop();
            std::fs::write(&one, "2").unwrap();
        });
        if got != (true, vec![link.clone()]) {
            wrong.push(format!("a link pointed at another file as its watch was made and back: changes made, heard {got:?}"));
        }
        take(&mut held);
        let (to, away) = ((shared.clone(), folder.clone()), (shared.clone(), one.clone()));
        between(&shared, When::Watching, move || point(&to.0, &to.1));
        between(&shared, When::Wanted(shared.clone()), move || point(&away.0, &away.1));
        let w = watch([shared.clone()], |_| {}).unwrap();
        let made = BETWEEN.with_borrow(Vec::is_empty);
        caught_up(&folder_w, &folder_rx, &b).unwrap();
        std::fs::create_dir(folder.join("child")).unwrap();
        let heard = next(&folder_rx);
        drop(w);
        if !made || heard != [folder.clone(), folder.join("child")] {
            wrong.push(format!("a folder another link named as its watch was made: changes made {made}, the folder's item heard {heard:?}"));
        }
        drop((held, folder_w));
        assert!(wrong.is_empty(), "{wrong:#?}");
        println!("{NAME}: ran alone");
    }

    /// A call that panics leaves the program's other watches told: it
    /// ended the watch thread they share, and nothing was heard again.
    /// Run alone in a process of its own.
    #[test]
    fn a_call_that_panics_leaves_the_others_told() {
        const NAME: &str = "a_call_that_panics_leaves_the_others_told";
        if alone(NAME) {
            return;
        }
        let scratch = tempfile::tempdir().unwrap();
        let (faulty, sound) = (scratch.path().join("faulty"), scratch.path().join("sound"));
        let (tx, called) = mpsc::channel();
        let _faulty = watch([faulty.clone()], move |_| {
            tx.send(()).unwrap();
            panic!("a watcher's own fault");
        })
        .unwrap();
        let (tx, rx) = mpsc::channel();
        let _sound = watch([sound.clone()], move |p| tx.send(p.to_vec()).unwrap()).unwrap();
        std::fs::write(&faulty, "1").unwrap();
        called.recv_timeout(Duration::from_secs(60)).expect("the faulty watch called");
        std::fs::write(&sound, "1").unwrap();
        assert_eq!(next(&rx), std::slice::from_ref(&sound), "the other watch, after one call panicked");
        println!("{NAME}: ran alone");
    }

    /// A watch is dropped with its call, though the call holds the last
    /// handle to another watch; and paths are taken from an iterator that
    /// ends another watch as it's gone through. Each ended the second
    /// watch under the lock it needs, and hung the program (a debug
    /// build's lock panics). Run alone in a process of its own, as every
    /// watch waits for that lock.
    #[test]
    fn a_watch_ended_by_anothers_call_or_paths_is_let_go() {
        const NAME: &str = "a_watch_ended_by_anothers_call_or_paths_is_let_go";
        if alone(NAME) {
            return;
        }
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("file");
        let (tx, done) = mpsc::channel();
        let steps = ["its call", "the paths of watch", "of set", "of add", "of remove"];
        std::thread::spawn(move || {
            let another = || watch([path.clone()], |_| {}).unwrap();
            // The path, once `w` is ended.
            let ending = |w: Watch| std::iter::once(w).map(|w| (drop(w), path.clone()).1);
            let owned = another();
            let owner = watch([path.clone()], move |_| _ = &owned).unwrap();
            drop(owner);
            tx.send(()).unwrap();
            let w = watch(ending(another()), |_| {}).unwrap();
            tx.send(()).unwrap();
            w.set(ending(another()));
            tx.send(()).unwrap();
            w.add(ending(another()));
            tx.send(()).unwrap();
            w.remove(ending(another()));
            tx.send(()).unwrap();
        });
        for step in steps {
            done.recv_timeout(Duration::from_secs(60)).unwrap_or_else(|e| panic!("a watch ended by {step}: {e}"));
        }
        println!("{NAME}: ran alone");
    }

    /// A link to a folder whose items are watched is told of when it's
    /// pointed at another folder (a link renamed over it): what it holds
    /// is another folder's, though the link was there all along. Its
    /// watcher was told nothing, and kept the first folder's items.
    #[test]
    fn a_folder_link_pointed_at_another_folder_is_listed_again() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().to_path_buf();
        for d in ["a", "b"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
            std::fs::write(dir.join(d).join("item"), d).unwrap();
        }
        let link = dir.join("home");
        std::os::unix::fs::symlink("a", &link).unwrap();
        let (tx, rx) = mpsc::channel();
        let w = watch_dir_entries([link.clone()], &[], move |p| tx.send(p.to_vec()).unwrap()).unwrap();
        std::os::unix::fs::symlink("b", dir.join("home.new")).unwrap();
        std::fs::rename(dir.join("home.new"), &link).unwrap();
        assert_eq!(next(&rx), std::slice::from_ref(&link), "pointed at another folder");
        drop(w);
    }

    #[test]
    fn grown_shrunk_and_shared() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().to_path_buf();
        std::fs::create_dir_all(dir.join("a")).unwrap();
        let (a, b, c) = (dir.join("a"), dir.join("b"), dir.join("c.txt"));
        let (tx1, rx1) = mpsc::channel();
        let (tx2, rx2) = mpsc::channel();
        let one = watch([a.clone()], told(tx1)).unwrap();
        let two = watch([a.clone(), c.clone()], told(tx2)).unwrap();
        // Both follow a: both hear of an item in it.
        std::fs::write(a.join("x"), "x").unwrap();
        assert_eq!(next(&rx1), [a.clone(), a.join("x")]);
        assert_eq!(next(&rx2), [a.clone(), a.join("x")]);
        // One gone, the other still hears.
        drop(one);
        caught_up(&two, &rx2, &dir).unwrap();
        std::fs::write(a.join("y"), "y").unwrap();
        assert_eq!(next(&rx2), [a.clone(), a.join("y")]);
        // Grown by a folder not there yet: made, it's heard of.
        caught_up(&two, &rx2, &dir).unwrap();
        two.add([b.clone()]);
        std::fs::create_dir(&b).unwrap();
        assert!(next(&rx2).contains(&b));
        // Removing a leaves c before b, even when b changes first.
        caught_up(&two, &rx2, &dir).unwrap();
        two.remove([a.clone()]);
        {
            let _held = service().unwrap().state.lock().unwrap();
            std::fs::write(a.join("z"), "z").unwrap();
            std::fs::write(b.join("first"), "b").unwrap();
            std::fs::write(&c, "c").unwrap();
        }
        assert_eq!(next(&rx2), [c.clone(), b.clone(), b.join("first")]);
        // Set: b kept as it was, a back.
        caught_up(&two, &rx2, &dir).unwrap();
        two.set([b.clone(), a.clone()]);
        std::fs::write(b.join("w"), "w").unwrap();
        assert_eq!(next(&rx2), [b.clone(), b.join("w")]);
        // a removed and made again, with an item: still followed.
        caught_up(&two, &rx2, &dir).unwrap();
        std::fs::remove_dir_all(&a).unwrap();
        caught_up(&two, &rx2, &dir).unwrap();
        std::fs::create_dir(&a).unwrap();
        caught_up(&two, &rx2, &dir).unwrap();
        std::fs::write(a.join("v"), "v").unwrap();
        assert_eq!(next(&rx2), [a.clone(), a.join("v")]);
        drop(two);
    }

    // Run these tests in separate processes so draining the kernel queue
    // here cannot take events from another test.
    fn folder_changes(state: &mut State, after_read: impl FnOnce()) -> Vec<PathBuf> {
        let mut burst = Burst::default();
        state.read(&mut burst);
        after_read();
        let mut calls = state.calls(burst);
        assert_eq!(calls.len(), 1);
        calls.pop().unwrap().1
    }

    #[test]
    fn a_folder_still_reports_new_files_after_an_overflow_lost_its_watch() {
        const NAME: &str = "a_folder_still_reports_new_files_after_an_overflow_lost_its_watch";
        if alone(NAME) {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_path_buf();
        let _watch = watch([dir.clone()], |_| {}).unwrap();
        let mut state = service().unwrap().state.lock().unwrap();
        // The directory is deleted and its inode number reused before
        // the queue drains. Reproduce that kernel state without depending
        // on the filesystem's choice of inode or the machine's queue size.
        let wd = state.dirs[&dir].wd.unwrap();
        // SAFETY: this test owns the watch and holds the queue lock.
        assert_eq!(unsafe { libc::inotify_rm_watch(state.fd.as_raw_fd(), wd) }, 0);
        let mut ignored = [0u8; std::mem::size_of::<libc::inotify_event>()];
        assert_eq!(rustix::io::read(&state.fd, &mut ignored[..]).unwrap(), ignored.len());
        let _ = state.calls(Burst { overflow: true, ..Burst::default() });

        let new = dir.join("new");
        std::fs::write(&new, "changed").unwrap();
        assert_eq!(folder_changes(&mut state, || {}), [dir, new]);
        println!("{NAME}: ran alone");
    }

    #[test]
    fn update_files_follow_a_replaced_parent_without_waking_for_sibling_writes() {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        use std::fs;

        const NAME: &str = "update_files_follow_a_replaced_parent_without_waking_for_sibling_writes";
        if alone(NAME) {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("olo-state");
        let report = dir.join("release-a");
        let neighbor = dir.join("release-b");
        let (tx, rx) = mpsc::channel();
        let reports = follow_files([report.clone()], told(tx)).unwrap();
        assert_eq!(next(&rx), std::slice::from_ref(&report));

        let mut state = service().unwrap().state.lock().unwrap();
        let quiet = |state: &mut State| {
            // Retiring an old file watch also queues IN_IGNORED.
            let mut retired = Burst::default();
            state.read(&mut retired);
            assert!(state.calls(retired).is_empty());
            fs::write(&neighbor, "2").unwrap();
            let mut fds = [PollFd::new(&state.fd, PollFlags::IN)];
            assert_eq!(poll(&mut fds, Some(&Timespec::default())).unwrap(), 0);
            fs::write(dir.join("new"), "3").unwrap();
            fs::rename(dir.join("new"), &neighbor).unwrap();
            let mut burst = Burst::default();
            state.read(&mut burst);
            assert!(state.calls(burst).is_empty(), "another display reached this window");
        };
        fs::create_dir(&dir).unwrap();
        fs::write(&neighbor, "1").unwrap();
        assert_eq!(folder_changes(&mut state, || {}), std::slice::from_ref(&report));
        quiet(&mut state);
        fs::write(&report, "there").unwrap();
        assert_eq!(folder_changes(&mut state, || {}), std::slice::from_ref(&report));
        quiet(&mut state);
        drop(state);

        // A folder window can join and leave without losing writes
        // or keeping them enabled for the remaining file listener.
        let folder = watch([dir.clone()], |_| {}).unwrap();
        {
            let mut state = service().unwrap().state.lock().unwrap();
            fs::write(&neighbor, "4").unwrap();
            assert_eq!(folder_changes(&mut state, || {}), [dir.clone(), neighbor.clone()]);
        }
        drop(folder);
        let mut state = service().unwrap().state.lock().unwrap();
        quiet(&mut state);

        // Keep each old file alive. The file itself receives no event
        // when only its parent moves. The second swap needs a new watch.
        for retired in ["old", "older"] {
            let next = root.path().join("incoming");
            fs::create_dir(&next).unwrap();
            fs::write(next.join("release-a"), "next").unwrap();
            fs::write(next.join("release-b"), "next").unwrap();
            fs::rename(&dir, root.path().join(retired)).unwrap();
            fs::rename(&next, &dir).unwrap();
            assert_eq!(folder_changes(&mut state, || {}), std::slice::from_ref(&report));
            quiet(&mut state);
            fs::write(&report, "in place").unwrap();
            assert_eq!(folder_changes(&mut state, || {}), std::slice::from_ref(&report));
            fs::write(dir.join("new"), "published").unwrap();
            fs::rename(dir.join("new"), &report).unwrap();
            assert_eq!(folder_changes(&mut state, || {}), std::slice::from_ref(&report));
        }
        drop(state);
        drop(reports);
        println!("{NAME}: ran alone");
    }

    #[test]
    fn joining_an_existing_file_watch_tracks_the_current_parent() {
        use std::fs;

        const NAME: &str = "joining_an_existing_file_watch_tracks_the_current_parent";
        if alone(NAME) {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("live");
        let report = dir.join("release");
        for name in ["live", "one", "two"] {
            let folder = root.path().join(name);
            fs::create_dir(&folder).unwrap();
            fs::write(folder.join("release"), name).unwrap();
        }

        // A file watch alone stays on the file in the old directory.
        let plain = watch([report.clone()], |_| {}).unwrap();
        fs::rename(&dir, root.path().join("old")).unwrap();
        fs::rename(root.path().join("one"), &dir).unwrap();
        // Publish a second folder between opening and watching the first.
        let live = dir.clone();
        let base = root.path().to_owned();
        between(&dir, When::Watching, move || {
            fs::rename(&live, base.join("one")).unwrap();
            fs::rename(base.join("two"), &live).unwrap();
        });
        let (tx, rx) = mpsc::channel();
        let _watch = follow_files([report.clone()], told(tx)).unwrap();
        assert_eq!(next(&rx), std::slice::from_ref(&report));
        assert_eq!(fs::read_to_string(&report).unwrap(), "two");
        drop(plain);

        let mut state = service().unwrap().state.lock().unwrap();
        let mut joined = Burst::default();
        state.read(&mut joined);
        drop(state.calls(joined));
        fs::write(&report, "edited").unwrap();
        assert_eq!(folder_changes(&mut state, || {}), std::slice::from_ref(&report));

        // Keep each target alive as a symlink takes the folder's place
        // and is then redirected. Writes must follow the new target.
        fs::rename(&dir, root.path().join("two")).unwrap();
        for name in ["one", "two"] {
            let target = root.path().join(name);
            point(&dir, &target);
            assert_eq!(folder_changes(&mut state, || {}), std::slice::from_ref(&report));
            fs::write(target.join("release"), "published").unwrap();
            assert_eq!(folder_changes(&mut state, || {}), std::slice::from_ref(&report));
        }
        println!("{NAME}: ran alone");
    }

    #[test]
    fn waiting_for_a_missing_file_sleeps_through_its_neighbors_writes() {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        use std::fs;

        const NAME: &str = "waiting_for_a_missing_file_sleeps_through_its_neighbors_writes";
        if alone(NAME) {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("runtime");
        let alias = root.path().join("other-name");
        fs::create_dir(&dir).unwrap();
        std::os::unix::fs::symlink(&dir, &alias).unwrap();
        let missing = dir.join("backup.json");
        let neighbor = dir.join("meters.json");
        fs::write(&neighbor, "1").unwrap();
        let (tx, rx) = mpsc::channel();
        let _waiting = watch([missing.clone()], told(tx)).unwrap();
        let quiet = || {
            // Hold the reader while the kernel queues any events.
            let state = service().unwrap().state.lock().unwrap();
            fs::write(&neighbor, "2").unwrap();
            let mut fds = [PollFd::new(&state.fd, PollFlags::IN)];
            assert_eq!(poll(&mut fds, Some(&Timespec::default())).unwrap(), 0, "writing meters woke the watcher");
        };
        quiet();
        let folder = watch([dir.clone()], |_| {}).unwrap();
        // The same directory under another name uses the same kernel
        // watch. A second missing file must leave the folder's writes on.
        let _other = watch([alias.join("history.json")], |_| {}).unwrap();
        {
            let mut state = service().unwrap().state.lock().unwrap();
            fs::write(&neighbor, "3").unwrap();
            assert_eq!(folder_changes(&mut state, || {}), [dir, neighbor.clone()]);
        }
        drop(folder);
        quiet();
        fs::write(&missing, "ready").unwrap();
        assert_eq!(next(&rx), [missing]);
        println!("{NAME}: ran alone");
    }

    #[test]
    fn a_folder_created_before_its_first_watch_needs_a_listing() {
        use std::fs;
        const NAME: &str = "a_folder_created_before_its_first_watch_needs_a_listing";
        if alone(NAME) {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let shown = root.path().join("shown");
        let missing = shown.join("missing");
        let _watch = watch([shown.clone()], |_| {}).unwrap();
        let mut state = service().unwrap().state.lock().unwrap();

        fs::create_dir(&shown).unwrap();
        fs::write(shown.join("first"), "").unwrap();
        // A second listener starts watching the folder midway through the writes.
        state.follow(&missing, false);
        fs::write(shown.join("last"), "").unwrap();
        assert_eq!(folder_changes(&mut state, || {}), std::slice::from_ref(&shown));
        state.unfollow(&missing, false);

        let next = shown.join("next");
        fs::write(&next, "").unwrap();
        assert_eq!(folder_changes(&mut state, || {}), [shown, next]);
        println!("{NAME}: ran alone");
    }

    #[test]
    fn a_folder_replaced_as_another_listener_joins_needs_a_listing() {
        use std::{
            fs,
            os::unix::fs::{PermissionsExt, symlink},
        };
        const NAME: &str = "a_folder_replaced_as_another_listener_joins_needs_a_listing";
        // SAFETY: no arguments.
        if unsafe { libc::geteuid() } == 0 || alone(NAME) {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let files = root.path().join("files");
        let links = root.path().join("links");
        let shown = links.join("shown");
        fs::create_dir(&files).unwrap();
        fs::create_dir(&links).unwrap();
        symlink(&files, &shown).unwrap();
        let _open = Open(vec![links.clone()]);
        fs::set_permissions(&links, fs::Permissions::from_mode(0o300)).unwrap();
        let watch = watch([shown.clone()], |_| {}).unwrap();
        assert!(!watch.covers(&shown) && watch.unwatched([&shown]).is_empty());
        let mut state = service().unwrap().state.lock().unwrap();
        for restart in [false, true] {
            fs::rename(&files, root.path().join(format!("old-{restart}"))).unwrap();
            fs::create_dir(&files).unwrap();
            fs::write(files.join("first"), "").unwrap();
            // A second listener retries the incomplete watch before the burst.
            state.follow(&shown, false);
            state.unfollow(&shown, false);
            if restart {
                // Only the previous listeners missed the first write.
                state.unfollow(&shown, false);
                state.follow(&shown, false);
            }
            fs::write(files.join("last"), "").unwrap();
            let changed = folder_changes(&mut state, || {});
            if restart {
                assert_eq!(changed, [shown.clone(), shown.join("last")]);
            } else {
                assert_eq!(changed, std::slice::from_ref(&shown));
            }
        }
        println!("{NAME}: ran alone");
    }

    #[test]
    fn a_folder_replaced_after_reading_its_items_needs_a_new_listing() {
        use std::{fs, os::unix::fs::symlink};
        const NAME: &str = "a_folder_replaced_after_reading_its_items_needs_a_new_listing";
        if alone(NAME) {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let files = root.path().join("files");
        let links = root.path().join("links");
        let shown = links.join("shown");
        let link = || {
            fs::create_dir(&links).unwrap();
            symlink(&files, &shown).unwrap();
        };
        fs::create_dir(&files).unwrap();
        link();
        let _watch = watch([shown.clone()], |_| {}).unwrap();
        let mut state = service().unwrap().state.lock().unwrap();

        // Moving the link's folder preserves the filename from its unchanged target.
        fs::write(files.join("a"), "").unwrap();
        fs::rename(&links, root.path().join("old-links")).unwrap();
        link();
        assert_eq!(folder_changes(&mut state, || {}), [shown.clone(), shown.join("a")]);

        // Replacing the target schedules another look at the next burst.
        fs::rename(&files, root.path().join("old")).unwrap();
        fs::create_dir(&files).unwrap();
        fs::write(files.join("b"), "").unwrap();
        assert_eq!(folder_changes(&mut state, || {}), std::slice::from_ref(&shown));
        fs::remove_file(files.join("b")).unwrap();
        let changed = folder_changes(&mut state, || {
            fs::rename(&files, root.path().join("second")).unwrap();
            fs::create_dir(&files).unwrap();
            fs::write(files.join("last"), "").unwrap();
        });
        // Reporting the old deletion beside the folder would hide "last".
        assert_eq!(changed, [shown]);
        println!("{NAME}: ran alone");
    }

    /// A folder removed and made again at once, with items of the names it had and others:
    /// one who keeps its listing by what it's told, and lists it whole when told of the
    /// folder alone, has what is on disk. (Fault: told only of the items seen going from
    /// the old one, a File Manager showed five of a folder's eight for good.)
    #[test]
    fn a_folder_made_again_is_told_of_alone() {
        const GUARD: Duration = Duration::from_secs(75);
        let scratch = test_dir::new("olo-watch-again-");
        let root = scratch.path();
        let dir = root.join("shown");
        let names = |dir: &Path| std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).collect::<HashSet<_>>();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a"), "").unwrap();
        let (tx, rx) = mpsc::channel();
        let _watch = watch([dir.clone()], told(tx)).unwrap();
        let mut listed = names(&dir);
        for round in 0..40 {
            std::fs::remove_dir_all(&dir).unwrap();
            std::fs::create_dir(&dir).unwrap();
            for name in ["a", "b", "c"] {
                std::fs::write(dir.join(name), "").unwrap();
            }
            let last = dir.join(format!("last-{round}"));
            std::fs::write(&last, "").unwrap();
            while !listed.contains(&last) {
                match &rx.recv_timeout(GUARD).expect("the last item was never told of")[..] {
                    [_] => listed = names(&dir),
                    [_, items @ ..] => items.iter().for_each(|item| {
                        if item.exists() {
                            listed.insert(item.clone())
                        } else {
                            listed.remove(item)
                        };
                    }),
                    [] => {}
                }
            }
            assert_eq!(listed, names(&dir), "round {round}");
        }
    }

    /// A folder in the place of another is told of, and so is each folder followed under it
    /// that is another one now. (Fault: only the folder swapped was told of, and the file
    /// index kept what its folders had held.)
    #[test]
    fn folders_under_a_folder_swapped_for_another_are_told_of() {
        let scratch = test_dir::new("olo-watch-swapped-");
        let root = scratch.path();
        let (dir, other) = (root.join("dir"), root.join("other"));
        for dir in [&dir, &other] {
            std::fs::create_dir_all(dir.join("same/deep")).unwrap();
        }
        let followed = [root.to_owned(), dir.clone(), dir.join("same"), dir.join("same/deep")];
        let (tx, rx) = mpsc::channel();
        let _watch = watch_dir_entries(followed.clone(), &[], told(tx)).unwrap();
        std::fs::rename(&dir, root.join("gone")).unwrap();
        std::fs::rename(&other, &dir).unwrap();
        std::fs::write(root.join("last"), "").unwrap();
        // (Told in one call, or in a few.)
        let mut seen = HashSet::new();
        while !followed.iter().all(|dir| seen.contains(dir)) {
            seen.extend(rx.recv_timeout(Duration::from_secs(20)).unwrap_or_else(|_| panic!("told only of {seen:?}")));
        }
    }

    /// A folder made just as it is asked after, before the folder above it is watched for it,
    /// is watched as one that was there. (Fault: nothing told of its coming, nor of anything
    /// in it till it changed again.)
    #[test]
    fn a_folder_made_as_its_watch_is_set_up_is_followed() {
        let scratch = test_dir::new("olo-watch-meanwhile-");
        let root = scratch.path();
        let dir = root.join("dir");
        let made = dir.clone();
        MEANWHILE.set(Some(Box::new(move || std::fs::create_dir(made).unwrap())));
        let (tx, rx) = mpsc::channel();
        let watch = watch([dir.clone()], told(tx)).unwrap();
        assert!(dir.exists() && watch.unwatched([&dir]).is_empty(), "it has no watch of its own");
        std::fs::write(dir.join("x"), "").unwrap();
        assert!(rx.recv_timeout(Duration::from_secs(20)).unwrap().contains(&dir.join("x")));
    }

    fn cpu_ms() -> f64 {
        // SAFETY: getrusage fills the struct it's given.
        let mut u: libc::rusage = unsafe { std::mem::zeroed() };
        unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) };
        let t = |v: libc::timeval| v.tv_sec as f64 * 1e3 + v.tv_usec as f64 / 1e3;
        t(u.ru_utime) + t(u.ru_stime)
    }

    /// What a folder made or removed costs with many followed, as the
    /// command palette follows every folder of a home, and what the top
    /// one swapped for another costs, which holds half as many
    /// (`--ignored --nocapture`; TMPDIR on disk: it makes 45,000 folders).
    #[test]
    #[ignore]
    fn a_change_among_many() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().join("home");
        let mut folders = vec![dir.clone()];
        for a in 0..30 {
            for b in 0..1000 {
                folders.push(dir.join(format!("a{a}/b{b}")));
            }
        }
        for f in &folders {
            std::fs::create_dir_all(f).unwrap();
        }
        let (tx, rx) = mpsc::channel();
        let t = cpu_ms();
        let w = watch(folders.clone(), move |p| tx.send(p.len()).unwrap()).unwrap();
        eprintln!("watching {} folders: {:.1} ms", folders.len(), cpu_ms() - t);
        let n = 20;
        let t = cpu_ms();
        for i in 0..n {
            let new = dir.join(format!("a{}/b{i}/new", i % 30));
            std::fs::create_dir(&new).unwrap();
            rx.recv_timeout(Duration::from_secs(5)).unwrap();
            std::fs::remove_dir(&new).unwrap();
            rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        eprintln!("a folder made or removed: {:.2} ms", (cpu_ms() - t) / (2 * n) as f64);
        // As the palette does: its folders again, one more.
        let t = cpu_ms();
        for i in 0..n {
            let mut more = folders.clone();
            more.push(dir.join(format!("a0/b{i}/x")));
            w.set(more);
        }
        eprintln!("set again, one more: {:.2} ms", (cpu_ms() - t) / n as f64);
        w.set(folders.clone());
        let half = scratch.path().join("half");
        for f in folders.iter().step_by(2) {
            std::fs::create_dir_all(half.join(f.strip_prefix(&dir).unwrap())).unwrap();
        }
        while rx.try_recv().is_ok() {}
        let t = cpu_ms();
        {
            let _held = service().unwrap().state.lock().unwrap();
            std::fs::rename(&dir, scratch.path().join("old")).unwrap();
            std::fs::rename(&half, &dir).unwrap();
        }
        let (mut told, mut calls) = (0, 0);
        while told < folders.len() {
            told += rx.recv_timeout(Duration::from_secs(60)).unwrap();
            calls += 1;
        }
        // (The look after it done too: the lock is held for a burst.)
        w.add([scratch.path().join("mark")]);
        std::fs::write(scratch.path().join("mark"), "").unwrap();
        rx.recv_timeout(Duration::from_secs(60)).unwrap();
        eprintln!("the top one swapped: {told} told in {calls} calls, {:.1} ms", cpu_ms() - t);
        drop(w);
    }
}
