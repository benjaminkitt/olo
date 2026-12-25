//! Find walks folders in parallel with the file index's ignore rules
//! (skipping hidden and .gitignored files unless asked not to) and
//! `grep-searcher` reads file contents, skipping binary files. Matching
//! follows ripgrep's defaults: a literal string, smart case (case-blind
//! unless the query has a capital letter).
//!
//! Tracker's Find window's engine, and the one the Armada daemon answers a
//! file manager's Find with: each makes its own item of a path found
//! (`make`: Tracker an `Entry`, the daemon what it sends), and the rest
//! is this, once.

use olo_sync::Mutex;
use std::{
    ffi::OsStr,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use grep_matcher::Matcher;
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkMatch};
use olo_file_index::SearchRules;
use olo_files::mounts::{MOUNTINFO, Mounts};
use rayon::prelude::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Names,
    Contents,
    Either,
}

impl Mode {
    pub const LABELS: [&'static str; 3] = ["Name", "Contents", "Name or contents"];

    pub fn from_index(i: usize) -> Mode {
        match i {
            1 => Mode::Contents,
            2 => Mode::Either,
            _ => Mode::Names,
        }
    }
}

/// A result: the item (as the caller's `make` made it of its path), and
/// for a contents match the first matching line.
#[derive(Debug, Clone)]
pub struct Hit<T> {
    pub entry: T,
    pub line: Option<(u64, String)>,
}

/// Live progress, read by the window while the search runs.
#[derive(Debug, Default)]
pub struct Progress {
    pub scanned: AtomicU64,
    /// The folder most recently entered.
    pub folder: Mutex<PathBuf>,
}

pub struct Query {
    pub root: PathBuf,
    pub text: String,
    pub mode: Mode,
    /// Also look in hidden files and ones .gitignore (etc.) excludes.
    pub everything: bool,
    /// How many threads look at once (0: as many as the computer has, 12 at most).
    pub threads: usize,
    /// How folders are listed and files opened: by their paths where none
    /// (Tracker), or the caller's own way (the Armada daemon, from its
    /// home's descriptor, never through a link).
    pub reader: Option<Arc<dyn Reader>>,
}

/// What an item found in a folder is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Folder,
    File,
    /// A link (never followed), a device, a socket, a pipe.
    Other,
}

/// A caller's own way to list a folder and open a file for [`Query`].
pub trait Reader: Send + Sync {
    /// The items in folder `dir`: each one's path and what it is, a link
    /// as [`Kind::Other`]. An error ends the search as [`Step::Failed`],
    /// once the rest is looked at, except below the folder searched where
    /// it is one that went (`NotFound`, `NotADirectory`) or is another
    /// account's (`PermissionDenied`).
    fn list(&self, dir: &Path) -> std::io::Result<Vec<(PathBuf, Kind)>>;
    /// File `path`, opened to read; none where it can't be, or isn't a
    /// file.
    fn open(&self, path: &Path) -> Option<std::fs::File>;
}

/// Files larger than this are found by name but their contents aren't read.
const MAX_CONTENT_SIZE: u64 = 64 * 1024 * 1024;
/// Longest snippet of a matching line shown in the results.
const SNIPPET: usize = 160;

fn matcher(text: &str) -> Option<RegexMatcher> {
    RegexMatcherBuilder::new().fixed_strings(true).case_smart(true).build(text).ok()
}

/// Whether a name is one [`Mode::Names`] finds for `text` (none: nothing can be): for a
/// caller that looks through names it keeps, as the Armada daemon does through its index,
/// to find what a walk would.
pub fn names(text: &str) -> Option<impl Fn(&OsStr) -> bool> {
    let m = matcher(text.trim())?;
    Some(move |name: &OsStr| m.is_match(name.to_string_lossy().as_bytes()).unwrap_or(false))
}

/// What a batch of hits says of the search.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// There may be more.
    Going,
    /// That was all of it.
    Done,
    /// It ended before it had looked everywhere: a thread for it couldn't
    /// be started, one of them failed, or a folder couldn't be read.
    Failed,
}

