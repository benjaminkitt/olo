//! Files under a home, for finding by name: the palette's index, and the
//! one the Armada daemon answers a file manager's Find with. Walked once,
//! then each folder followed ([`olo_watch`]). Edits to ignore rules also
//! refresh the folders below them. A new download is found at once and nothing
//! is walked on a timer ([`keep`]). FUSE and network mounts under the home
//! are left out ([`Index::walk`]).

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::{
    collections::{BTreeMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    io::{BufRead, BufReader, ErrorKind},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant, SystemTime},
};

use olo_files::mounts::{MOUNTINFO, Mounts};
use olo_sync::{Mutex, RwLock};

pub mod rank;

/// At most this many files are indexed.
const MAX_FILES: usize = 400_000;
/// How deep under home the index goes, unless [`keep_to`] says.
const MAX_DEPTH: usize = 12;
/// A folder changed this close to being listed is listed again once it is followed: a file
/// that came right after may have left it the same time, which some disks keep to two
/// seconds.
const TOO_RECENT: Duration = Duration::from_secs(3);

/// Files under home, for finding by name (hidden files and what
/// .gitignore files exclude are left out): walked once, then each folder
/// is followed (`olo_watch`). Only changes to a folder or its inherited
/// rules cause it to be listed again. Nothing is
/// walked on a timer. The kernel's watches are shared by every program:
/// past a share of them the index is walked again instead, when asked
/// and a few minutes old.
#[derive(Default)]
pub struct Index {
    pub files: std::collections::BTreeSet<PathBuf>,
    dirs: std::collections::BTreeSet<PathBuf>,
    /// The folders of `dirs` too deep to look in.
    deep: std::collections::BTreeSet<PathBuf>,
    /// How deep it goes ([`MAX_DEPTH`] where none is said).
    deepest: Option<usize>,
    /// How many files it takes ([`MAX_FILES`] where none is said).
    most: Option<usize>,
    /// Something was left out for want of room. It stays so when files go: what was left
    /// out is found only by walking it all again.
    full: bool,
    /// The folders of `dirs` the kernel wouldn't watch: what comes into one isn't told.
    unwatched: std::collections::BTreeSet<PathBuf>,
    /// The folders of `dirs` (home too) that couldn't be read to their end: what is in one
    /// isn't known till it is listed again.
    unread: std::collections::BTreeSet<PathBuf>,
    /// The folders listed since [`Index::unsettled`] was last asked, each with which it was
    /// and when it had last changed as it was listed (none: too recently to tell a change
    /// since).
    listed: Vec<(PathBuf, Option<Looked>)>,
    /// The person's own Git excludes (`core.excludesFile`), for what is in a repository.
    global: Option<Arc<Gitignore>>,
    /// Only folders with local rules or a repository boundary have an entry.
    /// A new name there needn't cause a walk of the whole tree.
    rule_versions: BTreeMap<PathBuf, u64>,
    /// Folders that came and went since `take_moved`: what the watch
    /// gains and loses (not every folder handed to it again, ~37,000 in
    /// a home of code, at each one made or removed).
    came: Vec<PathBuf>,
    went: Vec<PathBuf>,
    /// Where the mounts are listed: `/proc/self/mountinfo` unless a test
    /// gives a file of its own.
    mountinfo: Option<PathBuf>,
    /// Set when the index is let go ([`Kept`]'s drop): a walk under way
    /// ends at the next folder.
    stop: Option<Arc<AtomicBool>>,
}

/// Both walks use the ignore crate's patterns. Its walker opens a folder
/// before applying its filter, so we list the children ourselves.
struct Rules {
    ignore: Option<Gitignore>,
    git: Option<Gitignore>,
    exclude: Option<Gitignore>,
    repo: bool,
    version: Option<u64>,
}

impl Rules {
    fn read(dir: &Path, out: &HashSet<PathBuf>, in_repo: bool) -> Self {
        let kind = |p: &Path| {
            if out.contains(p) {
                return None;
            }
            p.symlink_metadata().ok().map(|m| m.file_type())
        };
        let mut version = DefaultHasher::new();
        let mut load = |path: PathBuf| {
            if !kind(&path)?.is_file() {
                return None;
            }
            // Track the lines the matcher actually sees. Editors can keep
            // the timestamp and two saves can have the same length.
            let file = olo_files::file::open_regular(&path).ok()?;
            path.file_name().hash(&mut version);
            let mut rules = GitignoreBuilder::new(dir);
            for (i, line) in BufReader::new(file).lines().map_while(Result::ok).enumerate() {
                // Match GitignoreBuilder::add, including a leading UTF-8 BOM.
                let line = if i == 0 { line.trim_start_matches('\u{feff}') } else { &line };
                line.hash(&mut version);
                let _ = rules.add_line(Some(path.clone()), line);
            }
            rules.build().ok()
        };
        let git = dir.join(".git");
        let marker = kind(&git);
        let repo = marker.is_some() || kind(&dir.join(".jj")).is_some();
        let exclude = if marker.is_some_and(|t| t.is_dir()) && kind(&git.join("info")).is_some_and(|t| t.is_dir()) { load(git.join("info/exclude")) } else { None };
        let ignore = load(dir.join(".ignore"));
        let git = if repo || in_repo { load(dir.join(".gitignore")) } else { None };
        let version = (repo || ignore.is_some() || git.is_some() || exclude.is_some()).then(|| {
            repo.hash(&mut version);
            version.finish()
        });
        Self { ignore, git, exclude, repo, version }
    }

    fn visible(stack: &[impl std::borrow::Borrow<Self>], path: &Path, folder: bool, global: Option<&Gitignore>) -> bool {
        // Closest rule first within each class. .ignore overrides Git,
        // and Git's rules stop at the nearest repository boundary.
        let repo = stack.iter().rposition(|r| r.borrow().repo).unwrap_or(stack.len());
        let patterns = stack
            .iter()
            .rev()
            .filter_map(|r| r.borrow().ignore.as_ref())
            .chain(stack[repo..].iter().rev().filter_map(|r| r.borrow().git.as_ref()))
            .chain(stack.get(repo).and_then(|r| r.borrow().exclude.as_ref()))
            .chain(global.filter(|_| repo < stack.len()));
        for pattern in patterns {
            let matched = pattern.matched(path, folder);
            if !matched.is_none() {
                return matched.is_whitelist();
            }
        }
        !path.file_name().unwrap().as_bytes().starts_with(b".")
    }
}

