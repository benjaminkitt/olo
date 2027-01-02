//! What one side has: an `Index` of files, directories and symlinks under a
//! root, with stat-based caching so re-scanning an unchanged tree reads zero
//! file bytes, and a compact binary encoding for the on-disk cache.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::chunk::{self, ChunkId, ChunkRef};
use crate::folder::{Folder, Near, Stat};

/// Legacy temporary suffix once used by `wire::receive` while building a file
/// beside its destination; still recognized by [`is_part_name`] and skipped by
/// `Index::scan`.
pub const PART_SUFFIX: &str = ".olo-sync-part";

/// Fixed-length temporary prefix used by `wire::receive` while building a file
/// beside its destination (`.olo-sync-part-<16 hex>`), fitting `NAME_MAX` even
/// for 255-byte filenames; skipped by `Index::scan`.
pub const PART_PREFIX: &str = ".olo-sync-part-";

/// Whether a single filename (not a path) is a receiver partial-transfer file.
pub fn is_part_name(name: &str) -> bool {
    name.starts_with(PART_PREFIX) || name.ends_with(PART_SUFFIX)
}

/// Maximum number of example paths recorded per skipped category in [`Skipped`].
pub const MAX_SKIPPED_PATHS: usize = 200;

const MAGIC: &[u8; 8] = b"OLOSYNC\0";
const FORMAT_VERSION: u32 = 2;
const TRAILER_LEN: usize = 16;
const MAX_INDEX_STR_LEN: usize = 64 << 10;
const INDEX_IO_BUF: usize = 64 << 10;

/// What kind of filesystem entry an [`Entry`] describes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    /// Symlink with its raw link target (recorded, never followed).
    Symlink(String),
    /// Hard link to an earlier included regular file in the same index
    /// (its root-relative path).
    HardLink(String),
}

/// One entry in an [`Index`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Relative path using `/` separators (never leading `/`, never `.` or `..`).
    pub path: String,
    pub kind: EntryKind,
    pub size: u64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub ino: u64,
    /// Unix permission bits (`mode & 0o777` for files; `mode & 0o3777` for
    /// directories, keeping setgid and sticky but never setuid).
    pub mode: u32,
    /// Whole-file BLAKE3 (zeros for directories and hard links; BLAKE3 of target for symlinks).
    pub hash: [u8; 32],
    /// Content-defined chunks (empty for directories, symlinks and hard links).
    pub chunks: Vec<ChunkRef>,
}

/// Which paths to include when walking a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filter {
    /// Whether to descend into subdirectories. Default: `true`.
    pub recursive: bool,
    /// Glob patterns to exclude (e.g. `".git"`, `"*.tmp"`, `"build/out"`,
    /// `"/.cache"`). A pattern starting with `/` matches only from the root;
    /// a pattern without `/` matches any path component; a pattern with `/`
    /// inside matches the whole relative path.
    pub exclude: Vec<String>,
    /// If non-empty, only non-directory entries matching at least one pattern
    /// are included (directories are still traversed when `recursive` is true,
    /// unless excluded).
    pub include: Vec<String>,
    /// If non-empty, these files alone, by their whole relative path, and
    /// the folders on their way: no patterns (a name with `*` in it is
    /// itself). A single file sent: its folder, and it.
    pub only: Vec<String>,
}

impl Default for Filter {
    fn default() -> Self {
        Self { recursive: true, exclude: Vec::new(), include: Vec::new(), only: Vec::new() }
    }
}

impl Filter {
    pub fn all() -> Self {
        Self::default()
    }

    pub fn shallow() -> Self {
        Self { recursive: false, ..Self::default() }
    }

    /// Whether a directory at `rel_path` should be entered (and kept).
    pub fn allow_dir(&self, rel_path: &str) -> bool {
        if !self.only.is_empty() {
            return self.only.iter().any(|p| p.strip_prefix(rel_path).is_some_and(|rest| rest.starts_with('/')));
        }
        if !self.recursive {
            return false;
        }
        !self.is_excluded(rel_path)
    }

    /// Whether a file or symlink at `rel_path` passes the filter.
    pub fn matches_entry(&self, rel_path: &str) -> bool {
        if !self.only.is_empty() {
            return self.only.iter().any(|p| p == rel_path);
        }
        if self.is_excluded(rel_path) {
            return false;
        }
        if self.include.is_empty() {
            return true;
        }
        self.include.iter().any(|p| pattern_matches(p, rel_path.as_bytes()))
    }

    fn is_excluded(&self, rel_path: &str) -> bool {
        self.is_excluded_bytes(rel_path.as_bytes())
    }

    /// Check a host filename before Move saves it for Undo. Each byte
    /// matters, including bytes that cannot be represented in UTF-8.
    pub fn is_excluded_bytes(&self, rel_path: &[u8]) -> bool {
        if self.exclude.iter().any(|p| pattern_matches(p, rel_path)) {
            return true;
        }
        // An excluded ancestor folder excludes everything under it (so a
        // root-anchored pattern like `/.cache` also excludes `.cache/foo`).
        let mut end = rel_path.len();
        while let Some(slash) = rel_path[..end].iter().rposition(|&b| b == b'/') {
            let ancestor = &rel_path[..slash];
            if self.exclude.iter().any(|p| pattern_matches(p, ancestor)) {
                return true;
            }
            end = slash;
        }
        false
    }
}

fn pattern_matches(pattern: &str, rel_path: &[u8]) -> bool {
    if let Some(anchored) = pattern.strip_prefix('/') {
        let anchored = anchored.trim_end_matches('/');
        if anchored.is_empty() {
            return false;
        }
        // Root-anchored: a single-segment pattern like `/.cache` or `/*.tmp`
        // matches only at the root, never deeper in a subfolder.
        if !anchored.contains('/') && rel_path.contains(&b'/') {
            return false;
        }
        glob_match(anchored.as_bytes(), rel_path)
    } else if pattern.contains('/') {
        glob_match(pattern.as_bytes(), rel_path)
    } else {
        rel_path.split(|&b| b == b'/').any(|seg| glob_match(pattern.as_bytes(), seg))
    }
}

/// Simple `*` / `?` glob matcher (non-backtracking DP / two-pointer).
fn glob_match(pat: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);
    while t < text.len() {
        if p < pat.len() && (pat[p] == b'?' || pat[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pat.len() && pat[p] == b'*' {
            star_p = Some(p);
            p += 1;
            star_t = t;
        } else if let Some(sp) = star_p {
            p = sp + 1;
            star_t += 1;
            t = star_t;
        } else {
            return false;
        }
    }
    while p < pat.len() && pat[p] == b'*' {
        p += 1;
    }
    p == pat.len()
}

/// Validate that a relative path has no leading/trailing `/`, no empty
/// segments, no `.` or `..`, no NUL bytes, and no reserved partial-transfer
/// filename (`.olo-sync-part-...` or `*.olo-sync-part`).
pub fn validate_rel_path(path: &str) -> Result<(), &'static str> {
    if path.is_empty() {
        return Err("empty path");
    }
    if path.starts_with('/') {
        return Err("absolute path");
    }
    if path.ends_with('/') {
        return Err("trailing slash");
    }
    if path.as_bytes().contains(&0) {
        return Err("nul byte in path");
    }
    for seg in path.split('/') {
        if seg.is_empty() {
            return Err("empty path segment");
        }
        if seg == "." || seg == ".." {
            return Err("dot segment in path");
        }
        if is_part_name(seg) {
            return Err("reserved partial-transfer name");
        }
    }
    Ok(())
}