/// Run `q` on worker threads until done or `cancel` is set. `make` makes
/// the caller's item of each path found (None: it went meanwhile, and isn't
/// a hit); `send` gets batches of hits (at most every 150 ms) and is called
/// a last time with how it ended, unless it was cancelled. An error where
/// it couldn't be started at all: `send` is never called then.
pub fn spawn<T: Send + 'static>(
    q: Query,
    cancel: Arc<AtomicBool>,
    progress: Arc<Progress>,
    make: impl Fn(&Path) -> Option<T> + Send + Sync + 'static,
    send: impl Fn(Vec<Hit<T>>, Step) + Send + 'static,
) -> std::io::Result<()> {
    spawn_with_table(q, cancel, progress, make, send, MOUNTINFO.into())
}

fn spawn_with_table<T: Send + 'static>(
    q: Query,
    cancel: Arc<AtomicBool>,
    progress: Arc<Progress>,
    make: impl Fn(&Path) -> Option<T> + Send + Sync + 'static,
    send: impl Fn(Vec<Hit<T>>, Step) + Send + 'static,
    table: PathBuf,
) -> std::io::Result<()> {
    std::thread::Builder::new().name("find".into()).spawn(move || {
        let Some(m) = matcher(q.text.trim()) else {
            send(Vec::new(), Step::Done);
            return;
        };
        // Keep the same upper bound as ignore's parallel walker. Each worker
        // reuses its search buffer, and folders can be listed in parallel.
        let most = std::thread::available_parallelism().map_or(1, |n| n.get()).min(12);
        let threads = if q.threads == 0 { most } else { q.threads.min(most) };
        // (A worker that fails ends the search, not the program.)
        let Ok(pool) = rayon::ThreadPoolBuilder::new().num_threads(threads).panic_handler(|_| {}).build() else {
            send(Vec::new(), Step::Failed);
            return;
        };
        let (tx, rx) = mpsc::channel::<Hit<T>>();
        let whole = Arc::new(AtomicBool::new(false));
        let (stop, looked) = (cancel.clone(), whole.clone());
        pool.spawn(move || {
            looked.store(walk(&q.root, q.mode, q.everything, q.reader.as_deref(), &m, &stop, &progress, &make, &tx, &table), Ordering::Release);
            // (Its end is heard once what it says is known.)
            drop(tx);
        });
        // Batch results so the window redraws a few times a second, not
        // once per hit.
        let mut batch = Vec::new();
        let mut last = Instant::now();
        loop {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(hit) => batch.push(hit),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            if !batch.is_empty() && last.elapsed() > Duration::from_millis(150) {
                send(std::mem::take(&mut batch), Step::Going);
                last = Instant::now();
            }
        }
        if !cancel.load(Ordering::Relaxed) {
            send(batch, if whole.load(Ordering::Acquire) { Step::Done } else { Step::Failed });
        }
    })?;
    Ok(())
}