/// Find can start inside a repository. It also shares a folder's rules
/// between parallel searches of its children.
#[derive(Clone, Default)]
pub struct SearchRules {
    stack: Vec<Arc<Rules>>,
    global: Option<Arc<Gitignore>>,
}

impl SearchRules {
    pub fn parents(root: &Path, mounts: &Mounts, boundary: Option<&Path>) -> Self {
        let mut rules = Self::default();
        if boundary.is_none() {
            rules.global = global_ignore(mounts).map(Arc::new);
        }
        let parents: Vec<_> = root.ancestors().skip(1).take_while(|p| boundary.is_none_or(|base| p.starts_with(base))).collect();
        for parent in parents.into_iter().rev() {
            rules.push(parent, &mounts.below(parent));
        }
        rules
    }

    fn push(&mut self, dir: &Path, out: &HashSet<PathBuf>) {
        let in_repo = self.stack.iter().any(|r| r.repo);
        self.stack.push(Arc::new(Rules::read(dir, out, in_repo)));
    }

    pub fn child(&self, dir: &Path, out: &HashSet<PathBuf>) -> Self {
        let mut next = self.clone();
        next.push(dir, out);
        next
    }

    pub fn visible(&self, path: &Path, folder: bool) -> bool {
        Rules::visible(&self.stack, path, folder, self.global.as_deref())
    }
}

