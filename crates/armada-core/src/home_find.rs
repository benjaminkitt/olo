//! A person's Find in the host's home ([`fo::FolderAsk::Find`]).
//!
//! **Names** come from an index of home's file names, the desktop's own
//! (`olo_file_index`, which the palette keeps): made at the first Find, kept up to date
//! as folders change while any file manager is open on the host, and let go
//! [`LINGER`] after the last one closes. Till its first walk is done, for hidden files or
//! those `.gitignore` leaves out, and wherever it can't answer for every item there,
//! names are found by walking.
//!
//! **Contents** are read by `olo_find` on [`THREADS`] threads, the host being someone's
//! computer: each folder listed and each file opened from home's descriptor
//! ([`Home::find`]), never through a link, so nothing outside home is listed or read.
//! Every hit is looked at again in home before it is said.

use std::collections::HashMap;
use std::ffi::CString;
use std::os::fd::AsRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, mpsc};
use std::time::{Duration, Instant};

use olo_armada_proto::folders::{self as fo, FindMode, FolderSaid, Hit};
use olo_sync::{Condvar, Mutex};

use super::{Home, Unfound, open_at, read_names, stat_at, stat_of, upload};

/// How long the index is kept after the last file manager on the host closed.
pub(crate) const LINGER: Duration = Duration::from_secs(600);
/// How deep under home the index goes: deeper than any folders people make, where a
/// palette's index leaves out what is far down.
const INDEX_DEPTH: usize = 64;
/// How many threads a walk reads with.
const THREADS: usize = 2;
/// How many of the index's hits are looked at again in home before they are said: Stop is
/// heard between.
const LOOKED_AT_ONCE: usize = 200;

/// The indexes kept, by home: each with how many streams are open on it.
#[derive(Default)]
struct Indexes {
    homes: HashMap<PathBuf, Kept>,
}

#[derive(Default)]
struct Kept {
    index: Option<Arc<olo_file_index::Kept>>,
    streams: usize,
    /// Moved on at each stream opened: a linger started before it ends without letting
    /// the index go.
    opened: u64,
}

static INDEXES: LazyLock<(Mutex<Indexes>, Condvar)> = LazyLock::new(Default::default);

/// A folders stream open on `home`: while one is, its index is kept.
pub(crate) struct Using {
    home: PathBuf,
}

impl Using {
    pub(crate) fn new(home: &Path) -> Using {
        let (lock, woken) = &*INDEXES;
        let mut indexes = lock.lock().unwrap_or_else(|e| e.into_inner());
        let kept = indexes.homes.entry(home.to_owned()).or_default();
        kept.streams += 1;
        kept.opened += 1;
        drop(indexes);
        woken.notify_all();
        Using { home: home.to_owned() }
    }
}

impl Drop for Using {
    fn drop(&mut self) {
        let (lock, woken) = &*INDEXES;
        let mut indexes = lock.lock().unwrap_or_else(|e| e.into_inner());
        let Some(kept) = indexes.homes.get_mut(&self.home) else { return };
        kept.streams = kept.streams.saturating_sub(1);
        let (streams, indexed, opened) = (kept.streams, kept.index.is_some(), kept.opened);
        if streams == 0 && !indexed {
            indexes.homes.remove(&self.home);
        }
        drop(indexes);
        woken.notify_all();
        if streams > 0 || !indexed {
            return;
        }
        let home = self.home.clone();
        // (One thread waits out the linger, woken early by a stream opened: idle, it
        // costs nothing. With no thread to be had the index goes now: nothing would let it go
        // later.)
        if std::thread::Builder::new().name("home-find-linger".into()).spawn(move || linger(&home, opened, LINGER)).is_err() {
            linger(&self.home, opened, Duration::ZERO);
        }
    }
}