/// Every item under `root` looked at, on the threads of the pool this runs
/// in: false where the mounts to leave out can't be read, and nothing was, or
/// where a folder that is there couldn't be.
#[allow(clippy::too_many_arguments)]
fn walk<T: Send>(
    root: &Path,
    mode: Mode,
    everything: bool,
    reader: Option<&dyn Reader>,
    m: &RegexMatcher,
    cancel: &AtomicBool,
    progress: &Progress,
    make: &(impl Fn(&Path) -> Option<T> + Sync),
    tx: &mpsc::Sender<Hit<T>>,
    table: &Path,
) -> bool {
    let Ok(mounts) = Mounts::read_with(table, virtual_fs) else { return false };
    let out = mounts.below(root);
    let boundary = if cfg!(test) { table.parent() } else { None };
    let parents = (!everything).then(|| SearchRules::parents(root, &mounts, boundary));
    let root = Entry { path: root.to_owned(), kind: None, rules: parents.map(Arc::new) };
    let whole = AtomicBool::new(true);
    let children = |dir: &Entry| {
        if cancel.load(Ordering::Relaxed) || dir.kind.is_some_and(|kind| kind != Kind::Folder) {
            return Vec::new();
        }
        let entries = match list(reader, &dir.path, &out) {
            Ok(entries) => entries,
            Err(e) => {
                // (One that went meanwhile, or is another account's, has nothing to find in
                // it. The folder searched has to be read.)
                if dir.kind.is_none() || !matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::PermissionDenied) {
                    whole.store(false, Ordering::Relaxed);
                }
                return Vec::new();
            }
        };
        let rules = dir.rules.as_ref().map(|r| Arc::new(r.child(&dir.path, &out)));
        let mut children = Vec::new();
        for (path, kind) in entries {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            if rules.as_ref().is_some_and(|r| !r.visible(&path, kind == Kind::Folder)) {
                continue;
            }
            children.push(Entry { path, kind: Some(kind), rules: if kind == Kind::Folder { rules.clone() } else { None } });
        }
        children
    };
    rayon::iter::walk_tree_prefix(root, children).for_each_init(
        || SearcherBuilder::new().binary_detection(BinaryDetection::quit(0)).line_number(true).build(),
        |searcher, entry| {
            let Some(kind) = entry.kind else { return };
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let path = &entry.path;
            progress.scanned.fetch_add(1, Ordering::Relaxed);
            if kind == Kind::Folder
                && let Ok(mut f) = progress.folder.try_lock()
            {
                *f = path.to_owned();
            }
            let name = path.file_name().unwrap().to_string_lossy();
            let by_name = mode != Mode::Contents && m.is_match(name.as_bytes()).unwrap_or(false);
            let line = if !by_name && mode != Mode::Names && kind == Kind::File { first_match(searcher, m, path, reader) } else { None };
            if (by_name || line.is_some())
                && let Some(entry) = make(path)
            {
                let _ = tx.send(Hit { entry, line });
            }
        },
    );
    whole.into_inner()
}

struct Entry {
    path: PathBuf,
    kind: Option<Kind>,
    rules: Option<Arc<SearchRules>>,
}

/// The items of folder `dir`, by the caller's reader or by its path, the
/// mounts left out (`out`) never looked at. An error where one couldn't be
/// told from a folder, whose items would be missed: not of one that went
/// meanwhile, or is another account's.
fn list(reader: Option<&dyn Reader>, dir: &Path, out: &std::collections::HashSet<PathBuf>) -> std::io::Result<Vec<(PathBuf, Kind)>> {
    if let Some(reader) = reader {
        return Ok(reader.list(dir)?.into_iter().filter(|(path, _)| !out.contains(path)).collect());
    }
    let mut items = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        // Even file_type can stat a mount if readdir returned DT_UNKNOWN.
        if out.contains(&path) {
            continue;
        }
        let kind = entry.file_type();
        #[cfg(test)]
        let kind = tests::told(&path, kind);
        let kind = match kind {
            Ok(kind) => kind,
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::PermissionDenied) => continue,
            Err(e) => return Err(e),
        };
        items.push((
            path,
            if kind.is_dir() {
                Kind::Folder
            } else if kind.is_file() {
                Kind::File
            } else {
                Kind::Other
            },
        ));
    }
    Ok(items)
}

/// In addition to the mounts the index skips, leave out kernel files
/// and runtime state. Keep real disks under /run/media.
fn virtual_fs(dir: &Path, kind: &[u8]) -> bool {
    matches!(
        kind,
        b"proc"
            | b"sysfs"
            | b"devtmpfs"
            | b"devpts"
            | b"cgroup"
            | b"cgroup2"
            | b"securityfs"
            | b"debugfs"
            | b"tracefs"
            | b"fusectl"
            | b"configfs"
            | b"bpf"
            | b"pstore"
            | b"efivarfs"
            | b"mqueue"
            | b"hugetlbfs"
            | b"binfmt_misc"
            | b"rpc_pipefs"
    ) || kind == b"tmpfs" && (dir.starts_with("/run") && !dir.starts_with("/run/media") || dir.starts_with("/dev"))
}