/// Check the paths the ignore crate can open to find core.excludesFile,
/// then check the named file before loading it.
fn global_ignore(mounts: &Mounts) -> Option<Gitignore> {
    let home = std::env::home_dir()?;
    let xdg = std::env::var_os("XDG_CONFIG_HOME").filter(|s| !s.is_empty()).map(PathBuf::from).unwrap_or_else(|| home.join(".config"));
    let configs = [
        Some(home.join(".gitconfig")),
        Some(xdg.join("git/config")),
        std::env::var_os("GIT_CONFIG_GLOBAL").map(PathBuf::from),
        Some(std::env::var_os("GIT_CONFIG_SYSTEM").filter(|s| !s.is_empty()).map(PathBuf::from).unwrap_or_else(|| "/etc/gitconfig".into())),
    ];
    if configs.iter().flatten().any(|path| mounts.blocked(path, None).is_some()) {
        return None;
    }
    let file = ignore::gitignore::gitconfig_excludes_path()?;
    if mounts.blocked(&file, None).is_some() || !file.is_file() {
        return None;
    }
    let mut rules = GitignoreBuilder::new(std::env::current_dir().ok()?);
    rules.add(file);
    rules.build().ok()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Listing {
    New,
    Changed,
    RulesChanged,
}

impl Index {
    /// Read one snapshot per walk or burst. A FUSE request can wait for
    /// a server that has already frozen for suspend. Keep home itself
    /// searchable, even on NFS, and map kernel paths to the spelling
    /// used by the caller when home is a link.
    fn left_out(&mut self, home: &Path) -> HashSet<PathBuf> {
        let table = self.mountinfo.as_deref().unwrap_or(Path::new(MOUNTINFO));
        let out = Mounts::read(table).unwrap_or_default().below(home);
        // A mount can cover an indexed folder without changing its parent.
        for mount in &out {
            if self.files.contains(mount) {
                self.forget(mount);
            }
        }
        out
    }

    /// Add `root`'s items, and everything under them, leaving out FUSE and
    /// network mounts ([`Index::left_out`]).
    pub fn walk(&mut self, home: &Path, root: &Path) {
        let out = self.left_out(home);
        self.list(home, root, &out, Listing::New);
    }

    fn list(&mut self, home: &Path, dir: &Path, out: &HashSet<PathBuf>, listing: Listing) {
        let Ok(relative) = dir.strip_prefix(home) else { return };
        let mut stack: Vec<Rules> = Vec::new();
        let mut parent = home.to_owned();
        // A queued change can arrive after a parent has become a link.
        // Accept the caller's spelling of home, but no links below it.
        for part in relative.components() {
            let child = parent.join(part);
            if out.contains(&child) {
                self.forget(&child);
                return;
            }
            let there = child.symlink_metadata();
            // (Not known to have gone: what was in it stays, and nothing is said for sure.)
            if let Err(e) = &there
                && !matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::PermissionDenied)
            {
                self.unread.insert(child);
                return;
            }
            if !there.is_ok_and(|m| m.is_dir()) {
                self.forget(&child);
                return;
            }
            stack.push(Rules::read(&parent, out, stack.iter().any(|r| r.repo)));
            parent = child;
        }
        self.children(dir, out, &mut stack, listing);
    }

    fn children(&mut self, dir: &Path, out: &HashSet<PathBuf>, stack: &mut Vec<Rules>, listing: Listing) {
        if self.stopped() {
            return;
        }
        if stack.len() >= self.deepest.unwrap_or(MAX_DEPTH) {
            self.deep.insert(dir.to_owned());
            return;
        }
        let changed = listing != Listing::New;
        if !changed {
            self.listed.push((dir.to_owned(), changed_at(dir).filter(|(_, at)| SystemTime::now().duration_since(*at).is_ok_and(|past| past >= TOO_RECENT))));
        }
        self.unread.remove(dir);
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) => {
                // (A folder nobody but another account can read has nothing to find in it.)
                if e.kind() != ErrorKind::PermissionDenied {
                    self.unread.insert(dir.to_owned());
                }
                return;
            }
        };
        let rules = Rules::read(dir, out, stack.iter().any(|r| r.repo));
        let previous = match rules.version {
            Some(version) => self.rule_versions.insert(dir.to_owned(), version),
            None => self.rule_versions.remove(dir),
        };
        let rescan = listing == Listing::RulesChanged || rules.version != previous;
        stack.push(rules);
        let mut missing = HashSet::new();
        if changed {
            let descendants = self.files.range(dir.to_owned()..).take_while(|p| p.starts_with(dir));
            missing.extend(descendants.filter(|p| p.parent() == Some(dir)).cloned());
        }
        for entry in entries {
            // (Read no further: what was here before and isn't met may still be there.)
            let Ok(entry) = entry else {
                self.unread.insert(dir.to_owned());
                missing.clear();
                break;
            };
            let path = entry.path();
            // Even file_type can stat the path when readdir gave no d_type.
            if out.contains(&path) {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                self.unread.insert(dir.to_owned());
                missing.remove(&path);
                continue;
            };
            let folder = kind.is_dir();
            if !Rules::visible(stack, &path, folder, self.global.as_deref()) {
                continue;
            }
            if missing.remove(&path) {
                if folder == self.dirs.contains(&path) {
                    if folder && rescan {
                        self.children(&path, out, stack, Listing::RulesChanged);
                    }
                    continue;
                }
                self.forget(&path);
            }
            if self.files.len() >= self.most.unwrap_or(MAX_FILES) {
                self.full = true;
                if changed {
                    continue;
                }
                break;
            }
            if folder {
                if self.dirs.insert(path.clone()) {
                    self.came.push(path.clone());
                }
                self.files.insert(path.clone());
                self.children(&path, out, stack, Listing::New);
            } else {
                self.files.insert(path);
            }
        }
        for path in missing {
            self.forget(&path);
        }
        stack.pop();
    }

    /// Forget `p` and everything under it.
    fn forget(&mut self, p: &Path) {
        for (set, dirs) in [(&mut self.files, false), (&mut self.deep, false), (&mut self.unwatched, false), (&mut self.unread, false), (&mut self.dirs, true)] {
            let gone: Vec<PathBuf> = set.range(p.to_owned()..).take_while(|q| q.starts_with(p)).cloned().collect();
            for g in &gone {
                set.remove(g);
            }
            if dirs {
                for dir in &gone {
                    self.rule_versions.remove(dir);
                }
                self.went.extend(gone);
            }
        }
    }

    /// The folders that came and went since last asked, as they are now
    /// (one that came and went is in neither).
    pub fn take_moved(&mut self) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let (came, went) = (std::mem::take(&mut self.came), std::mem::take(&mut self.went));
        (came.into_iter().filter(|d| self.dirs.contains(d)).collect(), went.into_iter().filter(|d| !self.dirs.contains(d)).collect())
    }

    /// The folders listed since this was last asked that changed meanwhile, or may have.
    /// Asked once they are followed, so that what came into one between its listing and
    /// its watch is found by listing it again.
    fn unsettled(&mut self) -> Vec<PathBuf> {
        // Writing an existing ignore file leaves its folder's time alone.
        // Check the local rules once the watch can see further edits.
        std::mem::take(&mut self.listed).into_iter().filter(|(dir, at)| self.rule_versions.contains_key(dir) || at.is_none() || changed_at(dir) != *at).map(|(dir, _)| dir).collect()
    }

    /// Folders `dirs` listed again, and `watch` given the folders that came and relieved of
    /// those that went, till nothing listed can have changed before it was watched.
    fn take_in(&mut self, home: &Path, watch: &olo_watch::Watch, mut dirs: Vec<PathBuf>) {
        while !dirs.is_empty() && !self.stopped() {
            dirs.sort();
            dirs.dedup();
            let out = self.left_out(home);
            for dir in &dirs {
                self.changed_leaving(home, dir, &out);
            }
            let (came, went) = self.take_moved();
            if !went.is_empty() {
                watch.remove(went);
            }
            if !came.is_empty() {
                watch.add(came.iter().cloned());
                self.unwatched.extend(watch.unwatched(&came));
            }
            // (Another folder in the place of one watched, or events the kernel dropped:
            // olo-watch has watched it and all under it again, or couldn't.)
            dirs.dedup_by(|dir, above| dir.starts_with(above));
            for dir in &dirs {
                self.look_at_watches(home, dir, watch);
            }
            dirs = self.unsettled();
        }
    }

    /// Which of `dir` and the folders under it have no watch now.
    fn look_at_watches(&mut self, home: &Path, dir: &Path, watch: &olo_watch::Watch) {
        let own = (dir == home).then(|| home.to_owned());
        let bare = watch.unwatched(own.iter().chain(self.dirs.range(dir.to_owned()..).take_while(|d| d.starts_with(dir))));
        let had: Vec<PathBuf> = self.unwatched.range(dir.to_owned()..).take_while(|d| d.starts_with(dir)).cloned().collect();
        for dir in had {
            self.unwatched.remove(&dir);
        }
        self.unwatched.extend(bare);
    }

    /// Every folder followed from now on (`changed` told of those that change), and what
    /// changed since the walk taken in. None where the kernel has no watch to give.
    fn follow(&mut self, home: &Path, changed: impl Fn(&[PathBuf]) + Send + Sync + 'static) -> Option<olo_watch::Watch> {
        // (All of them, followed at once here.)
        let _ = self.take_moved();
        let folders = self.folders(home);
        let watch = olo_watch::watch_dir_entries(folders.iter().cloned(), &[".ignore", ".gitignore", ".git"], changed)?;
        self.unwatched.extend(watch.unwatched(&folders));
        let dirs = self.unsettled();
        self.take_in(home, &watch, dirs);
        Some(watch)
    }

    fn stopped(&self) -> bool {
        self.stop.as_ref().is_some_and(|stop| stop.load(Ordering::Relaxed))
    }

    /// Folder `dir` changed (or went): list it again, walking what is new
    /// in it.
    pub fn changed(&mut self, home: &Path, dir: &Path) {
        let out = self.left_out(home);
        self.changed_leaving(home, dir, &out);
    }

    fn changed_leaving(&mut self, home: &Path, dir: &Path, out: &HashSet<PathBuf>) {
        if dir == home || self.dirs.contains(dir) {
            self.list(home, dir, out, Listing::Changed);
        }
    }

    /// Whether all that is shown under folder `dir` is here, as the rules have it: not of
    /// one left out itself (a hidden folder, one `.gitignore` names) or that can't be read, or
    /// with a folder in it too deep to look in, not watched or not read to its end, nor once
    /// the index has been full.
    fn covers(&self, home: &Path, dir: &Path) -> bool {
        let under = |set: &std::collections::BTreeSet<PathBuf>, counts: fn(&PathBuf) -> bool| set.range(dir.to_owned()..).take_while(|p| p.starts_with(dir)).any(counts);
        // (A folder in it nobody but another account can read has nothing to find in it.)
        let read = |dir: &PathBuf| std::fs::read_dir(dir).is_ok();
        !self.full && (dir == home || self.dirs.contains(dir)) && read(&dir.to_owned()) && !under(&self.deep, |_| true) && !under(&self.unread, |_| true) && !under(&self.unwatched, read)
    }

    /// The folders to follow: home and every folder in the index.
    pub fn folders(&self, home: &Path) -> Vec<PathBuf> {
        std::iter::once(home.to_owned()).chain(self.dirs.iter().cloned()).collect()
    }
}

