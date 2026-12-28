//! Scanning a folder on a worker thread into a tree the window draws
//! while it grows. Sizes are what files take on disk (allocated blocks,
//! so sparse files count what they use), hard links count once, and the
//! scan stays on one file system (`volumes::Mounts`).

use olo_sync::{Mutex, RwLock};
use std::{
    collections::{HashMap, HashSet},
    ffi::{OsStr, OsString},
    ops::Range,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crate::volumes::Mounts;

pub type NodeId = u32;
pub const ROOT: NodeId = 0;

/// The scan and the last check on the worker both look at the entry itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct Identity {
    device: u64,
    inode: u64,
    pub directory: bool,
}

impl Identity {
    pub(super) fn of(meta: &std::fs::Metadata) -> Self {
        Self { device: meta.dev(), inode: meta.ino(), directory: meta.is_dir() }
    }

    pub fn verify(self, path: &Path) -> std::io::Result<()> {
        if self == Self::of(&std::fs::symlink_metadata(path)?) { Ok(()) } else { Err(std::io::Error::from_raw_os_error(libc::ESTALE)) }
    }
}

#[derive(Debug)]
pub struct Node {
    pub name: Box<str>,
    /// Bytes on disk, with everything inside for a folder.
    pub size: u64,
    pub parent: NodeId,
    pub dir: bool,
    /// Files inside (a folder), or 1.
    pub files: u64,
    // One range of child IDs per folder leaves room for the scan identity.
    children: Range<NodeId>,
    device: u64,
    inode: u64,
    /// A folder the scan couldn't read (its size is a floor).
    pub unreadable: bool,
    /// Moved to the Trash or deleted since: left out everywhere.
    pub gone: bool,
}

impl Node {
    pub fn identity(&self) -> Identity {
        Identity { device: self.device, inode: self.inode, directory: self.dir }
    }

    fn range(&self) -> Range<usize> {
        self.children.start as usize..self.children.end as usize
    }
}

#[derive(Debug, Default)]
pub struct Tree {
    // The scanner appends each folder in one batch. Sorting changes only
    // the order within its range. Undo reuses the original node IDs.
    order: Vec<NodeId>,
    // Only names that lost bytes in the display label need a second copy.
    raw_names: HashMap<NodeId, Box<OsStr>>,
    // Only files with more than one name inside this scan.
    links: HashMap<Identity, Vec<NodeId>>,
    linked_children: HashMap<NodeId, Vec<NodeId>>,
    pub nodes: Vec<Node>,
    pub root: PathBuf,
    /// Bumped by every change, so views know to sort again.
    pub generation: u64,
    /// Children are in order of size (the scan has finished).
    pub sorted: bool,
}

impl Tree {
    pub fn new(root: &Path) -> Tree {
        let name = root.file_name().map_or_else(|| root.display().to_string(), |n| n.to_string_lossy().into_owned());
        let node = Node { name: name.into(), size: 0, parent: ROOT, dir: true, files: 0, children: 0..0, device: 0, inode: 0, unreadable: false, gone: false };
        Tree { nodes: vec![node], root: root.to_path_buf(), ..Default::default() }
    }

    fn set_children(&mut self, parent: NodeId, children: impl IntoIterator<Item = NodeId>) {
        let first = self.order.len() as NodeId;
        self.order.extend(children);
        self.nodes[parent as usize].children = first..self.order.len() as NodeId;
    }

    fn direct(&self, id: NodeId) -> &[NodeId] {
        &self.order[self.nodes[id as usize].range()]
    }

    fn sort_children(&mut self, id: NodeId) {
        self.order[self.nodes[id as usize].range()].sort_by(|&a, &b| self.nodes[b as usize].size.cmp(&self.nodes[a as usize].size));
    }