/// The first line of `path` that matches, with its number.
fn first_match(searcher: &mut Searcher, m: &RegexMatcher, path: &Path, reader: Option<&dyn Reader>) -> Option<(u64, String)> {
    let mut found = None;
    match reader {
        Some(reader) => {
            let file = reader.open(path)?;
            if file.metadata().map(|md| md.len() > MAX_CONTENT_SIZE).unwrap_or(true) {
                return None;
            }
            let _ = searcher.search_file(m, &file, First(&mut found));
        }
        None => {
            if std::fs::metadata(path).map(|md| md.len() > MAX_CONTENT_SIZE).unwrap_or(true) {
                return None;
            }
            let _ = searcher.search_path(m, path, First(&mut found));
        }
    }
    found
}

/// A sink that keeps the first match and stops.
struct First<'a>(&'a mut Option<(u64, String)>);

impl Sink for First<'_> {
    type Error = std::io::Error;

    fn matched(&mut self, _: &Searcher, mat: &SinkMatch<'_>) -> Result<bool, Self::Error> {
        let text = String::from_utf8_lossy(mat.bytes());
        let text = text.trim();
        let snippet: String = if text.chars().count() > SNIPPET { text.chars().take(SNIPPET).chain(['…']).collect() } else { text.to_owned() };
        *self.0 = Some((mat.line_number().unwrap_or(0), snippet));
        Ok(false)
    }
}

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;
#[cfg(test)]
#[path = "../../../tools/dev/test_mounts.rs"]
mod test_mounts;

#[cfg(test)]
mod tests {
    use super::*;

    /// An item on a disk whose folders don't say what is in them (some FUSE ones, an old NFS):
    /// it has to be asked, and can't say, for this reason.
    static UNTOLD: std::sync::Mutex<Option<(PathBuf, i32)>> = std::sync::Mutex::new(None);

    pub(super) fn told(path: &Path, kind: std::io::Result<std::fs::FileType>) -> std::io::Result<std::fs::FileType> {
        match UNTOLD.lock().unwrap().as_ref().filter(|(untold, _)| untold == path) {
            Some((_, error)) => Err(std::io::Error::from_raw_os_error(*error)),
            None => kind,
        }
    }

    /// Each hit made as its path (the name and the path are what's asked).
    fn search(root: &Path, text: &str, mode: Mode, everything: bool, table: &Path) -> Vec<Hit<PathBuf>> {
        let (all, ended) = search_with(root, text, mode, everything, table, |p| Some(p.to_owned()));
        assert_eq!(ended, Step::Done);
        all
    }

    fn search_with(root: &Path, text: &str, mode: Mode, everything: bool, table: &Path, make: impl Fn(&Path) -> Option<PathBuf> + Send + Sync + 'static) -> (Vec<Hit<PathBuf>>, Step) {
        run(Query { root: root.into(), text: text.into(), mode, everything, threads: 0, reader: None }, table, make)
    }

    fn run(query: Query, table: &Path, make: impl Fn(&Path) -> Option<PathBuf> + Send + Sync + 'static) -> (Vec<Hit<PathBuf>>, Step) {
        let (tx, rx) = mpsc::channel();
        spawn_with_table(
            query,
            Arc::new(AtomicBool::new(false)),
            Arc::default(),
            make,
            move |hits, step| {
                let _ = tx.send((hits, step));
            },
            table.to_owned(),
        )
        .unwrap();
        let mut all = Vec::new();
        const HANG_GUARD: Duration = Duration::from_secs(75);
        let deadline = Instant::now() + HANG_GUARD;
        let ended = loop {
            let (hits, step) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("Find did not finish");
            all.extend(hits);
            if step != Step::Going {
                break step;
            }
        };
        all.sort_by(|a, b| a.entry.cmp(&b.entry));
        (all, ended)
    }