/// Which folder one was (its device and inode), and when it had last changed.
type Looked = ((u64, u64), SystemTime);

fn changed_at(dir: &Path) -> Option<Looked> {
    let md = dir.symlink_metadata().ok()?;
    Some(((md.dev(), md.ino()), md.modified().ok()?))
}

/// The most folders the index follows however many watches the kernel
/// allows: what Fedora's 524,288 gave it. Each holds a little of the
/// kernel's memory, never swapped, for as long as it is followed, and
/// where Olo sets the watches there is no limit on them in effect
/// (`olo_crash::INOTIFY_MOST`): a larger home is walked again when
/// asked, as before.
const FOLLOWED_AT_MOST: usize = 65_536;

/// How many folders the index may follow: a share of the kernel's
/// watches, and no more than [`FOLLOWED_AT_MOST`].
pub fn watch_budget() -> usize {
    let max = std::fs::read_to_string("/proc/sys/fs/inotify/max_user_watches").ok().and_then(|s| s.trim().parse::<usize>().ok()).unwrap_or(8192);
    (max / 8).min(FOLLOWED_AT_MOST)
}

/// An index kept by a thread of its own ([`keep`]); let go when dropped:
/// its thread ends, and with it the folders followed.
pub struct Kept {
    pub index: Arc<RwLock<Index>>,
    /// Its folders are followed (else they were too many: walked again
    /// when asked, [`Kept::asked`]).
    following: Arc<AtomicBool>,
    /// Its first walk is done.
    walked: Arc<AtomicBool>,
    /// Some folders changed (none: walk it all again); None: let it go.
    rewalk: mpsc::Sender<Option<Vec<PathBuf>>>,
    stop: Arc<AtomicBool>,
    walked_at: Mutex<Instant>,
}

impl Drop for Kept {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.rewalk.send(None);
    }
}

impl Kept {
    /// Something was looked for in it: not followed (too many folders), it
    /// is walked again now and then, when asked; followed, the folders it couldn't read are
    /// listed again.
    pub fn asked(&self) {
        let mut at = self.walked_at.lock().unwrap_or_else(|e| e.into_inner());
        if at.elapsed() <= Duration::from_secs(300) {
            return;
        }
        let again = if self.following.load(Ordering::Relaxed) {
            let unread: Vec<PathBuf> = self.index.read().unwrap_or_else(|e| e.into_inner()).unread.iter().cloned().collect();
            if unread.is_empty() {
                return;
            }
            unread
        } else {
            Vec::new()
        };
        *at = Instant::now();
        let _ = self.rewalk.send(Some(again));
    }

    /// What `answer` finds in it, where it can answer for all that is under folder `dir` of
    /// `home` now: walked, every folder's changes followed as they come (else it may be
    /// minutes old), and nothing left out for its depth, its size or a folder that couldn't
    /// be read. None where it can't, and a search has to read the folders. Nothing is taken
    /// into it between the two.
    pub fn answering<T>(&self, home: &Path, dir: &Path, answer: impl FnOnce(&Index) -> T) -> Option<T> {
        if !self.walked() || !self.following.load(Ordering::Relaxed) {
            return None;
        }
        let index = self.index.read().unwrap_or_else(|e| e.into_inner());
        index.covers(home, dir).then(|| answer(&index))
    }

    /// Whether its first walk is done: till then it holds only part of
    /// what is there.
    pub fn walked(&self) -> bool {
        self.walked.load(Ordering::Acquire)
    }
}

/// The best of `paths` for `words` ([`rank::words`]) by file name, best
/// first, at most `most`: every word in the name, ranked by
/// [`rank::score`], a path deeper down after one higher up. None for
/// fewer than two letters typed.
pub fn best<'a>(paths: impl IntoIterator<Item = &'a PathBuf>, words: &[String], most: usize) -> Vec<&'a PathBuf> {
    if words.iter().map(|w| w.chars().count()).sum::<usize>() < 2 {
        return Vec::new();
    }
    let named = |p: &&PathBuf| {
        let lower = p.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
        words.iter().all(|w| lower.contains(w.as_str()))
    };
    ranked(paths.into_iter().filter(named), words, most)
}

/// `paths`, found for `words` by the caller's own rule, ranked as [`best`] ranks: at most
/// `most` of them, and none left out for its name. (A search that ignores case finds “ς”
/// for “σ”, which are two letters here: such a name comes after the others.)
pub fn ranked<'a>(paths: impl IntoIterator<Item = &'a PathBuf>, words: &[String], most: usize) -> Vec<&'a PathBuf> {
    let score = |p: &PathBuf| rank::score(words, &p.file_name().unwrap_or_default().to_string_lossy(), "").unwrap_or(0) - p.components().count() as i32;
    let mut hits: Vec<(i32, &PathBuf)> = paths.into_iter().map(|p| (score(p), p)).collect();
    hits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    hits.truncate(most);
    hits.into_iter().map(|(_, p)| p).collect()
}

/// `home`'s index, walked once on a thread named `name` and then kept as
/// its folders change; `changed` is called after the walk and after each
/// change it takes in.
pub fn keep(name: &str, home: PathBuf, changed: impl Fn() + Send + 'static) -> Kept {
    keep_to(name, home, MAX_DEPTH, changed)
}

/// [`keep`], `deepest` folders deep.
pub fn keep_to(name: &str, home: PathBuf, deepest: usize, changed: impl Fn() + Send + 'static) -> Kept {
    let global = || global_ignore(&Mounts::read(Path::new(MOUNTINFO)).unwrap_or_default()).map(Arc::new);
    keep_with_rules(name, home, deepest, global, changed)
}