    #[cfg(test)]
    pub(crate) fn sample(root: &Path, entries: impl IntoIterator<Item = (String, u64, bool, NodeId)>) -> Self {
        let mut tree = Self::new(root);
        let mut folders = vec![Vec::new()];
        for (name, size, dir, parent) in entries {
            let id = tree.nodes.len() as NodeId;
            folders[parent as usize].push(id);
            folders.push(Vec::new());
            tree.nodes.push(Node { name: name.into(), size, parent, dir, files: 1, children: 0..0, device: 1, inode: id as u64, unreadable: false, gone: false });
        }
        for (id, children) in folders.into_iter().enumerate() {
            tree.set_children(id as NodeId, children);
        }
        tree.nodes[ROOT as usize].size = tree.direct(ROOT).iter().map(|&c| tree.nodes[c as usize].size).sum();
        tree
    }

    fn file_name(&self, id: NodeId) -> &OsStr {
        self.raw_names.get(&id).map(Box::as_ref).unwrap_or_else(|| OsStr::new(&*self.nodes[id as usize].name))
    }

    pub fn set_name(&mut self, id: NodeId, name: &OsStr) {
        let (label, raw) = split_name(name.to_owned());
        self.nodes[id as usize].name = label;
        if let Some(raw) = raw {
            self.raw_names.insert(id, raw);
        } else {
            self.raw_names.remove(&id);
        }
    }

    pub fn path(&self, mut id: NodeId) -> PathBuf {
        let mut parts = Vec::new();
        while id != ROOT {
            parts.push(self.file_name(id));
            id = self.nodes[id as usize].parent;
        }
        let mut p = self.root.clone();
        for part in parts.iter().rev() {
            p.push(part);
        }
        p
    }

    /// The node at `path`, if the scan has reached it.
    pub fn find(&self, path: &Path) -> Option<NodeId> {
        let rest = path.strip_prefix(&self.root).ok()?;
        let mut id = ROOT;
        for part in rest.components() {
            id = *self.direct(id).iter().find(|&&c| !self.nodes[c as usize].gone && self.file_name(c) == part.as_os_str())?;
        }
        Some(id)
    }

    pub fn present(&self, mut id: NodeId) -> bool {
        loop {
            let Some(node) = self.nodes.get(id as usize) else { return false };
            if node.gone {
                return false;
            }
            if id == ROOT {
                return true;
            }
            id = node.parent;
        }
    }

    pub fn is_inside(&self, id: NodeId, folder: NodeId) -> bool {
        let mut at = id;
        loop {
            if at == folder {
                return true;
            }
            if at == ROOT {
                return false;
            }
            at = self.nodes[at as usize].parent;
        }
    }

    /// What's in `id`, largest first, leaving out anything smaller than
    /// `min` bytes.
    pub fn children(&self, id: NodeId, min: u64) -> Vec<NodeId> {
        let mut out: Vec<NodeId> = self.direct(id).iter().copied().filter(|&c| !self.nodes[c as usize].gone && self.nodes[c as usize].size >= min).collect();
        if !self.sorted {
            out.sort_by(|&a, &b| self.nodes[b as usize].size.cmp(&self.nodes[a as usize].size));
        }
        out
    }

    // Index the branches that contain hard links. Removing a folder then
    // visits only those branches, stopping where the path is already indexed.
    fn link_path(&mut self, mut id: NodeId) {
        while self.nodes[id as usize].parent != ROOT {
            let folder = self.nodes[id as usize].parent;
            let children = self.linked_children.entry(folder).or_default();
            children.push(id);
            if children.len() > 1 {
                break;
            }
            id = folder;
        }
    }

    fn adjust(&mut self, file: NodeId, bytes: u64, files: u64, add: bool, changed: &mut HashSet<NodeId>) {
        let mut at = self.nodes[file as usize].parent;
        loop {
            let node = &mut self.nodes[at as usize];
            if add {
                node.size += bytes;
                node.files += files;
            } else {
                node.size = node.size.saturating_sub(bytes);
                node.files = node.files.saturating_sub(files);
            }
            if self.sorted {
                changed.insert(at);
            }
            if at == ROOT || node.gone {
                break;
            }
            at = node.parent;
        }
    }