    /// A search one of whose threads fails says it didn't look everywhere. (Fault: it said
    /// it was done, with nothing found.)
    #[test]
    fn a_search_that_fails_half_way_never_says_it_is_done() {
        let scratch = test_dir::new("failed");
        std::fs::write(scratch.path().join("needle"), "").unwrap();
        let table = scratch.path().join("mountinfo");
        std::fs::write(&table, "").unwrap();
        let (hits, ended) = search_with(scratch.path(), "needle", Mode::Names, true, &table, |_| panic!("a worker of the test's fails"));
        assert_eq!((hits.len(), ended), (0, Step::Failed));
    }

    /// A folder whose disk fails leaves the search unfinished, whatever else it found, and so
    /// does one searched that can't be read. One below it that went, or is another
    /// account's, has nothing to find. An item the disk can't say is a folder is as much of one.
    /// (Faults: each was an empty folder, and the search said that was all; so was that item.)
    #[test]
    fn a_folder_that_cannot_be_read_is_no_empty_one() {
        struct Failing(PathBuf, i32);
        impl Reader for Failing {
            fn list(&self, dir: &Path) -> std::io::Result<Vec<(PathBuf, Kind)>> {
                if dir == self.0 {
                    return Err(std::io::Error::from_raw_os_error(self.1));
                }
                Ok(vec![(dir.join("needle"), Kind::File), (dir.join("sub"), Kind::Folder)])
            }

            fn open(&self, _: &Path) -> Option<std::fs::File> {
                None
            }
        }
        let scratch = test_dir::new("unread");
        let table = scratch.path().join("mountinfo");
        std::fs::write(&table, "").unwrap();
        let root = scratch.path().join("root");
        for (failing, error, expected) in [
            (root.join("sub"), libc::EIO, (1, Step::Failed)),
            (root.join("sub"), libc::ENOENT, (1, Step::Done)),
            (root.join("sub"), libc::EACCES, (1, Step::Done)),
            (root.clone(), libc::EACCES, (0, Step::Failed)),
            (root.clone(), libc::EIO, (0, Step::Failed)),
        ] {
            let reader: Option<Arc<dyn Reader>> = Some(Arc::new(Failing(failing, error)));
            let (hits, ended) = run(Query { root: root.clone(), text: "needle".into(), mode: Mode::Names, everything: true, threads: 0, reader }, &table, |p| Some(p.to_owned()));
            assert_eq!((hits.len(), ended), expected, "error {error}");
        }
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/needle"), "").unwrap();
        for (error, expected) in [(libc::EIO, (0, Step::Failed)), (libc::ENOENT, (0, Step::Done))] {
            *UNTOLD.lock().unwrap() = Some((root.join("sub"), error));
            let (hits, ended) = search_with(&root, "needle", Mode::Names, true, &table, |p| Some(p.to_owned()));
            assert_eq!((hits.len(), ended), expected, "error {error} of what it is");
        }
        *UNTOLD.lock().unwrap() = None;
    }

    #[test]
    fn names_contents_and_filters() {
        let scratch = test_dir::new("olo-find-");
        let dir = scratch.path().join("root");
        let table = scratch.path().join("mountinfo");
        test_mounts::write(&table, &[]);
        let run = |root: &Path, text: &str, mode, all| search(root, text, mode, all, &table);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::create_dir_all(dir.join(".hidden")).unwrap();
        std::fs::write(dir.join("Report.txt"), "nothing here\n").unwrap();
        std::fs::write(dir.join("sub/notes.md"), "line one\nthe quarterly REPORT is due\n").unwrap();
        std::fs::write(dir.join("sub/blob.bin"), b"report\0\x01\x02").unwrap();
        std::fs::write(dir.join(".hidden/report-old.txt"), "x").unwrap();
        // .gitignore applies only inside a git repo unless require_git is off.
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join(".gitignore"), "ignored/\n").unwrap();
        std::fs::create_dir_all(dir.join("ignored")).unwrap();
        std::fs::write(dir.join("ignored/report.log"), "report").unwrap();

        let names = |hits: &[Hit<PathBuf>]| hits.iter().map(|h| h.entry.file_name().unwrap().to_string_lossy().into_owned()).collect::<Vec<_>>();

