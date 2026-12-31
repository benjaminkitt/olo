use std::{
    collections::BTreeSet,
    ffi::{OsStr, OsString},
    fs::{File, Metadata},
    io::{self, Read},
    os::{fd::AsRawFd as _, unix::ffi::OsStrExt as _},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use olo_kit::tr;
use rustix::fs::{self, CWD, Dir, OFlags, ResolveFlags};

use crate::{
    Mode,
    files::{Filters, Lines, Version},
    images::Images,
};

pub(crate) enum Report {
    Files(Lines),
    Folders(std::sync::Arc<Vec<Entry>>),
    Images(std::sync::Arc<Images>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Status {
    Unreadable,
    SkippedLink,
    Backup,
    Special,
    TypeChanged,
    Left,
    Right,
    Changed,
    Same,
}

#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub path: PathBuf,
    pub sizes: [Option<u64>; 2],
    pub status: Status,
    pub reason: Option<String>,
    pub versions: [Option<Version>; 2],
}

impl Entry {
    pub fn can_open(&self) -> bool {
        matches!(self.status, Status::Same | Status::Changed) && self.sizes.iter().all(Option::is_some)
    }
}

pub(crate) struct Job<'a> {
    pub stop: &'a AtomicBool,
    notify: &'a mut dyn FnMut(String, Vec<Entry>),
    last: Instant,
    pending: Vec<Entry>,
}

impl Job<'_> {
    pub fn check(&self) -> Result<(), String> {
        if self.stop.load(Ordering::Relaxed) { Err(tr!("Stopped").into()) } else { Ok(()) }
    }

    pub fn progress(&mut self, status: impl FnOnce() -> String) -> Result<(), String> {
        self.check()?;
        if self.last.elapsed() >= Duration::from_millis(120) {
            (self.notify)(status(), std::mem::take(&mut self.pending));
            self.last = Instant::now();
        }
        Ok(())
    }
}

// Pin the object before opening it for I/O. Opening a device or FIFO
// to check its type can block. Keep links in the tree unfollowed,
// including when someone opens a row later.
pub(crate) fn pin(path: &Path) -> io::Result<File> {
    let flags = OFlags::PATH | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    Ok(fs::openat2(CWD, path, flags, fs::Mode::empty(), ResolveFlags::NO_SYMLINKS)?.into())
}

fn readable(pinned: &File) -> io::Result<File> {
    if !pinned.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, tr!("Choose a regular file.")));
    }
    File::open(format!("/proc/self/fd/{}", pinned.as_raw_fd()))
}

pub(crate) fn open(path: &Path) -> Result<File, String> {
    pin(path).and_then(|p| readable(&p)).map_err(|why| tr!("Couldn’t open “{}”. {}", path.display(), why))
}

#[cfg(test)]
pub(crate) fn compare(mode: Mode, paths: &[PathBuf; 2], stop: &AtomicBool, notify: impl FnMut(String, Vec<Entry>)) -> Result<Report, String> {
    run(mode, paths, &Filters::default(), None, stop, notify)
}

pub(crate) fn run(mode: Mode, paths: &[PathBuf; 2], filters: &Filters, page: Option<u64>, stop: &AtomicBool, mut notify: impl FnMut(String, Vec<Entry>)) -> Result<Report, String> {
    let mut job = Job { stop, notify: &mut notify, last: Instant::now(), pending: Vec::new() };
    job.check()?;
    match mode {
        Mode::Files => match page {
            Some(at) => crate::files::page(paths, at, &mut job),
            None => crate::files::compare(paths, filters, &mut job),
        }
        .map(Report::Files),
        Mode::Images => crate::images::compare(paths, &mut job).map(std::sync::Arc::new).map(Report::Images),
        Mode::Folders => {
            let directory = |path: &Path| {
                let dir = pin(path).map_err(|e| tr!("Couldn’t open “{}”. {}", path.display(), e))?;
                if !dir.metadata().is_ok_and(|m| m.is_dir()) {
                    return Err(tr!("Choose a folder. “{}” is not a folder or is a link.", path.display()));
                }
                Ok(dir)
            };
            let left = directory(&paths[0])?;
            let right = directory(&paths[1])?;
            let mut tree = Tree { buffers: [vec![0; 64 << 10], vec![0; 64 << 10]], include: globs(&filters.include)?, exclude: globs(&filters.exclude)?, ..Tree::default() };
            tree.walk([Some(&left), Some(&right)], Path::new(""), 0, &mut job)?;
            job.check()?;
            tree.entries.sort_by_key(|row| row.status);
            Ok(Report::Folders(std::sync::Arc::new(tree.entries)))
        }
    }
}