/// One category of entries passed over during a scan: exact total count and
/// up to [`MAX_SKIPPED_PATHS`] example paths.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkippedKind {
    pub count: u64,
    pub paths: Vec<String>,
}

impl SkippedKind {
    pub fn push(&mut self, path: String) {
        self.count += 1;
        if self.paths.len() < MAX_SKIPPED_PATHS {
            self.paths.push(path);
        }
    }
}

/// Everything a scan saw and passed over rather than sending, grouped by why:
/// counted and named, never silently dropped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Skipped {
    /// Files, folders or symlinks that couldn't be read or stat'd.
    pub unread: SkippedKind,
    /// Entries whose name wasn't valid UTF-8 (lossily printed).
    pub non_utf8: SkippedKind,
    /// Special files (sockets, FIFOs, devices).
    pub special: SkippedKind,
    /// Folders on another filesystem below the root (`st_dev` differs).
    pub mounts: SkippedKind,
}

impl Skipped {
    pub fn is_empty(&self) -> bool {
        self.unread.count == 0 && self.non_utf8.count == 0 && self.special.count == 0 && self.mounts.count == 0
    }

    pub fn total(&self) -> u64 {
        self.unread.count.saturating_add(self.non_utf8.count).saturating_add(self.special.count).saturating_add(self.mounts.count)
    }
}

/// Snapshot of every synced entry under a root, ordered by relative path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Index {
    pub entries: BTreeMap<String, Entry>,
    /// What a scan saw and couldn't read (no leave to), each with why:
    /// neither sent nor, by a mirror, taken away on the other side, since
    /// what it holds isn't known. Not kept in the encoding.
    pub unread: BTreeMap<String, String>,
    /// Folders on another filesystem below the root (`st_dev` differs from
    /// root's), passed over. Not kept in the encoding.
    pub mounts: Vec<String>,
    /// Names that weren't valid UTF-8, lossily printed. Not kept in the encoding.
    pub non_utf8: Vec<String>,
    /// Special files (sockets, FIFOs, devices), passed over. Not kept in the encoding.
    pub special: Vec<String>,
}

impl Index {
    /// Walk `root` with `filter`, reusing `hash` and `chunks` from `previous`
    /// whenever a file's size, mtime, ctime and inode are unchanged.
    ///
    /// Symlinks are recorded with their target and never followed, not even
    /// one put in place of a folder while the scan is in it. Special files
    /// (sockets, FIFOs, device nodes) and `.olo-sync-part` temp files are
    /// skipped.
    pub fn scan(root: &Path, filter: &Filter, previous: Option<&Index>) -> io::Result<Self> {
        Self::scan_with_progress(root, filter, previous, &mut |_, _| {})
    }

    /// Like [`Index::scan`], calling `on_entry(rel_path, size)` as each regular
    /// file is indexed.
    pub fn scan_with_progress(root: &Path, filter: &Filter, previous: Option<&Index>, on_entry: &mut dyn FnMut(&str, u64)) -> io::Result<Self> {
        Self::scan_with_progress_cancel(root, filter, previous, on_entry, None)
    }

    /// Like [`Index::scan_with_progress`], aborting promptly with
    /// [`io::ErrorKind::ConnectionAborted`] when `cancel` becomes true while
    /// preserving sparse hole hashing.
    pub fn scan_with_progress_cancel(root: &Path, filter: &Filter, previous: Option<&Index>, on_entry: &mut dyn FnMut(&str, u64), cancel: Option<&AtomicBool>) -> io::Result<Self> {
        Self::scan_held(&Folder::open(root)?, filter, previous, on_entry, cancel)
    }

    /// Like [`Index::scan_with_progress_cancel`], of a folder already open.
    pub(crate) fn scan_held(root: &Folder, filter: &Filter, previous: Option<&Index>, on_entry: &mut dyn FnMut(&str, u64), cancel: Option<&AtomicBool>) -> io::Result<Self> {
        let mut buf = Vec::new();
        let mut hash = |_: &str, mut file: fs::File, size: u64| chunk::hash_and_chunk_file_in_cancel(&mut buf, &mut file, size, cancel);
        Self::walk(root, filter, previous, Some(&mut hash), &mut |_, dev| dev, on_entry, cancel).map(|(index, _)| index)
    }

    /// Like [`Index::scan`], reading each file through `open`, which is given
    /// its path and the file (useful in tests to verify that re-scanning an
    /// unchanged tree opens and reads zero files).
    pub fn scan_with<R: io::Read>(root: &Path, filter: &Filter, previous: Option<&Index>, open: impl FnMut(&str, fs::File) -> io::Result<R>) -> io::Result<Self> {
        Self::scan_with_dev(&Folder::open(root)?, filter, previous, open, |_, dev| dev)
    }

    /// Like [`Index::scan_with`], of a folder already open. `dev_of` is given
    /// a path and the device it is on, and says which one to take it as on.
    pub(crate) fn scan_with_dev<R: io::Read>(
        root: &Folder,
        filter: &Filter,
        previous: Option<&Index>,
        mut open: impl FnMut(&str, fs::File) -> io::Result<R>,
        mut dev_of: impl FnMut(&str, u64) -> u64,
    ) -> io::Result<Self> {
        let mut buf = Vec::new();
        let mut hash = |path: &str, file: fs::File, size: u64| hash_through(&mut open, path, file, size, &mut buf);
        Self::walk(root, filter, previous, Some(&mut hash), &mut dev_of, &mut |_, _| {}, None).map(|(index, _)| index)
    }

    /// Walk `root` by `stat` alone, reusing cached hashes and chunks from
    /// `previous` where `(size, mtime_ns, ctime_ns, ino)` match and leaving
    /// uncached regular files unhashed (their paths returned in the second
    /// value so the sender can hash only files that need comparison or delta
    /// negotiation and stream brand-new files in a single read pass).
    #[cfg(test)]
    pub(crate) fn scan_stat_with_progress(root: &Path, filter: &Filter, previous: Option<&Index>, on_entry: &mut dyn FnMut(&str, u64)) -> io::Result<(Self, HashSet<String>)> {
        Self::scan_stat_with_progress_cancel(&Folder::open(root)?, filter, previous, on_entry, None)
    }