    // The first name still present in scan order accounts for all blocks.
    // When every name is gone, keep the size on one entry for Undo.
    fn reassign(&mut self, key: Identity, changed: &mut HashSet<NodeId>) {
        let Some(names) = self.links.get(&key) else { return };
        let Some(&to) = names.iter().find(|&&id| self.present(id)) else { return };
        if self.nodes[to as usize].size != 0 {
            return;
        }
        let Some(&from) = names.iter().find(|&&id| self.nodes[id as usize].size != 0) else { return };
        let bytes = std::mem::take(&mut self.nodes[from as usize].size);
        if !self.nodes[from as usize].gone {
            self.adjust(from, bytes, 0, false, changed);
        }
        self.nodes[to as usize].size = bytes;
        self.adjust(to, bytes, 0, true, changed);
    }

    fn set_gone(&mut self, ids: &[NodeId], gone: bool) {
        let mut changed = HashSet::new();
        let mut affected = HashSet::new();
        let mut stack = Vec::new();
        let mut edited = false;
        for &id in ids {
            let node = &mut self.nodes[id as usize];
            if id == ROOT || node.gone == gone {
                continue;
            }
            edited = true;
            node.gone = gone;
            if node.dir {
                if self.linked_children.contains_key(&id) {
                    stack.push(id);
                }
            } else if self.links.contains_key(&node.identity()) {
                affected.insert(node.identity());
            }
            let (size, files) = (node.size, node.files);
            self.adjust(id, size, files, !gone, &mut changed);
        }
        if !edited {
            return;
        }

        // Another name for the same file may be in the same reply. Wait
        // until every row is in its final state before assigning the blocks.
        let mut visited = HashSet::new();
        while let Some(id) = stack.pop() {
            if let Some(children) = self.linked_children.get(&id) {
                if visited.insert(id) {
                    stack.extend_from_slice(children);
                }
            } else {
                affected.insert(self.nodes[id as usize].identity());
            }
        }
        for key in affected {
            self.reassign(key, &mut changed);
        }
        for folder in changed {
            self.sort_children(folder);
        }
        self.generation += 1;
    }

    /// Hide the entries removed in one operation.
    pub fn remove(&mut self, ids: &[NodeId]) {
        self.set_gone(ids, true);
    }

    /// Show the entries the worker put back in their folders.
    pub fn put_back(&mut self, ids: &[NodeId]) {
        self.set_gone(ids, false);
    }

    fn sort_all(&mut self) {
        for i in 0..self.nodes.len() {
            if self.nodes[i].dir {
                self.sort_children(i as NodeId);
            }
        }
        self.sorted = true;
        self.generation += 1;
    }
}

/// How a scan is going, shared with the window.
#[derive(Debug, Default)]
pub struct Progress {
    pub files: AtomicU64,
    pub bytes: AtomicU64,
    /// Folders that couldn't be read.
    pub unreadable: AtomicU64,
    pub current: Mutex<PathBuf>,
    pub cancel: AtomicBool,
    pub done: AtomicBool,
}

pub struct Scan {
    pub tree: Arc<RwLock<Tree>>,
    pub progress: Arc<Progress>,
}

impl Scan {
    pub fn running(&self) -> bool {
        !self.progress.done.load(Ordering::Relaxed)
    }

    pub fn cancel(&self) {
        self.progress.cancel.store(true, Ordering::Relaxed);
    }
}

/// Scan `root` on a thread; `tick` runs every tenth of a second while it
/// does, and once at the end.
pub fn start(root: PathBuf, tick: impl Fn() + Send + 'static) -> Scan {
    let tree = Arc::new(RwLock::new(Tree::new(&root)));
    let progress = Arc::new(Progress::default());
    let (t, p) = (tree.clone(), progress.clone());
    std::thread::Builder::new()
        .name("scan".into())
        .spawn(move || {
            walk(&root, &t, &p, &tick);
            if let Ok(mut tree) = t.write() {
                tree.sort_all();
            }
            p.done.store(true, Ordering::Relaxed);
            tick();
        })
        .expect("thread");
    Scan { tree, progress }
}

/// An entry found in a folder, before it goes into the tree.
struct Found {
    name: Box<str>,
    size: u64,
    identity: Identity,
    linked: bool,
}