/// Read the user's Git configuration on the worker. A private test home
/// supplies its own rules without reading the host's Git configuration.
fn keep_with_rules(name: &str, home: PathBuf, deepest: usize, global: impl Fn() -> Option<Arc<Gitignore>> + Send + 'static, changed: impl Fn() + Send + 'static) -> Kept {
    let stop = Arc::new(AtomicBool::new(false));
    let index = Arc::new(RwLock::new(Index { stop: Some(stop.clone()), deepest: Some(deepest), ..Index::default() }));
    let (changed_tx, changed_rx) = mpsc::channel::<Option<Vec<PathBuf>>>();
    let rewalk = changed_tx.clone();
    let following = Arc::new(AtomicBool::new(false));
    let first = Arc::new(AtomicBool::new(false));
    let (walk_home, walked, follows, done, stopped) = (home, index.clone(), following.clone(), first.clone(), stop.clone());
    let started = std::thread::Builder::new().name(name.into()).spawn(move || {
        {
            let mut ix = walked.write().unwrap_or_else(|e| e.into_inner());
            ix.global = global();
            ix.walk(&walk_home, &walk_home);
        }
        if stopped.load(Ordering::Relaxed) {
            return;
        }
        done.store(true, Ordering::Release);
        let budget = watch_budget();
        let (watch, folders) = {
            let mut ix = walked.write().unwrap_or_else(|e| e.into_inner());
            let folders = ix.dirs.len() + 1;
            let tx = changed_tx.clone();
            let watch = (folders <= budget).then(|| {
                ix.follow(&walk_home, move |dirs| {
                    let _ = tx.send(Some(dirs.to_vec()));
                })
            });
            ix.listed = Vec::new();
            (watch.flatten(), folders)
        };
        follows.store(watch.is_some(), Ordering::Relaxed);
        // The Palette reads the names on this notification. Include edits
        // made between the first listing and the start of the watches.
        if stopped.load(Ordering::Relaxed) {
            return;
        }
        changed();
        if watch.is_none() {
            tracing::info!(folders, budget, "not following the file index's folders: it is walked again when asked");
        }
        // (The watch's own sender is dropped with it, here: the index's end
        // is said by `None`, which `Kept`'s drop sends.)
        drop(changed_tx);
        while let Ok(Some(mut dirs)) = changed_rx.recv() {
            // A burst (a copy, a checkout): every folder in it at once.
            let mut ended = false;
            while let Ok(more) = changed_rx.try_recv() {
                match more {
                    Some(more) => dirs.extend(more),
                    None => ended = true,
                }
            }
            if ended {
                break;
            }
            let mut ix = walked.write().unwrap_or_else(|e| e.into_inner());
            if dirs.is_empty() {
                // Asked again, not followed: walked whole.
                *ix = Index { mountinfo: ix.mountinfo.take(), stop: ix.stop.take(), deepest: ix.deepest, global: global(), ..Index::default() };
                ix.walk(&walk_home, &walk_home);
                let _ = (ix.take_moved(), ix.unsettled());
            } else if let Some(watch) = &watch {
                ix.take_in(&walk_home, watch, dirs);
            }
            drop(ix);
            changed();
        }
    });
    // (No thread for it: nobody waits for a first walk that never comes, and with nothing
    // followed it never answers.)
    if let Err(error) = started {
        tracing::warn!(%error, "no thread to keep the file index with");
        first.store(true, Ordering::Release);
    }
    Kept { index, following, walked: first, rewalk, stop, walked_at: Mutex::new(Instant::now()) }
}

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_index_follows_folders_that_change() {
        let scratch = test_dir::new("index");
        let home = scratch.path().join("home");
        let mountinfo = scratch.path().join("mountinfo");
        std::fs::write(&mountinfo, "").unwrap();
        std::fs::create_dir_all(home.join("Documents/old")).unwrap();
        std::fs::write(home.join("Documents/old/a.txt"), "a").unwrap();
        std::fs::write(home.join("Documents/b.txt"), "b").unwrap();
        std::fs::create_dir_all(home.join(".git/info")).unwrap();
        std::fs::write(home.join(".git/info/exclude"), "local.txt").unwrap();
        std::fs::write(home.join(".gitignore"), "*.log\nhidden.txt").unwrap();
        std::fs::write(home.join(".ignore"), "!*.log").unwrap();
        for name in ["debug.log", "hidden.txt", "local.txt", ".private"] {
            std::fs::write(home.join("Documents").join(name), "").unwrap();
        }
        let mut ix = Index { mountinfo: Some(mountinfo), ..Index::default() };
        ix.walk(&home, &home);
        assert!(ix.files.contains(&home.join("Documents/old/a.txt")));
        assert!(ix.files.contains(&home.join("Documents/debug.log")));
        assert!(!ix.files.contains(&home.join("Documents/hidden.txt")));
        assert!(!ix.files.contains(&home.join("Documents/.private")));
        assert!(!ix.files.contains(&home.join("Documents/local.txt")));
        let _ = ix.take_moved();
        // A folder gone and one new (with things in it), seen as their
        // parent changing: only that one is listed again.
        std::fs::remove_dir_all(home.join("Documents/old")).unwrap();
        std::fs::create_dir_all(home.join("Documents/new/deep")).unwrap();
        std::fs::write(home.join("Documents/new/deep/c.txt"), "c").unwrap();
        ix.changed(&home, &home.join("Documents"));
        assert!(!ix.files.iter().any(|p| p.starts_with(home.join("Documents/old"))));
        assert!(!ix.files.contains(&home.join("Documents/hidden.txt")));
        assert!(ix.files.contains(&home.join("Documents/new/deep/c.txt")) && ix.files.contains(&home.join("Documents/b.txt")));
        assert!(ix.folders(&home).contains(&home.join("Documents/new/deep")));
        // What the watch gains and loses: only those folders.
        let (mut came, went) = ix.take_moved();
        came.sort();
        assert_eq!((came, went), (vec![home.join("Documents/new"), home.join("Documents/new/deep")], vec![home.join("Documents/old")]));
        assert_eq!(ix.take_moved(), (vec![], vec![]), "told once");
        // A folder that went, reported itself: forgotten with all inside.
        std::fs::remove_dir_all(home.join("Documents")).unwrap();
        ix.changed(&home, &home.join("Documents"));
        assert!(ix.files.is_empty(), "{:?}", ix.files);
        let (came, mut went) = ix.take_moved();
        went.sort();
        assert_eq!((came, went), (vec![], vec![home.join("Documents"), home.join("Documents/new"), home.join("Documents/new/deep")]));
    }

    #[test]
    fn edits_to_ignore_files_reach_existing_descendants() {
        use std::fs;

        let scratch = test_dir::new("ignore-edits");
        let mountinfo = scratch.path().join("mountinfo");
        fs::write(&mountinfo, "").unwrap();
        for name in [".gitignore", ".ignore"] {
            let home = scratch.path().join(&name[1..]);
            let rules = home.join(name);
            let child = home.join("child");
            let build = child.join("build");
            let text = child.join("a.txt");
            let log = child.join("a.log");
            let nested = build.join("nested");
            fs::create_dir_all(home.join(".git")).unwrap();
            fs::create_dir_all(&build).unwrap();
            for path in [&text, &log, &nested, &rules] {
                fs::write(path, "").unwrap();
            }
            let mut ix = Index { mountinfo: Some(mountinfo.clone()), ..Index::default() };
            ix.walk(&home, &home);
            let (tx, rx) = mpsc::channel();
            let watch = ix.follow(&home, move |dirs| drop(tx.send(dirs.to_vec()))).unwrap();
            for (pattern, visible) in [("child/*.txt\nchild/build/", [false, true, false]), ("child/*.log\nchild/build/", [true, false, false]), ("", [true, true, true])] {
                fs::write(&rules, pattern).unwrap();
                ix.take_in(&home, &watch, rx.recv_timeout(Duration::from_secs(10)).unwrap());
                assert_eq!([&text, &log, &nested].map(|p| ix.files.contains(p)), visible, "{name} {pattern:?}");
                assert_eq!(ix.folders(&home).contains(&build), visible[2]);
            }
            // The folder that came back also needs its watch back.
            let late = build.join("late");
            fs::write(&late, "").unwrap();
            let until = Instant::now() + Duration::from_secs(10);
            while !ix.files.contains(&late) {
                ix.take_in(&home, &watch, rx.recv_timeout(until.saturating_duration_since(Instant::now())).unwrap());
            }
        }
    }

    #[test]
    fn the_first_notification_can_answer_a_search() {
        let scratch = test_dir::new("index-ready");
        let home = scratch.path().to_owned();
        let file = home.join("notes.txt");
        std::fs::write(&file, "").unwrap();
        let (notify, notified) = mpsc::channel();
        let (resume, paused) = mpsc::channel::<()>();
        let kept = keep_with_rules(
            "index-ready",
            home.clone(),
            MAX_DEPTH,
            || None,
            move || {
                // Read the result before the worker can take another step.
                if notify.send(()).is_ok() {
                    let _ = paused.recv_timeout(Duration::from_secs(10));
                }
            },
        );
        notified.recv_timeout(Duration::from_secs(10)).expect("the first listing");
        let answer = kept.answering(&home, &home, |ix| ix.files.contains(&file));
        drop(resume);
        assert_eq!(answer, Some(true));
    }

    #[test]
    fn a_rule_edited_between_listing_and_watching_is_applied() {
        use std::fs::{self, File};

        let scratch = test_dir::new("ignore-handoff");
        let home = scratch.path().join("home");
        let mountinfo = scratch.path().join("mountinfo");
        fs::write(&mountinfo, "").unwrap();
        fs::create_dir_all(home.join("child")).unwrap();
        let file = home.join("child/a.txt");
        fs::write(&file, "").unwrap();
        let rules = home.join(".ignore");
        fs::write(&rules, "child/*.txt").unwrap();
        let old = SystemTime::now() - Duration::from_secs(86_400);
        for path in [home.clone(), home.join("child"), rules.clone()] {
            File::open(path).unwrap().set_modified(old).unwrap();
        }
        let mut ix = Index { mountinfo: Some(mountinfo), ..Index::default() };
        ix.walk(&home, &home);
        assert!(!ix.files.contains(&file));
        fs::write(&rules, "").unwrap();
        let _watch = ix.follow(&home, |_| {}).unwrap();
        assert!(ix.files.contains(&file));
        assert!(ix.covers(&home, &home));
    }

    #[test]
    fn ignore_rules_stay_with_the_folders_they_cover() {
        use std::fs;

        let scratch = test_dir::new("rules");
        let home = scratch.path().join("home");
        let mountinfo = scratch.path().join("mountinfo");
        fs::write(&mountinfo, "").unwrap();
        for dir in ["Notes", ".kept", "Work/.git", "Work/src/sub", "Work/target/debug", "Work/inner/.git", "Work/sibling"] {
            fs::create_dir_all(home.join(dir)).unwrap();
        }
        fs::write(home.join("Notes/.gitignore"), "*.log").unwrap();
        fs::write(home.join(".ignore"), "!.kept/").unwrap();
        fs::write(home.join("Work/.gitignore"), "target/").unwrap();
        fs::write(home.join("Work/src/.gitignore"), "*.log").unwrap();
        fs::write(home.join("Work/inner/.gitignore"), "draft").unwrap();
        for name in ["Notes/a.log", ".kept/a", "Work/src/sub/a.log", "Work/src/sub/b", "Work/target/debug/a", "Work/inner/draft", "Work/sibling/draft"] {
            fs::write(home.join(name), "").unwrap();
        }

        let mut ix = Index { mountinfo: Some(mountinfo), ..Index::default() };
        ix.walk(&home, &home);
        let check = |ix: &Index| {
            for name in ["Notes/a.log", ".kept", ".kept/a", "Work/src/sub/b", "Work/sibling/draft"] {
                assert!(ix.files.contains(&home.join(name)), "missing {name}");
            }
            for name in ["Work/src/sub/a.log", "Work/target", "Work/inner/draft"] {
                assert!(!ix.files.iter().any(|p| p.starts_with(home.join(name))), "indexed {name}");
            }
            assert!(!ix.folders(&home).iter().any(|p| p.starts_with(home.join("Work/target"))));
        };
        check(&ix);
        for dir in ["", "Notes", "Work", "Work/src/sub", "Work/inner", "Work/sibling"] {
            ix.changed(&home, &home.join(dir));
        }
        check(&ix);

        // The person's own Git excludes, which Find's walk applies in a repository.
        fs::write(home.join("Notes/b"), "").unwrap();
        let mut rules = GitignoreBuilder::new(scratch.path());
        rules.add_line(None, "b").unwrap();
        let mut ix = Index { mountinfo: ix.mountinfo.take(), global: Some(Arc::new(rules.build().unwrap())), ..Index::default() };
        ix.walk(&home, &home);
        assert!(ix.files.contains(&home.join("Notes/b")), "left out where there is no repository");
        assert!(!ix.files.contains(&home.join("Work/src/sub/b")), "indexed what the person’s Git excludes name");
    }

    /// A Find answered from the index misses nothing that is there. What came into a folder
    /// after it was listed and before it was followed is in the index, and an index that
    /// ran out of room once doesn't answer for home, also when files have gone since.
    /// (Faults: a file saved while the index was first made was never found, and nor was
    /// one left out of a full index.)
    #[test]
    fn an_index_that_answers_has_everything() {
        use std::fs::{self, File};

        let scratch = test_dir::new("whole");
        let home = scratch.path().join("home");
        let mountinfo = scratch.path().join("mountinfo");
        fs::write(&mountinfo, "").unwrap();
        fs::create_dir_all(home.join("Old/in")).unwrap();
        fs::create_dir_all(home.join("New")).unwrap();
        fs::write(home.join("Old/a"), "").unwrap();
        let long_ago = SystemTime::now() - Duration::from_secs(86_400);
        for dir in ["Old/in", "Old"] {
            File::open(home.join(dir)).unwrap().set_modified(long_ago).unwrap();
        }
        let index = |most| Index { mountinfo: Some(mountinfo.clone()), most, ..Index::default() };
        let mut ix = index(None);
        ix.walk(&home, &home);
        fs::write(home.join("Old/late"), "").unwrap();
        fs::create_dir(home.join("New/folder")).unwrap();
        fs::write(home.join("New/folder/late"), "").unwrap();
        let _watch = ix.follow(&home, |_| {}).unwrap();
        assert!(ix.files.contains(&home.join("Old/late")) && ix.files.contains(&home.join("New/folder/late")), "{:?}", ix.files);
        assert!(ix.covers(&home, &home));

        let mut ix = index(Some(6));
        ix.walk(&home, &home);
        assert_eq!(ix.files.len(), 6);
        fs::remove_file(home.join("Old/late")).unwrap();
        fs::remove_file(home.join("New/folder/late")).unwrap();
        for dir in ["Old", "New/folder"] {
            ix.changed(&home, &home.join(dir));
        }
        assert!(ix.files.len() < 6 && !ix.covers(&home, &home), "{:?}", ix.files);
    }

    /// A folder that can't be read to its end leaves the index unable to answer for it, and
    /// for the folders above it, till it is read; so does one put in the place of a folder
    /// it followed that it couldn't follow then. (Fault: both counted as looked in, and a
    /// Find said there was nothing in them.)
    #[test]
    fn a_folder_the_index_could_not_read_or_follow_is_never_answered_for() {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::fs::PermissionsExt as _;
        // SAFETY: no arguments, no failure.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let scratch = test_dir::new("unread");
        let home = scratch.path().join("home");
        let mountinfo = scratch.path().join("mountinfo");
        std::fs::write(&mountinfo, "").unwrap();
        for dir in ["long", "plain", "swapped"] {
            std::fs::create_dir_all(home.join(dir)).unwrap();
        }
        // (Deeper than any one path can say: listing it by its path fails.)
        let name = std::ffi::CString::new("n".repeat(250)).unwrap();
        let mut at = std::fs::File::open(home.join("long")).unwrap();
        for _ in 0..18 {
            // SAFETY: an open folder and one name; the descriptor made is the test's own.
            at = unsafe {
                assert_eq!(libc::mkdirat(at.as_raw_fd(), name.as_ptr(), 0o700), 0);
                std::os::fd::FromRawFd::from_raw_fd(libc::openat(at.as_raw_fd(), name.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC))
            };
        }
        let mut ix = Index { mountinfo: Some(mountinfo), deepest: Some(64), ..Index::default() };
        ix.walk(&home, &home);
        let (tx, rx) = mpsc::channel();
        let watch = ix.follow(&home, move |dirs| drop(tx.send(dirs.to_vec()))).unwrap();
        let covered = |ix: &Index| ["long", "plain", "swapped", ""].map(|dir| ix.covers(&home, &home.join(dir)));
        assert_eq!(covered(&ix), [false, true, true, false]);

        let other = scratch.path().join("other");
        std::fs::create_dir(&other).unwrap();
        std::fs::write(other.join("found.txt"), "").unwrap();
        std::fs::rename(home.join("swapped"), scratch.path().join("gone")).unwrap();
        std::fs::rename(&other, home.join("swapped")).unwrap();
        std::fs::set_permissions(home.join("swapped"), std::fs::Permissions::from_mode(0o000)).unwrap();
        std::fs::write(home.join("last.txt"), "").unwrap();
        while !ix.files.contains(&home.join("last.txt")) {
            let dirs = rx.recv_timeout(Duration::from_secs(75)).unwrap();
            ix.take_in(&home, &watch, dirs);
        }
        std::fs::set_permissions(home.join("swapped"), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(!ix.files.contains(&home.join("swapped/found.txt")));
        assert_eq!(covered(&ix), [false, true, false, false]);
    }

    /// A folder swapped for another of the same name, with a folder in it that has the name of
    /// one that was in the first: what that one holds is found, and what the first held isn't
    /// any more, whether they were swapped while it was followed or between its walk and
    /// that. (Fault: a folder still a folder wasn't looked in again.)
    #[test]
    fn a_folder_in_a_folder_swapped_for_another_is_listed_again() {
        use std::fs::{self, File};
        let scratch = test_dir::new("swapped");
        let mountinfo = scratch.path().join("mountinfo");
        fs::write(&mountinfo, "").unwrap();
        for before_it_is_followed in [false, true] {
            let home = scratch.path().join(format!("home-{before_it_is_followed}"));
            let long_ago = SystemTime::now() - Duration::from_secs(86_400);
            for (dir, file) in [("A", "old"), (".other", "new")] {
                fs::create_dir_all(home.join(dir).join("B")).unwrap();
                fs::write(home.join(dir).join("B").join(file), "").unwrap();
                // (Times that say nothing of it, as a copy with its times kept has.)
                for dir in [home.join(dir).join("B"), home.join(dir)] {
                    File::open(dir).unwrap().set_modified(long_ago).unwrap();
                }
            }
            let swap = || {
                fs::rename(home.join("A"), home.join(".gone")).unwrap();
                fs::rename(home.join(".other"), home.join("A")).unwrap();
            };
            let mut ix = Index { mountinfo: Some(mountinfo.clone()), ..Index::default() };
            ix.walk(&home, &home);
            assert!(ix.files.contains(&home.join("A/B/old")));
            if before_it_is_followed {
                swap();
            }
            let (tx, rx) = mpsc::channel();
            let watch = ix.follow(&home, move |dirs| drop(tx.send(dirs.to_vec()))).unwrap();
            if !before_it_is_followed {
                swap();
                fs::write(home.join("last"), "").unwrap();
                while !ix.files.contains(&home.join("last")) || !ix.files.contains(&home.join("A/B/new")) {
                    let dirs = rx.recv_timeout(Duration::from_secs(20)).unwrap_or_else(|_| panic!("not found: {:?}", ix.files));
                    ix.take_in(&home, &watch, dirs);
                }
            }
            assert!(ix.files.contains(&home.join("A/B/new")) && !ix.files.contains(&home.join("A/B/old")), "{:?}", ix.files);
        }
    }

    #[test]
    fn the_index_leaves_out_cloud_drives_and_shares() {
        use rustix::fs::inotify::{self, CreateFlags, Reader, WatchFlags};
        use std::{fs, os::unix::fs::symlink};

        let scratch = test_dir::new("mounts");
        let home = scratch.path().join("home");
        let table = scratch.path().join("mountinfo");
        let drive = home.join(std::ffi::OsStr::from_bytes(b"Drive \t\n\\\xff"));
        let disk = home.join("Disk");
        let later = home.join("Later");
        for dir in [&drive, &disk, &later] {
            fs::create_dir_all(dir.join("Photos")).unwrap();
            fs::write(dir.join("Photos/a.jpg"), "x").unwrap();
        }
        fs::write(home.join(".ignore"), "*.tmp").unwrap();
        let mut info = Vec::new();
        let line = |info: &mut Vec<u8>, path: &Path, kind: &str| {
            info.extend_from_slice(b"2 1 0:50 / ");
            for &b in path.as_os_str().as_bytes() {
                match b {
                    b' ' | b'\t' | b'\n' | b'\\' => info.extend(format!("\\{b:03o}").bytes()),
                    _ => info.push(b),
                }
            }
            info.extend(format!(" rw shared:2 - {kind} drive rw\n").bytes());
        };
        line(&mut info, &home, "nfs4");
        line(&mut info, &drive, "fuse.rclone");
        line(&mut info, &drive.join("Photos"), "ext4");
        line(&mut info, &disk, "ext4");
        for (name, kind) in [("Trigger", "autofs"), ("Share", "coda"), ("USB", "fuseblk.ntfs-3g")] {
            let mount = home.join(name);
            fs::create_dir(&mount).unwrap();
            line(&mut info, &mount, kind);
        }
        fs::write(&table, &info).unwrap();

        // Opening a drive, even without listing its contents, can stop suspend.
        // Read the queued opens synchronously. A new local folder must be among them.
        let fd = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).unwrap();
        let watch = |p: &Path| inotify::add_watch(&fd, p, WatchFlags::OPEN).unwrap();
        let cloud = watch(&drive);
        let local = watch(&disk);
        let opened = || {
            let mut buf = [std::mem::MaybeUninit::uninit(); 4096];
            let mut reader = Reader::new(&fd, &mut buf);
            let mut seen = Vec::new();
            loop {
                match reader.next() {
                    Ok(event) => seen.push(event.wd()),
                    Err(rustix::io::Errno::AGAIN) => return seen,
                    Err(e) => panic!("{e}"),
                }
            }
        };
        let mut ix = Index { mountinfo: Some(table.clone()), ..Index::default() };
        ix.walk(&home, &home);
        let seen = opened();
        assert!(seen.contains(&local));
        assert!(!seen.contains(&cloud), "cold walk opened the drive");
        for name in ["Trigger", "Share", "USB"] {
            assert!(!ix.files.contains(&home.join(name)));
        }
        assert!(ix.files.contains(&disk.join("Photos/a.jpg")));
        assert!(ix.files.contains(&later.join("Photos/a.jpg")));
        assert!(!ix.files.iter().any(|p| p.starts_with(&drive)));
        ix.take_moved();

        let link = home.join("Link");
        symlink(&drive, &link).unwrap();
        let new = home.join("New");
        fs::create_dir(&new).unwrap();
        let added = watch(&new);
        ix.changed(&home, &home);
        let seen = opened();
        assert!(seen.contains(&added));
        assert!(!seen.contains(&local), "unchanged ignore rules caused a walk of an existing folder");
        assert!(!seen.contains(&cloud), "changed parent opened the drive");
        assert!(!ix.folders(&home).contains(&link));
        assert!(!ix.files.contains(&link.join("Photos")));
        ix.take_moved();

        let share = watch(&later);
        line(&mut info, &later, "nfs");
        fs::write(&table, info).unwrap();
        // Even a change elsewhere must retire the old hits and watches.
        ix.changed(&home, &disk);
        assert!(!ix.files.iter().any(|p| p.starts_with(&later)));
        let (_, went) = ix.take_moved();
        assert_eq!(went, [later.clone(), later.join("Photos")]);
        ix.changed(&home, &later);
        ix.changed(&home, &home);
        let seen = opened();
        assert!(seen.contains(&local));
        assert!(!seen.contains(&share) && !seen.contains(&cloud));
    }
}