    pub(crate) fn scan_stat_with_progress_cancel(
        root: &Folder,
        filter: &Filter,
        previous: Option<&Index>,
        on_entry: &mut dyn FnMut(&str, u64),
        cancel: Option<&AtomicBool>,
    ) -> io::Result<(Self, HashSet<String>)> {
        Self::walk(root, filter, previous, None, &mut |_, dev| dev, on_entry, cancel)
    }

    fn walk<'a>(
        root: &'a Folder,
        filter: &'a Filter,
        previous: Option<&'a Index>,
        hash: Option<HashFile<'a>>,
        dev_of: &'a mut dyn FnMut(&str, u64) -> u64,
        on_entry: &'a mut dyn FnMut(&str, u64),
        cancel: Option<&'a AtomicBool>,
    ) -> io::Result<(Self, HashSet<String>)> {
        let root_dev = dev_of("", Stat::of(root)?.dev());
        let mut scan = Scan { root, root_dev, filter, previous, hash, dev_of, on_entry, cancel, seen_inodes: HashMap::new(), unhashed: HashSet::new(), out: Self::default() };
        scan.tree()?;
        Ok((scan.out, scan.unhashed))
    }

    /// Summary of everything this scan passed over (counted, and up to
    /// [`MAX_SKIPPED_PATHS`] example paths per kind).
    pub fn skipped(&self) -> Skipped {
        let mut s = Skipped::default();
        for p in self.unread.keys() {
            s.unread.push(p.clone());
        }
        for p in &self.non_utf8 {
            s.non_utf8.push(p.clone());
        }
        for p in &self.special {
            s.special.push(p.clone());
        }
        for p in &self.mounts {
            s.mounts.push(p.clone());
        }
        s
    }

    /// What `root` has at `paths` alone (a scoped session's receiver: the
    /// entries a sender names, nothing else of a root that may be a whole
    /// home looked at), each as `scan` would have it: a file unchanged
    /// since `previous` not read again, folders and symlinks recorded as
    /// `scan` records them, anything that isn't there or is reached through
    /// a symlink left out (the receiver refuses to write there anyway), and
    /// anything that can't be read in `unread`.
    pub fn scan_paths(root: &Path, paths: &[String], previous: Option<&Index>) -> io::Result<Self> {
        let mut buf = Vec::new();
        let mut hash = |_: &str, mut file: fs::File, size: u64| chunk::hash_and_chunk_file_in(&mut buf, &mut file, size);
        Self::scan_named(&Folder::open(root)?, paths, previous, &mut hash)
    }

    /// Like [`Index::scan_paths`], of a folder already open and reading each
    /// file through `open`.
    pub(crate) fn scan_paths_with<R: io::Read>(root: &Folder, paths: &[String], previous: Option<&Index>, mut open: impl FnMut(&str, fs::File) -> io::Result<R>) -> io::Result<Self> {
        let mut buf = Vec::new();
        let mut hash = |path: &str, file: fs::File, size: u64| hash_through(&mut open, path, file, size, &mut buf);
        Self::scan_named(root, paths, previous, &mut hash)
    }

    fn scan_named(root: &Folder, paths: &[String], previous: Option<&Index>, hash: HashFile<'_>) -> io::Result<Self> {
        let (filter, mut near) = (Filter::default(), Near::new(root.clone()));
        let mut scan = Scan {
            root,
            root_dev: 0,
            filter: &filter,
            previous,
            hash: Some(hash),
            dev_of: &mut |_, dev| dev,
            on_entry: &mut |_, _| {},
            cancel: None,
            seen_inodes: HashMap::new(),
            unhashed: HashSet::new(),
            out: Self::default(),
        };
        for rel in paths {
            if validate_rel_path(rel).is_err() {
                continue;
            }
            let Ok((here, name)) = near.parent_of(rel) else { continue };
            match here.stat(name) {
                Ok(st) if st.is_dir() => {
                    scan.out.entries.insert(rel.clone(), entry_of(rel, EntryKind::Dir, &st));
                }
                Ok(st) if st.is_link() || st.is_file() => scan.take(&here, name, rel.clone(), &st)?,
                Ok(_) => {}
                Err(e) => scan.left_out(rel.clone(), &e),
            }
        }
        Ok(scan.out)
    }

    /// Deterministic 32-byte digest of the whole tree's synced state (paths,
    /// kinds, sizes, modes, and content hashes). Two indexes with the same
    /// `tree_hash` have identical trees, so a sync can finish in one round
    /// trip without exchanging a manifest.
    pub fn tree_hash(&self) -> [u8; 32] {
        let mut h = blake3::Hasher::new();
        h.update(b"olo-rex-sync-tree-v1");
        h.update(&(self.entries.len() as u64).to_le_bytes());
        for entry in self.entries.values() {
            h.update(&(entry.path.len() as u32).to_le_bytes());
            h.update(entry.path.as_bytes());
            match &entry.kind {
                EntryKind::File => {
                    h.update(&[0u8]);
                    h.update(&entry.size.to_le_bytes());
                    h.update(&entry.mode.to_le_bytes());
                    h.update(&entry.hash);
                }
                EntryKind::Dir => {
                    h.update(&[1u8]);
                    h.update(&final_dir_mode(entry.mode).to_le_bytes());
                }
                EntryKind::Symlink(target) => {
                    h.update(&[2u8]);
                    h.update(&(target.len() as u32).to_le_bytes());
                    h.update(target.as_bytes());
                }
                EntryKind::HardLink(target) => {
                    h.update(&[3u8]);
                    h.update(&(target.len() as u32).to_le_bytes());
                    h.update(target.as_bytes());
                }
            }
        }
        *h.finalize().as_bytes()
    }

    /// Count of regular-file entries.
    pub fn file_count(&self) -> u64 {
        self.entries.values().filter(|e| matches!(e.kind, EntryKind::File)).count() as u64
    }

    /// Compact binary encoding with magic, version, explicit lengths, and a
    /// trailing 16-byte BLAKE3 integrity tag.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64 + self.entries.len() * 64);
        self.encode_to(&mut out).expect("encoding into Vec cannot fail");
        out
    }

    /// Stream the binary encoding directly to `writer` with a trailing 16-byte
    /// BLAKE3 integrity tag, without buffering the whole index in memory.
    pub fn encode_to(&self, writer: impl Write) -> io::Result<()> {
        let mut hw = HashingWriter::new(writer);
        hw.write_all(MAGIC)?;
        hw.write_all(&FORMAT_VERSION.to_le_bytes())?;
        let count = u32::try_from(self.entries.len()).map_err(|_| invalid_data("too many entries in index"))?;
        hw.write_all(&count.to_le_bytes())?;

        for entry in self.entries.values() {
            write_str_to(&mut hw, &entry.path)?;
            let has_chunks = matches!(entry.kind, EntryKind::File) && !entry.chunks.is_empty();
            match &entry.kind {
                EntryKind::File => hw.write_all(&[if has_chunks { 4 } else { 0 }])?,
                EntryKind::Dir => hw.write_all(&[1])?,
                EntryKind::Symlink(target) => {
                    hw.write_all(&[2])?;
                    write_str_to(&mut hw, target)?;
                }
                EntryKind::HardLink(target) => {
                    hw.write_all(&[3])?;
                    write_str_to(&mut hw, target)?;
                }
            }
            hw.write_all(&entry.size.to_le_bytes())?;
            hw.write_all(&entry.mtime_ns.to_le_bytes())?;
            hw.write_all(&entry.ctime_ns.to_le_bytes())?;
            hw.write_all(&entry.ino.to_le_bytes())?;
            hw.write_all(&entry.mode.to_le_bytes())?;
            if matches!(entry.kind, EntryKind::File) {
                hw.write_all(&entry.hash)?;
                if has_chunks {
                    let chunk_count = u32::try_from(entry.chunks.len()).map_err(|_| invalid_data("too many chunks in entry"))?;
                    hw.write_all(&chunk_count.to_le_bytes())?;
                    for c in &entry.chunks {
                        hw.write_all(&c.len.to_le_bytes())?;
                        hw.write_all(&c.id)?;
                    }
                }
            }
        }

        let (mut inner, tag) = hw.finish();
        inner.write_all(&tag.as_bytes()[..TRAILER_LEN])?;
        inner.flush()
    }

    /// Decode an index produced by [`Index::encode`]. Any bad magic, unknown
    /// version, truncated buffer, bad checksum or malformed path returns an
    /// `io::Error` rather than panicking or over-allocating.
    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        Self::decode_from(bytes)
    }

    /// Stream-decode an index produced by [`Index::encode_to`] / [`Index::save`]
    /// without reading the whole file into memory first.
    pub fn decode_from(reader: impl Read) -> io::Result<Self> {
        let mut hr = HashingReader::new(reader);
        let magic = hr.read_array::<8>().map_err(|_| invalid_data("index too short"))?;
        if &magic != MAGIC {
            return Err(invalid_data("bad index magic"));
        }
        let version = hr.read_u32()?;
        if version != FORMAT_VERSION {
            return Err(invalid_data(format!("unsupported index version {version}")));
        }
        let count = hr.read_u32()? as usize;
        let mut entries = BTreeMap::new();
        let mut str_buf = Vec::new();
        for _ in 0..count {
            let path = hr.read_str(&mut str_buf)?;
            validate_rel_path(&path).map_err(|e| invalid_data(format!("invalid path: {e}")))?;
            let kind_tag = hr.read_u8()?;
            let (kind, has_chunks) = match kind_tag {
                0 => (EntryKind::File, false),
                4 => (EntryKind::File, true),
                1 => (EntryKind::Dir, false),
                2 => (EntryKind::Symlink(hr.read_str(&mut str_buf)?), false),
                3 => {
                    let target = hr.read_str(&mut str_buf)?;
                    validate_rel_path(&target).map_err(|e| invalid_data(format!("invalid hardlink target: {e}")))?;
                    (EntryKind::HardLink(target), false)
                }
                _ => return Err(invalid_data(format!("unknown entry kind {kind_tag}"))),
            };
            let size = hr.read_u64()?;
            let mtime_ns = hr.read_i64()?;
            let ctime_ns = hr.read_i64()?;
            let ino = hr.read_u64()?;
            let mode = hr.read_u32()?;
            let (hash, chunks) = match &kind {
                EntryKind::File => {
                    let hash = hr.read_array::<32>()?;
                    let chunks = if has_chunks {
                        let chunk_count = hr.read_u32()? as usize;
                        // Bound initial capacity so a corrupt header cannot force a huge allocation before EOF.
                        let mut chunks = Vec::with_capacity(chunk_count.min(4096));
                        for _ in 0..chunk_count {
                            let len = hr.read_u32()?;
                            let id: ChunkId = hr.read_array::<16>()?;
                            chunks.push(ChunkRef { len, id });
                        }
                        chunks.shrink_to_fit();
                        chunks
                    } else {
                        Vec::new()
                    };
                    (hash, chunks)
                }
                EntryKind::Dir | EntryKind::HardLink(_) => ([0u8; 32], Vec::new()),
                EntryKind::Symlink(target) => (*blake3::hash(target.as_bytes()).as_bytes(), Vec::new()),
            };
            entries.insert(path.clone(), Entry { path, kind, size, mtime_ns, ctime_ns, ino, mode, hash, chunks });
        }

        let (mut inner, expected) = hr.finish();
        let mut trailer = [0u8; TRAILER_LEN];
        inner.read_exact(&mut trailer).map_err(|_| invalid_data("truncated index trailer"))?;
        if expected.as_bytes()[..TRAILER_LEN] != trailer {
            return Err(invalid_data("index checksum mismatch"));
        }
        let mut extra = [0u8; 1];
        if inner.read(&mut extra)? != 0 {
            return Err(invalid_data("trailing bytes in index"));
        }
        Ok(Self { entries, ..Self::default() })
    }

    /// Write the encoded index atomically to `path` (streamed through a
    /// `BufWriter` to a temporary sibling file, then renamed into place).
    pub fn save(&self, path: &Path) -> io::Result<()> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let pid = std::process::id();
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("index");
        let tmp_name = format!(".{file_name}.tmp.{pid}.{seq}");
        let tmp_path = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.join(tmp_name),
            _ => Path::new(&tmp_name).to_path_buf(),
        };
        let res = (|| -> io::Result<()> {
            let f = fs::OpenOptions::new().write(true).create_new(true).open(&tmp_path)?;
            let mut w = BufWriter::with_capacity(INDEX_IO_BUF, f);
            self.encode_to(&mut w)?;
            w.flush()?;
            drop(w);
            fs::rename(&tmp_path, path)?;
            Ok(())
        })();
        if res.is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
        res
    }

    /// Load and decode an index previously saved with [`Index::save`],
    /// streaming through a `BufReader`.
    pub fn load(path: &Path) -> io::Result<Self> {
        let f = fs::File::open(path)?;
        let r = BufReader::with_capacity(INDEX_IO_BUF, f);
        Self::decode_from(r)
    }
}