/// The index of `home` let go once `after` has passed with no stream opened since
/// `opened`.
fn linger(home: &Path, opened: u64, after: Duration) {
    let (lock, woken) = &*INDEXES;
    let until = Instant::now() + after;
    let mut indexes = lock.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        let Some(kept) = indexes.homes.get(home) else { return };
        if kept.opened != opened || kept.streams > 0 {
            return;
        }
        let now = Instant::now();
        if now >= until {
            break;
        }
        indexes = woken.wait_timeout(indexes, until - now).unwrap_or_else(|e| e.into_inner()).0;
    }
    let index = indexes.homes.remove(home).and_then(|kept| kept.index);
    drop(indexes);
    woken.notify_all();
    if index.is_some() {
        tracing::info!("let go of the host's Find index: no file manager has been open on it for a while");
    }
    drop(index);
}

/// `home`'s index, made at the first Find. None is made once no stream is open (a Find
/// whose File Manager has closed): nothing would let it go.
fn index_of(home: &Path) -> Option<Arc<olo_file_index::Kept>> {
    let (lock, _) = &*INDEXES;
    let mut indexes = lock.lock().unwrap_or_else(|e| e.into_inner());
    let kept = indexes.homes.get_mut(home)?;
    if kept.index.is_none() && kept.streams > 0 {
        kept.index = Some(Arc::new(olo_file_index::keep_to("home-find-index", home.to_owned(), INDEX_DEPTH, || {})));
    }
    kept.index.clone()
}

/// The linger of `home`'s index ended now, once no stream is open on it (for tests,
/// which don't wait [`LINGER`]).
#[cfg(test)]
pub(crate) fn linger_now(home: &Path) {
    let (lock, woken) = &*INDEXES;
    let until = Instant::now() + Duration::from_secs(75);
    let mut indexes = lock.lock().unwrap_or_else(|e| e.into_inner());
    while indexes.homes.get(home).is_some_and(|kept| kept.streams > 0) && Instant::now() < until {
        indexes = woken.wait_timeout(indexes, Duration::from_millis(50)).unwrap_or_else(|e| e.into_inner()).0;
    }
    let opened = indexes.homes.get(home).map_or(0, |kept| kept.opened);
    drop(indexes);
    linger(home, opened, Duration::ZERO);
}

/// Whether `home` has an index kept now (for tests: what a linger let go).
#[cfg(test)]
pub(crate) fn is_kept(home: &Path) -> bool {
    let (lock, _) = &*INDEXES;
    lock.lock().unwrap_or_else(|e| e.into_inner()).homes.get(home).is_some_and(|kept| kept.index.is_some())
}

/// Home read for `olo_find`: each folder listed and each file opened from home's
/// descriptor, never through a link.
struct Reader {
    home: Arc<Home>,
}

impl Reader {
    fn relative<'a>(&self, path: &'a Path) -> Option<&'a [u8]> {
        path.strip_prefix(&self.home.path).ok().map(|rel| rel.as_os_str().as_bytes())
    }
}

impl olo_find::Reader for Reader {
    fn list(&self, dir: &Path) -> std::io::Result<Vec<(PathBuf, olo_find::Kind)>> {
        let gone = || std::io::Error::from(std::io::ErrorKind::NotFound);
        let rel = self.relative(dir).ok_or_else(gone)?;
        let found = self.home.find_bytes(rel, false).map_err(|why| match why {
            Unfound::Missing | Unfound::NotFolder | Unfound::Loop | Unfound::Out { .. } => gone(),
            Unfound::Denied => std::io::ErrorKind::PermissionDenied.into(),
            Unfound::TooLong { .. } | Unfound::Other(_) => std::io::Error::other(why.code()),
        })?;
        if !found.is_folder() {
            return Err(gone());
        }
        let mut items = Vec::new();
        for name in read_names(&found.fd)? {
            if upload::staging_name(name.as_bytes()) {
                continue;
            }
            let Ok(c) = CString::new(name.as_bytes()) else { continue };
            let st = match stat_at(found.fd.as_raw_fd(), &c) {
                Ok(st) => st,
                Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied) => continue,
                Err(e) => return Err(e),
            };
            let kind = match st.st_mode & libc::S_IFMT {
                libc::S_IFDIR => olo_find::Kind::Folder,
                libc::S_IFREG => olo_find::Kind::File,
                _ => olo_find::Kind::Other,
            };
            items.push((dir.join(&name), kind));
        }
        Ok(items)
    }

    fn open(&self, path: &Path) -> Option<std::fs::File> {
        let found = self.home.find_bytes(self.relative(path)?, false).ok()?;
        let (parent, name) = found.parent.as_ref()?;
        let name = CString::new(name.as_bytes()).ok()?;
        let fd = open_at(parent.as_raw_fd(), &name, libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOCTTY).ok()?;
        let st = stat_of(fd.as_raw_fd()).ok()?;
        (st.st_mode & libc::S_IFMT == libc::S_IFREG && st.st_ino == found.st.st_ino && st.st_dev == found.st.st_dev).then(|| std::fs::File::from(fd))
    }
}