        // Smart case: lower-case query is case-blind.
        assert_eq!(names(&run(&dir, "report", Mode::Names, false)), ["Report.txt"]);
        // A capital makes it case-sensitive.
        assert!(run(&dir, "REPORT", Mode::Names, false).is_empty());
        // Contents: first matching line with its number; binaries skipped.
        let c = run(&dir, "report", Mode::Contents, false);
        assert_eq!(names(&c), ["notes.md"]);
        assert_eq!(c[0].line, Some((2, "the quarterly REPORT is due".into())));
        // Hidden and ignored files only when asked.
        let all = names(&run(&dir, "report", Mode::Names, true));
        assert!(all.contains(&"report-old.txt".to_owned()) && all.contains(&"report.log".to_owned()));
    }

    #[test]
    fn only_an_explicit_search_enters_a_cloud_drive() {
        use std::fs;
        let scratch = test_dir::new("find-mounts-");
        let home = scratch.path().join("home");
        let table = scratch.path().join("mountinfo");
        let drive = home.join("Cloud \t\n\\");
        let disk = home.join("Disk");
        let git = home.join("Git/.git");
        let ignore = home.join("Ignore/.ignore");
        let patterns = home.join("Patterns/.gitignore");
        let exclude = home.join("Exclude/.git/info/exclude");
        fs::create_dir_all(home.join("Patterns/.git")).unwrap();
        let mounts = [&drive, &git, &ignore, &patterns, &exclude];
        for dir in mounts.into_iter().chain([&disk]) {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("needle"), "find me").unwrap();
        }
        test_mounts::write(&table, &mounts.map(|p| (p.as_path(), "fuse.rclone")));
        let opened = test_mounts::watch(&[&drive, &disk, &git, &ignore, &patterns, &exclude]);
        for everything in [true, false] {
            let hits = search(&home, "needle", Mode::Either, everything, &table);
            assert_eq!(opened(), [disk.as_path()]);
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].entry, disk.join("needle"));
        }
        // A link chosen as the root also names the drive. It gives no
        // permission to open a second mount inside it.
        let alias = scratch.path().join("link");
        std::os::unix::fs::symlink(&drive, &alias).unwrap();
        let nested = drive.join("nested");
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("other"), "find me").unwrap();
        test_mounts::write(&table, &[(&drive, "fuse.rclone"), (&nested, "nfs")]);
        let selected = test_mounts::watch(&[&drive, &nested]);
        for root in [&drive, &alias] {
            let hits = search(root, "find me", Mode::Contents, false, &table);
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].entry, root.join("needle"));
            assert_eq!(selected(), [drive.as_path()]);
        }
    }

    #[test]
    fn searching_through_a_link_skips_the_same_mounted_parent_rules() {
        use std::{fs, os::unix::fs::symlink};
        let scratch = test_dir::new("find-link-");
        let parent = scratch.path().join("parent");
        let alias = scratch.path().join("alias");
        let table = scratch.path().join("mountinfo");
        let sub = parent.join("sub");
        let remote = parent.join(".ignore");
        let local = sub.join(".ignore");
        let wanted = sub.join("wanted");
        let skipped = sub.join("skipped");
        fs::create_dir_all(&sub).unwrap();
        symlink(&parent, &alias).unwrap();
        fs::write(&remote, "wanted\n").unwrap();
        fs::write(&local, "skipped\n").unwrap();
        fs::write(&wanted, "needle").unwrap();
        fs::write(&skipped, "needle").unwrap();
        test_mounts::write(&table, &[(&remote, "fuse.rclone")]);
        let opened = test_mounts::watch(&[&remote, &local, &wanted, &skipped]);
        for dir in [parent, alias] {
            let root = dir.join("sub");
            let hits = search(&root, "needle", Mode::Contents, false, &table);
            assert_eq!(opened(), [local.as_path(), wanted.as_path()], "through {}", dir.display());
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].entry, root.join("wanted"));
        }
    }
}