/// How many folders on the way down a scan keeps open. In a tree deeper than
/// this, those nearest the root are let go and opened again when the scan
/// comes back up to them, so no depth uses up the files this program may have
/// open.
const MOST_HELD: usize = 32;

/// Gives the hash and chunks of a file, from its path, the file and its size.
type HashFile<'a> = &'a mut dyn FnMut(&str, fs::File, u64) -> io::Result<chunk::FileDigest>;

/// Hashes what `open` reads from `file`.
fn hash_through<R: io::Read>(open: &mut impl FnMut(&str, fs::File) -> io::Result<R>, path: &str, file: fs::File, size: u64, buf: &mut Vec<u8>) -> io::Result<chunk::FileDigest> {
    let read = open(path, file)?;
    if size >= chunk::CHUNK_MIN_SIZE { chunk::hash_and_chunk_in(buf, read) } else { chunk::hash_only_in(buf, read) }
}

/// The path of `name` in the folder at `folder` (empty for the root).
fn joined(folder: &str, name: &str) -> String {
    if folder.is_empty() { name.to_owned() } else { format!("{folder}/{name}") }
}

/// The entry for what `st` says is at `path`, without what only reading it
/// tells.
pub(crate) fn entry_of(path: &str, kind: EntryKind, st: &Stat) -> Entry {
    let mode = if kind == EntryKind::Dir { final_dir_mode(st.mode()) } else { st.mode() & 0o777 };
    Entry { path: path.to_owned(), kind, size: 0, mtime_ns: st.mtime_ns(), ctime_ns: st.ctime_ns(), ino: st.ino(), mode, hash: [0u8; 32], chunks: Vec::new() }
}

