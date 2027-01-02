//! A folder window's model: its folder's items (and in column view the
//! columns after it), listed on workers and kept up to date from what
//! changes on disk, with the selection kept by item through it all.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use olo_kit::{Cx, Messenger, widgets::TextFieldEvent};
use olo_kit_base::list::{ListState, matching_rows};

use crate::{
    ViewMode,
    folder::{EntryIdentity, FolderMsg, FolderWin, PutBackIdentity, SavedIdentity},
    fs,
    fs::Entry,
    watch,
};

/// Back and Forward can open only folders. A requested selection can
/// include files, even a file with the name of a former folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingSelection {
    History(PathBuf),
    Folder(PathBuf),
    Items(Vec<PathBuf>),
    /// Keep the submitted edit until the worker answers and the new
    /// name appears. The watch can update the listing before either.
    Rename {
        attempt: u64,
        old: PathBuf,
        typed: String,
        ident: Option<(u64, u64)>,
        rex: Option<Box<RexListing>>,
        new: Option<PathBuf>,
        fuse: Option<Box<fs::FuseFile>>,
    },
    /// Only the response to this guarded listing may select these files.
    Revealed(u64, Vec<PathBuf>),
    /// A Rex column can be waiting for its parent when Undo finishes.
    PutBack {
        root: u64,
        generation: u64,
        paths: Vec<PathBuf>,
        identities: Vec<PutBackIdentity>,
    },
    Restored(Vec<PathBuf>, Vec<Option<SavedIdentity>>),
}

/// The host and listing that supplied the row under edit.
#[derive(Clone, PartialEq, Eq)]
pub struct RexListing {
    pub(super) generation: u64,
    pub(super) endpoint: Option<Arc<str>>,
    pub(super) changed: Option<(i64, u32)>,
    pub(super) link: bool,
    pub(super) directory: bool,
    pub(super) checking: bool,
}

impl std::fmt::Debug for RexListing {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("RexListing")
    }
}

impl PendingSelection {
    fn as_slice(&self) -> &[PathBuf] {
        match self {
            Self::History(path) | Self::Folder(path) => std::slice::from_ref(path),
            Self::Rename { new, .. } => new.as_slice(),
            Self::Items(paths) | Self::Revealed(_, paths) | Self::PutBack { paths, .. } | Self::Restored(paths, _) => paths,
        }
    }
}

/// A column to the right of the root in column view.
pub struct Pane {
    pub path: PathBuf,
    identity: Option<EntryIdentity>,
    pub entries: Vec<Entry>,
    pub list: ListState,
    /// Changed on disk while being listed: list again when it lands.
    pub dirty: bool,
    /// The listing request we are waiting for. Zero means a remote
    /// column is waiting for its parent's listing before it can start.
    pub generation: u64,
    pub loading: bool,
    /// Select the first item once listed (→ came in before the listing).
    pub first: bool,
    /// Free bytes reported by this pane's last listing worker (local or remote).
    pub free_bytes: Option<u64>,
    pub omitted_names: u64,
    /// Disk change occurred in this pane while inactive; refresh free space once active.
    pub free_dirty: bool,
}

impl Pane {
    fn new(path: PathBuf, identity: Option<EntryIdentity>) -> Self {
        Pane {
            path,
            identity,
            entries: Vec::new(),
            list: ListState { multiple: true, ..Default::default() },
            dirty: false,
            generation: 0,
            loading: true,
            first: false,
            free_bytes: None,
            omitted_names: 0,
            free_dirty: false,
        }
    }
}

/// Folders are listed on worker threads (listing stats every item and can
/// take a while on big or slow folders); results come back as
/// `FolderMsg::Listed` to the window that asked.
#[derive(Clone)]
pub struct Loader {
    pub to: Messenger<FolderMsg>,
}

/// Keep selected items through a refresh. Only an explicit request
/// in `extra` can select a replacement at the same path.
pub fn replace_entries(entries: &mut Vec<Entry>, list: &mut ListState, mut v: Vec<Entry>, sort: Order, extra: &mut Vec<PathBuf>) {
    fs::refresh_launchers(&mut v);
    reorder(entries, list, Some(v), sort, extra);
}

