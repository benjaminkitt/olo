//! A folder grant covers the ordinary files directly inside one folder.
//! Open each entry through its parent handle before trusting the index.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs::{self, File, Metadata},
    io::Read,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::UNIX_EPOCH,
};

use olo_file_index::{Index, best, rank};
use rustix::fs::{Mode, OFlags, ResolveFlags, open, openat2};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{Approval, Error, Grant, Kind, MAX_BYTES, MAX_ROWS, Request, Result, Row, id};

/// A rename keeps this identity. If the filesystem has no birth time,
/// do not let a reused inode silently take over a saved project link.
#[derive(Clone, Copy, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Node {
    device: u64,
    inode: u64,
    born: u128,
}

impl Node {
    fn of(meta: &Metadata) -> Result<Self> {
        let born = meta.created()?.duration_since(UNIX_EPOCH).map_err(|_| Error::Unavailable)?.as_nanos();
        Ok(Self { device: meta.dev(), inode: meta.ino(), born })
    }
}

pub(crate) struct Directory {
    pub path: PathBuf,
    pub node: Node,
    pub fd: File,
}

fn entered(fd: &File, name: &Path, flags: OFlags) -> Result<File> {
    openat2(fd, name, flags | OFlags::CLOEXEC, Mode::empty(), ResolveFlags::BENEATH | ResolveFlags::NO_XDEV | ResolveFlags::NO_SYMLINKS).map(File::from).map_err(|e| match e {
        rustix::io::Errno::LOOP | rustix::io::Errno::XDEV => Error::Denied,
        _ => std::io::Error::from(e).into(),
    })
}

pub(crate) fn held(fd: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()))
}

impl Directory {
    pub fn open(path: &Path) -> Result<Self> {
        if !path.is_absolute() {
            return Err(Error::Invalid);
        }
        let fd = File::from(open(path, OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty()).map_err(std::io::Error::from)?);
        Ok(Self { node: Node::of(&fd.metadata()?)?, path: path.into(), fd })
    }

    pub fn verify(&self) -> Result<()> {
        let here = Self::open(&self.path).map_err(|e| if e == Error::Denied { e } else { Error::Unavailable })?;
        if here.node != self.node {
            return Err(Error::Replaced);
        }
        Ok(())
    }

    pub fn child(&self, name: &str) -> Result<Self> {
        if name.starts_with('.') || Path::new(name).file_name().and_then(|n| n.to_str()) != Some(name) {
            return Err(Error::Denied);
        }
        let fd = entered(&self.fd, Path::new(name), OFlags::DIRECTORY)?;
        Ok(Self { node: Node::of(&fd.metadata()?)?, path: self.path.join(name), fd })
    }