/// Item `path` (a full path found under home) looked at again in home: its path from
/// home and its item, or none where it went or leads out.
fn hit_of(home: &Home, path: &Path, line: Option<(u64, String)>) -> Option<Hit> {
    let rel = path.strip_prefix(&home.path).ok()?;
    let name = rel.file_name()?;
    let parent = rel.parent().map(|p| p.as_os_str().as_bytes()).unwrap_or_default();
    let dir = home.find_bytes(parent, true).ok()?;
    if !dir.is_folder() || upload::staging_name(name.as_bytes()) {
        return None;
    }
    let item = home.item(&dir, name)?;
    let mut parts = dir.parts.clone();
    parts.push(name.to_owned());
    let path = parts.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>().join("/");
    Some(Hit { path, item, line })
}

/// Hits said a line at a time: false where the stream is gone.
fn say_hits(id: u64, mut hits: Vec<Hit>, say: &dyn Fn(&FolderSaid) -> bool) -> bool {
    while let Some(page) = super::page(&mut hits) {
        if !say(&FolderSaid::Found { id, hits: page }) {
            return false;
        }
    }
    hits.is_empty() || say(&FolderSaid::Found { id, hits })
}

/// [`fo::FolderAsk::Find`]: hits said as they are found, then [`FolderSaid::FindDone`];
/// nothing more once stopped.
#[allow(clippy::too_many_arguments)]
pub(crate) fn find(home: &Arc<Home>, id: u64, text: &str, mode: FindMode, under: &str, everything: bool, stop: &AtomicBool, say: &dyn Fn(&FolderSaid) -> bool) {
    let text = text.trim();
    if text.is_empty() || text.len() > fo::MAX_FIND_TEXT {
        say(&FolderSaid::Refused { id: Some(id), code: "bad_find".into(), words: format!("Type what to find: at most {} bytes.", fo::MAX_FIND_TEXT) });
        return;
    }
    let folder = match home.find(under, true) {
        Ok(found) if found.is_folder() => found,
        Ok(_) => return refuse(id, under, Unfound::NotFolder, say),
        Err(why) => return refuse(id, under, why, say),
    };
    let mut root = home.path.clone();
    root.extend(&folder.parts);
    let mut indexing = false;
    if mode == FindMode::Names
        && !everything
        && let Some(index) = index_of(&home.path)
    {
        index.asked();
        indexing = !index.walked();
        // (What the index can't answer for whole is walked: a hidden folder, a home too large
        // for it, and one letter, which it finds nothing for.)
        let words = olo_file_index::rank::words(text);
        if text.chars().nth(1).is_some()
            && let Some(found) = olo_find::names(text)
            && let Some((best, scanned)) = index.answering(&home.path, &root, |ix| {
                let under = ix.files.range(root.clone()..).take_while(|p| p.starts_with(&root)).filter(|p| **p != root && p.file_name().is_some_and(&found));
                let best: Vec<PathBuf> = olo_file_index::ranked(under, &words, fo::MAX_HITS + 1).into_iter().cloned().collect();
                (best, ix.files.len() as u64)
            })
        {
            for some in best[..best.len().min(fo::MAX_HITS)].chunks(LOOKED_AT_ONCE) {
                let hits = some.iter().filter_map(|p| hit_of(home, p, None)).collect();
                if stop.load(Ordering::Relaxed) || !say_hits(id, hits, say) {
                    return;
                }
            }
            say(&FolderSaid::FindDone { id, scanned, from_index: true, more: best.len() > fo::MAX_HITS });
            return;
        }
    }
    walk(home, id, text, mode, root, everything, indexing, stop, say);
}