fn reorder(entries: &mut Vec<Entry>, list: &mut ListState, replacement: Option<Vec<Entry>>, sort: Order, extra: &mut Vec<PathBuf>) {
    let mut keep = HashMap::with_capacity(list.selected.len() + extra.len());
    for entry in list.selected.iter().filter_map(|&i| entries.get(i)) {
        keep.insert(entry.path.clone(), Some(EntryIdentity::from(entry)));
    }
    keep.extend(extra.drain(..).map(|path| (path, None)));
    let item = |row: Option<usize>| row.and_then(|i| entries.get(i)).map(|e| (e.path.clone(), EntryIdentity::from(e)));
    let (anchor, cursor) = (item(list.anchor), item(list.cursor));
    if let Some(v) = replacement {
        *entries = v;
    }
    sort_entries(entries, sort);
    list.selected = entries.iter().enumerate().filter_map(|(i, e)| keep.get(&e.path)?.as_ref().is_none_or(|id| *id == EntryIdentity::from(e)).then_some(i)).collect();
    let row = |item: Option<(PathBuf, EntryIdentity)>| item.and_then(|(p, id)| entries.iter().position(|e| e.path == p && EntryIdentity::from(e) == id));
    list.anchor = row(anchor);
    list.cursor = row(cursor);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SortKey {
    Name,
    Size,
    Modified,
    Kind,
}

/// How a folder's items are put in order: `None` is Olo's own, the
/// folders by name and then the files most recently changed first;
/// `Some` a key chosen by hand (`sorts`), up or down, folders still
/// first.
pub type Order = Option<(SortKey, bool)>;

/// A download stays with its destination kind as its percentage changes.
/// Links and launchers sort by the description in the Kind column.
fn shown_kind<'a>(e: &'a Entry, name: &mut impl FnMut(fs::Kind) -> &'static str) -> &'a str {
    if e.broken || e.launcher.is_some() || e.leads_out.is_some() { e.shown().kind.as_str() } else { e.file_kind(name) }
}

pub fn sort_entries(entries: &mut [Entry], order: Order) {
    use olo_kit_base::files::natural_cmp;

    // Compare the stem first so Untitled.md precedes Untitled 2.md.
    // A leading dot alone belongs to the name.
    fn stem(entry: &Entry) -> &str {
        let name = entry.label();
        if !entry.is_dir
            && let Some((base, _)) = name.rsplit_once('.')
            && !base.is_empty()
        {
            base
        } else {
            name
        }
    }

    let mut kind_name = olo_kit_base::files::kind_names();
    entries.sort_by(|a, b| {
        // Folders first, then the chosen key; names break ties, compared
        // as shown (a launcher by its application's name).
        let folders = b.is_dir.cmp(&a.is_dir);
        let name = || natural_cmp(stem(a), stem(b)).then_with(|| natural_cmp(a.label(), b.label()));
        let Some((key, asc)) = order else {
            let newest = || b.modified.cmp(&a.modified).then_with(name);
            return folders.then_with(|| if a.is_dir { name() } else { newest() });
        };
        let o = match key {
            SortKey::Name => name(),
            SortKey::Size => a.size.cmp(&b.size).then_with(name),
            SortKey::Modified => a.modified.cmp(&b.modified).then_with(name),
            SortKey::Kind => shown_kind(a, &mut kind_name).cmp(shown_kind(b, &mut kind_name)).then_with(name),
        };
        folders.then(if asc { o } else { o.reverse() })
    });
}

impl FolderWin {
    /// Relist the folder (and any columns) in the background.
    pub fn reload(&mut self, hidden: bool) {
        self.hidden = hidden;
        self.request(None);
        for k in 0..self.panes.len() {
            self.request(Some(k));
        }
    }

    /// List the root (`None`) or column `k` on a worker thread.
    pub fn request(&mut self, pane: Option<usize>) {
        self.request_from(pane, None)
    }

    pub(crate) fn request_from(&mut self, pane: Option<usize>, source: Option<(String, Vec<PathBuf>)>) {
        // Keep the restored location and selection available immediately.
        // A deep path must not occupy a Rex connection for every ancestor.
        if let Some(k) = pane
            && fs::is_remote(&self.panes[k].path)
            && if k == 0 { self.loading } else { self.panes[k - 1].loading }
        {
            let child = &mut self.panes[k];
            child.generation = 0;
            child.loading = true;
            return;
        }
        self.generation += 1;
        let generation = self.generation;
        let path = match pane {
            None => {
                self.root_generation = generation;
                self.loading = true;
                self.listed = Arc::default();
                self.dirty = false;
                self.path.clone()
            }
            Some(k) => {
                let p = &mut self.panes[k];
                p.generation = generation;
                p.loading = true;
                p.dirty = false;
                p.path.clone()
            }
        };
        // A successful Rex rename selects only from the first new
        // listing, never a cached row with the same name.
        if let Some((_, pending)) = self.pending_select.iter_mut().find(|(dir, _)| *dir == path) {
            match pending {
                PendingSelection::Rename { new: Some(_), rex: Some(source), .. } if !source.checking => {
                    source.generation = generation;
                    source.checking = true;
                }
                PendingSelection::PutBack { generation: expected, .. } if *expected == 0 => *expected = generation,
                _ => {}
            }
        }
        let source = source.map(|(host, files)| {
            self.pending_select.retain(|(dir, _)| dir != &path);
            if !files.is_empty() {
                self.pending_select.push((path.clone(), PendingSelection::Revealed(generation, files)));
            }
            host
        });
        let (hidden, counter, Loader { to }) = (self.hidden, self.listed.clone(), self.loader.clone());
        let counter = if pane.is_none() { counter } else { Arc::default() };
        std::thread::spawn(move || {
            let (result, free_bytes, host_state, resolved, fetch_local_space) = if let Some(mut rex) = fs::rex_path(&path) {
                let stable = source.map(|source| std::mem::replace(&mut rex.host, source));
                let listing = crate::remote::list(&rex, hidden).and_then(|res| {
                    if stable.as_ref().is_some_and(|expected| expected != &res.host) {
                        return Err(olo_kit::words::tr("The host or its connection changed. Choose the host again.").to_owned());
                    }
                    Ok(res)
                });
                match listing {
                    Ok(res) => {
                        counter.fetch_add(res.entries.len() as u64, std::sync::atomic::Ordering::Relaxed);
                        let canonical = fs::RexPath::new(&res.host, &res.resolved).with_scheme(rex.scheme).to_path_buf();
                        (Ok(res.entries), res.free_bytes, Some(crate::remote::HostState::Connected), Some((canonical, res.omitted_names)), false)
                    }
                    Err(e) => {
                        let st = crate::remote::host_state(&rex);
                        (Err(e), None, Some(st), None, false)
                    }
                }
            } else {
                let r = fs::list_counting(&path, hidden, &counter).map_err(|e| match e.kind() {
                    std::io::ErrorKind::NotFound => olo_kit::words::tr("This folder was moved or deleted.").to_owned(),
                    std::io::ErrorKind::PermissionDenied => olo_kit::words::tr("You don’t have permission to see inside this folder.").to_owned(),
                    _ => e.to_string(),
                });
                let ok = r.is_ok();
                (r, None, None, None, ok)
            };
            // What Open With offers for the kinds here, worked out after the
            // listing goes out so slow statvfs or Open With lookups never delay
            // showing the folder's entries.
            let kinds: std::collections::BTreeSet<String> = result.as_ref().map(|v| v.iter().map(|e| olo_xdg::open::kind_of(&e.name, e.is_dir)).collect()).unwrap_or_default();
            let space_path = fetch_local_space.then(|| path.clone());
            // A window that can't show its folder reads it again once the host,
            // or the client, stands otherwise. (Olo Agent Armada tells its own
            // panes. The list of hosts is the client's alone.)
            let was = match fs::rex_path(&path) {
                Some(at) => host_state.clone().filter(|state| at.scheme == fs::RemoteScheme::Rex && !state.is_connected()),
                None => (result.is_err() && path == Path::new(fs::REX_SCHEME)).then_some(crate::remote::HostState::RexNotRunning),
            };
            if let Some(was) = was {
                fs::follow_client(path.clone(), was);
            }
            to.send(FolderMsg::Listed { path, generation, result, free_bytes, host_state, resolved });
            if let Some(dir) = space_path {
                let free = fs::folder_free_bytes(&dir);
                to.send(FolderMsg::FreeSpace { path: dir, generation: Some(generation), seq: None, free_bytes: free });
            }
            olo_xdg::open::warm(kinds);
        });
    }

    /// A listing came back; ignore it if a newer one was asked for since.
    pub fn listed(
        &mut self,
        path: &Path,
        generation: u64,
        result: Result<Vec<Entry>, String>,
        free_bytes: Option<u64>,
        host_state: Option<crate::remote::HostState>,
        resolved: Option<(PathBuf, u64)>,
    ) {
        self.stamp += 1;
        let editing = self.rename_target();
        let sort = self.sort;
        let mut first = None;
        let omitted_names = resolved.as_ref().map_or(0, |(_, n)| *n);
        if path == self.path && generation == self.root_generation {
            self.omitted_names = omitted_names;
            self.loading = false;
            if let Some(st) = host_state {
                self.remote_state = Some(st);
            }
            if free_bytes.is_some() || result.is_err() || fs::is_remote(path) {
                self.free_bytes = free_bytes;
            }
            if let Some((canon, _)) = resolved
                && canon != self.path
            {
                if self.history.get(self.at) == Some(&self.path) {
                    self.history[self.at] = canon.clone();
                }
                self.path = canon;
                self.path_said = false;
            }
            if self.dirty {
                // Something changed after the listing began: what it found
                // may already be stale, so look again (keeping what is
                // shown meanwhile).
                self.request(None);
            }
            match result {
                Ok(v) => {
                    replace_entries(&mut self.entries, &mut self.list, v, sort, &mut Vec::new());
                    self.error = None;
                }
                Err(e) => {
                    self.entries.clear();
                    self.list.selected.clear();
                    self.error = Some(e);
                }
            }
        } else if let Some(k) = self.panes.iter().position(|p| p.path == path && p.generation == generation) {
            if let Some(st) = host_state {
                self.remote_state = Some(st);
            }
            match result {
                Ok(v) => {
                    let p = &mut self.panes[k];
                    p.loading = false;
                    p.omitted_names = omitted_names;
                    if free_bytes.is_some() || fs::is_remote(path) {
                        p.free_bytes = free_bytes;
                    }
                    p.free_dirty = false;
                    let again = p.dirty;
                    replace_entries(&mut p.entries, &mut p.list, v, sort, &mut Vec::new());
                    first = std::mem::take(&mut p.first).then_some(k + 1);
                    if again {
                        self.request(Some(k));
                    }
                }
                // The folder is gone: so are it and the columns after it.
                Err(_) => self.close_branch(k),
            }
        } else {
            return;
        }
        let listed_dir = if path == self.path || (generation == self.root_generation) { self.path.as_path() } else { path };
        if let Some(k) = self.column_of(listed_dir) {
            self.check_child(k);
            self.select_pending(k, true);
            if self.panes.get(k).is_some_and(|child| child.loading && child.generation == 0) {
                self.request(Some(k));
            }
        }
        // Back and Forward queue one child per folder, in order. Keep
        // unopened descendants while the preceding request can still
        // open their parent.
        let mut next = None;
        let reachable: Vec<bool> = self
            .pending_select
            .iter()
            .map(|(dir, paths)| {
                let keep = next == Some(dir) || self.column_of(dir).is_some();
                next = match paths.as_slice() {
                    [child] if keep && self.view == ViewMode::Columns => Some(child),
                    _ => None,
                };
                keep
            })
            .collect();
        let mut reachable = reachable.into_iter();
        self.pending_select.retain(|_| reachable.next().unwrap_or(false));
        // → went into this column before it was listed: in now, as it
        // would have then.
        if let Some(k) = first
            && self.active == k
            && let Some(p) = self.panes.get(k - 1)
            && p.list.selected.is_empty()
            && !p.entries.is_empty()
        {
            self.choose(k, 0);
        }
        self.check_rename(editing);
    }

    /// Re-sort what is shown (no relisting needed).
    pub fn resort(&mut self) {
        self.stamp += 1;
        let sort = self.sort;
        reorder(&mut self.entries, &mut self.list, None, sort, &mut Vec::new());
        for p in &mut self.panes {
            reorder(&mut p.entries, &mut p.list, None, sort, &mut Vec::new());
        }
    }

    /// Move the selection by `d` items (Quick Look's arrow keys); the
    /// newly selected item.
    pub fn step_selection(&mut self, d: isize) -> Option<Entry> {
        let (entries, list) = self.current();
        let k = list.step(d, entries.len())?;
        let (entries, list) = self.begin_active_selection();
        list.select(k);
        entries.get(k).cloned()
    }

    /// The folders shown, for the watcher.
    pub fn watched(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(self.path.as_path()).chain(self.panes.iter().map(|p| p.path.as_path()))
    }

    /// Splice changes seen on disk into the root and columns: items that
    /// appeared, changed or went away, keeping the selection and sort.
    pub fn apply(&mut self, changes: &[watch::Change], cx: &mut Cx<Self>) {
        self.stamp += 1;
        let editing = self.rename_target();
        let (sort, hidden) = (self.sort, self.hidden);
        let mut rescan = Vec::new();
        let mut touched_panes = Vec::new();
        for pane in std::iter::once(None).chain((0..self.panes.len()).map(Some)) {
            let dir = match pane {
                None => self.path.clone(),
                Some(k) => self.panes[k].path.clone(),
            };
            let mine: Vec<&watch::Change> = changes.iter().filter(|c| matches!(c, watch::Change::Item { dir: d, .. } | watch::Change::Rescan(d) | watch::Change::Watched(d) if *d == dir)).collect();
            if mine.is_empty() {
                continue;
            }
            let (entries, list, loading, dirty) = match pane {
                None => (&mut self.entries, &mut self.list, self.loading, &mut self.dirty),
                Some(k) => {
                    let p = &mut self.panes[k];
                    (&mut p.entries, &mut p.list, p.loading, &mut p.dirty)
                }
            };
            if loading {
                *dirty = true;
            }
            // (Newly watched: listed again, as it was listed before its watch
            // was in place. A listing under way is begun again: the person sees
            // the folder once.)
            if mine.iter().any(|c| matches!(c, watch::Change::Rescan(_) | watch::Change::Watched(_))) {
                rescan.push((pane, mine.iter().any(|c| matches!(c, watch::Change::Rescan(_)))));
                continue;
            }
            touched_panes.push(pane);
            let mut v = entries.clone();
            for c in mine {
                let watch::Change::Item { path, entry, .. } = c else { continue };
                v.retain(|e| e.path != *path);
                if let Some(e) = entry
                    && (hidden || !e.name.starts_with('.'))
                {
                    v.push(e.clone());
                }
            }
            replace_entries(entries, list, v, sort, &mut Vec::new());
        }
        // Deepest first, so dropping a gone column doesn't shift the rest.
        let active_pane = (self.view == ViewMode::Columns && self.active > 0).then(|| self.active - 1);
        let active_rescanned = rescan.iter().any(|(pane, _)| *pane == active_pane);
        let active_touched = touched_panes.contains(&active_pane);
        for pane in &touched_panes {
            if *pane != active_pane
                && let Some(k) = *pane
                && let Some(p) = self.panes.get_mut(k)
            {
                p.free_dirty = true;
            }
        }
        for (pane, may_be_gone) in rescan.into_iter().rev() {
            match pane {
                // (Only for a Rescan: a folder newly watched is there, and its
                // disk isn't asked on this thread.)
                Some(k) if may_be_gone && !self.panes[k].path.is_dir() => self.close_branch(k),
                _ => self.request(pane),
            }
        }
        for pane in touched_panes {
            self.check_child(pane.map_or(0, |i| i + 1));
        }
        let waiting: Vec<PathBuf> = self.pending_select.iter().map(|(d, _)| d.clone()).collect();
        for dir in waiting {
            if let Some(k) = self.column_of(&dir) {
                self.select_pending(k, false);
            }
        }
        if active_touched && !active_rescanned {
            self.refresh_free_space_async(cx);
        }
        self.check_rename(editing);
    }

    /// Show a new item right away (before the next listing lands), so it
    /// can be selected or renamed at once.
    pub fn add_entry(&mut self, path: &Path) {
        let Some(e) = fs::entry(path) else { return };
        self.insert_entry(e);
    }

    /// Insert an already-constructed entry into the current view.
    pub fn insert_entry(&mut self, e: Entry) {
        self.stamp += 1;
        let sort = self.sort;
        let (entries, list) = self.current_mut();
        if entries.iter().any(|x| x.path == e.path) {
            return;
        }
        let mut v = entries.clone();
        v.push(e);
        replace_entries(entries, list, v, sort, &mut Vec::new());
    }

    /// The folder commands act on: the window's, or in column view the
    /// active column's.
    pub fn current_dir(&self) -> PathBuf {
        match self.active_pane() {
            Some(p) => p.path.clone(),
            None => self.path.clone(),
        }
    }

    pub fn active_pane(&self) -> Option<&Pane> {
        if self.view == ViewMode::Columns && self.active > 0 { self.panes.get(self.active - 1) } else { None }
    }

    /// The entries and selection commands act on (see `current_dir`).
    pub fn current(&self) -> (&[Entry], &ListState) {
        match self.active_pane() {
            Some(p) => (&p.entries, &p.list),
            None => (&self.entries, &self.list),
        }
    }

    pub fn current_mut(&mut self) -> (&mut Vec<Entry>, &mut ListState) {
        if self.view == ViewMode::Columns && self.active > 0 && self.active <= self.panes.len() {
            let p = &mut self.panes[self.active - 1];
            (&mut p.entries, &mut p.list)
        } else {
            (&mut self.entries, &mut self.list)
        }
    }

    pub fn selected_entries(&self) -> Vec<Entry> {
        let (entries, list) = self.current();
        list.selected.iter().filter_map(|&i| entries.get(i)).cloned().collect()
    }

    pub fn selected_paths(&self) -> Vec<PathBuf> {
        self.selected_entries().into_iter().map(|e| e.path).collect()
    }

    /// Column view: show `dir` as the column after column `k`.
    pub fn open_column(&mut self, k: usize, dir: PathBuf, hidden: bool) {
        self.hidden = hidden;
        self.panes.truncate(k);
        let entries = self.panes.last().map_or(&self.entries, |p| &p.entries);
        let identity = entries.iter().find(|e| e.path == dir).map(EntryIdentity::from);
        self.panes.push(Pane::new(dir, identity));
        self.request(Some(k));
    }

    // A column can open from a cached listing. If a new listing shows
    // another item in its place, discard the column and its pending replies.
    fn check_child(&mut self, k: usize) {
        let Some(child) = self.panes.get(k) else { return };
        let (entries, loading) = if k == 0 { (&self.entries, self.loading) } else { (&self.panes[k - 1].entries, self.panes[k - 1].loading) };
        match entries.iter().find(|e| e.path == child.path) {
            Some(e) if e.is_dir && child.identity.as_ref().is_none_or(|id| *id == EntryIdentity::from(e)) => {
                self.panes[k].identity = Some(EntryIdentity::from(e));
                return;
            }
            None if loading || child.identity.is_none() => return,
            _ => {}
        }
        self.close_branch(k);
    }

    fn close_branch(&mut self, k: usize) {
        let child = std::mem::take(&mut self.panes[k].path);
        self.forget_hosted_branch(k, &child);
        Self::forget_route(&mut self.pending_select, &child);
        self.panes.truncate(k);
        self.active = self.active.min(k);
        self.show.retain(|&(column, _)| column <= k);
    }

    fn forget_route(pending: &mut Vec<(PathBuf, PendingSelection)>, child: &Path) {
        pending.retain(|(dir, request)| !fs::starts_with_dir(dir, child) && !matches!(request, PendingSelection::History(path) | PendingSelection::Folder(path) if path == child));
    }

    // A parent can still be waiting for a listing. Only a known file
    // rules out a directory at this stage.
    fn known_file(&self, k: usize, path: &Path) -> bool {
        let entries = if k == 0 { &self.entries } else { &self.panes[k - 1].entries };
        entries.iter().any(|entry| entry.path == path && !entry.is_dir)
    }

    /// Start editing the name of `p` in place.
    pub fn edit_name(&mut self, p: &Path, cx: &mut Cx<Self>) {
        self.cancel_rename_reply();
        self.select_path(p);
        // (A name is edited only where its app changes files.)
        if !self.may_change() {
            return;
        }
        let e = self.current().0.iter().find(|e| e.path == p);
        let rename = crate::items::Rename::new(p.to_owned(), e, cx);
        // Return takes the name; typing grows the field.
        let field = rename.field.downgrade();
        cx.subscribe(&rename.field, move |f: &mut FolderWin, e: &TextFieldEvent, cx| {
            if f.editing.as_ref().is_none_or(|edit| edit.field.downgrade() != field) {
                return;
            }
            match e {
                TextFieldEvent::Entered => f.end_rename(true, cx),
                TextFieldEvent::Changed => {
                    f.name_changed = true;
                    cx.invalidate();
                }
                TextFieldEvent::Typed(_) => {}
            }
        });
        self.rename_warning = false;
        self.editing = Some(rename);
        self.pending_edit = None;
        if self.path_edit.take().is_some() {
            self.path_edit_gen = self.path_edit_gen.wrapping_add(1);
            self.path_resolver.cancel_active();
        }
    }

    fn select_path(&mut self, p: &Path) {
        if let Some(i) = self.current().0.iter().position(|e| e.path == p) {
            self.begin_active_selection().1.select(i);
            self.reveal_name(i);
        }
    }

    // The selection can be offscreen after a resize or a scroll.
    // Reveal the editor even when the same column is still active.
    pub(super) fn reveal_name(&mut self, row: usize) {
        let column = if self.view == ViewMode::Columns {
            self.col_focus = None;
            self.active
        } else {
            0
        };
        self.show_row(column, row);
    }

    fn show_row(&mut self, column: usize, row: usize) {
        self.show.retain(|&(k, _)| k != column);
        self.show.push((column, row));
    }

    /// Restore an upgraded Column View's deepest open directory before restoring
    /// its selection (if any). Older saved states without `location` fall back
    /// to [`Self::select_paths`].
    pub fn restore_columns(&mut self, location: Option<&Path>, selected: &[PathBuf]) {
        if self.view == ViewMode::Columns
            && let Some(loc) = location
            && loc != self.path
            && fs::starts_with_dir(loc, &self.path)
        {
            let steps = fs::relative_components(loc, &self.path).unwrap_or_default();
            let mut at = self.path.clone();
            self.pending_select.clear();
            for (k, name) in steps.into_iter().enumerate() {
                let next = fs::join_os(&at, &name);
                if self.known_file(k, &next) {
                    break;
                }
                self.pending_select.push((at.clone(), PendingSelection::Folder(next.clone())));
                let hidden = self.hidden;
                self.open_column(k, next.clone(), hidden);
                at = next;
            }
            self.active = self.panes.len();
            let mut k = 0;
            while k <= self.panes.len() {
                self.select_pending(k, false);
                k += 1;
            }
            if !selected.is_empty() {
                self.select_paths(selected);
            }
            return;
        }
        self.select_paths(selected);
    }

    /// Select exactly `paths` (items of one folder) where that folder is
    /// shown; in column view, opening the columns down to it if it is
    /// inside this one, as it was before a reload. Any not listed yet are
    /// selected when that folder's listing brings them in.
    pub fn select_paths(&mut self, paths: &[PathBuf]) {
        let Some(dir) = paths.first().and_then(|p| fs::parent_of(p)) else { return };
        // A row can satisfy only one pending selection. Counting a
        // duplicate would reselect it after the person chose another.
        let mut seen = HashSet::new();
        let paths: Vec<PathBuf> = paths.iter().filter(|p| fs::parent_of(p).as_deref() == Some(dir.as_path()) && seen.insert(*p)).cloned().collect();
        let k = match self.column_of(&dir) {
            Some(k) => k,
            None if self.view == ViewMode::Columns && fs::starts_with_dir(&dir, &self.path) => {
                // From the deepest column on the way, each selects the
                // folder the next one shows.
                let mut k = (1..=self.panes.len()).rev().find(|&k| fs::starts_with_dir(&dir, &self.panes[k - 1].path)).unwrap_or(0);
                let mut at = self.column_at(k).0.to_owned();
                let steps = fs::relative_components(&dir, &at).unwrap_or_default();
                for name in steps {
                    let next = fs::join_os(&at, &name);
                    if self.known_file(k, &next) {
                        return;
                    }
                    self.request_selection(k, at, PendingSelection::Folder(next.clone()));
                    if self.column_of(&next).is_none() {
                        let hidden = self.hidden;
                        self.open_column(k, next.clone(), hidden);
                    }
                    (at, k) = (next, k + 1);
                }
                k
            }
            None => return,
        };
        if self.view == ViewMode::Columns {
            self.active = k;
        }
        self.request_selection(k, dir, PendingSelection::Items(paths));
    }

    // Undo can put a file back where a different file blocked it.
    // Wait for the requested listing instead of selecting that old row.
    pub(super) fn select_put_back(&mut self, items: Vec<(PathBuf, PutBackIdentity)>) {
        let dir = self.current_dir();
        if self.editing.is_some() || !fs::RexPath::is_rex(&dir) {
            return;
        }
        let (paths, identities): (Vec<_>, Vec<_>) = items.into_iter().filter(|(path, _)| fs::parent_of(path).as_ref() == Some(&dir)).unzip();
        if paths.is_empty() {
            return;
        }
        let generation = self.active_pane().map_or(self.root_generation, |p| p.generation);
        self.pending_select.retain(|(d, _)| *d != dir);
        self.pending_select.push((dir, PendingSelection::PutBack { root: self.root_generation, generation, paths, identities }));
    }

    // A click can arrive before a saved selection or a renamed item
    // appears in the listing. The new choice takes precedence.
    pub(super) fn cancel_old_selection(&mut self) {
        self.pending_select.retain(|(_, request)| !matches!(request, PendingSelection::Restored(..) | PendingSelection::Rename { .. } | PendingSelection::PutBack { .. }));
    }

    pub(super) fn cancel_rename_reply(&mut self) {
        self.pending_select.retain(|(_, request)| !matches!(request, PendingSelection::Rename { .. }));
    }

    pub(super) fn restore_selection(&mut self, paths: Vec<PathBuf>, identities: Vec<Option<SavedIdentity>>) {
        let Some(dir) = paths.first().and_then(|p| fs::parent_of(p)) else { return };
        if identities.len() != paths.len() {
            return;
        }
        let Some(k) = self.column_of(&dir) else { return };
        self.active = k;
        self.request_selection(k, dir, PendingSelection::Restored(paths, identities));
    }

    fn request_selection(&mut self, k: usize, dir: PathBuf, selection: PendingSelection) {
        self.pending_select.retain(|(d, _)| *d != dir);
        if !self.select_in(k, &selection) {
            self.pending_select.push((dir, selection));
        }
    }

    /// Select what waits for column `k`'s folder, now that it lists more;
    /// once `landed` (its listing is in), what still isn't there won't be.
    pub(crate) fn select_pending(&mut self, k: usize, landed: bool) {
        let dir = self.column_at(k).0.to_owned();
        let Some((_, selection)) = self.pending_select.iter().find(|(d, _)| *d == dir).cloned() else { return };
        if let PendingSelection::Rename { new, rex, fuse, .. } = &selection {
            if fuse.is_some() {
                // A watch can see the old number before the reload arrives.
                // Match once, on the settled listing after this rename.
                let loading = if k == 0 { self.loading } else { self.panes[k - 1].loading };
                if !loading {
                    self.pending_select.retain(|(d, _)| *d != dir);
                    if self.current_dir() == dir {
                        self.select_in(k, &selection);
                    }
                }
                return;
            }
            if let Some(source) = rex {
                if !landed {
                    return;
                }
                // A second refresh or another visit invalidates the
                // reply even if the new host shows identical rows.
                let generation = if k == 0 { self.root_generation } else { self.panes[k - 1].generation };
                if !source.checking || source.generation != generation || dir != self.current_dir() {
                    self.pending_select.retain(|(d, _)| *d != dir);
                    return;
                }
            }
            if new.is_none() {
                return;
            }
        }
        if let PendingSelection::PutBack { root, generation, .. } = &selection {
            if !landed {
                return;
            }
            self.pending_select.retain(|(d, _)| *d != dir);
            if *root == self.root_generation && dir == self.current_dir() && *generation == self.active_pane().map_or(self.root_generation, |p| p.generation) {
                self.select_in(k, &selection);
            }
            return;
        }
        if let PendingSelection::Revealed(generation, _) = &selection {
            if k != 0 || *generation != self.root_generation {
                self.pending_select.retain(|(d, _)| *d != dir);
                return;
            }
            if !landed {
                return;
            }
            self.active = 0;
        }
        // Apply the saved selection once, on the complete listing. A
        // partial selection could grow while a double click is held.
        if !landed && matches!(selection, PendingSelection::Restored(..)) {
            return;
        }
        if let PendingSelection::History(path) | PendingSelection::Folder(path) = &selection
            && self.known_file(k, path)
        {
            if matches!(selection, PendingSelection::History(_)) {
                self.forget_hosted_branch(k, path);
            }
            Self::forget_route(&mut self.pending_select, path);
            return;
        }
        let open = self.panes.len();
        let all = self.select_in(k, &selection);
        // Back and Forward put the keyboard in the destination folder.
        // Follow each new column as its parent finishes loading.
        if self.panes.len() > open && matches!(selection, PendingSelection::History(_)) {
            self.active = self.panes.len();
        }
        let loading = if k == 0 { self.loading } else { self.panes[k - 1].loading };
        // An already open column can be absent from a filtered listing.
        if !all
            && landed
            && !loading
            && self.panes.len() == k
            && let PendingSelection::History(path) = &selection
        {
            self.forget_hosted_branch(k, path);
        }
        // After the first complete listing, a refresh reconciles the
        // current selection with the new entries by identity.
        if all || (landed && (!loading || matches!(selection, PendingSelection::Restored(..)))) {
            self.pending_select.retain(|(d, _)| *d != dir);
        }
    }

    /// Select the requested items already listed in column `k`. Return
    /// true if the column lists them all.
    fn select_in(&mut self, k: usize, selection: &PendingSelection) -> bool {
        let paths = selection.as_slice();
        let (_, entries, list) = self.column_at(k);
        let rows: Vec<usize> = if let PendingSelection::Rename { old, new: Some(new), typed, ident, rex, fuse, .. } = selection {
            // A filename edit can change the file kind. A trusted
            // launcher label edit keeps the name and replaces the file.
            entries
                .iter()
                .position(|e| {
                    if e.path != *new {
                        return false;
                    }
                    if let Some(source) = rex {
                        // A successful rename can change ctime.
                        return e.ident == *ident && e.shown.rex_endpoint() == source.endpoint.as_ref() && e.is_link == source.link && e.is_dir == source.directory;
                    }
                    if let Some(file) = fuse {
                        return file.matches(e);
                    }
                    if old == new { e.active_launcher().and_then(|l| l.application_name()) == Some(typed.as_str()) } else { e.ident == *ident }
                })
                .into_iter()
                .collect()
        } else if let PendingSelection::PutBack { identities, .. } = selection {
            let expected: HashMap<_, _> = paths.iter().zip(identities).collect();
            entries.iter().enumerate().filter_map(|(i, e)| expected.get(&e.path)?.matches(e).then_some(i)).collect()
        } else if let PendingSelection::Restored(_, identities) = selection {
            let expected: HashMap<_, _> = paths.iter().zip(identities).collect();
            entries.iter().enumerate().filter_map(|(i, e)| expected.get(&e.path)?.as_ref()?.matches(e).then_some(i)).collect()
        } else {
            let folders_only = !matches!(selection, PendingSelection::Items(_) | PendingSelection::Revealed(..));
            matching_rows(paths.iter().map(PathBuf::as_path), entries.iter().map(|e| e.path.as_path())).filter(|&i| !folders_only || entries[i].is_dir).collect()
        };
        let Some(&first) = rows.first() else { return paths.is_empty() };
        list.select(first);
        list.selected.extend(rows.iter().copied());
        self.show_row(k, first);
        self.follow(k);
        rows.len() == paths.len()
    }

    /// Show the folder another way, what it has selected still in view.
    pub fn set_view(&mut self, view: ViewMode) {
        self.view = view;
        if view == ViewMode::Columns {
            self.active = 0;
        }
        self.show = self.list.cursor().filter(|c| self.list.selected.contains(c)).or_else(|| self.list.selected.first().copied()).map(|row| (0, row)).into_iter().collect();
    }

    /// The root's row to scroll into view (`show`), in the views of one
    /// column.
    pub fn take_show(&mut self) -> Option<usize> {
        std::mem::take(&mut self.show).into_iter().find_map(|(k, row)| (k == 0).then_some(row))
    }

    /// Column view: the columns after column `k` follow what it has
    /// selected, as choosing does (a folder's column, else none).
    pub(super) fn follow(&mut self, k: usize) {
        if self.view != ViewMode::Columns {
            return;
        }
        let (_, entries, list) = self.column_at(k);
        let folder = match (list.selected.len(), list.selected.first()) {
            (1, Some(&i)) => entries.get(i).filter(|e| e.is_dir).map(|e| e.path.clone()),
            _ => None,
        };
        match folder {
            Some(dir) if self.panes.get(k).is_some_and(|p| p.path == dir) => {}
            Some(dir) => {
                let hidden = self.hidden;
                self.open_column(k, dir, hidden);
            }
            None => self.panes.truncate(k),
        }
        self.active = self.active.min(self.panes.len());
    }

    /// Column `k`'s folder, items and selection (0: the root).
    pub fn column_at(&mut self, k: usize) -> (&Path, &mut Vec<Entry>, &mut ListState) {
        if k == 0 {
            (&self.path, &mut self.entries, &mut self.list)
        } else {
            let p = &mut self.panes[k - 1];
            (&p.path, &mut p.entries, &mut p.list)
        }
    }

    /// The column showing `dir`: 0, the root; the others in column view.
    pub fn column_of(&self, dir: &Path) -> Option<usize> {
        if dir == self.path {
            return Some(0);
        }
        if self.view != ViewMode::Columns {
            return None;
        }
        self.panes.iter().position(|p| p.path == dir).map(|k| k + 1)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        ffi::OsString,
        os::unix::ffi::OsStringExt,
        sync::mpsc,
        time::{Duration, UNIX_EPOCH},
    };

    use super::*;

    fn item(name: &str, dir: bool, at: u64) -> Entry {
        Entry {
            path: PathBuf::from("/f").join(name),
            name: name.into(),
            is_dir: dir,
            is_link: false,
            broken: false,
            size: at,
            modified: Some(UNIX_EPOCH + Duration::from_secs(at)),
            mode: 0o644,
            kind: if dir { fs::Kind::Folder } else { fs::Kind::Text },
            app_icon: None,
            downloading: None,
            leads_out: None,
            ident: None,
            launcher: None,
            shown: Default::default(),
        }
    }

    fn names(v: &[Entry]) -> Vec<&str> {
        v.iter().map(|e| e.name.as_str()).collect()
    }

    #[test]
    fn a_rex_rename_refusal_only_restores_the_original_listed_entry() {
        use crate::{holder::asked, remote::HostState};
        use olo_kit::{View as _, lint};

        crate::test_language::in_language("en", || {
            asked::record();
            let root = fs::RexPath::new("id:LabOne", "/docs");
            let dir = root.to_path_buf();
            let mut lint = lint::Lint::new();
            lint.tree_after(
                &olo_kit::WindowOptions::new("Files", 620., 380.),
                move |cx| FolderWin::new(1, dir.clone(), ViewMode::List, false, cx),
                move |view, cx| {
                    let file = |name: &str, ino: Option<u64>, endpoint: Option<&str>| {
                        let mut entry = item(name, false, 1);
                        entry.path = root.join(name).to_path_buf();
                        entry.ident = ino.map(|i| (8, i));
                        entry.shown.set_rex_source(endpoint.map(Arc::from), Some((1_440_000_000, 0)));
                        entry
                    };
                    let draft = file("draft.txt", Some(41), Some("work"));
                    let other = file("other.txt", Some(42), Some("work"));
                    let listed = |v: &mut FolderWin, cx: &mut Cx<FolderWin>, entry: &Entry| {
                        let reply = FolderMsg::Listed {
                            path: root.to_path_buf(),
                            generation: v.root_generation,
                            result: Ok(vec![entry.clone(), other.clone()]),
                            free_bytes: None,
                            host_state: Some(HostState::Connected),
                            resolved: Some((root.to_path_buf(), 0)),
                        };
                        v.message(reply, cx);
                    };
                    let typed = "  Taken ä.txt  ";
                    let submit = |v: &mut FolderWin, cx: &mut Cx<FolderWin>| {
                        v.edit_name(&draft.path, cx);
                        v.editing.as_ref().unwrap().field.update(cx, |f, cx| f.set_text(typed, cx));
                        v.end_rename(true, cx);
                        let (name, attempt) = asked::take_rename(&draft.path).unwrap();
                        assert_eq!(name, typed);
                        attempt
                    };
                    let refused = |attempt| FolderMsg::RetryRename { attempt, path: draft.path.clone(), typed: typed.into() };

                    // Deliver the listing while still on the window's turn.
                    // No Rex service is registered in this test.
                    listed(view, cx, &draft);
                    let first = submit(view, cx);
                    let second = submit(view, cx);
                    view.message(refused(first), cx);
                    view.message(refused(second), cx);
                    assert!(view.editing.is_none());
                    listed(view, cx, &draft);
                    let field = view.editing.as_ref().unwrap().field.read(cx);
                    assert_eq!((field.text(), field.selection()), (typed, 0..typed.len()));
                    view.window_activated(false, cx);
                    assert!(asked::take_rename(&draft.path).is_none());

                    // An identical name, or matching file numbers on
                    // another endpoint, do not identify the same file.
                    let older = file("draft.txt", None, Some("work"));
                    let missing = file("draft.txt", Some(41), None);
                    let unverified = file("draft.txt", Some(41), Some("work|unverified"));
                    let replaced = file("draft.txt", Some(91), Some("work"));
                    let reconnected = file("draft.txt", Some(41), Some("other"));
                    let mut reused = draft.clone();
                    reused.shown.set_rex_source(Some(Arc::from("work")), Some((1_440_000_000, 1)));
                    let mut undated = draft.clone();
                    undated.shown.set_rex_source(Some(Arc::from("work")), None);
                    for (shown, now) in
                        [(&draft, &replaced), (&draft, &reconnected), (&draft, &reused), (&draft, &undated), (&undated, &undated), (&older, &older), (&missing, &missing), (&unverified, &unverified)]
                    {
                        listed(view, cx, shown);
                        let sent = submit(view, cx);
                        view.message(refused(sent), cx);
                        listed(view, cx, now);
                        assert!(view.editing.is_none());
                    }

                    // While the host checks the item, another selection wins.
                    listed(view, cx, &draft);
                    let sent = submit(view, cx);
                    view.message(refused(sent), cx);
                    view.select_paths(std::slice::from_ref(&other.path));
                    listed(view, cx, &draft);
                    assert!(view.editing.is_none());
                    assert_eq!(view.selected_paths(), [other.path.clone()]);

                    // The reply to a newer refresh cannot stand in for
                    // the request that checked the original item.
                    let sent = submit(view, cx);
                    view.message(refused(sent), cx);
                    view.request(None);
                    listed(view, cx, &draft);
                    assert!(view.editing.is_none());

                    // Even an older host's alert must leave a later draft alone.
                    listed(view, cx, &older);
                    let sent = submit(view, cx);
                    view.edit_name(&draft.path, cx);
                    view.editing.as_ref().unwrap().field.update(cx, |f, cx| f.set_text("pending.txt", cx));
                    view.message(FolderMsg::RenameWarning(true), cx);
                    view.window_activated(false, cx);
                    view.message(FolderMsg::RenameWarning(false), cx);
                    view.message(refused(sent), cx);
                    assert_eq!(view.editing.as_ref().unwrap().text(cx), "pending.txt");
                    assert!(asked::take_rename(&draft.path).is_none());
                    view.end_rename(false, cx);

                    // A confirmed rename can still be selected when
                    // ctime changed or the helper omitted it.
                    for (before, after) in [(&older, &older), (&draft, &reused), (&undated, &undated)] {
                        listed(view, cx, before);
                        let sent = submit(view, cx);
                        let mut renamed = after.clone();
                        renamed.path = root.join(typed.trim()).to_path_buf();
                        renamed.name = typed.trim().to_owned();
                        view.message(FolderMsg::Renamed { attempt: sent, old: draft.path.clone(), new: renamed.path.clone(), fuse: None }, cx);
                        view.request(None);
                        listed(view, cx, &renamed);
                        assert_eq!(view.selected_paths(), [renamed.path]);
                    }

                    let spaced = file("Draft ", Some(41), Some("work"));
                    listed(view, cx, &spaced);
                    view.edit_name(&spaced.path, cx);
                    view.window_activated(false, cx);
                    assert!(asked::take_rename(&spaced.path).is_none());
                },
            );
        });
    }

    #[test]
    fn folders_by_name_then_files_newest_first() {
        let mut v = vec![item("old.txt", false, 1), item("b", true, 9), item("new.txt", false, 3), item("A10", true, 1), item("a2", true, 5), item("mid.txt", false, 2)];
        sort_entries(&mut v, None);
        assert_eq!(names(&v), ["a2", "A10", "b", "new.txt", "mid.txt", "old.txt"]);
        // Chosen by hand: that key for all, folders still first.
        sort_entries(&mut v, Some((SortKey::Name, true)));
        assert_eq!(names(&v), ["a2", "A10", "b", "mid.txt", "new.txt", "old.txt"]);
        sort_entries(&mut v, Some((SortKey::Modified, false)));
        assert_eq!(names(&v), ["b", "a2", "A10", "new.txt", "mid.txt", "old.txt"]);
    }

    #[test]
    fn sorting_by_name_puts_the_original_before_its_numbered_copies() {
        let mut files = ["Untitled 10.md", ".env 2", "Untitled 2.md", ".env", "Untitled.md", "Untitled", ".env 10", "Untitled.csv"].map(|name| item(name, false, 1));
        let mut order = [".env", ".env 2", ".env 10", "Untitled", "Untitled.csv", "Untitled.md", "Untitled 2.md", "Untitled 10.md"];
        sort_entries(&mut files, Some((SortKey::Name, true)));
        assert_eq!(names(&files), order);
        order.reverse();
        sort_entries(&mut files, Some((SortKey::Name, false)));
        assert_eq!(names(&files), order);
    }

    /// By Kind, an item sorts by the kind its column shows: a broken
    /// link's "Broken Link", not the kind its name gives it.
    #[test]
    fn kinds_sort_as_shown() {
        let pdf = Entry { kind: fs::Kind::Pdf, ..item("b.pdf", false, 2) };
        let broken = Entry { is_link: true, broken: true, ..item("z.txt", false, 3) };
        // A PDF being downloaded sorts as a PDF, not as its "Downloading".
        let download = Entry { kind: fs::Kind::Pdf, downloading: Some(Some(100)), ..item("d.pdf.part", false, 5) };
        let mut v = vec![item("c.txt", false, 1), pdf, broken, item("a.txt", false, 4), download];
        sort_entries(&mut v, Some((SortKey::Kind, true)));
        assert_eq!(v.iter().map(Entry::kind_text).collect::<Vec<_>>(), ["Broken Link", "PDF Document", "Downloading, 5%", "Text", "Text"]);
        assert_eq!(names(&v), ["z.txt", "b.pdf", "d.pdf.part", "a.txt", "c.txt"]);
        sort_entries(&mut v, Some((SortKey::Kind, false)));
        assert_eq!(names(&v), ["c.txt", "a.txt", "d.pdf.part", "b.pdf", "z.txt"]);
    }

    #[test]
    fn german_folder_kinds_sort_as_shown_and_keep_the_selected_file() {
        crate::test_language::in_language("en", || {
            let mut lint = olo_kit::lint::Lint::new();
            let dir = crate::test_dir::new("kinds-");
            let path = dir.path().to_owned();
            let document = path.join(OsString::from_vec(b"report-\xff".to_vec()));
            let text = path.join(OsString::from_vec(b"report-\xfe".to_vec()));
            let name = document.file_name().unwrap().to_string_lossy();
            assert_eq!(name, text.file_name().unwrap().to_string_lossy());
            let image = path.join("b.png");
            let remote = |name: &str| Entry { path: PathBuf::from(format!("armada://box/~/Downloads/{name}")), kind: olo_kit_base::files::kind_for_name(name, false, 0o644), ..item(name, false, 1) };
            let entries = vec![
                Entry { kind: fs::Kind::Document, path: document.clone(), ..item(&name, false, 1) },
                Entry { is_link: true, broken: true, leads_out: Some("/etc".into()), ..item("outside", false, 0) },
                Entry { kind: fs::Kind::Image, path: image.clone(), ..item("b.png", false, 1) },
                Entry { kind: fs::Kind::Archive, ..item("c.zip", false, 1) },
                Entry { kind: fs::Kind::Pdf, downloading: Some(Some(100)), ..item("d.pdf.part", false, 5) },
                Entry { path: text.clone(), ..item(&name, false, 1) },
                remote("Reader.desktop"),
                remote("Z.zip.crdownload"),
            ];
            let (restored, selection) = mpsc::channel();
            let (image_row, text_row) = (image.clone(), text.clone());
            let nodes = lint.tree_after(
                &olo_kit::WindowOptions::new("Files", 820.0, 380.0),
                move |cx| FolderWin::new(1, path.clone(), ViewMode::List, false, cx),
                move |view, cx| {
                    view.root_generation += 1;
                    view.loading = false;
                    view.entries = entries;
                    view.sort = Some((SortKey::Kind, true));
                    view.resort();
                    assert_eq!(view.entries[1].shown().kind.as_str(), "Document");
                    view.list.select(1);
                    let row_of = |path| view.entries.iter().position(|entry| &entry.path == path).unwrap();
                    view.list.selected.insert(row_of(&image_row));
                    view.list.move_cursor(row_of(&text_row));
                    olo_kit::words::set("de");
                    cx.invalidate();
                    cx.after_flush(move |cx| {
                        cx.update_main_view(|view: &mut FolderWin, _| {
                            let path_at = |row: Option<usize>| row.map(|i| view.entries[i].path.clone());
                            restored.send((view.selected_paths(), path_at(view.list.anchor), path_at(view.list.cursor()))).unwrap();
                        });
                    });
                },
            );
            let rows = nodes.iter().filter(|node| node.role == "Row").collect::<Vec<_>>();
            let expected = ["Archiv", "Bild", "Dokument", "Link zu /etc", "Wird heruntergeladen, 5\u{a0}%", "Starter", "Text", "Wird heruntergeladen"];
            assert_eq!(rows.len(), expected.len());
            for (row, kind) in rows.iter().zip(expected) {
                assert!(row.name.as_deref().unwrap().ends_with(kind), "expected {kind} in {:?}", row.name);
            }
            assert_eq!(rows[1].selected, Some(true));
            assert_eq!(rows[2].selected, Some(true));
            assert!(rows[5].name.as_deref().unwrap().contains("Reader.desktop"));
            assert_ne!(rows[6].selected, Some(true));
            assert!(rows[7].name.as_deref().unwrap().contains("Z.zip.crdownload"));
            assert_eq!(selection.try_recv().unwrap(), (vec![image, document.clone()], Some(document), Some(text)));
        });
    }

    #[test]
    fn editing_a_selected_name_reveals_the_field_in_every_folder_view() {
        use olo_kit::{lint, px, size};

        crate::test_language::in_language("en", || {
            let _lint = lint::Lint::new();
            let mut hidden = Vec::new();
            for mode in [ViewMode::Columns, ViewMode::Icons, ViewMode::MiniIcons, ViewMode::List] {
                let dir = crate::test_dir::new("folder-edit-name-");
                for name in ["Alpha", "Bravo", "Charlie", "Delta", "Echo", "Foxtrot", "Golf", "Hotel", "Zeta"] {
                    std::fs::write(dir.path().join(format!("{name}.txt")), b"").unwrap();
                }
                let path = dir.path().to_owned();
                let window = olo_kit::open_window(olo_kit::WindowOptions::new("Files", 560., 380.), move |cx| FolderWin::new(1, path, mode, false, cx));
                lint::until_drawn(&window, "nine files", |v, _| !v.loading && v.entries.len() == 9);
                window.update(|v, cx| {
                    v.sort = Some((SortKey::Name, true));
                    v.resort();
                    v.list.select(8);
                    cx.invalidate();
                });
                lint::drawn(&window, |cx| cx.resize_window(size(px(240.), px(160.))));
                lint::until_drawn(&window, "the smaller folder", |_, cx| !cx.resize_pending() && cx.viewport_size() == size(px(240.), px(160.)));
                window.update(|v, cx| v.run("rename", cx));
                lint::settle(&window);
                let visible = |expected: &'static str| {
                    lint::drawn(&window, move |cx| {
                        cx.agent_nodes().into_iter().any(|n| {
                            n.role == "TextInput"
                                && n.focused
                                && n.value.as_ref().is_some_and(|s| s.as_str() == expected)
                                && !n.bounds.is_empty()
                                && n.clip.is_none_or(|c| n.bounds.intersect(&c) == n.bounds)
                        })
                    })
                };
                if !visible("Zeta.txt") {
                    hidden.push((mode, "selected name"));
                }
                const LONG: &str = "A long name that needs the field to scroll to its last letter.txt";
                window.update(|v, cx| {
                    v.editing.as_ref().unwrap().field.update(cx, |f, cx| {
                        f.set_text(LONG, cx);
                        f.caret_to_end(cx);
                    });
                    cx.invalidate();
                });
                lint::settle(&window);
                if !visible(LONG) {
                    hidden.push((mode, "long name"));
                }
                // The field can also move while a new name is still being typed.
                for (w, h) in [(560., 380.), (240., 160.)] {
                    lint::drawn(&window, move |cx| cx.resize_window(size(px(w), px(h))));
                    lint::settle(&window);
                }
                if !visible(LONG) {
                    hidden.push((mode, "resized while editing"));
                }
                let mut changes = Vec::new();
                for i in 0..8 {
                    let path = dir.path().join(format!("Earlier {i}"));
                    std::fs::write(&path, b"").unwrap();
                    changes.push(watch::Change::Item { dir: dir.path().to_owned(), entry: fs::entry(&path), path });
                }
                window.update(move |v, cx| {
                    v.apply(&changes, cx);
                    cx.invalidate();
                });
                lint::settle(&window);
                if !visible(LONG) {
                    hidden.push((mode, "new files above the editor"));
                }
                // A wheel can move the editor out of view. The next edit should bring it back.
                lint::drawn(&window, |cx| {
                    let field = cx.agent_nodes().into_iter().find(|n| n.focused && n.role == "TextInput").unwrap();
                    cx.headless_wheel(field.bounds.center(), olo_kit::point(px(0.), px(-1000.)))
                })
                .recv_timeout(lint::DRAWN_GUARD)
                .unwrap();
                lint::settle(&window);
                assert!(!visible(LONG), "{mode:?} did not let the person scroll away");
                lint::drawn(&window, |cx| cx.headless_key("backspace")).recv_timeout(lint::DRAWN_GUARD).unwrap();
                lint::settle(&window);
                if !visible(&LONG[..LONG.len() - 1]) {
                    hidden.push((mode, "edit after scrolling"));
                }
                // Pressing the scroll bar moves the view without ending the edit.
                lint::drawn(&window, |cx| {
                    let up = cx.agent_nodes().into_iter().find(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_str() == "Scroll Up") && n.enabled).unwrap();
                    cx.headless_click(up.bounds.center())
                })
                .recv_timeout(lint::DRAWN_GUARD)
                .unwrap();
                lint::drawn(&window, |cx| cx.headless_key("t->t")).recv_timeout(lint::DRAWN_GUARD).unwrap();
                lint::settle(&window);
                if !visible(LONG) {
                    hidden.push((mode, "edit after pressing the scroll bar"));
                }
                window.update(|v, cx| v.end_rename(false, cx));
                window.close();
            }
            assert!(hidden.is_empty(), "Edit Name gave the keyboard to a hidden field in {hidden:?}");
        });
    }

    /// Measure the single-line editor without losing the real line break.
    #[test]
    fn a_name_with_a_line_break_is_drawn_on_one_line_in_each_view() {
        use olo_kit::lint;

        crate::test_language::in_language("en", || {
            let _lint = lint::Lint::new();
            let dir = crate::test_dir::new("line-break-");
            std::fs::write(dir.path().join("First\nSecond"), b"").unwrap();
            for view in [ViewMode::List, ViewMode::Icons, ViewMode::MiniIcons, ViewMode::Columns] {
                let path = dir.path().to_owned();
                let window = olo_kit::open_window(olo_kit::WindowOptions::new("Files", 820., 380.), move |cx| FolderWin::new(1, path, view, false, cx));
                lint::until_drawn(&window, "the file with a line break", |v, _| !v.loading && v.entries.len() == 1);
                let names = lint::drawn(&window, |cx| cx.agent_nodes().into_iter().filter_map(|n| n.name).filter(|n| n.contains("First")).collect::<Vec<_>>());
                assert!(!names.is_empty() && names.iter().all(|n| !n.contains('\n')), "{view:?}: {names:?}");
                window.update(|v, cx| {
                    v.list.select(0);
                    v.run("rename", cx);
                });
                lint::until_drawn(&window, "the visible single-line name field", |_, cx| {
                    cx.agent_nodes().iter().any(|n| n.role == "TextInput" && n.focused && n.value.as_ref().is_some_and(|value| value.as_str() == "First Second") && !n.bounds.is_empty())
                });
                let (send, edited) = mpsc::channel();
                window.update(move |v, cx| {
                    send.send(v.editing.as_ref().unwrap().text(cx)).unwrap();
                    v.end_rename(false, cx);
                });
                assert_eq!(edited.recv_timeout(lint::DRAWN_GUARD).unwrap(), "First\nSecond");
                window.close();
            }
        });
    }

    #[test]
    fn rex_undo_selects_the_restored_file_after_a_name_collision() {
        use crate::remote::HostState;
        use olo_kit::{View as _, lint};

        crate::test_language::in_language("en", || {
            for columns in [false, true] {
                let docs = fs::RexPath::new("id:LabOne", "/docs");
                let root = if columns { fs::RexPath::new("id:LabOne", "/").to_path_buf() } else { docs.to_path_buf() };
                let mode = if columns { ViewMode::Columns } else { ViewMode::List };
                lint::Lint::new().tree_after(
                    &olo_kit::WindowOptions::new("Files", 720., 380.),
                    move |cx| FolderWin::new(1, root.clone(), mode, false, cx),
                    move |view, cx| {
                        // Deliver each listing on this window turn. In Columns,
                        // the child request waits for its parent's response.
                        let list = |v: &mut FolderWin, cx: &mut Cx<FolderWin>, k: usize, entries| {
                            let generation = if k == 0 { v.root_generation } else { v.panes[k - 1].generation };
                            let path = v.column_at(k).0.to_owned();
                            v.message(
                                FolderMsg::Listed { path: path.clone(), generation, result: Ok(entries), free_bytes: None, host_state: Some(HostState::Connected), resolved: Some((path, 0)) },
                                cx,
                            );
                        };
                        let mut folder = Entry { path: docs.to_path_buf(), ident: Some((8, 5)), ..item("docs", true, 1) };
                        folder.shown.set_rex_source(Some(Arc::from("work")), None);
                        if columns {
                            list(view, cx, 0, vec![folder.clone()]);
                            view.select_paths(std::slice::from_ref(&folder.path));
                        }
                        let file = |name, ino| {
                            let mut entry = Entry { path: docs.join(name).to_path_buf(), ident: Some((8, ino)), ..item(name, false, 1) };
                            entry.shown.set_rex_source(Some(Arc::from("work")), Some((1_440_000_001, 23)));
                            entry
                        };
                        let (blocked, moved, restored, other) = (file("draft.txt", 71), file("final.txt", 41), file("draft.txt", 41), file("other.txt", 43));
                        let k = usize::from(columns);
                        let expected = PutBackIdentity { endpoint: Arc::from("work"), file: (8, 41), changed: Some((1_440_000_001, 23)) };
                        let reload = || FolderMsg::ReloadPutBack { hidden: false, items: vec![(restored.path.clone(), expected.clone())] };
                        let land = |v: &mut FolderWin, cx: &mut Cx<FolderWin>, target: &Entry| {
                            if columns {
                                list(v, cx, 0, vec![folder.clone()]);
                            }
                            list(v, cx, k, vec![target.clone(), other.clone()]);
                        };
                        for case in ["undo", "choose another", "refresh", "superseded"] {
                            list(view, cx, k, vec![blocked.clone(), moved.clone(), other.clone()]);
                            let initial = if case == "refresh" { &blocked } else { &moved };
                            view.select_paths(std::slice::from_ref(&initial.path));
                            if case == "refresh" {
                                view.message(FolderMsg::Reload(false), cx);
                            } else {
                                view.message(reload(), cx);
                                assert_eq!(view.selected_paths(), [moved.path.clone()], "the old occupant was selected");
                            }
                            if case == "choose another" {
                                view.message(FolderMsg::Step(1), cx);
                            } else if case == "superseded" {
                                view.message(FolderMsg::Reload(false), cx);
                            }
                            land(view, cx, &restored);
                            match case {
                                "undo" => {
                                    assert_eq!(view.selected_paths(), [restored.path.clone()]);
                                    assert_eq!(view.selected_entries()[0].ident, Some((8, 41)));
                                }
                                "choose another" => assert_eq!(view.selected_paths(), [other.path.clone()]),
                                _ => assert!(view.selected_paths().is_empty(), "{case} passed a selection to a replacement"),
                            }
                        }

                        // Only the first fresh listing may satisfy the job.
                        // Another occupant must leave an unrelated choice alone.
                        let mut reused = restored.clone();
                        reused.shown.set_rex_source(Some(Arc::from("work")), Some((1_440_000_001, 24)));
                        let mut reconnected = restored.clone();
                        reconnected.shown.set_rex_source(Some(Arc::from("home")), expected.changed);
                        let mut unknown = restored.clone();
                        unknown.shown = Default::default();
                        for target in [&blocked, &reused, &reconnected, &unknown] {
                            view.select_paths(std::slice::from_ref(&other.path));
                            view.message(reload(), cx);
                            land(view, cx, target);
                            assert_eq!(view.selected_paths(), [other.path.clone()]);
                            view.message(FolderMsg::Reload(false), cx);
                            land(view, cx, &restored);
                            assert_eq!(view.selected_paths(), [other.path.clone()]);
                        }
                        let mut older = restored.clone();
                        older.shown.set_rex_source(Some(Arc::from("work")), None);
                        view.message(reload(), cx);
                        land(view, cx, &older);
                        assert_eq!(view.selected_paths(), [older.path]);

                        // Even an ordinary refresh can reconnect to a different
                        // endpoint with the same device and file numbers.
                        view.message(FolderMsg::Reload(false), cx);
                        land(view, cx, &reconnected);
                        assert!(view.selected_paths().is_empty());
                        if columns {
                            // A changed parent also invalidates a pending
                            // selection and the previous child listing.
                            let generation = view.panes[0].generation;
                            view.message(reload(), cx);
                            let mut replacement = folder.clone();
                            replacement.shown.set_rex_source(Some(Arc::from("home")), None);
                            list(view, cx, 0, vec![replacement]);
                            view.listed(&folder.path, generation, Ok(vec![restored]), None, None, None);
                            assert!(view.panes.is_empty() && view.pending_select.is_empty() && view.selected_paths().is_empty());
                        }
                    },
                );
            }
        });
    }

    #[test]
    fn a_replacement_listing_restores_selection_waiting_for_missing_rows() {
        crate::test_language::in_language("en", || {
            let mut lint = olo_kit::lint::Lint::new();
            let dir = crate::test_dir::new("selection-restore-");
            let path = dir.path().to_owned();
            let (built, drive) = (path.clone(), path.clone());
            let (restored, selection) = mpsc::channel();
            lint.tree_after(
                &olo_kit::WindowOptions::new("Files", 820.0, 380.0),
                move |cx| FolderWin::new(1, built.clone(), ViewMode::List, false, cx),
                move |view, cx| {
                    let entry = |name: &str| Entry { path: drive.join(name), ..item(name, false, 1) };
                    let (new, kept) = (entry("first"), entry("middle"));
                    view.entries = vec![kept.clone(), entry("removed")];
                    view.sort = Some((SortKey::Name, true));
                    view.root_generation += 1;
                    view.loading = true;
                    view.dirty = false;
                    view.select_paths(&[kept.path.clone(), new.path.clone()]);
                    let waiting = (view.selected_paths(), view.pending_select.len());
                    view.listed(&drive, view.root_generation, Ok(vec![entry("last"), kept, new]), None, None, None);
                    let path_at = |row: Option<usize>| row.map(|i| view.entries[i].path.clone());
                    restored.send((waiting, view.selected_paths(), view.pending_select.is_empty(), path_at(view.list.anchor), path_at(view.list.cursor()))).unwrap();
                    cx.invalidate();
                },
            );
            let (waiting, paths, restored, anchor, cursor) = selection.try_recv().unwrap();
            assert_eq!(waiting, (vec![path.join("middle")], 1));
            assert_eq!(paths, [path.join("first"), path.join("middle")]);
            assert!(restored);
            assert_eq!((anchor, cursor), (Some(path.join("first")), Some(path.join("first"))));
        });
    }

    #[test]
    fn duplicate_selection_requests_do_not_override_a_later_choice_on_refresh() {
        crate::test_language::in_language("en", || {
            let mut lint = olo_kit::lint::Lint::new();
            let dir = crate::test_dir::new("selection-twice-");
            let (built, drive) = (dir.path().to_owned(), dir.path().to_owned());
            let (send, selected) = mpsc::channel();
            lint.tree_after(
                &olo_kit::WindowOptions::new("Files", 560.0, 380.0),
                move |cx| FolderWin::new(1, built.clone(), ViewMode::List, false, cx),
                move |view, cx| {
                    let entry = |name: &str| Entry { path: drive.join(name), ..item(name, false, 1) };
                    view.root_generation += 1;
                    view.loading = false;
                    view.entries = vec![entry("one"), entry("two")];
                    view.select_paths(&[drive.join("one"), drive.join("one")]);
                    assert_eq!(view.selected_paths(), [drive.join("one")]);
                    view.list.select(1);
                    view.apply(&[watch::Change::Item { dir: drive.clone(), path: drive.join("three"), entry: Some(entry("three")) }], cx);
                    send.send(view.selected_paths()).unwrap();
                },
            );
            assert_eq!(selected.try_recv().unwrap(), [dir.path().join("two")]);
        });
    }

    #[test]
    fn german_folder_counts_during_and_after_loading() {
        crate::test_language::in_language("de", || {
            let mut lint = olo_kit::lint::Lint::new();
            let dir = crate::test_dir::new("counts-");
            let window = olo_kit::WindowOptions::new("Files", 560.0, 380.0);
            for loading in [true, false] {
                let path = dir.path().to_owned();
                let nodes = lint.tree_after(
                    &window,
                    move |cx| FolderWin::new(1, path.clone(), ViewMode::List, false, cx),
                    move |view, cx| {
                        // Ignore any late reply from the initial directory scan.
                        view.root_generation += 1;
                        view.loading = loading;
                        view.listed = Arc::new(1206.into());
                        if !loading {
                            view.entries = vec![item("file", false, 1); 1206];
                        }
                        view.free_bytes = Some(1024);
                        cx.invalidate();
                    },
                );
                let shows = |label| nodes.iter().any(|node| node.name.as_deref() == Some(label));
                assert!(shows(if loading { "Wird geladen … 1.206 Objekte" } else { "1.206 Objekte" }));
                assert!(shows("1,0 KB frei"));
            }
        });
    }

    #[test]
    fn active_pane_index_does_not_underflow_when_active_is_zero() {
        for view in [ViewMode::Icons, ViewMode::List, ViewMode::Columns] {
            let active: usize = 0;
            let active_pane = (view == ViewMode::Columns && active > 0).then(|| active - 1);
            assert_eq!(active_pane, None);
        }
        let active: usize = 2;
        assert_eq!((ViewMode::Columns == ViewMode::Columns && active > 0).then(|| active - 1), Some(1));
    }

    #[test]
    fn selected_items_do_not_pass_their_selection_to_replacements() {
        let scratch = crate::test_dir::new("tracker-replacement-");
        let dir = scratch.path();
        let archive = dir.join("Archive");
        let notes = dir.join("Notes");
        std::fs::create_dir(&archive).unwrap();
        std::fs::write(&notes, "Draft").unwrap();
        let read = || vec![fs::entry(&archive).unwrap(), fs::entry(&notes).unwrap()];
        let mut entries = read();
        let mut list = ListState { multiple: true, ..Default::default() };
        list.select(0);
        list.selected.insert(1);
        std::fs::rename(&archive, dir.join("Backup")).unwrap();
        std::fs::create_dir(&archive).unwrap();
        replace_entries(&mut entries, &mut list, read(), None, &mut Vec::new());
        assert_eq!(list.selected.iter().copied().collect::<Vec<_>>(), [1]);
        assert_eq!((list.anchor, list.cursor), (None, None));
        replace_entries(&mut entries, &mut list, read(), None, &mut vec![archive]);
        assert_eq!(list.selected.iter().copied().collect::<Vec<_>>(), [0, 1]);
    }

    #[test]
    fn rex_selection_survives_an_edit_but_not_a_change_of_connection() {
        let file = |endpoint: Option<&str>, seconds| {
            let path = fs::RexPath::new("id:LabOne", "/docs/final.txt").to_path_buf();
            let mut entry = Entry { path, ident: Some((8, 41)), ..item("final.txt", false, 1) };
            entry.shown.set_rex_source(endpoint.map(Arc::from), Some((seconds, 0)));
            entry
        };
        let work = Some("work");
        for (before, after) in [(work, work), (None, None), (work, None), (None, work), (work, Some("home"))] {
            let mut entries = vec![file(before, 1)];
            let mut list = ListState::default();
            list.select(0);
            replace_entries(&mut entries, &mut list, vec![file(after, 2)], None, &mut Vec::new());
            let selected = (before == after).then_some(0);
            assert_eq!(list.selected.first().copied(), selected);
            assert_eq!((list.anchor, list.cursor), (selected, selected));
        }
    }

    #[test]
    fn a_refreshed_parent_closes_a_replaced_child_and_ignores_its_late_reply() {
        crate::test_language::in_language("en", || {
            for folder in [false, true] {
                let scratch = crate::test_dir::new("tracker-late-");
                let root = scratch.path().to_owned();
                let child = root.join("Reports");
                let cached = Entry { path: child.clone(), ident: Some((1, 2)), ..item("Reports", true, 1) };
                let new = Entry { path: child.clone(), ident: Some((1, 3)), ..item("Reports", folder, 1) };
                let built = root.clone();
                let (send, receive) = mpsc::channel();
                let mut lint = olo_kit::lint::Lint::new();
                lint.tree_after(
                    &olo_kit::WindowOptions::new("Files", 820.0, 380.0),
                    move |cx| FolderWin::new(1, built.clone(), ViewMode::Columns, false, cx),
                    move |view, cx| {
                        view.history.push(child.clone());
                        view.listed(&root, view.root_generation, Ok(vec![cached]), None, None, None);
                        view.request(None);
                        view.go(1, cx);
                        let generation = view.panes[0].generation;
                        view.listed(&root, view.root_generation, Ok(vec![new]), None, None, None);
                        view.listed(&child, generation, Ok(vec![item("Old", false, 1)]), None, None, None);
                        send.send((view.panes.len(), view.active, view.list.selected.is_empty())).unwrap();
                    },
                );
                assert_eq!(receive.try_recv().unwrap(), (0, 0, true));
            }
        });
    }

    #[test]
    fn a_path_through_a_known_file_never_opens_or_waits_for_a_folder() {
        crate::test_language::in_language("en", || {
            for restore in [false, true] {
                let scratch = crate::test_dir::new("tracker-file-");
                let root = scratch.path().to_owned();
                let path = root.join("Reports");
                let file = Entry { path: path.clone(), ..item("Reports", false, 1) };
                let built = root.clone();
                let (send, receive) = mpsc::channel();
                let mut lint = olo_kit::lint::Lint::new();
                lint.tree_after(
                    &olo_kit::WindowOptions::new("Files", 820.0, 380.0),
                    move |cx| FolderWin::new(1, built.clone(), ViewMode::Columns, false, cx),
                    move |view, _| {
                        view.listed(&root, view.root_generation, Ok(vec![file]), None, None, None);
                        let selected = [path.join("January")];
                        view.restore_columns(restore.then_some(path.as_path()), &selected);
                        send.send((view.panes.len(), view.pending_select.len())).unwrap();
                    },
                );
                assert_eq!(receive.try_recv().unwrap(), (0, 0));
            }
        });
    }

    #[test]
    fn a_failed_child_listing_forgets_its_route_only_if_it_is_current() {
        crate::test_language::in_language("en", || {
            let scratch = crate::test_dir::new("tracker-route-");
            let root = scratch.path().to_owned();
            let child = root.join("Reports");
            let (send, receive) = mpsc::channel();
            let mut lint = olo_kit::lint::Lint::new();
            lint.tree_after(
                &olo_kit::WindowOptions::new("Files", 820.0, 380.0),
                move |cx| FolderWin::new(1, root.clone(), ViewMode::Columns, false, cx),
                move |view, _| {
                    view.select_paths(&[child.join("January")]);
                    let prior = view.panes[0].generation;
                    view.request(Some(0));
                    let current = view.panes[0].generation;
                    view.listed(&child, prior, Err("Moved".into()), None, None, None);
                    let waiting = view.pending_select.len();
                    view.listed(&child, current, Err("Moved".into()), None, None, None);
                    send.send((waiting, view.panes.len(), view.pending_select.len())).unwrap();
                },
            );
            assert_eq!(receive.try_recv().unwrap(), (2, 0, 0));
        });
    }

    #[test]
    fn refreshing_an_item_or_its_parent_cancels_a_stale_rename() {
        crate::test_language::in_language("en", || {
            for change_parent in [false, true] {
                let scratch = crate::test_dir::new("tracker-edit-");
                let root = scratch.path().to_owned();
                let child = root.join("Reports");
                let dir = Entry { path: child.clone(), ident: Some((1, 2)), ..item("Reports", true, 1) };
                let note = Entry { path: child.join("Notes"), ident: Some((1, 3)), ..item("Notes", false, 1) };
                let built = root.clone();
                let (send, receive) = mpsc::channel();
                let mut lint = olo_kit::lint::Lint::new();
                lint.tree_after(
                    &olo_kit::WindowOptions::new("Files", 820.0, 380.0),
                    move |cx| FolderWin::new(1, built.clone(), ViewMode::Columns, false, cx),
                    move |view, cx| {
                        view.listed(&root, view.root_generation, Ok(vec![dir.clone()]), None, None, None);
                        view.choose(0, 0);
                        let generation = view.panes[0].generation;
                        view.listed(&child, generation, Ok(vec![note.clone()]), None, None, None);
                        view.select_paths(std::slice::from_ref(&note.path));
                        view.edit_name(&note.path, cx);
                        view.listed(&child, generation, Ok(vec![note.clone()]), None, None, None);
                        let kept = view.editing.is_some();
                        let (path, generation, mut replacement) = if change_parent { (root, view.root_generation, dir) } else { (child, generation, note) };
                        replacement.ident = Some((1, 4));
                        view.listed(&path, generation, Ok(vec![replacement]), None, None, None);
                        send.send((kept, view.editing.is_none())).unwrap();
                    },
                );
                assert_eq!(receive.try_recv().unwrap(), (true, true));
            }
        });
    }

    #[test]
    fn a_known_file_ends_a_folder_request_even_before_the_listing_finishes() {
        crate::test_language::in_language("en", || {
            for file_first in [true, false] {
                let scratch = crate::test_dir::new("tracker-forward-");
                let root = scratch.path().to_owned();
                let reports = root.join("Reports");
                let file = Entry { path: reports.clone(), ..item("Reports", false, 1) };
                let dir = Entry { path: reports.clone(), ..item("Reports", true, 1) };
                let built = root.clone();
                let (send, receive) = mpsc::channel();
                let mut lint = olo_kit::lint::Lint::new();
                lint.tree_after(
                    &olo_kit::WindowOptions::new("Files", 820.0, 380.0),
                    move |cx| FolderWin::new(1, built.clone(), ViewMode::Columns, false, cx),
                    move |view, cx| {
                        view.history.push(reports.join("January"));
                        let initial = if file_first { vec![file.clone()] } else { Vec::new() };
                        view.listed(&root, view.root_generation, Ok(initial), None, None, None);
                        view.request(None);
                        view.go(1, cx);
                        let changed = |entry| watch::Change::Item { dir: root.clone(), path: reports.clone(), entry: Some(entry) };
                        if !file_first {
                            view.apply(&[changed(file)], cx);
                        }
                        let pending = view.pending_select.len();
                        view.apply(&[changed(dir)], cx);
                        send.send((pending, view.panes.len(), view.selected_paths())).unwrap();
                    },
                );
                assert_eq!(receive.try_recv().unwrap(), (0, 0, Vec::new()));
            }
        });
    }

    #[test]
    fn forward_never_selects_a_file_in_place_of_a_folder() {
        crate::test_language::in_language("en", || {
            let scratch = crate::test_dir::new("tracker-forward-file-");
            let root = scratch.path().to_owned();
            let path = root.join("Reports");
            std::fs::write(&path, "Summary").unwrap();
            let file = fs::entry(&path).unwrap();
            let built = root.clone();
            let (send, receive) = mpsc::channel();
            let mut lint = olo_kit::lint::Lint::new();
            lint.tree_after(
                &olo_kit::WindowOptions::new("Files", 820.0, 380.0),
                move |cx| FolderWin::new(1, built.clone(), ViewMode::Columns, false, cx),
                move |view, cx| {
                    view.history.push(file.path.join("January"));
                    view.listed(&root, view.root_generation, Ok(Vec::new()), None, None, None);
                    view.request(None);
                    view.go(1, cx);
                    view.listed(&root, view.root_generation, Ok(vec![file.clone()]), None, None, None);
                    let history = view.selected_paths();
                    view.listed(&root, view.root_generation, Ok(Vec::new()), None, None, None);
                    view.restore_columns(None, std::slice::from_ref(&file.path));
                    view.listed(&root, view.root_generation, Ok(vec![file]), None, None, None);
                    send.send((history, view.selected_paths())).unwrap();
                },
            );
            assert_eq!(receive.try_recv().unwrap(), (vec![], vec![path]));
        });
    }

    #[test]
    fn selecting_a_name_to_edit_overrides_forward_only_if_the_item_exists() {
        crate::test_language::in_language("en", || {
            let scratch = crate::test_dir::new("tracker-rename-");
            let root = scratch.path().to_owned();
            let note = root.join("Notes");
            let folder = root.join("Reports");
            std::fs::write(&note, "Draft").unwrap();
            std::fs::create_dir(&folder).unwrap();
            let notes = fs::entry(&note).unwrap();
            let reports = fs::entry(&folder).unwrap();
            let built = root.clone();
            let (send, receive) = mpsc::channel();
            let mut lint = olo_kit::lint::Lint::new();
            lint.tree_after(
                &olo_kit::WindowOptions::new("Files", 820.0, 380.0),
                move |cx| FolderWin::new(1, built.clone(), ViewMode::Columns, false, cx),
                move |view, cx| {
                    view.history.push(folder);
                    view.listed(&root, view.root_generation, Ok(vec![notes.clone()]), None, None, None);
                    view.request(None);
                    view.go(1, cx);
                    view.select_path(&root.join("Missing"));
                    let waiting = !view.pending_select.is_empty();
                    view.select_path(&notes.path);
                    view.listed(&root, view.root_generation, Ok(vec![notes, reports]), None, None, None);
                    send.send((waiting, view.selected_paths())).unwrap();
                },
            );
            assert_eq!(receive.try_recv().unwrap(), (true, vec![note]));
        });
    }
}