/// One walk of a tree from its root, which is held open. Each folder is
/// reached from the one before it and its files are read from it directly
/// ([`Folder`]). A folder swapped for a link during the walk therefore leads
/// nowhere else.
struct Scan<'a> {
    root: &'a Folder,
    root_dev: u64,
    filter: &'a Filter,
    previous: Option<&'a Index>,
    /// `None` looks no further than `stat`, and puts the files that would
    /// have been read in `unhashed`.
    hash: Option<HashFile<'a>>,
    dev_of: &'a mut dyn FnMut(&str, u64) -> u64,
    on_entry: &'a mut dyn FnMut(&str, u64),
    cancel: Option<&'a AtomicBool>,
    seen_inodes: HashMap<(u64, u64), String>,
    unhashed: HashSet<String>,
    out: Index,
}

/// A folder a [`Scan`] is in.
struct Level {
    path: String,
    /// The names in it that are still to be looked at.
    names: std::vec::IntoIter<String>,
    /// The folder, unless it was let go ([`MOST_HELD`]).
    held: Option<Folder>,
}

impl Scan<'_> {
    fn go_on(&self) -> io::Result<()> {
        if self.cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "stopped"));
        }
        Ok(())
    }

    /// Notes why `rel` isn't in the index. (A tree is read while it changes.
    /// What is gone by the time it is read was never there to send. What
    /// can't be read is named, and the rest goes on.)
    fn left_out(&mut self, rel: String, e: &io::Error) {
        if e.kind() != io::ErrorKind::NotFound {
            self.out.unread.insert(rel, e.to_string());
        }
    }

    /// Takes in everything below the root, depth first and in order.
    fn tree(&mut self) -> io::Result<()> {
        self.go_on()?;
        let root = self.root;
        let names = self.names(root, "")?;
        // (A folder that was deleted lists nothing. That isn't a folder
        // emptied, which a mirror would make the other side.)
        if names.is_empty() && Stat::of(root)?.is_gone() {
            return Err(io::Error::from_raw_os_error(libc::ENOENT));
        }
        let mut levels = vec![Level { path: String::new(), names: names.into_iter(), held: Some(root.clone()) }];
        while let Some(level) = levels.last_mut() {
            self.go_on()?;
            let Some(name) = level.names.next() else {
                levels.pop();
                continue;
            };
            let here = match level.held.take() {
                Some(here) => here,
                None => match root.below(&level.path) {
                    Ok(here) => here,
                    Err(e) => {
                        self.left_out(std::mem::take(&mut level.path), &e);
                        levels.pop();
                        continue;
                    }
                },
            };
            let here = &*level.held.insert(here);
            let rel = joined(&level.path, &name);
            // (No program can open a path as long as this, and the wire
            // carries none longer.)
            if rel.len() >= libc::PATH_MAX as usize {
                self.left_out(rel, &io::Error::from_raw_os_error(libc::ENAMETOOLONG));
                continue;
            }
            let st = match here.stat(&name) {
                Ok(st) => st,
                Err(e) => {
                    self.left_out(rel, &e);
                    continue;
                }
            };
            if !st.is_dir() {
                if !self.filter.matches_entry(&rel) {
                    continue;
                }
                if st.is_link() || st.is_file() {
                    self.take(here, &name, rel, &st)?;
                } else {
                    // Special files (sockets, FIFOs, devices): recorded, never silently dropped.
                    self.out.special.push(rel);
                }
                continue;
            }
            if !self.filter.allow_dir(&rel) {
                continue;
            }
            // One filesystem: never descend into a mount on another device.
            if (self.dev_of)(&rel, st.dev()) != self.root_dev {
                self.out.mounts.push(rel);
                continue;
            }
            self.out.entries.insert(rel.clone(), entry_of(&rel, EntryKind::Dir, &st));
            let inner = match here.folder(&name) {
                Ok(inner) => inner,
                Err(e) => {
                    self.left_out(rel, &e);
                    continue;
                }
            };
            let names = self.names(&inner, &rel)?;
            levels.push(Level { path: rel, names: names.into_iter(), held: Some(inner) });
            // (Never the root, which has no path to open it by. It is held
            // for the whole walk anyway.)
            if let Some(far) = levels.len().checked_sub(MOST_HELD + 1)
                && far > 0
            {
                levels[far].held = None;
            }
        }
        Ok(())
    }

    /// The names in `folder` (at `path`) in order. Those that can't be sent
    /// are noted instead.
    fn names(&mut self, folder: &Folder, path: &str) -> io::Result<Vec<String>> {
        let listing = match folder.names() {
            Ok(listing) => listing,
            Err(e) if path.is_empty() => return Err(e),
            Err(e) => {
                self.left_out(path.to_owned(), &e);
                return Ok(Vec::new());
            }
        };
        let (mut names, mut non_utf8) = (Vec::new(), Vec::new());
        for name in listing {
            self.go_on()?;
            match name.map(OsString::into_string) {
                Ok(Ok(name)) if is_part_name(&name) => {
                    let rel = joined(path, &name);
                    if self.filter.matches_entry(&rel) {
                        self.out.unread.insert(rel, "reserved partial-transfer name".into());
                    }
                }
                Ok(Ok(name)) => names.push(name),
                Ok(Err(name)) => {
                    let rel = joined(path, &name.to_string_lossy());
                    if self.filter.only.is_empty() && !self.filter.is_excluded(&rel) {
                        non_utf8.push(rel);
                    }
                }
                Err(e) => {
                    let at = if path.is_empty() { "." } else { path };
                    self.out.unread.entry(at.to_owned()).or_insert_with(|| format!("reading folder: {e}"));
                }
            }
        }
        non_utf8.sort();
        self.out.non_utf8.append(&mut non_utf8);
        names.sort();
        Ok(names)
    }

    /// Takes in the link or file `name` of the folder `here`. Its path is
    /// `rel`.
    fn take(&mut self, here: &Folder, name: &str, rel: String, st: &Stat) -> io::Result<()> {
        if st.is_link() {
            match here.link(name).map(OsString::into_string) {
                Ok(Ok(target)) => {
                    let (size, hash) = (target.len() as u64, *blake3::hash(target.as_bytes()).as_bytes());
                    let entry = Entry { size, hash, ..entry_of(&rel, EntryKind::Symlink(target), st) };
                    self.out.entries.insert(rel, entry);
                }
                Ok(Err(_)) => {
                    self.out.unread.insert(rel, "its target isn't UTF-8".into());
                }
                Err(e) => self.left_out(rel, &e),
            }
            return Ok(());
        }
        if st.has_twins()
            && let Some(first) = self.seen_inodes.get(&st.id())
        {
            let entry = entry_of(&rel, EntryKind::HardLink(first.clone()), st);
            self.out.entries.insert(rel, entry);
            return Ok(());
        }
        let stamp = (st.size(), st.mtime_ns(), st.ctime_ns(), st.ino());
        let known = self.previous.and_then(|index| index.entries.get(&rel)).filter(|e| e.kind == EntryKind::File && (e.size, e.mtime_ns, e.ctime_ns, e.ino) == stamp);
        let (size, hash, chunks) = if let Some(known) = known {
            (known.size, known.hash, known.chunks.clone())
        } else if let Some(hash) = &mut self.hash {
            match here.file(name).and_then(|file| hash(&rel, file, st.size())) {
                Ok(digest) => (digest.size, digest.hash, digest.chunks),
                Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => return Err(e),
                Err(e) => {
                    self.left_out(rel, &e);
                    return Ok(());
                }
            }
        } else {
            self.unhashed.insert(rel.clone());
            (st.size(), [0u8; 32], Vec::new())
        };
        if st.has_twins() {
            self.seen_inodes.insert(st.id(), rel.clone());
        }
        (self.on_entry)(&rel, size);
        let entry = Entry { size, hash, chunks, ..entry_of(&rel, EntryKind::File, st) };
        self.out.entries.insert(rel, entry);
        Ok(())
    }
}