fn globs(text: &str) -> Result<Option<globset::GlobSet>, String> {
    if text.trim().is_empty() {
        return Ok(None);
    }
    if text.len() > 2048 {
        return Err(tr!("Use shorter filename filters.").into());
    }
    let mut set = globset::GlobSetBuilder::new();
    for part in text.split([';', ',']).map(str::trim).filter(|s| !s.is_empty()) {
        set.add(globset::GlobBuilder::new(part).literal_separator(true).build().map_err(|e| e.to_string())?);
    }
    set.build().map(Some).map_err(|e| e.to_string())
}

#[derive(Default)]
struct Tree {
    include: Option<globset::GlobSet>,
    exclude: Option<globset::GlobSet>,
    entries: Vec<Entry>,
    names: usize,
    path_bytes: usize,
    buffers: [Vec<u8>; 2],
}

impl Tree {
    fn unreadable(&mut self, parent: &Path, side: usize, error: rustix::io::Errno, job: &mut Job<'_>) -> Result<bool, String> {
        let why = if side == 0 { tr!("Couldn’t read the left folder. {}", error) } else { tr!("Couldn’t read the right folder. {}", error) };
        if parent.as_os_str().is_empty() {
            return Err(why);
        }
        let row = Entry { path: parent.to_owned(), sizes: [None; 2], status: Status::Unreadable, reason: Some(why), versions: [None; 2] };
        job.pending.push(row.clone());
        self.entries.push(row);
        Ok(false)
    }

    fn walk(&mut self, dirs: [Option<&File>; 2], parent: &Path, depth: usize, job: &mut Job<'_>) -> Result<bool, String> {
        if depth > 64 {
            return Err(tr!("Choose folders with at most 64 levels of subfolders.").into());
        }
        let mut names = BTreeSet::<OsString>::new();
        for (side, dir) in dirs.into_iter().enumerate() {
            let Some(dir) = dir else { continue };
            let list = fs::openat(dir, ".", OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, fs::Mode::empty()).and_then(Dir::new);
            let list = match list {
                Ok(list) => list,
                Err(e) => return self.unreadable(parent, side, e, job),
            };
            for item in list {
                job.progress(|| tr!("Checking {} items…", self.names))?;
                let item = match item {
                    Ok(item) => item,
                    Err(e) => return self.unreadable(parent, side, e, job),
                };
                let name = OsStr::from_bytes(item.file_name().to_bytes());
                if matches!(name.as_bytes(), b"." | b"..") || !names.insert(name.to_os_string()) {
                    continue;
                }
                self.names += 1;
                self.path_bytes += parent.as_os_str().len() + name.len() + 1;
                if self.names > 50_000 || self.path_bytes > 16 << 20 {
                    return Err(tr!("These folders are too large. Compare a pair of subfolders instead.").into());
                }
            }
        }
        for name in names {
            let path = parent.join(&name);
            let matches = |set: &globset::GlobSet| set.is_match(&path) || set.is_match(Path::new(&name));
            if self.exclude.as_ref().is_some_and(matches) {
                continue;
            }
            let included = self.include.as_ref().is_none_or(matches);
            job.progress(|| tr!("Checking “{}”…", path.display()))?;
            let pair = dirs.map(|dir| dir.map(|dir| node(dir, &name)).transpose().map(Option::flatten));
            let mut row = Entry { path, sizes: [None; 2], status: Status::Unreadable, reason: None, versions: [None; 2] };
            match pair {
                [Ok(left), Ok(right)] => {
                    let pair = [left.as_ref(), right.as_ref()];
                    row.versions = pair.map(|item| item.map(|(_, m)| Version::of(m)));
                    row.sizes = pair.map(|item| item.filter(|(_, m)| m.is_file()).map(|(_, m)| m.len()));
                    let folders = pair.map(|item| item.filter(|(_, m)| m.is_dir()).map(|(f, _)| f));
                    if folders.iter().any(Option::is_some) {
                        let before = self.entries.len();
                        if !self.walk(folders, &row.path, depth + 1, job)? {
                            continue;
                        }
                        if folders.iter().all(Option::is_some) && self.entries.len() > before {
                            continue;
                        }
                    }
                    if !included {
                        continue;
                    }
                    let kinds = pair.map(|item| item.map(|(_, m)| m.file_type()));
                    row.status = if kinds.iter().flatten().any(|kind| kind.is_symlink()) {
                        Status::SkippedLink
                    } else if kinds.iter().flatten().any(|kind| !kind.is_file() && !kind.is_dir()) {
                        Status::Special
                    } else if pair.iter().flatten().any(|(_, m)| crate::write::is_backup(&name, m)) {
                        Status::Backup
                    } else {
                        match pair {
                            [Some((l, a)), Some((r, b))] if a.is_file() && b.is_file() => {
                                if a.len() != b.len() {
                                    Status::Changed
                                } else {
                                    match equal(l, r, a.len(), &row.path, &mut self.buffers, job) {
                                        Ok(true) => Status::Same,
                                        Ok(false) => Status::Changed,
                                        Err(why) => {
                                            job.check()?;
                                            row.reason = Some(why);
                                            Status::Unreadable
                                        }
                                    }
                                }
                            }
                            [Some((_, a)), Some((_, b))] if a.is_dir() && b.is_dir() => Status::Same,
                            [Some(_), Some(_)] => Status::TypeChanged,
                            [Some(_), None] => Status::Left,
                            [None, Some(_)] => Status::Right,
                            [None, None] => {
                                row.reason = Some(tr!("The item disappeared during comparison.").into());
                                Status::Unreadable
                            }
                        }
                    };
                }
                [Err(error), _] | [_, Err(error)] => row.reason = Some(error.to_string()),
            }
            job.pending.push(row.clone());
            self.entries.push(row);
        }
        Ok(true)
    }
}