    pub fn file(&self, name: &Path) -> Result<File> {
        let handle = entered(&self.fd, name, OFlags::PATH)?;
        let meta = handle.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(Error::Denied);
        }
        Ok(File::open(held(&handle))?)
    }

    pub fn entries(&self) -> Result<fs::ReadDir> {
        Ok(fs::read_dir(held(&self.fd))?)
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Document {
    directory: Node,
    file: Node,
    pub name: String,
    pub bytes: u64,
    pub modified_ns: i128,
}

impl Document {
    pub fn id(&self) -> String {
        id((self.directory, self.file))
    }

    fn row(&self) -> Row {
        Row { id: self.id(), body: json!({"name": self.name, "bytes": self.bytes}) }
    }
}

/// The project keeps the original reference until someone explicitly
/// accepts a move or replaces a link.
#[derive(Clone, Serialize, Deserialize)]
pub struct ProjectLink {
    pub project: String,
    pub target: Document,
}

#[derive(PartialEq, Eq)]
pub enum Location {
    Here(Document),
    Moved(Document),
    Missing,
    Replaced,
}

/// Olo's watcher reports the directory alone when it loses events.
#[derive(Default)]
struct Changes {
    rescan: bool,
    names: BTreeSet<PathBuf>,
}

#[derive(Default)]
struct Edit {
    before: Option<String>,
    after: Option<Row>,
}

pub struct Folder {
    dir: Directory,
    changes: Arc<Mutex<Changes>>,
    grant: Grant,
    index: Index,
    files: BTreeMap<PathBuf, Document>,
    // A partial rename must not give two names to one identity.
    nodes: HashSet<Node>,
}

impl Folder {
    pub fn open(approval: Approval, path: &Path) -> Result<Self> {
        Ok(Self {
            dir: Directory::open(path)?,
            changes: Arc::new(Mutex::new(Changes { rescan: true, ..Changes::default() })),
            grant: Grant::new(approval, Kind::Document, false),
            index: Index::default(),
            files: BTreeMap::new(),
            nodes: HashSet::new(),
        })
    }

    pub fn grant(&self) -> &Grant {
        &self.grant
    }

    pub fn watch(&self, request: &Request, changed: impl Fn() + Send + Sync + 'static) -> Result<()> {
        let dir = self.dir.path.clone();
        let changes = self.changes.clone();
        changes.lock().map_err(|_| Error::Unavailable)?.rescan = true;
        self.grant.watch(request, vec![dir.clone()], move |paths| {
            let mut pending = changes.lock().unwrap_or_else(|e| e.into_inner());
            let mut named = false;
            for path in paths {
                if path.parent() != Some(&dir) {
                    continue;
                }
                named = true;
                if !pending.rescan
                    && let Some(name) = path.file_name().and_then(|n| n.to_str()).filter(|n| !n.starts_with('.'))
                {
                    pending.names.insert(name.into());
                    if pending.names.len() > MAX_ROWS {
                        pending.rescan = true;
                        pending.names.clear();
                    }
                }
            }
            if !named {
                pending.rescan = true;
            }
            if pending.rescan || !pending.names.is_empty() {
                drop(pending);
                changed();
            }
        })
    }

    fn checked(&self, path: &Path) -> Result<(Document, File)> {
        if path.file_name() != Some(path.as_os_str()) {
            return Err(Error::Denied);
        }
        let fd = self.dir.file(path)?;
        let meta = fd.metadata()?;
        let doc = Document {
            directory: self.dir.node,
            file: Node::of(&meta)?,
            name: path.to_str().ok_or(Error::Invalid)?.into(),
            bytes: meta.len(),
            modified_ns: i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec()),
        };
        Ok((doc, fd))
    }

    /// Rebuild after reconnect or a known gap. Watch before the first
    /// refresh so changes made during the scan stay in the queue.
    pub fn refresh(&mut self, request: &Request) -> Result<()> {
        self.update(request, true)
    }

    /// Consume one burst of watch events. An overflow, a missing watch
    /// or a replaced directory requires a fresh listing.
    pub fn sync(&mut self, request: &Request) -> Result<()> {
        self.update(request, false)
    }

    fn update(&mut self, request: &Request, full: bool) -> Result<()> {
        self.grant.clone().refresh(request, || {
            let result = (|| {
                self.dir.verify()?;
                let changes = std::mem::take(&mut *self.changes.lock().map_err(|_| Error::Unavailable)?);
                let covered = self.grant.access(|s| s.watch.as_ref().is_some_and(|w| w.covers(&self.dir.path)))?;
                if full || changes.rescan || !covered {
                    self.clear();
                    // Index::walk would enter subfolders outside the grant.
                    for entry in self.dir.entries()? {
                        self.grant.check(request)?;
                        let entry = entry?;
                        let name = PathBuf::from(entry.file_name());
                        if entry.file_type()?.is_file() && name.to_str().is_some_and(|n| !n.starts_with('.')) {
                            self.recheck(name)?;
                            request.progress(self.files.len());
                        }
                    }
                    self.dir.verify()?;
                    self.grant.publish(request, self.files.values().map(Document::row).collect())
                } else if changes.names.is_empty() {
                    self.grant.check(request)
                } else {
                    self.patch(request, changes.names)
                }
            })();
            if result.is_err() {
                self.clear();
                self.changes.lock().unwrap_or_else(|e| e.into_inner()).rescan = true;
            }
            result
        })
    }

    fn clear(&mut self) {
        self.files.clear();
        self.nodes.clear();
        self.index.files.clear();
    }

    fn patch(&mut self, request: &Request, names: BTreeSet<PathBuf>) -> Result<()> {
        let by_id = self.grant.0.approval.fields.is_some();
        let mut edits = BTreeMap::<String, Edit>::new();
        // Retire both sides of a rename before checking the new names.
        // A grant with a field list always orders its rows by ID.
        for name in &names {
            if let Some(old) = self.files.remove(name) {
                self.nodes.remove(&old.file);
                self.index.files.remove(name);
                let id = old.id();
                let key = if by_id { id.clone() } else { old.name };
                edits.entry(key).or_default().before = Some(id);
            }
        }
        for name in names {
            self.grant.check(request)?;
            self.recheck(name.clone())?;
            if let Some(doc) = self.files.get(&name) {
                let mut row = doc.row();
                let key = if by_id {
                    self.grant.restrict(&mut row)?;
                    row.id.clone()
                } else {
                    doc.name.clone()
                };
                edits.entry(key).or_default().after = Some(row);
            }
        }
        self.dir.verify()?;
        self.grant.check(request)?;
        self.grant.revise(|snapshot| {
            let mut bytes = snapshot.bytes;
            let mut count = snapshot.rows.len();
            let mut patch = Vec::with_capacity(edits.len());
            for (key, edit) in edits {
                let pos = snapshot.rows.binary_search_by(|row| {
                    let sort = if by_id { row.id.as_str() } else { row.body["name"].as_str().unwrap_or_default() };
                    sort.cmp(&key)
                });
                let old = pos.ok().map(|i| &snapshot.rows[i]);
                if old.map(|r| &r.id) != edit.before.as_ref() {
                    return Err(Error::Conflict);
                }
                if old == edit.after.as_ref() {
                    continue;
                }
                if let Some(old) = old {
                    bytes -= old.bytes();
                    count -= 1;
                }
                if let Some(new) = &edit.after {
                    bytes += new.bytes();
                    count += 1;
                }
                patch.push((pos, edit.after));
            }
            if bytes > MAX_BYTES || count > MAX_ROWS {
                return Err(Error::Limit);
            }
            if count != self.files.len() {
                return Err(Error::Conflict);
            }
            if patch.is_empty() {
                return Ok(false);
            }
            // Resolve every position before the first edit. Apply from
            // the end so an insertion never shifts a later position.
            request.check()?;
            let rows = Arc::make_mut(&mut snapshot.rows);
            for (pos, value) in patch.into_iter().rev() {
                match (pos, value) {
                    (Ok(i), Some(row)) => rows[i] = row,
                    (Ok(i), None) => {
                        rows.remove(i);
                    }
                    (Err(i), Some(row)) => rows.insert(i, row),
                    (Err(_), None) => unreachable!("an absent row cannot be removed"),
                }
            }
            snapshot.bytes = bytes;
            Ok(true)
        })?;
        self.grant.check(request)
    }

    fn recheck(&mut self, name: PathBuf) -> Result<()> {
        match self.checked(&name) {
            Ok((doc, _)) => {
                if !self.nodes.insert(doc.file) {
                    return Err(Error::Conflict);
                }
                self.index.files.insert(name.clone());
                self.files.insert(name, doc);
                if self.files.len() > MAX_ROWS {
                    return Err(Error::Limit);
                }
            }
            Err(Error::Missing | Error::Denied) => (),
            Err(error) => return Err(error),
        }
        Ok(())
    }

    pub fn find(&self, request: &Request, query: &str, most: usize) -> Result<Vec<Document>> {
        self.grant.begin(request)?;
        self.dir.verify()?;
        if query.len() > 1024 {
            return Err(Error::Limit);
        }
        let words = rank::words(query);
        let paths = if words.is_empty() { self.index.files.iter().take(most).collect() } else { best(&self.index.files, &words, most.min(MAX_ROWS)) };
        let mut found = Vec::new();
        for path in paths {
            self.grant.check(request)?;
            if let Ok((doc, _)) = self.checked(path)
                && self.files.get(path).is_some_and(|old| old.file == doc.file)
            {
                found.push(doc);
            }
        }
        self.grant.check(request)?;
        Ok(found)
    }

    /// Resolve against the folder itself. Looking up a saved link also
    /// recovers a move missed while the app wasn't watching.
    pub fn resolve(&mut self, request: &Request, link: &ProjectLink) -> Result<Location> {
        if link.target.directory != self.dir.node {
            return Err(Error::Denied);
        }
        self.refresh(request)?;
        let result = match self.files.values().find(|d| d.file == link.target.file) {
            Some(doc) if doc.name == link.target.name => Location::Here(doc.clone()),
            Some(doc) => Location::Moved(doc.clone()),
            None if self.files.contains_key(Path::new(&link.target.name)) => Location::Replaced,
            None => Location::Missing,
        };
        self.grant.check(request)?;
        Ok(result)
    }

    pub fn read(&self, request: &Request, doc: &Document) -> Result<Vec<u8>> {
        self.grant.begin(request)?;
        self.dir.verify()?;
        if doc.directory != self.dir.node || doc.name.starts_with('.') {
            return Err(Error::Denied);
        }
        let (actual, fd) = self.checked(Path::new(&doc.name))?;
        if actual.file != doc.file {
            return Err(Error::Replaced);
        }
        if actual != *doc {
            return Err(Error::Conflict);
        }
        let mut bytes = Vec::new();
        fd.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > MAX_BYTES {
            return Err(Error::Limit);
        }
        if self.checked(Path::new(&doc.name))?.0 != actual {
            return Err(Error::Conflict);
        }
        self.grant.check(request)?;
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Principal;
    use std::{sync::mpsc, time::Duration};

    #[test]
    fn sync_keeps_unchanged_ids_and_forgets_a_replaced_directory() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("work");
        fs::create_dir(&path)?;
        fs::write(path.join("a"), "one")?;
        fs::write(path.join("b"), "two")?;
        let principal = Principal { app: "index".into(), revision: "1".into(), layer: None, caller: String::new() };
        let request = Request::new(&principal, Duration::from_secs(60));
        let mut folder = Folder::open(Approval { principal, fields: None, expires: None, calls_per_minute: 16 }, &path)?;
        let (wake, changes) = mpsc::sync_channel(1);
        folder.watch(&request, move || {
            let _ = wake.try_send(());
        })?;
        folder.refresh(&request)?;
        let grant = folder.grant().clone();
        // The original ID buffer can move with its row, but regenerating
        // every ID would allocate a new buffer while the old one is live.
        let stable = || grant.access(|s| s.current.rows[1].id.as_ptr() as usize);
        let original = stable()?;
        fs::write(path.join("a"), "longer")?;
        changes.recv_timeout(Duration::from_secs(60))?;
        folder.sync(&request)?;
        assert_eq!(stable()?, original);
        fs::rename(&path, temp.path().join("away"))?;
        fs::create_dir(&path)?;
        assert_eq!(folder.sync(&request), Err(Error::Replaced));
        assert!(folder.files.is_empty());
        assert!(folder.index.files.is_empty());
        assert!(grant.access(|s| s.current.rows.is_empty())?);
        fs::remove_dir(&path)?;
        fs::rename(temp.path().join("away"), &path)?;
        folder.sync(&request)?;
        assert_eq!(grant.access(|s| s.current.rows.len())?, 2);
        Ok(())
    }
}