/// A folder's working mode while the receiver is writing into it: its owner
/// can always read, write and enter it (`| 0o700`), before the end of the
/// session sets it back to [`final_dir_mode`].
pub fn dir_mode(mode: u32) -> u32 {
    (mode & 0o3777) | 0o700
}

/// A folder's final mode: keeps setgid (`0o2000`), sticky (`0o1000`) and
/// `rwx` bits (`0o777`), never setuid (`0o4000`).
pub fn final_dir_mode(mode: u32) -> u32 {
    mode & 0o3777
}

fn write_str_to(w: &mut impl Write, s: &str) -> io::Result<()> {
    let len = u32::try_from(s.len()).map_err(|_| invalid_data("string too long for index"))?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(s.as_bytes())
}

fn invalid_data(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

struct HashingWriter<W> {
    inner: W,
    hasher: blake3::Hasher,
}

impl<W: Write> HashingWriter<W> {
    fn new(inner: W) -> Self {
        Self { inner, hasher: blake3::Hasher::new() }
    }

    fn finish(self) -> (W, blake3::Hash) {
        (self.inner, self.hasher.finalize())
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

struct HashingReader<R> {
    inner: R,
    hasher: blake3::Hasher,
}

impl<R: Read> HashingReader<R> {
    fn new(inner: R) -> Self {
        Self { inner, hasher: blake3::Hasher::new() }
    }

    fn finish(self) -> (R, blake3::Hash) {
        (self.inner, self.hasher.finalize())
    }

    fn read_exact_hashed(&mut self, buf: &mut [u8]) -> io::Result<()> {
        self.inner.read_exact(buf).map_err(|_| invalid_data("unexpected end of index"))?;
        self.hasher.update(buf);
        Ok(())
    }

    fn read_u8(&mut self) -> io::Result<u8> {
        let mut b = [0u8; 1];
        self.read_exact_hashed(&mut b)?;
        Ok(b[0])
    }

    fn read_u32(&mut self) -> io::Result<u32> {
        let mut b = [0u8; 4];
        self.read_exact_hashed(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    fn read_u64(&mut self) -> io::Result<u64> {
        let mut b = [0u8; 8];
        self.read_exact_hashed(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    fn read_i64(&mut self) -> io::Result<i64> {
        let mut b = [0u8; 8];
        self.read_exact_hashed(&mut b)?;
        Ok(i64::from_le_bytes(b))
    }

    fn read_array<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        let mut b = [0u8; N];
        self.read_exact_hashed(&mut b)?;
        Ok(b)
    }

    fn read_str(&mut self, scratch: &mut Vec<u8>) -> io::Result<String> {
        let len = self.read_u32()? as usize;
        if len > MAX_INDEX_STR_LEN {
            return Err(invalid_data("string exceeds index limit"));
        }
        scratch.resize(len, 0);
        self.read_exact_hashed(&mut scratch[..len])?;
        let s = std::str::from_utf8(&scratch[..len]).map_err(|_| invalid_data("invalid UTF-8 in index"))?;
        Ok(s.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Exact names: those files and the folders on their way, nothing a
    /// pattern would have taken with them.
    #[test]
    fn only_takes_the_named_files() {
        let f = Filter { only: vec!["a*b".into(), "deep/in/it.txt".into()], ..Filter::default() };
        assert!(f.matches_entry("a*b") && !f.matches_entry("axb") && f.matches_entry("deep/in/it.txt") && !f.matches_entry("deep/in/other.txt"));
        assert!(f.allow_dir("deep") && f.allow_dir("deep/in") && !f.allow_dir("de") && !f.allow_dir("other"));
    }

    #[test]
    fn unchanged_tree_reads_zero_files() {
        let scratch_dir = crate::scratch_dirs();
        let root = scratch_dir("zero-reads");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("a.txt"), b"hello world").unwrap();
        fs::write(root.join("sub/b.bin"), vec![42u8; 100_000]).unwrap();
        symlink("a.txt", root.join("link")).unwrap();

        let first_reads = AtomicUsize::new(0);
        let idx1 = Index::scan_with(&root, &Filter::all(), None, |_, file| {
            first_reads.fetch_add(1, Ordering::Relaxed);
            Ok(file)
        })
        .unwrap();
        assert_eq!(first_reads.load(Ordering::Relaxed), 2);
        assert_eq!(idx1.entries.len(), 4); // a.txt, link, sub, sub/b.bin
        assert_eq!(idx1.entries["link"].kind, EntryKind::Symlink("a.txt".into()));

        let second_reads = AtomicUsize::new(0);
        let idx2 = Index::scan_with(&root, &Filter::all(), Some(&idx1), |_, file| {
            second_reads.fetch_add(1, Ordering::Relaxed);
            Ok(file)
        })
        .unwrap();
        assert_eq!(second_reads.load(Ordering::Relaxed), 0);
        assert_eq!(idx1, idx2);
    }

    #[test]
    fn symlinks_are_never_followed() {
        let scratch_dir = crate::scratch_dirs();
        let root = scratch_dir("no-follow");
        let outside = scratch_dir("outside");
        fs::write(outside.join("secret.txt"), b"do not read").unwrap();
        symlink(&outside, root.join("escape_dir")).unwrap();
        symlink(outside.join("secret.txt"), root.join("escape_file")).unwrap();

        let idx = Index::scan(&root, &Filter::all(), None).unwrap();
        assert_eq!(idx.entries.len(), 2);
        assert!(matches!(idx.entries["escape_dir"].kind, EntryKind::Symlink(_)));
        assert!(matches!(idx.entries["escape_file"].kind, EntryKind::Symlink(_)));
    }

    /// A scan keeps only some folders open at once. In a tree deeper than that
    /// it still finds what comes after each folder in the one above it.
    #[test]
    fn a_tree_deeper_than_is_kept_open_is_read_whole() {
        let scratch_dir = crate::scratch_dirs();
        let root = scratch_dir("deep");
        let deep = MOST_HELD + 8;
        let mut at = root.clone();
        for _ in 0..deep {
            fs::write(at.join("z"), b"after the folder").unwrap();
            at.push("d");
            fs::create_dir(&at).unwrap();
        }
        let index = Index::scan(&root, &Filter::all(), None).unwrap();
        assert!(index.unread.is_empty(), "{:?}", index.unread);
        assert_eq!((index.file_count(), index.entries.len()), (deep as u64, 2 * deep));
    }

    #[test]
    fn encode_decode_round_trip_and_damage_refused() {
        let scratch_dir = crate::scratch_dirs();
        let root = scratch_dir("codec");
        fs::create_dir_all(root.join("dir")).unwrap();
        fs::write(root.join("dir/file.txt"), b"some data here").unwrap();
        symlink("dir/file.txt", root.join("sym")).unwrap();

        let idx = Index::scan(&root, &Filter::all(), None).unwrap();
        let encoded = idx.encode();
        let decoded = Index::decode(&encoded).unwrap();
        assert_eq!(idx, decoded);

        // Save/load atomic round trip.
        let cache = root.join("cache/index.bin");
        idx.save(&cache).unwrap();
        assert_eq!(Index::load(&cache).unwrap(), idx);

        // Damaged magic.
        let mut bad = encoded.clone();
        bad[0] ^= 0xff;
        assert!(Index::decode(&bad).is_err());

        // Old/wrong version.
        let mut bad = encoded.clone();
        bad[8] = 99;
        assert!(Index::decode(&bad).is_err());

        // Truncated.
        assert!(Index::decode(&encoded[..encoded.len() - 1]).is_err());
        assert!(Index::decode(&encoded[..10]).is_err());

        // Flipped bit in body.
        let mut bad = encoded.clone();
        bad[20] ^= 1;
        assert!(Index::decode(&bad).is_err());
    }

    #[test]
    fn filter_exclude_include_and_shallow() {
        let f = Filter { recursive: true, exclude: vec![".git".into(), "*.tmp".into(), "sub/skip.txt".into()], include: vec!["*.rs".into(), "*.txt".into()], only: vec![] };
        assert!(!f.allow_dir(".git"));
        assert!(!f.allow_dir("a/.git"));
        assert!(f.allow_dir("src"));
        assert!(f.matches_entry("src/main.rs"));
        assert!(!f.matches_entry("src/main.tmp"));
        assert!(!f.matches_entry("sub/skip.txt"));
        assert!(f.matches_entry("sub/keep.txt"));
        assert!(!f.matches_entry("bin/app"));

        let s = Filter::shallow();
        assert!(!s.allow_dir("sub"));
        assert!(s.matches_entry("top.txt"));
    }

    /// Item 2: root-anchored patterns starting with `/` match only from the
    /// root, while patterns without `/` match any component and patterns with
    /// `/` inside match the whole relative path.
    #[test]
    fn root_anchored_excludes_match_only_from_root() {
        let f = Filter { exclude: vec!["/.cache".into(), "/*.log".into(), "build/out".into(), "*.tmp".into()], ..Filter::default() };
        assert!(!f.allow_dir(".cache"));
        assert!(!f.matches_entry(".cache/data"));
        assert!(!f.matches_entry(".cache/sub/data"));
        assert!(f.allow_dir("proj/.cache"));
        assert!(f.matches_entry("proj/.cache/data"));
        assert!(!f.matches_entry("root.log"));
        assert!(f.matches_entry("proj/app.log"));
        assert!(!f.allow_dir("build/out"));
        assert!(f.allow_dir("nested/build/out"));
        assert!(!f.matches_entry("a.tmp"));
        assert!(!f.matches_entry("proj/b.tmp"));

        let scratch_dir = crate::scratch_dirs();
        let root = scratch_dir("anchored-exclude");
        fs::create_dir_all(root.join(".cache/sub")).unwrap();
        fs::create_dir_all(root.join("proj/.cache")).unwrap();
        fs::write(root.join(".cache/sub/x"), b"skip").unwrap();
        fs::write(root.join("proj/.cache/keep"), b"keep").unwrap();
        fs::write(root.join("root.log"), b"skip").unwrap();
        fs::write(root.join("proj/app.log"), b"keep").unwrap();

        let idx = Index::scan(&root, &f, None).unwrap();
        assert!(!idx.entries.contains_key(".cache"));
        assert!(!idx.entries.contains_key(".cache/sub/x"));
        assert!(!idx.entries.contains_key("root.log"));
        assert!(idx.entries.contains_key("proj/.cache/keep"));
        assert!(idx.entries.contains_key("proj/app.log"));
    }

    /// Item 4b + Item 5: hard links encode/decode cleanly and fixed-length
    /// `.olo-sync-part-<hash>` files are skipped by `Index::scan` and refused
    /// by `validate_rel_path`.
    #[test]
    fn hardlinks_roundtrip_in_index_and_part_files_skipped() {
        let scratch_dir = crate::scratch_dirs();
        let root = scratch_dir("hl-part-idx");
        fs::write(root.join("a.txt"), b"shared bytes").unwrap();
        fs::hard_link(root.join("a.txt"), root.join("b.txt")).unwrap();
        fs::write(root.join(format!("{PART_PREFIX}0123456789abcdef")), b"temp").unwrap();
        fs::write(root.join(format!("legacy{PART_SUFFIX}")), b"temp").unwrap();

        let idx = Index::scan(&root, &Filter::all(), None).unwrap();
        assert_eq!(idx.entries.len(), 2);
        assert_eq!(idx.entries["a.txt"].kind, EntryKind::File);
        assert_eq!(idx.entries["b.txt"].kind, EntryKind::HardLink("a.txt".into()));
        // Reserved part names are excluded from entries AND recorded in `unread`
        // so destructive moves never silently delete them.
        assert_eq!(idx.unread.len(), 2);
        assert!(idx.unread.contains_key(&format!("{PART_PREFIX}0123456789abcdef")));
        assert!(idx.unread.contains_key(&format!("legacy{PART_SUFFIX}")));

        let (lazy_idx, _unhashed) = Index::scan_stat_with_progress(&root, &Filter::all(), None, &mut |_, _| {}).unwrap();
        assert_eq!(lazy_idx.unread.len(), 2);

        let decoded = Index::decode(&idx.encode()).unwrap();
        assert_eq!(idx.entries, decoded.entries);
        assert!(validate_rel_path(&format!("{PART_PREFIX}0123456789abcdef")).is_err());
        assert!(validate_rel_path(&format!("sub/{PART_PREFIX}deadbeef")).is_err());

        // Scoped single-file filter ignores unrelated part files and non-UTF-8 siblings.
        use std::os::unix::ffi::OsStrExt;
        let bad_name = std::ffi::OsStr::from_bytes(b"sibling-\xff.txt");
        fs::write(root.join(bad_name), b"x").unwrap();
        let scoped_filter = Filter { only: vec!["a.txt".into()], ..Default::default() };
        let scoped_eager = Index::scan(&root, &scoped_filter, None).unwrap();
        assert!(scoped_eager.skipped().is_empty(), "scoped eager scan must ignore unrelated siblings: {:?}", scoped_eager.skipped());
        let (scoped_lazy, _) = Index::scan_stat_with_progress(&root, &scoped_filter, None, &mut |_, _| {}).unwrap();
        assert!(scoped_lazy.skipped().is_empty(), "scoped lazy scan must ignore unrelated siblings: {:?}", scoped_lazy.skipped());

        // Cancellable scan aborts immediately when cancel flag is set.
        let cancel = AtomicBool::new(true);
        let err = Index::scan_with_progress_cancel(&root, &Filter::all(), None, &mut |_, _| {}, Some(&cancel)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);

        // Skipped::total saturates instead of overflowing/wrapping to zero.
        let overflow =
            Skipped { unread: SkippedKind { count: u64::MAX, paths: vec![] }, non_utf8: SkippedKind { count: 1, paths: vec![] }, special: SkippedKind::default(), mounts: SkippedKind::default() };
        assert_eq!(overflow.total(), u64::MAX);
        assert!(!overflow.is_empty());
    }

    #[test]
    fn small_files_omit_chunks_and_large_files_keep_them() {
        let scratch_dir = crate::scratch_dirs();
        let root = scratch_dir("chunk-threshold");
        fs::write(root.join("small.txt"), b"tiny file").unwrap();
        fs::write(root.join("large.bin"), vec![0x5Au8; chunk::CHUNK_MIN_SIZE as usize + 1024]).unwrap();

        let idx = Index::scan(&root, &Filter::all(), None).unwrap();
        assert!(idx.entries["small.txt"].chunks.is_empty());
        assert_eq!(idx.entries["small.txt"].chunks.capacity(), 0);
        assert!(!idx.entries["large.bin"].chunks.is_empty());

        let cache = root.join("index.cache");
        idx.save(&cache).unwrap();
        let loaded = Index::load(&cache).unwrap();
        assert_eq!(loaded, idx);
        assert!(loaded.entries["small.txt"].chunks.is_empty());
        assert_eq!(loaded.entries["small.txt"].chunks.capacity(), 0);
        assert!(!loaded.entries["large.bin"].chunks.is_empty());

        // Trailing byte after checksum trailer must be rejected by streaming decode.
        let mut with_extra = idx.encode();
        with_extra.push(0);
        assert!(Index::decode(&with_extra).is_err());

        // Old version 1 header must be rejected cleanly.
        let mut old_ver = idx.encode();
        old_ver[8..12].copy_from_slice(&1u32.to_le_bytes());
        assert!(Index::decode(&old_ver).is_err());
    }

    fn read_proc_mem_kib(key: &str) -> Option<u64> {
        let status = fs::read_to_string("/proc/self/status").ok()?;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix(key) {
                return rest.split_whitespace().next()?.parse().ok();
            }
        }
        None
    }

    /// Peak memory (`VmHWM`) and cache size for scanning, saving, and loading an
    /// index of 200,000 small files plus a few multi-MiB files.
    #[test]
    #[ignore = "a measurement, run by hand"]
    fn index_bench_200k_memory() {
        let scratch = crate::test_dir::new("index-bench-");
        let base = scratch.path();
        let tree = base.join("tree");
        let cache = base.join("index.cache");
        {
            fs::create_dir_all(&tree).unwrap();
            for d in 0..200 {
                let dir = tree.join(format!("d{d:03}"));
                fs::create_dir_all(&dir).unwrap();
                for f in 0..1000 {
                    fs::write(dir.join(format!("f{f:04}.txt")), format!("dir {d} file {f} small payload\n")).unwrap();
                }
            }
            fs::create_dir_all(tree.join("large")).unwrap();
            let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
            let mut next = || {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x
            };
            for i in 0..5 {
                let mut buf = vec![0u8; 4 << 20];
                for chunk in buf.chunks_mut(8) {
                    let v = next().to_le_bytes();
                    chunk.copy_from_slice(&v[..chunk.len()]);
                }
                fs::write(tree.join(format!("large/big_{i}.bin")), &buf).unwrap();
            }
        }

        let t0 = std::time::Instant::now();
        let idx = Index::scan(&tree, &Filter::all(), None).unwrap();
        let scan_s = t0.elapsed().as_secs_f64();
        let rss_after_scan = read_proc_mem_kib("VmRSS:").unwrap_or(0);
        let hwm_after_scan = read_proc_mem_kib("VmHWM:").unwrap_or(0);

        let t1 = std::time::Instant::now();
        idx.save(&cache).unwrap();
        let save_s = t1.elapsed().as_secs_f64();
        let cache_bytes = fs::metadata(&cache).unwrap().len();
        let hwm_after_save = read_proc_mem_kib("VmHWM:").unwrap_or(0);

        let entries_count = idx.entries.len();
        drop(idx);

        let t2 = std::time::Instant::now();
        let loaded = Index::load(&cache).unwrap();
        let load_s = t2.elapsed().as_secs_f64();
        assert_eq!(loaded.entries.len(), entries_count);
        let rss_after_load = read_proc_mem_kib("VmRSS:").unwrap_or(0);
        let hwm_final = read_proc_mem_kib("VmHWM:").unwrap_or(0);

        println!(
            "entries={entries_count} cache={:.2} MiB scan={scan_s:.2}s save={save_s:.2}s load={load_s:.2}s | VmRSS scan={:.1} MiB load={:.1} MiB | VmHWM scan={:.1} MiB save={:.1} MiB final={:.1} MiB",
            cache_bytes as f64 / (1 << 20) as f64,
            rss_after_scan as f64 / 1024.0,
            rss_after_load as f64 / 1024.0,
            hwm_after_scan as f64 / 1024.0,
            hwm_after_save as f64 / 1024.0,
            hwm_final as f64 / 1024.0,
        );
    }
}