fn node(parent: &File, name: &OsStr) -> io::Result<Option<(File, Metadata)>> {
    let flags = OFlags::PATH | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    match fs::openat(parent, name, flags, fs::Mode::empty()) {
        Ok(fd) => {
            let file = File::from(fd);
            let meta = file.metadata()?;
            Ok(Some((file, meta)))
        }
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn equal(left: &File, right: &File, len: u64, path: &Path, buf: &mut [Vec<u8>; 2], job: &mut Job<'_>) -> Result<bool, String> {
    let mut a = readable(left).map_err(|e| e.to_string())?;
    let mut b = readable(right).map_err(|e| e.to_string())?;
    let mut read = 0;
    while read < len {
        job.progress(|| tr!("Comparing “{}” · {} MiB", path.display(), read >> 20))?;
        let n = (len - read).min(buf[0].len() as u64) as usize;
        a.read_exact(&mut buf[0][..n]).map_err(|e| e.to_string())?;
        b.read_exact(&mut buf[1][..n]).map_err(|e| e.to_string())?;
        if buf[0][..n] != buf[1][..n] {
            return Ok(false);
        }
        read += n as u64;
    }
    for file in [&mut a, &mut b] {
        if file.read(&mut [0]).map_err(|e| e.to_string())? != 0 {
            return Err(tr!("The file changed during comparison.").into());
        }
    }
    Ok(true)
}

pub(crate) fn mode_for(paths: &[PathBuf; 2]) -> Result<Mode, String> {
    let mut mode = None;
    for path in paths.iter().filter(|p| !p.as_os_str().is_empty()) {
        let meta = pin(path).and_then(|f| f.metadata()).map_err(|e| tr!("Couldn’t open “{}”. {}", path.display(), e))?;
        let kind = if meta.is_dir() {
            Mode::Folders
        } else if meta.is_file() {
            if image::ImageFormat::from_path(path).is_ok() { Mode::Images } else { Mode::Files }
        } else {
            return Err(tr!("Choose a regular file or a folder.").into());
        };
        mode = Some(match mode {
            Some(old) if (old == Mode::Folders) != (kind == Mode::Folders) => return Err(tr!("Choose two files or two folders.").into()),
            Some(old) if old != kind => Mode::Files,
            _ => kind,
        });
    }
    mode.ok_or_else(|| tr!("Choose a file or folder.").to_owned())
}