fn split_name(name: OsString) -> (Box<str>, Option<Box<OsStr>>) {
    match name.into_string() {
        Ok(text) => (text.into_boxed_str(), None),
        Err(raw) => (raw.to_string_lossy().into(), Some(raw.into_boxed_os_str())),
    }
}

fn walk(root: &Path, tree: &RwLock<Tree>, p: &Progress, tick: &dyn Fn()) {
    let mut mounts = Mounts::for_scan(root);
    let mut linked = HashMap::new();
    let mut stack: Vec<(NodeId, PathBuf)> = vec![(ROOT, root.to_path_buf())];
    if let Ok(meta) = std::fs::symlink_metadata(root) {
        add_size(&mut tree.write().unwrap(), ROOT, meta.blocks() * 512, 0);
    }
    let mut last_tick = Instant::now();
    while let Some((id, dir)) = stack.pop() {
        if p.cancel.load(Ordering::Relaxed) {
            return;
        }
        if last_tick.elapsed() >= Duration::from_millis(100) {
            *p.current.lock().unwrap() = dir.clone();
            tick();
            last_tick = Instant::now();
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => {
                p.unreadable.fetch_add(1, Ordering::Relaxed);
                tree.write().unwrap().nodes[id as usize].unreadable = true;
                continue;
            }
        };
        let mut found = Vec::new();
        let mut raw_names = Vec::new();
        for e in entries.flatten() {
            if p.cancel.load(Ordering::Relaxed) {
                return;
            }
            // DirEntry::metadata doesn't follow symlinks: a link is its own
            // few bytes, never what it points to.
            let Ok(meta) = e.metadata() else { continue };
            let dir = meta.is_dir();
            if dir && !mounts.enter(&e.path()) {
                continue;
            }
            let size = meta.blocks() * 512;
            let linked = !dir && size > 0 && meta.nlink() > 1;
            let (name, raw) = split_name(e.file_name());
            if let Some(raw) = raw {
                raw_names.push((found.len() as NodeId, raw));
            }
            found.push(Found { name, size, linked, identity: Identity::of(&meta) });
        }
        // Into the tree in one go, so the window waits at most a folder.
        let mut t = tree.write().unwrap();
        let (mut bytes, mut files) = (0, 0);
        let mut dirs = Vec::new();
        let first = t.nodes.len() as NodeId;
        t.raw_names.extend(raw_names.into_iter().map(|(offset, raw)| (first + offset, raw)));
        for f in found {
            let Identity { device, inode, directory: dir } = f.identity;
            let child = t.nodes.len() as NodeId;
            files += u64::from(!dir);
            t.nodes.push(Node { name: f.name, size: f.size, parent: id, dir, files: u64::from(!dir), children: 0..0, device, inode, unreadable: false, gone: false });
            if f.linked {
                let first = *linked.entry(f.identity).or_insert(child);
                if first != child {
                    t.nodes[child as usize].size = 0;
                    if !t.links.contains_key(&f.identity) {
                        t.link_path(first);
                    }
                    t.link_path(child);
                    t.links.entry(f.identity).or_insert_with(|| vec![first]).push(child);
                    // The user may have moved the first name during the scan.
                    if !t.present(first) && t.present(child) {
                        t.reassign(f.identity, &mut HashSet::new());
                    }
                    continue;
                }
            }
            bytes += f.size;
            if dir {
                dirs.push(child);
            }
        }
        let end = t.nodes.len() as NodeId;
        t.set_children(id, first..end);
        add_size(&mut t, id, bytes, files);
        for child in dirs.into_iter().rev() {
            stack.push((child, dir.join(t.file_name(child))));
        }
        drop(t);
        p.files.fetch_add(files, Ordering::Relaxed);
        p.bytes.fetch_add(bytes, Ordering::Relaxed);
    }
}

/// Add to `id` and every folder above it.
fn add_size(t: &mut Tree, mut id: NodeId, bytes: u64, files: u64) {
    loop {
        let n = &mut t.nodes[id as usize];
        n.size += bytes;
        n.files += files;
        if id == ROOT || n.gone {
            break;
        }
        id = n.parent;
    }
    t.generation += 1;
}

#[cfg(test)]
mod tests;