fn refuse(id: u64, under: &str, why: Unfound, say: &dyn Fn(&FolderSaid) -> bool) {
    say(&FolderSaid::Refused { id: Some(id), code: why.code().into(), words: why.said(under) });
}

/// A Find by walking `root`, as Tracker's Find does, read through home's descriptor
/// (`indexing`: as the index of names is still being made, which its progress says).
#[allow(clippy::too_many_arguments)]
fn walk(home: &Arc<Home>, id: u64, text: &str, mode: FindMode, root: PathBuf, everything: bool, indexing: bool, stop: &AtomicBool, say: &dyn Fn(&FolderSaid) -> bool) {
    let mode = match mode {
        FindMode::Names => olo_find::Mode::Names,
        FindMode::Contents => olo_find::Mode::Contents,
        FindMode::Either => olo_find::Mode::Either,
    };
    let query = olo_find::Query { root, text: text.to_owned(), mode, everything, threads: THREADS, reader: Some(Arc::new(Reader { home: home.clone() })) };
    let cancel = Arc::new(AtomicBool::new(false));
    let progress = Arc::new(olo_find::Progress::default());
    let (tx, rx) = mpsc::channel::<(Vec<olo_find::Hit<Hit>>, olo_find::Step)>();
    let made = home.clone();
    let failed = || {
        say(&FolderSaid::Refused { id: Some(id), code: "failed".into(), words: /* words */ "Find couldn’t start.".into() });
    };
    let started = olo_find::spawn(
        query,
        cancel.clone(),
        progress.clone(),
        move |path| hit_of(&made, path, None),
        move |hits, step| {
            let _ = tx.send((hits, step));
        },
    );
    if started.is_err() {
        return failed();
    }
    let (mut said, mut more, mut last_scanned, mut said_at) = (0usize, false, 0u64, Instant::now());
    loop {
        if stop.load(Ordering::Relaxed) {
            cancel.store(true, Ordering::Relaxed);
            return;
        }
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok((hits, step)) => {
                let room = fo::MAX_HITS - said;
                more |= hits.len() > room;
                let hits: Vec<Hit> = hits.into_iter().take(room).map(|h| Hit { line: h.line, ..h.entry }).collect();
                said += hits.len();
                if !say_hits(id, hits, say) {
                    cancel.store(true, Ordering::Relaxed);
                    return;
                }
                // (With as many as are shown, it goes on till it knows of one more.)
                if step == olo_find::Step::Done || more {
                    cancel.store(true, Ordering::Relaxed);
                    break;
                }
                // (It didn't look everywhere: never said as all there is.)
                if step == olo_find::Step::Failed {
                    return failed();
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let scanned = progress.scanned.load(Ordering::Relaxed);
                // (Said now and then with nothing new too: the app gives up on a host that
                // says nothing, and one large file can take a while to read.)
                if scanned != last_scanned || said_at.elapsed() >= super::changes::STILL_AT_IT {
                    (last_scanned, said_at) = (scanned, Instant::now());
                    let folder = progress.folder.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    let folder = folder.strip_prefix(&home.path).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
                    if !say(&FolderSaid::FindProgress { id, scanned, folder, indexing }) {
                        cancel.store(true, Ordering::Relaxed);
                        return;
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return failed(),
        }
    }
    say(&FolderSaid::FindDone { id, scanned: progress.scanned.load(Ordering::Relaxed), from_index: false, more });
}
