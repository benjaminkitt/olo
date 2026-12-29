//! On-disk `.olof` frame segment codec (`OLOFRM1\n`).
//!
//! A segment is `MAGIC`, then records: a little-endian u32 length and
//! that many bytes: when (u64 ms), the frame's width and height (u32),
//! whether it is a keyframe (u8), its tile count (u32), and each tile's
//! x, y, width, height (u16) and compressed length (u32) before its bytes.

use std::{
    collections::{HashMap, HashSet},
    io::{Read, Seek, SeekFrom, Write},
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::{MAX_RECORD_BYTES, canonical_grid_count, checked_local_frame_bytes, decode_zstd_exact_into, encode_zstd_bounded_into, validate_canonical_tile};

#[cfg(target_os = "linux")]
const O_NONBLOCK_FLAG: i32 = 0x800;
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const O_NOFOLLOW_FLAG: i32 = 0x10000;
#[cfg(all(target_os = "linux", not(target_arch = "aarch64")))]
const O_NOFOLLOW_FLAG: i32 = 0x20000;
#[cfg(target_os = "linux")]
const O_CLOEXEC_FLAG: i32 = 0x80000;

/// Open `path` read-only without blocking on FIFOs or following symlinks,
/// verifying via `fstat` that the opened descriptor is a regular file.
fn open_regular_ro(path: &Path) -> Option<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(target_os = "linux")]
    opts.custom_flags(O_NONBLOCK_FLAG | O_NOFOLLOW_FLAG | O_CLOEXEC_FLAG);
    let file = opts.open(path).ok()?;
    if !file.metadata().ok()?.file_type().is_file() {
        return None;
    }
    Some(file)
}

const MAGIC: &[u8; 8] = b"OLOFRM1\n";
pub(crate) const TILE: usize = 64;
const KEY_EVERY: Duration = Duration::from_secs(30);
const SEGMENT_MS: u64 = 5 * 60 * 1000;
const RECORD_HEADER_BYTES: usize = 21;

/// A whole frame: its size and RGBA rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

impl Frame {
    /// One of the screen's pictures (`ImageFormat::Rgba`): width, height,
    /// then the rows.
    pub fn decode_rgba(bytes: &[u8]) -> Option<Frame> {
        let width = u32::from_le_bytes(bytes.get(0..4)?.try_into().ok()?) as usize;
        let height = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?) as usize;
        let pixel_bytes = checked_local_frame_bytes(width, height).ok()?;
        let end = 8usize.checked_add(pixel_bytes)?;
        let rgba = bytes.get(8..end)?.to_vec();
        Some(Frame { width, height, rgba })
    }

    /// The tiles where `self` differs from `before` (all of them when it
    /// is None or another size), as (x, y, w, h).
    pub fn changed(&self, before: Option<&Frame>) -> Vec<(usize, usize, usize, usize)> {
        let same_size = before.is_some_and(|b| b.width == self.width && b.height == self.height);
        let mut out = Vec::new();
        for ty in (0..self.height).step_by(TILE) {
            for tx in (0..self.width).step_by(TILE) {
                let (w, h) = (TILE.min(self.width - tx), TILE.min(self.height - ty));
                let differs = !same_size
                    || (ty..ty + h).any(|y| {
                        let row = (y * self.width + tx) * 4;
                        self.rgba[row..row + w * 4] != before.unwrap().rgba[row..row + w * 4]
                    });
                if differs {
                    out.push((tx, ty, w, h));
                }
            }
        }
        out
    }

    /// Append the RGBA pixels of tile `(x, y, w, h)` directly into `out` without allocating per tile.
    pub fn copy_tile_into(&self, (x, y, w, h): (usize, usize, usize, usize), out: &mut Vec<u8>) {
        out.reserve(w * h * 4);
        for row in y..y + h {
            let at = (row * self.width + x) * 4;
            out.extend_from_slice(&self.rgba[at..at + w * 4]);
        }
    }

    /// Copy the RGBA pixels of tile `(x, y, w, h)` into a contiguous buffer.
    pub fn tile(&self, rect: (usize, usize, usize, usize)) -> Vec<u8> {
        let mut out = Vec::with_capacity(rect.2 * rect.3 * 4);
        self.copy_tile_into(rect, &mut out);
        out
    }

    /// Copy contiguous RGBA `pixels` into tile `(x, y, w, h)` of `self`.
    pub fn put_tile(&mut self, (x, y, w, h): (usize, usize, usize, usize), pixels: &[u8]) {
        for (i, row) in (y..y + h).enumerate() {
            let at = (row * self.width + x) * 4;
            if let (Some(dst), Some(src)) = (self.rgba.get_mut(at..at + w * 4), pixels.get(i * w * 4..(i + 1) * w * 4)) {
                dst.copy_from_slice(src);
            }
        }
    }
}

/// One frame record in a segment, as the index has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub at: u64,
    pub key: bool,
    offset: u64,
}

/// A segment's file and its frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub path: PathBuf,
    pub frames: Vec<Entry>,
}

/// A lightweight timestamp + keyframe mark for wire transport and scrubber UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameMark {
    pub at: u64,
    pub key: bool,
}

/// Source-neutral index of recorded frame timestamps and the screen's last size.
///
/// Local sources build this from [`Segment`]s; remote sources receive it over
/// the wire without exposing local filesystem paths or byte offsets.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameIndex {
    /// Sorted oldest-first.
    pub frames: Vec<FrameMark>,
    /// The size of the screen's last picture.
    pub last_size: Option<(usize, usize)>,
}

impl FrameIndex {
    pub fn from_segments(segments: &[Segment]) -> FrameIndex {
        let total: usize = segments.iter().map(|s| s.frames.len()).sum();
        let mut frames = Vec::with_capacity(total);
        for seg in segments {
            for e in &seg.frames {
                frames.push(FrameMark { at: e.at, key: e.key });
            }
        }
        FrameIndex { frames, last_size: last_size(segments) }
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn first(&self) -> Option<u64> {
        self.frames.first().map(|f| f.at)
    }

    pub fn last(&self) -> Option<u64> {
        self.frames.last().map(|f| f.at)
    }

    pub fn bounds(&self) -> Option<(u64, u64)> {
        Some((self.first()?, self.last()?))
    }

    /// The time of the frame showing the screen at `t` (frames are in time order).
    pub fn frame_time(&self, t: u64) -> Option<u64> {
        let i = self.frames.partition_point(|f| f.at <= t);
        self.frames.get(i.checked_sub(1)?).map(|f| f.at)
    }

    /// Timestamp of the first recorded frame strictly after `t`.
    pub fn next_after(&self, t: u64) -> Option<u64> {
        let i = self.frames.partition_point(|f| f.at <= t);
        self.frames.get(i).map(|f| f.at)
    }
}

fn checked_segments_in(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    if !std::fs::symlink_metadata(dir)?.is_dir() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "recording directory is not a real directory"));
    }
    let mut v = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "olof") && entry.file_type()?.is_file() {
            v.push(path);
        }
    }
    v.sort();
    Ok(v)
}

/// Playback can show an empty index. Recording and retention need a complete list.
fn segments_in(dir: &Path) -> Vec<PathBuf> {
    checked_segments_in(dir).unwrap_or_default()
}

/// The timestamp in a recorder segment's filename.
pub fn segment_start(path: &Path) -> Option<u64> {
    let digits = path.file_name()?.to_str()?.strip_prefix("frames-")?.strip_suffix(".olof")?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn retention_segments(mut segments: Vec<PathBuf>) -> Vec<PathBuf> {
    segments.retain(|path| segment_start(path).is_some());
    segments.sort_by_key(|path| segment_start(path));
    segments
}

fn next_timestamp(at: u64, previous: Option<u64>) -> Option<u64> {
    match previous {
        Some(last) if at <= last => last.checked_add(1),
        _ => Some(at),
    }
}

/// Project one strictly increasing timeline without changing record order
/// inside a segment. The cache keeps the original times on disk.
fn project_index(segments: &mut Vec<Segment>) -> bool {
    segments.retain(|segment| !segment.frames.is_empty());
    segments.sort_by(|a, b| {
        let start = |s: &Segment| segment_start(&s.path).unwrap_or(s.frames[0].at);
        start(a).cmp(&start(b)).then_with(|| a.path.cmp(&b.path))
    });
    let mut previous = None;
    let mut truncated = false;
    segments.retain_mut(|segment| {
        let mut kept = 0;
        for entry in &mut segment.frames {
            let Some(at) = next_timestamp(entry.at, previous) else {
                truncated = true;
                break;
            };
            entry.at = at;
            previous = Some(at);
            kept += 1;
        }
        segment.frames.truncate(kept);
        kept > 0
    });
    truncated
}

/// The frames in history folder `dir`, segment by segment, oldest first (read
/// from the records' heads: their pixels are left on disk). Empty (header-only)
/// segments, symlinks, and non-regular files are omitted so segment search
/// stays monotonic and never hangs on a FIFO.
pub fn index_dir(dir: &Path) -> Vec<Segment> {
    index_paths(segments_in(dir))
}

fn index_paths(paths: Vec<PathBuf>) -> Vec<Segment> {
    let mut segments = paths
        .into_iter()
        .filter_map(|path| {
            let frames = index_segment_entries(&path)?;
            (!frames.is_empty()).then_some(Segment { frames, path })
        })
        .collect();
    project_index(&mut segments);
    segments
}

/// The frames in `dir` as [`index_dir`] has them, reading again only the
/// segments that changed since `known` had them (a screen running adds to
/// its newest only).
pub fn index_known_in(dir: &Path, known: &mut HashMap<PathBuf, (u64, Vec<Entry>)>) -> Vec<Segment> {
    let paths = segments_in(dir);
    known.retain(|p, _| paths.contains(p));
    let mut segments = paths
        .into_iter()
        .filter_map(|path| {
            let meta = std::fs::symlink_metadata(&path).ok()?;
            if !meta.file_type().is_file() {
                return None;
            }
            // Keep the original cache type. Replacing a segment can keep
            // its length while changing all of its timestamps.
            use std::hash::{Hash as _, Hasher as _};
            let mut hasher = std::hash::DefaultHasher::new();
            (file_identity(&meta), meta.len(), meta.mtime(), meta.mtime_nsec(), meta.ctime(), meta.ctime_nsec()).hash(&mut hasher);
            let stamp = hasher.finish();
            let frames = match known.get(&path) {
                Some((previous, frames)) if *previous == stamp => frames.clone(),
                _ => {
                    let frames = index_segment_entries(&path)?;
                    known.insert(path.clone(), (stamp, frames.clone()));
                    frames
                }
            };
            (!frames.is_empty()).then_some(Segment { path, frames })
        })
        .collect();
    project_index(&mut segments);
    segments
}

/// Cached per-segment state for incremental indexing (avoiding full-file
/// rescans on append while catching equal-size inode replacements and
/// truncations).
#[derive(Debug, Clone)]
struct CachedSeg {
    dev: u64,
    ino: u64,
    parsed_offset: u64,
    file_len: u64,
    frames: Arc<Vec<Entry>>,
    last_size: Option<(usize, usize)>,
}

/// Result of an incremental scan via [`SegmentCache::scan`].
#[derive(Debug, Clone)]
pub struct IncrementalScan {
    pub segments: Vec<Segment>,
    pub last_size: Option<(usize, usize)>,
    /// True if any segment was added, removed, replaced, truncated, or grew.
    pub changed: bool,
    /// True if an existing segment was removed, replaced (inode changed), or truncated.
    pub replaced: bool,
    /// Number of newly scanned records during this call (useful for verification).
    pub scanned_records: usize,
}

/// Incremental `.olof` directory indexer keyed by `(dev, ino)` and parsed byte
/// offset so appending a frame only reads the newly written record(s) and
/// tracks `last_size` directly from record headers without reopening files.
#[derive(Debug, Default)]
pub struct SegmentCache {
    entries: HashMap<PathBuf, CachedSeg>,
    published: Vec<(PathBuf, usize)>,
}

impl SegmentCache {
    pub fn new() -> SegmentCache {
        SegmentCache::default()
    }

    pub fn scan(&mut self, dir: &Path) -> IncrementalScan {
        let paths = segments_in(dir);
        let prev_len = self.entries.len();
        self.entries.retain(|p, _| paths.contains(p));
        let mut replaced = self.entries.len() < prev_len;
        let mut changed = replaced;
        let mut scanned_records = 0usize;

        let mut segments = Vec::with_capacity(paths.len());

        for path in paths {
            let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
            if !meta.file_type().is_file() {
                continue;
            }
            let (dev, ino, len) = (meta.dev(), meta.ino(), meta.len());
            let mut updated: Option<CachedSeg> = None;

            if let Some(cur) = self.entries.get(&path) {
                if cur.dev == dev && cur.ino == ino && len == cur.file_len {
                    if !cur.frames.is_empty() {
                        segments.push(Segment { path, frames: (*cur.frames).clone() });
                    }
                    continue;
                } else if cur.dev == dev && cur.ino == ino && len > cur.file_len {
                    // Pure append on the same inode: seek straight to `cur.parsed_offset`.
                    if let Some(mut scanned) = scan_segment_from(&path, cur.parsed_offset)
                        && scanned.dev == dev
                        && scanned.ino == ino
                    {
                        scanned_records += scanned.entries.len();
                        let mut frames = (*cur.frames).clone();
                        let grew = !scanned.entries.is_empty();
                        frames.append(&mut scanned.entries);
                        let seg_last = scanned.last_size.or(cur.last_size);
                        if grew {
                            changed = true;
                        }
                        updated = Some(CachedSeg { dev: scanned.dev, ino: scanned.ino, parsed_offset: scanned.next_offset, file_len: scanned.file_len, frames: Arc::new(frames), last_size: seg_last });
                    }
                } else {
                    // Different inode or truncated: full rescan and mark replaced.
                    replaced = true;
                    changed = true;
                }
            } else {
                changed = true;
            }

            let seg_entry = match updated {
                Some(u) => u,
                None => {
                    let Some(scanned) = scan_segment_from(&path, 0) else {
                        self.entries.remove(&path);
                        continue;
                    };
                    scanned_records += scanned.entries.len();
                    CachedSeg { dev: scanned.dev, ino: scanned.ino, parsed_offset: scanned.next_offset, file_len: scanned.file_len, frames: Arc::new(scanned.entries), last_size: scanned.last_size }
                }
            };
            if !seg_entry.frames.is_empty() {
                segments.push(Segment { path: path.clone(), frames: (*seg_entry.frames).clone() });
            }
            self.entries.insert(path, seg_entry);
        }

        let truncated = project_index(&mut segments);
        let last_size = if truncated { last_size(&segments) } else { segments.last().and_then(|seg| self.entries.get(&seg.path)?.last_size) };
        let published: Vec<_> = segments.iter().map(|seg| (seg.path.clone(), seg.frames.len())).collect();
        if let Some(last) = self.published.len().checked_sub(1) {
            let tail_append =
                published.len() >= self.published.len() && self.published[..last] == published[..last] && self.published[last].0 == published[last].0 && self.published[last].1 <= published[last].1;
            if !tail_append {
                // An earlier segment grew or a new segment was inserted.
                // Its new marks may shift times that were already published.
                replaced = true;
            }
        }
        self.published = published;
        changed |= replaced;
        IncrementalScan { segments, last_size, changed, replaced, scanned_records }
    }
}

struct ScannedSegment {
    entries: Vec<Entry>,
    next_offset: u64,
    last_size: Option<(usize, usize)>,
    dev: u64,
    ino: u64,
    file_len: u64,
}

fn scan_record_header(head: &[u8; 21], offset: u64) -> Option<(Entry, (usize, usize), u64)> {
    let len = u32::from_le_bytes(head[0..4].try_into().ok()?) as u64;
    let at = u64::from_le_bytes(head[4..12].try_into().ok()?);
    let w = u32::from_le_bytes(head[12..16].try_into().ok()?) as usize;
    let h = u32::from_le_bytes(head[16..20].try_into().ok()?) as usize;
    if !(RECORD_HEADER_BYTES as u64..=MAX_RECORD_BYTES as u64).contains(&len) || checked_local_frame_bytes(w, h).is_err() {
        return None;
    }
    let next = offset.checked_add(4)?.checked_add(len)?;
    Some((Entry { at, key: head[20] == 1, offset }, (w, h), next))
}

/// Scan records in regular `.olof` file `path` starting at `start_offset` (0
/// verifies `MAGIC` first).
fn scan_segment_from(path: &Path, start_offset: u64) -> Option<ScannedSegment> {
    let file = open_regular_ro(path)?;
    let meta = file.metadata().ok()?;
    let (dev, ino, size) = (meta.dev(), meta.ino(), meta.len());
    let mut f = std::io::BufReader::new(file);
    let mut offset = if start_offset == 0 {
        let mut magic = [0u8; 8];
        f.read_exact(&mut magic).ok()?;
        if &magic != MAGIC {
            return None;
        }
        8u64
    } else {
        if start_offset < 8 || start_offset > size {
            return None;
        }
        f.seek(SeekFrom::Start(start_offset)).ok()?;
        start_offset
    };
    let mut out = Vec::new();
    let mut last_dims: Option<(usize, usize)> = None;
    'records: loop {
        let mut head = [0u8; 4 + 8 + 4 + 4 + 1];
        if f.read_exact(&mut head).is_err() {
            break;
        }
        // Older writers appended MAGIC when restarting in an occupied
        // segment. Its first four bytes can also be a plausible record
        // length in a large file. Look for the restart's keyframe first.
        let mut restart_offset = offset;
        let mut restart_head = head;
        while &restart_head[..MAGIC.len()] == MAGIC {
            restart_offset += MAGIC.len() as u64;
            if f.seek(SeekFrom::Start(restart_offset)).is_err() || f.read_exact(&mut restart_head).is_err() {
                // Leave an incomplete restart at its original boundary.
                break 'records;
            }
        }
        let restarted = (restart_offset != offset).then(|| scan_record_header(&restart_head, restart_offset)).flatten().filter(|(entry, _, _)| entry.key);
        let Some((entry, dims, next)) = restarted.or_else(|| scan_record_header(&head, offset)) else { break };
        if next > size {
            break;
        }
        out.push(entry);
        last_dims = Some(dims);
        offset = next;
        if f.seek(SeekFrom::Start(offset)).is_err() {
            break;
        }
    }
    Some(ScannedSegment { entries: out, next_offset: offset, last_size: last_dims, dev, ino, file_len: size })
}

fn index_segment_entries(path: &Path) -> Option<Vec<Entry>> {
    scan_segment_from(path, 0).map(|s| s.entries)
}

#[cfg(test)]
fn index_segment(path: &Path) -> Option<Vec<Entry>> {
    index_segment_entries(path)
}

/// The size of the screen's last picture (validated against local frame limits).
pub fn last_size(segments: &[Segment]) -> Option<(usize, usize)> {
    let seg = segments.iter().rev().find(|s| !s.frames.is_empty())?;
    record_size(&open_regular_ro(&seg.path)?, seg.frames.last()?)
}

fn record_size(file: &std::fs::File, entry: &Entry) -> Option<(usize, usize)> {
    use std::os::unix::fs::FileExt;
    let mut head = [0u8; 4 + 8 + 4 + 4];
    file.read_exact_at(&mut head, entry.offset).ok()?;
    let u = |at: usize| u32::from_le_bytes([head[at], head[at + 1], head[at + 2], head[at + 3]]) as usize;
    let (w, h) = (u(12), u(16));
    checked_local_frame_bytes(w, h).ok()?;
    Some((w, h))
}

/// The record at `offset` in `path`: when, and its tiles, applied to
/// `frame` (made the record's size if it isn't).
fn apply(path: &Path, offset: u64, frame: &mut Frame) -> Option<u64> {
    apply_from(&mut open_regular_ro(path)?, offset, frame)
}

/// [`apply`], from a segment's file already open.
fn apply_from(f: &mut std::fs::File, offset: u64, frame: &mut Frame) -> Option<u64> {
    let file_len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(offset)).ok()?;
    let mut len = [0u8; 4];
    f.read_exact(&mut len).ok()?;
    let rec_len = u32::from_le_bytes(len) as usize;
    if !(RECORD_HEADER_BYTES..=MAX_RECORD_BYTES).contains(&rec_len) {
        return None;
    }
    let rec_end = offset.checked_add(4)?.checked_add(rec_len as u64)?;
    if rec_end > file_len {
        return None;
    }
    let mut rec = [0u8; RECORD_HEADER_BYTES];
    f.read_exact(&mut rec).ok()?;
    let at = u64::from_le_bytes(rec.get(0..8)?.try_into().ok()?);
    let (w, h) = (u32::from_le_bytes(rec.get(8..12)?.try_into().ok()?) as usize, u32::from_le_bytes(rec.get(12..16)?.try_into().ok()?) as usize);
    let frame_bytes = checked_local_frame_bytes(w, h).ok()?;
    let keyframe = rec[16] == 1;
    let tiles = u32::from_le_bytes(rec.get(17..21)?.try_into().ok()?) as usize;
    let grid_count = canonical_grid_count(w, h);
    let payload = rec_len - RECORD_HEADER_BYTES;
    let max_tile = 12 + zstd::zstd_safe::compress_bound(TILE * TILE * 4);
    if tiles > grid_count || tiles > payload / 12 || payload > tiles.checked_mul(max_tile)? {
        return None;
    }
    let size_mismatch = frame.width != w || frame.height != h || frame.rgba.len() != frame_bytes;
    if keyframe && tiles != grid_count {
        return None;
    }
    // Legacy recordings wrote full-grid resize transitions with `keyframe == false`.
    // Accept a mismatched-size non-keyframe ONLY when it covers the entire
    // canonical grid (every unique canonical tile validated below); partial
    // mismatched-size deltas are still rejected.
    if !keyframe && size_mismatch && tiles != grid_count {
        return None;
    }
    let mut rec = vec![0u8; payload];
    f.read_exact(&mut rec).ok()?;
    let u16_at = |p: usize| rec.get(p..p.checked_add(2)?).map(|b| u16::from_le_bytes([b[0], b[1]]) as usize);
    // Validate every tile header on the canonical 64x64 grid (no duplicates,
    // exact grid bounds) and compressed slice before allocating or decompressing.
    let mut seen = vec![0u64; grid_count.div_ceil(64)];
    let mut p = 0usize;
    let mut expect_total = 0usize;
    for _ in 0..tiles {
        let (x, y, tw, th) = (u16_at(p)?, u16_at(p.checked_add(2)?)?, u16_at(p.checked_add(4)?)?, u16_at(p.checked_add(6)?)?);
        let tile_bytes = validate_canonical_tile(w, h, x, y, tw, th, &mut seen).ok()?;
        expect_total = expect_total.checked_add(tile_bytes)?;
        if expect_total > frame_bytes {
            return None;
        }
        let p8 = p.checked_add(8)?;
        let p12 = p.checked_add(12)?;
        let clen = u32::from_le_bytes(rec.get(p8..p12)?.try_into().ok()?) as usize;
        let end = p12.checked_add(clen)?;
        if end > rec.len() {
            return None;
        }
        p = end;
    }
    if p != rec.len() {
        return None;
    }
    // Decode all tiles before mutating `frame`, capping each decompression at its tile's pixels.
    let mut tile_buf = Vec::new();
    let mut decoded_pixels = Vec::new();
    let mut decoded_rects = Vec::with_capacity(tiles);
    let mut p = 0usize;
    for _ in 0..tiles {
        let (x, y, tw, th) = (u16_at(p)?, u16_at(p + 2)?, u16_at(p + 4)?, u16_at(p + 6)?);
        let clen = u32::from_le_bytes(rec[p + 8..p + 12].try_into().ok()?) as usize;
        let expect = tw * th * 4;
        decode_zstd_exact_into(&rec[p + 12..p + 12 + clen], expect, &mut tile_buf).ok()?;
        let start = decoded_pixels.len();
        decoded_pixels.extend_from_slice(&tile_buf);
        decoded_rects.push(((x, y, tw, th), start..start + expect));
        p += 12 + clen;
    }
    if frame.width != w || frame.height != h || frame.rgba.len() != frame_bytes {
        *frame = Frame { width: w, height: h, rgba: vec![0; frame_bytes] };
    }
    for (rect, range) in decoded_rects {
        frame.put_tile(rect, &decoded_pixels[range]);
    }
    Some(at)
}

/// The screen as it was at `at` (ms since the epoch): the last frame
/// recorded at or before then, built up from its keyframe. None before
/// the first.
pub fn frame_at(segments: &[Segment], at: u64) -> Option<(u64, Frame)> {
    let seg = segments.iter().rev().find(|s| s.frames.first().is_some_and(|f| f.at <= at))?;
    let last = seg.frames.iter().rposition(|f| f.at <= at)?;
    let key = seg.frames[..=last].iter().rposition(|f| f.key)?;
    let mut frame = Frame { width: 0, height: 0, rgba: Vec::new() };
    for e in &seg.frames[key..=last] {
        apply(&seg.path, e.offset, &mut frame)?;
    }
    Some((seg.frames[last].at, frame))
}

/// Binary search for the latest non-empty segment whose first frame is `<= t`,
/// tolerating empty (header-only) segments anywhere in `segments`.
fn find_segment(segments: &[Segment], t: u64) -> Option<usize> {
    let (mut lo, mut hi) = (0usize, segments.len());
    let mut best: Option<usize> = None;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        // Find a non-empty probe inside `lo..hi`, starting at `mid`.
        let probe = (mid..hi).find(|&i| !segments[i].frames.is_empty()).or_else(|| (lo..mid).rev().find(|&i| !segments[i].frames.is_empty()));
        let Some(p) = probe else { break };
        if segments[p].frames[0].at <= t {
            best = Some(p);
            lo = p + 1;
        } else {
            hi = p;
        }
    }
    best
}

fn file_identity(meta: &std::fs::Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

fn player_file<'a>(file: &'a mut Option<(usize, std::fs::File, (u64, u64))>, segment: usize, path: &Path) -> Option<&'a mut std::fs::File> {
    if file.as_ref().is_none_or(|(index, _, _)| *index != segment) {
        let f = open_regular_ro(path)?;
        let id = file_identity(&f.metadata().ok()?);
        *file = Some((segment, f, id));
    }
    file.as_mut().map(|(_, opened, _)| opened)
}

fn step_player(segments: &[Segment], at: &mut Option<(usize, usize)>, file: &mut Option<(usize, std::fs::File, (u64, u64))>, frame: &mut Frame, applied: &mut u64, t: u64) -> Option<u64> {
    let s = find_segment(segments, t)?;
    let seg = &segments[s];
    let last = seg.frames.partition_point(|f| f.at <= t).checked_sub(1)?;
    // (From the nearest keyframe when there's one past where it is: a
    // fast-forward across hours decodes a picture a sample, not every
    // keyframe between.)
    let key = seg.frames[..=last].iter().rposition(|f| f.key);
    let from = match *at {
        Some((ps, pi)) if ps == s && pi == last => return Some(seg.frames[last].at),
        Some((ps, pi)) if ps == s && pi < last => key.map_or(pi + 1, |k| k.max(pi + 1)),
        _ => key?,
    };
    let open = player_file(file, s, &seg.path)?;
    for (idx, e) in seg.frames[from..=last].iter().enumerate() {
        apply_from(open, e.offset, frame)?;
        *applied += 1;
        // Advance position after each successfully applied record so a failure
        // on a later record never leaves `*at` pointing at overwritten pixels.
        *at = Some((s, from + idx));
    }
    Some(seg.frames[last].at)
}

/// Plays frames forward: each record applied once, in order, going back
/// to a keyframe only on a jump back or into another segment, and on
/// from the nearest keyframe on a jump ahead past one. Where `t` is is
/// found by halving (a day's history is thousands of records), and the
/// segment's file kept open.
pub struct Player<'a> {
    segments: &'a [Segment],
    /// The segment and record the frame is up to.
    at: Option<(usize, usize)>,
    /// The segment whose file is open, with its `(dev, ino)` identity.
    file: Option<(usize, std::fs::File, (u64, u64))>,
    pub frame: Frame,
    /// How many records it has applied: the same as before a step, the
    /// picture hasn't changed.
    pub applied: u64,
}

impl<'a> Player<'a> {
    pub fn new(segments: &'a [Segment]) -> Player<'a> {
        Player { segments, at: None, file: None, frame: Frame { width: 0, height: 0, rgba: Vec::new() }, applied: 0 }
    }

    /// The screen as it was at `t`; None before the first frame.
    pub fn at(&mut self, t: u64) -> Option<&Frame> {
        step_player(self.segments, &mut self.at, &mut self.file, &mut self.frame, &mut self.applied, t)?;
        Some(&self.frame)
    }
}

/// Plays frames forward over an owned `Vec<Segment>` that can be updated as
/// new frames are appended without discarding the currently decoded frame.
pub struct OwnedPlayer {
    segments: Vec<Segment>,
    at: Option<(usize, usize)>,
    file: Option<(usize, std::fs::File, (u64, u64))>,
    pub frame: Frame,
    pub applied: u64,
}

impl OwnedPlayer {
    pub fn new(segments: Vec<Segment>) -> OwnedPlayer {
        OwnedPlayer { segments, at: None, file: None, frame: Frame { width: 0, height: 0, rgba: Vec::new() }, applied: 0 }
    }

    pub fn segments(&self) -> &[Segment] {
        &self.segments
    }

    /// Sizes from the target's keyframe through the requested picture,
    /// read at the indexed record offsets from the file used for playback.
    pub fn frame_chain_sizes(&mut self, t: u64) -> Option<Vec<(usize, usize)>> {
        let s = find_segment(&self.segments, t)?;
        let seg = &self.segments[s];
        let last = seg.frames.partition_point(|entry| entry.at <= t).checked_sub(1)?;
        let key = seg.frames[..=last].iter().rposition(|entry| entry.key)?;
        // The decoded position is only valid while its source file stays open.
        // Invalidate before switching, even if reading the new header fails.
        if self.at.is_some_and(|(decoded, _)| decoded != s || self.file.as_ref().is_none_or(|(opened, _, _)| *opened != decoded)) {
            self.at = None;
        }
        let file = player_file(&mut self.file, s, &seg.path)?;
        seg.frames[key..=last].iter().map(|entry| record_size(file, entry)).collect()
    }

    /// Replace the segment list, preserving the decoded frame and open file if
    /// the previously decoded record still sits on the same underlying inode at
    /// the same path and offset (invalidating both if the file was replaced or
    /// truncated).
    pub fn update(&mut self, segments: Vec<Segment>) {
        let keep = self.at.and_then(|(s, i)| {
            let old_seg = self.segments.get(s)?;
            let old_e = old_seg.frames.get(i)?;
            let new_s = segments.iter().position(|ns| ns.path == old_seg.path)?;
            let new_e = segments[new_s].frames.get(i)?;
            if *new_e != *old_e {
                return None;
            }
            // Verify the path on disk still refers to the same `(dev, ino)` regular
            // file as our open descriptor and wasn't replaced, symlinked, or truncated.
            let (open_s, _, open_id) = self.file.as_ref()?;
            if *open_s != s {
                return None;
            }
            let cur_meta = std::fs::symlink_metadata(&segments[new_s].path).ok()?;
            if !cur_meta.file_type().is_file() || file_identity(&cur_meta) != *open_id || cur_meta.len() <= old_e.offset {
                return None;
            }
            Some((new_s, i))
        });
        if let Some((new_s, i)) = keep {
            if let Some((open_s, _, _)) = &mut self.file {
                *open_s = new_s;
            }
            self.at = Some((new_s, i));
        } else {
            self.at = None;
            self.file = None;
            self.frame = Frame { width: 0, height: 0, rgba: Vec::new() };
        }
        self.segments = segments;
    }

    /// Clear all cached segments, open descriptors, and decoded pixels.
    pub fn reset(&mut self) {
        self.segments.clear();
        self.at = None;
        self.file = None;
        self.frame = Frame { width: 0, height: 0, rgba: Vec::new() };
    }

    /// The screen as it was at `t` (`(frame_timestamp_ms, &Frame)`); None
    /// before the first frame.
    pub fn at(&mut self, t: u64) -> Option<(u64, &Frame)> {
        let when = step_player(&self.segments, &mut self.at, &mut self.file, &mut self.frame, &mut self.applied, t)?;
        Some((when, &self.frame))
    }
}

/// Keeps a screen's frames: each one looked at, its changes written.
pub struct Writer {
    dir: PathBuf,
    max_bytes: u64,
    file: Option<(std::fs::File, u64, Instant)>,
    last: Option<Frame>,
    last_at: Option<u64>,
    last_key: Option<Instant>,
    force_key: bool,
}

fn segment_path(dir: &Path, start: u64) -> PathBuf {
    dir.join(format!("frames-{start:016}.olof"))
}

fn timestamp_after(at: u64, previous: Option<u64>) -> std::io::Result<u64> {
    next_timestamp(at, previous).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "no recording timestamp left"))
}

fn latest_recorded_time(dir: &Path) -> std::io::Result<Option<u64>> {
    let paths = checked_segments_in(dir)?;
    let latest_start = paths.iter().filter_map(|path| segment_start(path)).max();
    let indexed = index_paths(paths).last().and_then(|segment| segment.frames.last()).map(|entry| entry.at);
    Ok(indexed.max(latest_start))
}

fn create_segment(dir: &Path, mut start: u64) -> std::io::Result<(std::fs::File, u64)> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(target_os = "linux")]
    options.custom_flags(O_NOFOLLOW_FLAG | O_NONBLOCK_FLAG | O_CLOEXEC_FLAG);
    loop {
        let path = segment_path(dir, start);
        match options.open(&path) {
            Ok(mut file) => {
                file.write_all(MAGIC)?;
                return Ok((file, start));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let mut occupied: Vec<_> = index_segment_entries(&path).map(|frames| Segment { path, frames }).into_iter().collect();
                project_index(&mut occupied);
                let last = occupied.last().and_then(|segment| segment.frames.last()).map(|entry| entry.at).unwrap_or(start);
                start = timestamp_after(start, Some(start.max(last)))?;
            }
            Err(error) => return Err(error),
        }
    }
}

impl Writer {
    pub fn new(dir: PathBuf, max_bytes: u64) -> Writer {
        Writer { dir, max_bytes, file: None, last: None, last_at: None, last_key: None, force_key: false }
    }

    /// Ensure the next frame added is written as a full keyframe.
    pub fn force_keyframe(&mut self) {
        self.force_key = true;
    }

    /// Apply a confirmed retention limit without closing the current segment.
    pub fn set_max_bytes(&mut self, max_bytes: u64) {
        self.max_bytes = max_bytes;
        self.trim();
    }

    /// The segment being written, if recording has begun.
    pub fn active_segment_start(&self) -> Option<u64> {
        self.file.as_ref().map(|(_, start, _)| *start)
    }

    pub fn add(&mut self, frame: Frame, at: u64) -> std::io::Result<()> {
        self.add_with_time(frame, at, Instant::now())
    }

    fn add_with_time(&mut self, frame: Frame, at: u64, now: Instant) -> std::io::Result<()> {
        let expect = checked_local_frame_bytes(frame.width, frame.height).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        if frame.rgba.len() != expect {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("frame pixel length {} != expected {expect}", frame.rgba.len())));
        }
        let mut at = timestamp_after(at, self.last_at)?;
        // A new segment every few minutes, starting with a keyframe.
        if self.file.as_ref().is_none_or(|(_, start, opened)| at.saturating_sub(*start) >= SEGMENT_MS || now.saturating_duration_since(*opened) >= Duration::from_millis(SEGMENT_MS)) {
            if let Ok(m) = std::fs::symlink_metadata(&self.dir)
                && !m.file_type().is_dir()
            {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "recording directory is not a real directory"));
            }
            std::fs::create_dir_all(&self.dir)?;
            if self.file.is_none() {
                at = timestamp_after(at, latest_recorded_time(&self.dir)?)?;
            }
            let (file, start) = create_segment(&self.dir, at)?;
            at = start;
            self.file = Some((file, start, now));
            self.last = None;
            self.trim();
        }
        at = at.max(self.active_segment_start().unwrap_or(at));
        let size_changed = self.last.as_ref().is_some_and(|b| b.width != frame.width || b.height != frame.height);
        let key = std::mem::take(&mut self.force_key) || self.last.is_none() || size_changed || self.last_key.is_none_or(|k| k.elapsed() >= KEY_EVERY);
        let tiles = frame.changed(if key { None } else { self.last.as_ref() });
        if tiles.is_empty() {
            return Ok(());
        }
        let mut rec = Vec::with_capacity(64 << 10);
        rec.extend_from_slice(&at.to_le_bytes());
        rec.extend_from_slice(&(frame.width as u32).to_le_bytes());
        rec.extend_from_slice(&(frame.height as u32).to_le_bytes());
        rec.push(u8::from(key));
        rec.extend_from_slice(&(tiles.len() as u32).to_le_bytes());
        let mut raw_tile = Vec::with_capacity(TILE * TILE * 4);
        let mut packed = Vec::new();
        for t in &tiles {
            raw_tile.clear();
            frame.copy_tile_into(*t, &mut raw_tile);
            encode_zstd_bounded_into(&raw_tile, 3, &mut packed)?;
            for v in [t.0, t.1, t.2, t.3] {
                rec.extend_from_slice(&(v as u16).to_le_bytes());
            }
            rec.extend_from_slice(&(packed.len() as u32).to_le_bytes());
            rec.extend_from_slice(&packed);
        }
        let (f, _, _) = self.file.as_mut().unwrap();
        f.write_all(&(rec.len() as u32).to_le_bytes())?;
        f.write_all(&rec)?;
        if key {
            self.last_key = Some(Instant::now());
        }
        self.last_at = Some(at);
        self.last = Some(frame);
        Ok(())
    }

    /// Write a sequence of `(frame, at_ms, force_keyframe)` frames into `dir`.
    pub fn write_frames(dir: &Path, frames: Vec<(Frame, u64, bool)>) -> std::io::Result<()> {
        let mut w = Writer::new(dir.to_owned(), 1 << 40);
        for (frame, at, key) in frames {
            if key {
                w.force_keyframe();
            }
            w.add(frame, at)?;
        }
        Ok(())
    }

    /// Drop the oldest eligible segments while the frames take more than allowed.
    /// The byte cap takes precedence over anchors retained by age pruning.
    /// Removing an anchor can change the projected times of surviving legacy
    /// segments. Trim preserves the open segment and never rewrites recordings.
    fn trim(&self) {
        if self.max_bytes == u64::MAX {
            return;
        }
        let Ok(paths) = checked_segments_in(&self.dir) else { return };
        let segs = retention_segments(paths);
        let keep = self.active_segment_start().map(|start| segment_path(&self.dir, start)).filter(|path| segs.contains(path)).or_else(|| segs.last().cloned());
        let sizes = segs.iter().map(|p| std::fs::symlink_metadata(p).ok().filter(|m| m.is_file()).map(|m| m.len())).collect::<Option<Vec<_>>>();
        let Some(sizes) = sizes else { return };
        let mut total = sizes.iter().copied().fold(0u64, u64::saturating_add);
        for (p, size) in segs.iter().zip(sizes) {
            if total <= self.max_bytes {
                break;
            }
            if keep.as_ref() == Some(p) {
                continue;
            }
            if std::fs::remove_file(p).is_err() {
                break;
            }
            total = total.saturating_sub(size);
        }
    }
}

/// Drop fully expired segments. The next segment's start bounds the
/// gap after a recording, and overlapping records can have later times.
/// Keep the open writer's segment and any incomplete or unknown recording.
pub fn prune(dir: &Path, cutoff: u64, active_start: Option<u64>) {
    let Ok(paths) = checked_segments_in(dir) else { return };
    let segs = retention_segments(paths.clone());
    let active = active_start.map(|start| segment_path(dir, start));
    let candidates: Vec<_> = segs.windows(2).filter(|pair| active.as_ref() != Some(&pair[0]) && segment_start(&pair[1]).is_some_and(|next| next < cutoff)).collect();
    if candidates.is_empty() {
        return;
    }
    let mut segments = Vec::new();
    let mut original = HashMap::new();
    for path in paths {
        let Some(scan) = scan_segment_from(&path, 0) else {
            // Unrelated .olof files may be invalid. An unreadable recorder
            // segment could have shifted the projected times of its successors.
            if segment_start(&path).is_some() {
                return;
            }
            continue;
        };
        original.insert(path.clone(), (scan.entries.len(), scan.entries.first().map(|entry| entry.at), scan.next_offset == scan.file_len));
        segments.push(Segment { path, frames: scan.entries });
    }
    project_index(&mut segments);
    let indexed: HashMap<_, _> = segments.iter().map(|segment| (&segment.path, segment)).collect();
    // A shifted segment depends on its predecessor's last projected time.
    // Keep that chain while a recent or uncertain segment depends on it.
    let mut anchors = HashSet::new();
    let mut keep_previous = false;
    for segment in segments.iter().rev() {
        if keep_previous {
            anchors.insert(&segment.path);
        }
        let (count, first, complete) = original[&segment.path];
        let shifted = first.is_some_and(|at| segment.frames[0].at > at);
        let recent = segment.frames.last().is_some_and(|entry| entry.at >= cutoff);
        let uncertain = !complete || count != segment.frames.len();
        keep_previous = shifted && (keep_previous || recent || uncertain);
    }
    for pair in candidates {
        let path = &pair[0];
        let Some(&(record_count, _, true)) = original.get(path) else { continue };
        if anchors.contains(path) {
            continue;
        }
        let segment = indexed.get(path);
        let projected_count = segment.map_or(0, |segment| segment.frames.len());
        let last = segment.and_then(|segment| segment.frames.last()).map(|entry| entry.at);
        let next = indexed.get(&pair[1]).and_then(|segment| segment.frames.first()).map(|entry| entry.at);
        if projected_count == record_count && last.is_none_or(|at| at < cutoff) && next.is_none_or(|at| at < cutoff) {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(w: usize, h: usize, fill: u8) -> Frame {
        Frame { width: w, height: h, rgba: vec![fill; w * h * 4] }
    }

    #[test]
    fn history_followup_same_millisecond_creates_a_distinct_segment() {
        let folder = crate::test_dir::new("olof-same-start-");
        let dir = folder.path();
        let first = frame(1, 1, 1);
        let second = frame(1, 1, 2);
        let third = frame(1, 1, 3);
        Writer::write_frames(dir, vec![(first.clone(), 100, true), (second.clone(), 200, false)]).unwrap();
        let old = segment_path(dir, 100);
        let bytes = std::fs::read(&old).unwrap();
        let inode = std::fs::metadata(&old).unwrap().ino();
        let mut writer = Writer::new(dir.to_owned(), u64::MAX);
        writer.add(third.clone(), 100).unwrap();
        let segments = index_dir(dir);
        assert_eq!((std::fs::read(&old).unwrap(), std::fs::metadata(&old).unwrap().ino()), (bytes, inode));
        assert_eq!(segments.len(), 2);
        let next = segments[1].frames[0].at;
        assert!(next > 200);
        assert_eq!(frame_at(&segments, 100), Some((100, first)));
        assert_eq!(frame_at(&segments, 200), Some((200, second)));
        assert_eq!(frame_at(&segments, next), Some((next, third)));
    }

    #[test]
    fn a_recorder_cannot_restart_before_history_it_cannot_list() {
        use std::os::unix::fs::PermissionsExt as _;
        let folder = crate::test_dir::new("olof-unlisted-");
        let dir = folder.path();
        Writer::write_frames(dir, vec![(frame(1, 1, 1), 500, true)]).unwrap();
        let permissions = std::fs::metadata(dir).unwrap().permissions();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o300)).unwrap();
        let listed = std::fs::read_dir(dir).is_ok();
        let result = Writer::new(dir.to_owned(), u64::MAX).add(frame(1, 1, 2), 100);
        std::fs::set_permissions(dir, permissions).unwrap();
        if listed {
            // A privileged test process can still read the old timeline.
            result.unwrap();
            assert_eq!(index_dir(dir)[1].frames[0].at, 501);
        } else {
            assert!(result.is_err());
            assert_eq!(index_dir(dir).len(), 1);
        }
    }

    #[test]
    fn history_followup_writer_never_blocks_on_an_occupied_fifo() {
        use std::sync::mpsc;
        use std::time::Duration;
        let folder = crate::test_dir::new("olof-writer-fifo-");
        let dir = folder.path();
        let fifo = segment_path(dir, 100);
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        let (sent, done) = mpsc::channel();
        let worker_dir = dir.to_owned();
        let worker = std::thread::spawn(move || {
            let result = Writer::new(worker_dir, u64::MAX).add(frame(1, 1, 1), 100);
            sent.send(result).unwrap();
        });
        let result = done.recv_timeout(Duration::from_secs(1));
        let prompt = result.is_ok();
        if !prompt {
            let _reader = std::fs::OpenOptions::new().read(true).custom_flags(O_NONBLOCK_FLAG).open(&fifo).unwrap();
            done.recv_timeout(Duration::from_secs(3)).expect("the fixture did not release the old FIFO writer").unwrap();
        } else {
            result.unwrap().unwrap();
        }
        worker.join().unwrap();
        use std::os::unix::fs::FileTypeExt as _;
        assert!(prompt, "the writer waited for a FIFO reader");
        assert!(std::fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo());
        assert_eq!(index_dir(dir).len(), 1);
    }

    #[test]
    fn history_followup_writer_records_monotonic_times_when_the_clock_steps_back() {
        let folder = crate::test_dir::new("olof-writer-clock-");
        let dir = folder.path();
        let mut writer = Writer::new(dir.to_owned(), u64::MAX);
        writer.add(frame(1, 1, 1), 100).unwrap();
        writer.add(frame(1, 1, 2), 200).unwrap();
        let third = frame(1, 1, 3);
        writer.add(third.clone(), 150).unwrap();
        let segments = index_dir(dir);
        let segment = &segments[0];
        let bytes = std::fs::read(&segment.path).unwrap();
        let written: Vec<_> = segment
            .frames
            .iter()
            .map(|entry| {
                let start = entry.offset as usize + 4;
                u64::from_le_bytes(bytes[start..start + 8].try_into().unwrap())
            })
            .collect();
        assert_eq!(written.len(), 3);
        assert!(written.is_sorted(), "record timestamps {written:?} are out of order");
        assert_eq!(frame_at(&segments, written[2]), Some((written[2], third)));
    }

    #[test]
    fn history_followup_index_reads_a_legacy_repeated_header_and_backward_clock() {
        let folder = crate::test_dir::new("olof-legacy-restart-");
        let dir = folder.path();
        let first = frame(1, 1, 1);
        let second = frame(1, 1, 2);
        let third = frame(1, 1, 3);
        let fourth = frame(1, 1, 4);
        Writer::write_frames(dir, vec![(first, 100, true), (second.clone(), 200, false)]).unwrap();
        let path = segment_path(dir, 100);
        let other = crate::test_dir::new("olof-legacy-other-");
        Writer::write_frames(other.path(), vec![(third.clone(), 150, true), (fourth.clone(), 250, false)]).unwrap();
        let restart = std::fs::read(segment_path(other.path(), 150)).unwrap();
        let mut cache = SegmentCache::new();
        assert_eq!(cache.scan(dir).segments[0].frames.len(), 2);
        let mut old = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        old.write_all(MAGIC).unwrap();
        assert_eq!(cache.scan(dir).segments[0].frames.len(), 2);
        old.write_all(&restart[MAGIC.len()..]).unwrap();
        let incremental = cache.scan(dir);
        let complete = index_dir(dir);
        assert_eq!(incremental.segments, complete);
        assert_eq!(incremental.scanned_records, 2);
        assert_eq!(complete[0].frames.iter().map(|entry| entry.at).collect::<Vec<_>>(), [100, 200, 201, 250]);
        assert_eq!(frame_at(&complete, 200), Some((200, second)));
        assert_eq!(frame_at(&complete, 201), Some((201, third)));
        assert_eq!(frame_at(&complete, 250), Some((250, fourth)));
    }

    #[test]
    fn history_fix1_overlapping_segments_project_one_timeline_for_all_players() {
        let folder = crate::test_dir::new("olof-overlap-");
        let dir = folder.path();
        let first = frame(1, 1, 1);
        let second = frame(1, 1, 2);
        let later = frame(2, 1, 3);
        let restart = frame(1, 1, 4);
        let last = frame(1, 1, 5);
        Writer::write_frames(dir, vec![(first, 100, true), (second.clone(), 200, false)]).unwrap();
        let later_dir = crate::test_dir::new("olof-overlap-later-");
        Writer::write_frames(later_dir.path(), vec![(later.clone(), 300, true)]).unwrap();
        std::fs::copy(segment_path(later_dir.path(), 300), segment_path(dir, 300)).unwrap();
        let legacy_dir = crate::test_dir::new("olof-overlap-restart-");
        Writer::write_frames(legacy_dir.path(), vec![(restart.clone(), 150, true), (last.clone(), 400, false)]).unwrap();
        let mut cache = SegmentCache::new();
        let initial = cache.scan(dir);
        let mut known = HashMap::new();
        assert_eq!(index_known_in(dir, &mut known), initial.segments);
        let mut player = OwnedPlayer::new(initial.segments);
        assert_eq!(player.at(300), Some((300, &later)));

        let mut old = std::fs::OpenOptions::new().append(true).open(segment_path(dir, 100)).unwrap();
        old.write_all(&std::fs::read(segment_path(legacy_dir.path(), 150)).unwrap()).unwrap();
        let scan = cache.scan(dir);
        let complete = index_dir(dir);
        let index = FrameIndex::from_segments(&complete);
        assert_eq!(index.frames.iter().map(|entry| entry.at).collect::<Vec<_>>(), [100, 200, 201, 400, 401]);
        assert_eq!(scan.segments, complete);
        assert_eq!(index_known_in(dir, &mut known), complete);
        assert!(scan.changed && scan.replaced);
        assert_eq!(scan.scanned_records, 2);
        assert_eq!(scan.last_size, Some((2, 1)));
        assert!(!cache.scan(dir).changed);
        assert_eq!(cache.scan(dir).segments, complete);
        player.update(scan.segments);
        for (at, expected) in [(200, second), (201, restart), (400, last), (401, later)] {
            assert_eq!(index.frame_time(at), Some(at));
            assert_eq!(frame_at(&complete, at), Some((at, expected.clone())));
            assert_eq!(player.at(at), Some((at, &expected)));
        }
        prune(dir, 350, None);
        assert_eq!(index_dir(dir), complete, "the earlier overlapping segment still contains recent frames");
    }

    #[test]
    fn history_fix2_prune_retains_an_incomplete_old_segment() {
        let folder = crate::test_dir::new("olof-prune-uncertain-");
        let dir = folder.path();
        for at in [10, 100, 300] {
            Writer::write_frames(dir, vec![(frame(1, 1, 1), at, true)]).unwrap();
        }
        let uncertain = segment_path(dir, 100);
        std::fs::OpenOptions::new().append(true).open(&uncertain).unwrap().write_all(&[1, 2, 3]).unwrap();
        prune(dir, 350, None);
        assert!(!segment_path(dir, 10).exists(), "complete expired segment should be pruned");
        assert!(uncertain.is_file(), "an incomplete tail may contain a newer frame");
        assert!(segment_path(dir, 300).is_file());
    }

    #[test]
    fn history_fix3_prune_refuses_an_unreadable_earlier_anchor() {
        let folder = crate::test_dir::new("olof-prune-unreadable-anchor-");
        let dir = folder.path();
        Writer::write_frames(dir, vec![(frame(1, 1, 1), 100, true), (frame(1, 1, 2), 400, false)]).unwrap();
        for start in [200, 300] {
            let other = crate::test_dir::new("olof-prune-overlap-");
            Writer::write_frames(other.path(), vec![(frame(1, 1, 3), start, true)]).unwrap();
            std::fs::copy(segment_path(other.path(), start), segment_path(dir, start)).unwrap();
        }
        let anchor = segment_path(dir, 100);
        let original = std::fs::read(&anchor).unwrap();
        let mut damaged = original.clone();
        damaged[0] = b'X';
        std::fs::write(&anchor, &damaged).unwrap();
        let paths = segments_in(dir);
        let before: Vec<_> = paths.iter().map(|path| std::fs::read(path).unwrap()).collect();
        prune(dir, 350, None);
        let after: Vec<_> = paths.iter().map(|path| std::fs::read(path).ok()).collect();
        assert_eq!(after, before.into_iter().map(Some).collect::<Vec<_>>());
        std::fs::write(&anchor, original).unwrap();
        prune(dir, 350, None);
        assert_eq!(segments_in(dir), paths);
        prune(dir, 403, None);
        assert_eq!(segments_in(dir), [segment_path(dir, 300)]);
    }

    #[test]
    fn history_fix2_prune_preserves_shifted_retained_timeline() {
        let folder = crate::test_dir::new("olof-prune-anchor-");
        let dir = folder.path();
        Writer::write_frames(dir, vec![(frame(1, 1, 1), 100, true), (frame(1, 1, 2), 340, false)]).unwrap();
        let middle = crate::test_dir::new("olof-prune-anchor-middle-");
        Writer::write_frames(middle.path(), (0u8..20).map(|i| (frame(1, 1, i), 200 + u64::from(i), false)).collect()).unwrap();
        std::fs::copy(segment_path(middle.path(), 200), segment_path(dir, 200)).unwrap();
        let later = crate::test_dir::new("olof-prune-anchor-later-");
        Writer::write_frames(later.path(), vec![(frame(1, 1, 99), 300, true)]).unwrap();
        std::fs::copy(segment_path(later.path(), 300), segment_path(dir, 300)).unwrap();
        let before = index_dir(dir);
        assert_eq!((before[0].frames.last().unwrap().at, before[1].frames[0].at, before[1].frames.last().unwrap().at, before[2].frames[0].at), (340, 341, 360, 361));
        for _ in 0..2 {
            prune(dir, 350, None);
            assert_eq!(index_dir(dir), before, "the retained timeline depends on the older segment");
        }
        prune(dir, 362, None);
        assert_eq!(segments_in(dir), [segment_path(dir, 300)]);
    }

    #[test]
    fn history_fix2_rotates_and_trims_after_monotonic_segment_age() {
        let folder = crate::test_dir::new("olof-monotonic-rotation-");
        let dir = folder.path();
        let future = 60 * 60 * 1000;
        Writer::write_frames(dir, vec![(frame(1, 1, 9), future, true)]).unwrap();
        let mut writer = Writer::new(dir.to_owned(), 1);
        let now = Instant::now();
        writer.add_with_time(frame(1, 1, 1), 1, now).unwrap();
        let first = writer.active_segment_start().unwrap();
        assert!(first > future);
        let next = frame(1, 1, 2);
        writer.add_with_time(next.clone(), 2, now + Duration::from_millis(SEGMENT_MS + 1)).unwrap();
        let latest = writer.active_segment_start().unwrap();
        assert_eq!(latest, first + 1, "real elapsed time must rotate despite the retarded wall clock");
        assert!(!segment_path(dir, first).exists(), "rotation must trim the old segment");
        assert_eq!(index_dir(dir).len(), 1);
        assert_eq!(frame_at(&index_dir(dir), latest), Some((latest, next)));
    }

    #[test]
    fn history_fix1_fresh_writer_starts_after_existing_frames_even_without_a_collision() {
        let folder = crate::test_dir::new("olof-fresh-clock-");
        let dir = folder.path();
        Writer::write_frames(dir, vec![(frame(1, 1, 1), 100, true), (frame(1, 1, 2), 200, false)]).unwrap();
        Writer::write_frames(dir, vec![(frame(1, 1, 3), 300, true), (frame(1, 1, 4), 450, false)]).unwrap();
        let new = frame(1, 1, 5);
        let mut writer = Writer::new(dir.to_owned(), u64::MAX);
        writer.add(new.clone(), 150).unwrap();
        assert!(writer.active_segment_start().is_some_and(|start| start > 450));
        let segments = index_dir(dir);
        let index = FrameIndex::from_segments(&segments);
        let at = index.last().unwrap();
        assert_eq!(frame_at(&segments, at), Some((at, new)));
        assert!(index.frames.windows(2).all(|pair| pair[0].at < pair[1].at));
    }

    #[test]
    fn history_fix1_legacy_marker_recovers_with_a_sparse_giant_tail() {
        let folder = crate::test_dir::new("olof-sparse-marker-");
        let dir = folder.path();
        let first = frame(1, 1, 1);
        let next = frame(1, 1, 2);
        Writer::write_frames(dir, vec![(first, 10, true)]).unwrap();
        let restart_dir = crate::test_dir::new("olof-sparse-restart-");
        // When the repeated header is misread as a record, these timestamp
        // halves appear as valid dimensions 150 × 1.
        let at = (1u64 << 32) + 150;
        Writer::write_frames(restart_dir.path(), vec![(next.clone(), at, true)]).unwrap();
        let restart = std::fs::read(segment_path(restart_dir.path(), at)).unwrap();
        let path = segment_path(dir, 10);
        let mut cache = SegmentCache::new();
        assert_eq!(cache.scan(dir).segments[0].frames.len(), 1);
        let mut old = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        let marker_offset = old.metadata().unwrap().len();
        old.write_all(MAGIC).unwrap();
        assert_eq!(cache.scan(dir).segments[0].frames.len(), 1);
        old.write_all(&restart[MAGIC.len()..]).unwrap();
        assert_eq!(cache.scan(dir).segments[0].frames.len(), 2);
        let fake_length = u32::from_le_bytes(MAGIC[..4].try_into().unwrap()) as u64;
        old.set_len(marker_offset + 4 + fake_length + 64).unwrap();
        assert!(old.metadata().unwrap().blocks() * 512 < 1 << 20, "fixture must remain sparse");
        let incremental = cache.scan(dir);
        let complete = index_dir(dir);
        assert_eq!(complete, incremental.segments);
        assert_eq!(complete[0].frames.len(), 2);
        assert_eq!(frame_at(&complete, at), Some((at, next)));
    }

    #[test]
    fn history_followup_retention_orders_mixed_width_names_numerically() {
        for byte_limit in [true, false] {
            let folder = crate::test_dir::new("olof-numeric-retention-");
            let dir = folder.path();
            for at in [9, 100, 1000] {
                Writer::write_frames(dir, vec![(frame(1, 1, 1), at, true)]).unwrap();
                std::fs::rename(segment_path(dir, at), dir.join(format!("frames-{at}.olof"))).unwrap();
            }
            if byte_limit {
                Writer::new(dir.to_owned(), u64::MAX).set_max_bytes(1);
                assert!(dir.join("frames-1000.olof").is_file());
                assert_eq!(segments_in(dir).len(), 1);
            } else {
                prune(dir, 101, None);
                assert!(!dir.join("frames-9.olof").exists());
                assert!(dir.join("frames-100.olof").is_file());
                assert!(dir.join("frames-1000.olof").is_file());
            }
        }
    }

    #[test]
    fn confirmed_byte_limit_keeps_the_current_recording_segment() {
        let folder = crate::test_dir::new("olof-confirmed-limit-");
        let mut writer = Writer::new(folder.path().to_owned(), u64::MAX);
        writer.add(frame(1, 1, 1), 1).unwrap();
        let latest = 1 + SEGMENT_MS;
        writer.add(frame(1, 1, 2), latest).unwrap();
        assert_eq!(index_dir(folder.path()).len(), 2);
        writer.set_max_bytes(1);
        writer.add(frame(1, 1, 3), latest + 1).unwrap();
        let remaining = index_dir(folder.path());
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].frames.len(), 2);
    }

    #[test]
    fn recorder_fix2_byte_limit_keeps_the_open_segment_after_clock_steps_back() {
        for cap_before_open in [false, true] {
            let folder = crate::test_dir::new("olof-clock-step-");
            let dir = folder.path();
            let future = 5 * SEGMENT_MS;
            if cap_before_open {
                Writer::write_frames(dir, vec![(frame(1, 1, 9), future, true)]).unwrap();
            }
            let mut writer = Writer::new(dir.to_owned(), if cap_before_open { 1 } else { u64::MAX });
            writer.add(frame(1, 1, 1), 1).unwrap();
            let start = writer.active_segment_start().unwrap();
            if !cap_before_open {
                // An imported future-dated segment can still appear while
                // the writer has its earlier segment open.
                let incoming = crate::test_dir::new("olof-clock-import-");
                Writer::write_frames(incoming.path(), vec![(frame(1, 1, 9), future, true)]).unwrap();
                std::fs::copy(segment_path(incoming.path(), future), segment_path(dir, future)).unwrap();
            }
            writer.set_max_bytes(1);
            writer.add(frame(1, 1, 2), 2).unwrap();
            let remaining = index_dir(dir);
            assert_eq!(remaining.len(), 1);
            assert_eq!(remaining[0].frames.iter().map(|frame| frame.at).collect::<Vec<_>>(), [start, start + 1]);
            writer.add(frame(1, 1, 3), start + SEGMENT_MS).unwrap();
            writer.add(frame(1, 1, 4), start + SEGMENT_MS + 1).unwrap();
            let remaining = index_dir(dir);
            assert_eq!(remaining.len(), 1);
            assert_eq!(remaining[0].frames.iter().map(|frame| frame.at).collect::<Vec<_>>(), [start + SEGMENT_MS, start + SEGMENT_MS + 1]);
        }
    }

    #[test]
    fn recorder_fix2_age_prune_keeps_the_open_segment_after_clock_steps() {
        let folder = crate::test_dir::new("olof-age-clock-step-");
        let dir = folder.path();
        let at = |segment| 1 + segment * SEGMENT_MS;
        Writer::write_frames(dir, vec![(frame(1, 1, 9), at(0), true)]).unwrap();
        let mut writer = Writer::new(dir.to_owned(), u64::MAX);
        writer.add(frame(1, 1, 1), at(1)).unwrap();
        let incoming = crate::test_dir::new("olof-age-clock-import-");
        Writer::write_frames(incoming.path(), [2, 3, 4].into_iter().map(|segment| (frame(1, 1, 9), at(segment), true)).collect()).unwrap();
        for segment in [2, 3, 4] {
            std::fs::copy(segment_path(incoming.path(), at(segment)), segment_path(dir, at(segment))).unwrap();
        }
        prune(dir, at(3) + 1, writer.active_segment_start());
        writer.add(frame(1, 1, 2), at(1) + 1).unwrap();
        let remaining = index_dir(dir);
        assert_eq!(remaining.iter().map(|segment| segment.frames[0].at).collect::<Vec<_>>(), [at(1), at(3), at(4)]);
        assert_eq!(remaining[0].frames.iter().map(|frame| frame.at).collect::<Vec<_>>(), [at(1), at(1) + 1]);
    }

    #[test]
    fn recorder_fix3_trim_ignores_unrelated_olof_files() {
        let folder = crate::test_dir::new("olof-trim-files-");
        let dir = folder.path();
        let mut writer = Writer::new(dir.to_owned(), u64::MAX);
        let latest = 1 + SEGMENT_MS;
        writer.add(frame(1, 1, 1), 1).unwrap();
        writer.add(frame(1, 1, 2), latest).unwrap();
        let old = index_dir(dir);
        let cap = old.iter().map(|segment| std::fs::metadata(&segment.path).unwrap().len()).sum();
        let unrelated = ["a-backup.olof", "frames-.olof", "frames-+1.olof", "frames-18446744073709551616.olof", "frames-backup.olof", "z-backup.olof"];
        let contents = vec![9; 4096];
        for name in unrelated {
            std::fs::write(dir.join(name), &contents).unwrap();
        }
        let kept = || unrelated.iter().all(|name| std::fs::read(dir.join(name)).ok().as_deref() == Some(contents.as_slice()));
        writer.set_max_bytes(cap);
        assert_eq!((index_dir(dir), kept()), (old, true));
        writer.set_max_bytes(1);
        writer.add(frame(1, 1, 3), latest + 1).unwrap();
        let remaining = index_dir(dir);
        assert_eq!((remaining.len(), kept()), (1, true));
        assert_eq!(remaining[0].frames.iter().map(|frame| frame.at).collect::<Vec<_>>(), [latest, latest + 1]);
    }

    #[test]
    fn recorder_fix3_age_prune_ignores_unrelated_olof_files() {
        let folder = crate::test_dir::new("olof-prune-files-");
        let dir = folder.path();
        let at = |segment| 1 + segment * SEGMENT_MS;
        Writer::write_frames(dir, (0..3).map(|segment| (frame(1, 1, 1), at(segment), true)).collect()).unwrap();
        let unrelated = ["a-backup.olof", "frames-.olof", "frames-+1.olof", "frames-18446744073709551616.olof", "frames-backup.olof", "z-backup.olof"];
        for name in unrelated {
            std::fs::write(dir.join(name), b"unrelated file").unwrap();
        }
        prune(dir, at(1) + 1, None);
        let remaining = index_dir(dir);
        let kept = unrelated.iter().all(|name| std::fs::read(dir.join(name)).ok().as_deref() == Some(b"unrelated file"));
        assert_eq!((remaining.iter().map(|segment| segment.frames[0].at).collect::<Vec<_>>(), kept), (vec![at(1), at(2)], true));
    }

    #[test]
    fn keeps_what_changed_and_plays_it_back() {
        let folder = crate::test_dir::new("olo-codec-roundtrip-");
        let dir = folder.path();
        let mut w = Writer::new(dir.to_owned(), 512 << 20);
        let a = frame(200, 130, 10);
        w.add(a.clone(), 1_000).unwrap();
        // One pixel in the second tile row: only that tile goes.
        let mut b = a.clone();
        b.rgba[(70 * 200 + 5) * 4] = 99;
        assert_eq!(b.changed(Some(&a)), vec![(0, 64, 64, 64)]);
        w.add(b.clone(), 2_000).unwrap();
        // Nothing new: nothing kept.
        w.add(b.clone(), 3_000).unwrap();

        let segs = index_dir(dir);
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].frames.iter().map(|f| (f.at, f.key)).collect::<Vec<_>>(), vec![(1_000, true), (2_000, false)]);
        assert_eq!(last_size(&segs), Some((200, 130)));
        assert_eq!(frame_at(&segs, 1_500).unwrap(), (1_000, a.clone()));
        assert_eq!(frame_at(&segs, 9_000).unwrap(), (2_000, b.clone()));
        assert!(frame_at(&segs, 500).is_none());

        let idx = FrameIndex::from_segments(&segs);
        assert_eq!(idx.len(), 2);
        assert_eq!(idx.bounds(), Some((1_000, 2_000)));
        assert_eq!(idx.frame_time(999), None);
        assert_eq!(idx.frame_time(1_000), Some(1_000));
        assert_eq!(idx.frame_time(1_999), Some(1_000));
        assert_eq!(idx.frame_time(2_500), Some(2_000));
        assert_eq!(idx.next_after(0), Some(1_000));
        assert_eq!(idx.next_after(1_000), Some(2_000));
        assert_eq!(idx.next_after(2_000), None);
        assert_eq!(idx.last_size, Some((200, 130)));
    }

    #[test]
    fn owned_player_keeps_state_across_appends_and_jumps() {
        let folder = crate::test_dir::new("olo-codec-owned-player-");
        let dir = folder.path();
        let mut w = Writer::new(dir.to_owned(), 512 << 20);
        let f1 = frame(128, 64, 1);
        let mut f2 = f1.clone();
        f2.rgba[0] = 2;
        let mut f3 = f2.clone();
        f3.rgba[4] = 3;
        w.add(f1.clone(), 100).unwrap();
        w.add(f2.clone(), 200).unwrap();

        let mut known = HashMap::new();
        let segs1 = index_known_in(dir, &mut known);
        let mut p = OwnedPlayer::new(segs1);
        assert_eq!(p.at(150), Some((100, &f1)));
        assert_eq!(p.applied, 1);
        assert_eq!(p.at(200), Some((200, &f2)));
        assert_eq!(p.applied, 2);

        // Append a third frame and update the player: stepping to 300 only applies 1 record.
        w.add(f3.clone(), 300).unwrap();
        let segs2 = index_known_in(dir, &mut known);
        p.update(segs2);
        assert_eq!(p.at(300), Some((300, &f3)));
        assert_eq!(p.applied, 3);
        // Same timestamp again: no work.
        assert_eq!(p.at(350), Some((300, &f3)));
        assert_eq!(p.applied, 3);
        // Jump back rewinds to keyframe.
        assert_eq!(p.at(100), Some((100, &f1)));
        assert_eq!(p.applied, 4);
    }

    #[test]
    fn prune_removes_old_segments_and_keeps_latest() {
        let folder = crate::test_dir::new("olo-codec-prune-");
        let dir = folder.path();
        let a = frame(64, 64, 1);
        let b = frame(64, 64, 2);
        let c = frame(64, 64, 3);
        Writer::write_frames(dir, vec![(a, 1_000, true), (b, 1_000 + SEGMENT_MS, true), (c, 1_000 + 2 * SEGMENT_MS, true)]).unwrap();
        assert_eq!(segments_in(dir).len(), 3);
        prune(dir, 1_000 + SEGMENT_MS + 1, None);
        assert_eq!(segments_in(dir).len(), 2);
    }

    #[test]
    fn edges_are_partial_tiles_and_decode_rgba_guards_bounds() {
        let f = frame(130, 70, 0);
        let all = f.changed(None);
        assert_eq!(all.len(), 3 * 2);
        assert!(all.contains(&(128, 64, 2, 6)));

        let mut raw = Vec::new();
        raw.extend_from_slice(&2u32.to_le_bytes());
        raw.extend_from_slice(&2u32.to_le_bytes());
        raw.extend_from_slice(&[7u8; 16]);
        assert_eq!(Frame::decode_rgba(&raw), Some(Frame { width: 2, height: 2, rgba: vec![7; 16] }));
        assert_eq!(Frame::decode_rgba(&raw[..10]), None);
        let mut overflow = Vec::new();
        overflow.extend_from_slice(&u32::MAX.to_le_bytes());
        overflow.extend_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(Frame::decode_rgba(&overflow), None);
    }

    fn write_raw_segment(dir: &Path, name: &str, record: &[u8], declared_len: Option<u32>) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        let mut raw = Vec::new();
        raw.extend_from_slice(MAGIC);
        raw.extend_from_slice(&declared_len.unwrap_or(record.len() as u32).to_le_bytes());
        raw.extend_from_slice(record);
        std::fs::write(&path, raw).unwrap();
        path
    }

    #[test]
    fn rejects_olof_zstd_bomb_and_crafted_headers() {
        let folder = crate::test_dir::new("olo-codec-crafted-olof-");
        let dir = folder.path();
        let keep = frame(64, 64, 9);

        // 1. Record header declares 2 GiB on a 40-byte file: refused before allocating.
        let mut rec = Vec::new();
        rec.extend_from_slice(&1_000u64.to_le_bytes());
        rec.extend_from_slice(&64u32.to_le_bytes());
        rec.extend_from_slice(&64u32.to_le_bytes());
        rec.push(1);
        rec.extend_from_slice(&0u32.to_le_bytes());
        let p_trunc = write_raw_segment(dir, "frames-0001.olof", &rec, Some(0x7FFF_FFFF));
        assert!(index_segment(&p_trunc).unwrap().is_empty());
        let mut dst = keep.clone();
        assert!(apply(&p_trunc, 8, &mut dst).is_none());
        assert_eq!(dst, keep);

        // 2. Record names absurd frame dimensions (100_000 x 100_000): refused before allocating.
        let mut rec = Vec::new();
        rec.extend_from_slice(&2_000u64.to_le_bytes());
        rec.extend_from_slice(&100_000u32.to_le_bytes());
        rec.extend_from_slice(&100_000u32.to_le_bytes());
        rec.push(1);
        rec.extend_from_slice(&0u32.to_le_bytes());
        let p_dim = write_raw_segment(dir, "frames-0002.olof", &rec, None);
        let segs = vec![Segment { path: p_dim, frames: vec![Entry { at: 2_000, key: true, offset: 8 }] }];
        assert!(frame_at(&segs, 2_000).is_none());

        // Even if the file is large enough, reject the dimensions before reading the payload.
        let padded = write_raw_segment(dir, "frames-0002b.olof", &rec, Some(1 << 20));
        let mut file = std::fs::OpenOptions::new().read(true).write(true).open(padded).unwrap();
        file.set_len(8 + 4 + (1 << 20)).unwrap();
        assert!(apply_from(&mut file, 8, &mut dst).is_none());
        assert!(file.stream_position().unwrap() <= 8 + 4 + RECORD_HEADER_BYTES as u64);
        assert_eq!(dst, keep);

        // 3. Record names tile_count or tile clen bigger than the record holds.
        let mut rec = Vec::new();
        rec.extend_from_slice(&3_000u64.to_le_bytes());
        rec.extend_from_slice(&64u32.to_le_bytes());
        rec.extend_from_slice(&64u32.to_le_bytes());
        rec.push(1);
        rec.extend_from_slice(&1_000_000u32.to_le_bytes());
        let p_tcnt = write_raw_segment(dir, "frames-0003a.olof", &rec, None);
        let segs = vec![Segment { path: p_tcnt, frames: vec![Entry { at: 3_000, key: true, offset: 8 }] }];
        assert!(frame_at(&segs, 3_000).is_none());

        let mut rec = Vec::new();
        rec.extend_from_slice(&3_000u64.to_le_bytes());
        rec.extend_from_slice(&64u32.to_le_bytes());
        rec.extend_from_slice(&64u32.to_le_bytes());
        rec.push(1);
        rec.extend_from_slice(&1u32.to_le_bytes());
        for v in [0u16, 0, 64, 64] {
            rec.extend_from_slice(&v.to_le_bytes());
        }
        rec.extend_from_slice(&u32::MAX.to_le_bytes());
        let p_clen = write_raw_segment(dir, "frames-0003.olof", &rec, None);
        let segs = vec![Segment { path: p_clen, frames: vec![Entry { at: 3_000, key: true, offset: 8 }] }];
        assert!(frame_at(&segs, 3_000).is_none());

        // 3b. Out-of-bounds tile and duplicate overlapping tiles exceeding frame bytes.
        let tile_z = zstd::encode_all(&vec![0u8; 64 * 64 * 4][..], 3).unwrap();
        let mut rec = Vec::new();
        rec.extend_from_slice(&3_500u64.to_le_bytes());
        rec.extend_from_slice(&64u32.to_le_bytes());
        rec.extend_from_slice(&64u32.to_le_bytes());
        rec.push(1);
        rec.extend_from_slice(&1u32.to_le_bytes());
        for v in [60u16, 0, 10, 10] {
            rec.extend_from_slice(&v.to_le_bytes());
        }
        rec.extend_from_slice(&(tile_z.len() as u32).to_le_bytes());
        rec.extend_from_slice(&tile_z);
        let p_oob = write_raw_segment(dir, "frames-0003b.olof", &rec, None);
        let segs = vec![Segment { path: p_oob, frames: vec![Entry { at: 3_500, key: true, offset: 8 }] }];
        assert!(frame_at(&segs, 3_500).is_none());

        let mut rec = Vec::new();
        rec.extend_from_slice(&3_600u64.to_le_bytes());
        rec.extend_from_slice(&64u32.to_le_bytes());
        rec.extend_from_slice(&64u32.to_le_bytes());
        rec.push(1);
        rec.extend_from_slice(&2u32.to_le_bytes());
        for _ in 0..2 {
            for v in [0u16, 0, 64, 64] {
                rec.extend_from_slice(&v.to_le_bytes());
            }
            rec.extend_from_slice(&(tile_z.len() as u32).to_le_bytes());
            rec.extend_from_slice(&tile_z);
        }
        let p_dup = write_raw_segment(dir, "frames-0003c.olof", &rec, None);
        let segs = vec![Segment { path: p_dup, frames: vec![Entry { at: 3_600, key: true, offset: 8 }] }];
        assert!(frame_at(&segs, 3_600).is_none());

        // 4. Small compressed zstd bomb (~1 KiB) expanding to 8 MiB for a 64x64 (16 KiB) tile.
        let huge = vec![0u8; 8 * 1024 * 1024];
        for (idx, bomb) in [zstd::encode_all(&huge[..], 3).unwrap(), zstd::bulk::compress(&huge, 3).unwrap()].into_iter().enumerate() {
            let mut rec = Vec::new();
            rec.extend_from_slice(&4_000u64.to_le_bytes());
            rec.extend_from_slice(&64u32.to_le_bytes());
            rec.extend_from_slice(&64u32.to_le_bytes());
            rec.push(1);
            rec.extend_from_slice(&1u32.to_le_bytes());
            for v in [0u16, 0, 64, 64] {
                rec.extend_from_slice(&v.to_le_bytes());
            }
            rec.extend_from_slice(&(bomb.len() as u32).to_le_bytes());
            rec.extend_from_slice(&bomb);
            let p_bomb = write_raw_segment(dir, &format!("frames-bomb-{idx}.olof"), &rec, None);
            let segs = vec![Segment { path: p_bomb, frames: vec![Entry { at: 4_000, key: true, offset: 8 }] }];
            assert!(frame_at(&segs, 4_000).is_none());
        }
    }

    #[test]
    fn astra_f5_supports_4k_at_3x_and_validates_last_size() {
        // 3840x2160 at 3x = 11520x6480 = 298,598,400 RGBA bytes (> 256 MiB).
        let (w, h) = (11_520usize, 6_480usize);
        let mut raw = vec![0u8; 8 + w * h * 4];
        raw[0..4].copy_from_slice(&(w as u32).to_le_bytes());
        raw[4..8].copy_from_slice(&(h as u32).to_le_bytes());
        let decoded = Frame::decode_rgba(&raw);
        assert!(decoded.is_some(), "4K@3x (11520x6480) capture must decode on local path");

        // last_size must reject absurd/corrupt dimensions the decoder would refuse.
        let folder = crate::test_dir::new("olo-codec-f5-last-size-");
        let dir = folder.path();
        let mut rec = Vec::new();
        rec.extend_from_slice(&1_000u64.to_le_bytes());
        rec.extend_from_slice(&100_000u32.to_le_bytes());
        rec.extend_from_slice(&100_000u32.to_le_bytes());
        rec.push(1);
        rec.extend_from_slice(&0u32.to_le_bytes());
        let p = write_raw_segment(dir, "frames-bad-dim.olof", &rec, None);
        let segs = vec![Segment { path: p, frames: vec![Entry { at: 1_000, key: true, offset: 8 }] }];
        assert_eq!(last_size(&segs), None, "last_size must not advertise invalid dimensions");
    }

    #[test]
    fn astra_f8_rejects_excess_noncanonical_small_tiles_in_olof() {
        let folder = crate::test_dir::new("olo-codec-f8-olof-small-tiles-");
        let dir = folder.path();
        // A 64x64 frame has 1 canonical 64x64 grid tile; 64 tiny 1x1 tiles fit
        // within frame_bytes but exceed the canonical grid count and positions.
        let tiny = zstd::encode_all(&[1u8, 2, 3, 4][..], 3).unwrap();
        let mut rec = Vec::new();
        rec.extend_from_slice(&1_000u64.to_le_bytes());
        rec.extend_from_slice(&64u32.to_le_bytes());
        rec.extend_from_slice(&64u32.to_le_bytes());
        rec.push(1);
        rec.extend_from_slice(&64u32.to_le_bytes());
        for i in 0..64u16 {
            for v in [i, 0, 1, 1] {
                rec.extend_from_slice(&v.to_le_bytes());
            }
            rec.extend_from_slice(&(tiny.len() as u32).to_le_bytes());
            rec.extend_from_slice(&tiny);
        }
        let p = write_raw_segment(dir, "frames-small.olof", &rec, None);
        let segs = vec![Segment { path: p, frames: vec![Entry { at: 1_000, key: true, offset: 8 }] }];
        assert!(frame_at(&segs, 1_000).is_none(), "non-canonical excess tile table must be rejected");
    }

    #[test]
    fn astra_f19_failed_multirecord_seek_does_not_poison_cache() {
        let folder = crate::test_dir::new("olo-codec-f19-poison-");
        let dir = folder.path();
        let a = frame(64, 64, 10);
        let b = frame(64, 64, 20);
        Writer::write_frames(dir, vec![(a.clone(), 100, true), (b.clone(), 200, false)]).unwrap();
        let seg_path = segments_in(dir)[0].clone();
        // Append a third record C at t=300 with valid header + invalid zstd payload.
        let mut bad_rec = Vec::new();
        bad_rec.extend_from_slice(&300u64.to_le_bytes());
        bad_rec.extend_from_slice(&64u32.to_le_bytes());
        bad_rec.extend_from_slice(&64u32.to_le_bytes());
        bad_rec.push(0); // delta
        bad_rec.extend_from_slice(&1u32.to_le_bytes());
        for v in [0u16, 0, 64, 64] {
            bad_rec.extend_from_slice(&v.to_le_bytes());
        }
        let garbage = b"not-valid-zstd";
        bad_rec.extend_from_slice(&(garbage.len() as u32).to_le_bytes());
        bad_rec.extend_from_slice(garbage);
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&seg_path).unwrap();
            f.write_all(&(bad_rec.len() as u32).to_le_bytes()).unwrap();
            f.write_all(&bad_rec).unwrap();
        }
        let segs = index_dir(dir);
        assert_eq!(segs[0].frames.len(), 3);
        let mut p = OwnedPlayer::new(segs);
        // Cache frame A.
        assert_eq!(p.at(100), Some((100, &a)));
        // Seek past valid delta B to damaged record C -> fails.
        assert_eq!(p.at(300), None);
        // Seeking A again must return A's pixels, NOT B's poisoned pixels!
        assert_eq!(p.at(100), Some((100, &a)));
    }

    #[test]
    fn indexing_an_equal_sized_replacement_picks_up_its_new_timestamp() {
        let folder = crate::test_dir::new("olof-same-size-");
        let dir = folder.path();
        let image = frame(2, 2, 7);
        Writer::write_frames(dir, vec![(image.clone(), 100, true)]).unwrap();
        let mut known = HashMap::new();
        let old = index_known_in(dir, &mut known);
        let mut cache = SegmentCache::new();
        assert_eq!(cache.scan(dir).segments, old);
        let replacement = dir.join("new");
        Writer::write_frames(&replacement, vec![(image, 200, true)]).unwrap();
        let path = segment_path(&replacement, 200);
        assert_eq!(path.metadata().unwrap().len(), old[0].path.metadata().unwrap().len());
        std::fs::rename(path, &old[0].path).unwrap();
        assert_eq!(cache.scan(dir).segments[0].frames[0].at, 200);
        assert_eq!(index_known_in(dir, &mut known)[0].frames[0].at, 200);
    }

    #[test]
    fn astra_f20_replaced_segment_invalidates_unlinked_fd() {
        let folder = crate::test_dir::new("olo-codec-f20-replace-");
        let dir = folder.path();
        let f1 = frame(64, 64, 11);
        let f2 = frame(64, 64, 22);
        Writer::write_frames(dir, vec![(f1.clone(), 100, true)]).unwrap();
        let seg_path = segments_in(dir)[0].clone();
        let mut p = OwnedPlayer::new(index_dir(dir));
        assert_eq!(p.at(100), Some((100, &f1)));

        // Build a replacement file with identical first entry (same at/key/offset)
        // plus a second frame at t=200, then atomically rename it over `seg_path`.
        let tmp_dir = dir.join("tmp");
        Writer::write_frames(&tmp_dir, vec![(f1.clone(), 100, true), (f2.clone(), 200, false)]).unwrap();
        let new_file = segments_in(&tmp_dir)[0].clone();
        std::fs::rename(&new_file, &seg_path).unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);

        p.update(index_dir(dir));
        assert_eq!(p.at(200), Some((200, &f2)), "OwnedPlayer must reopen replaced segment inode");
    }

    #[test]
    fn history_fix4_player_rechecks_the_decoded_inode_after_probing_another_segment() {
        for valid_probe in [true, false] {
            let folder = crate::test_dir::new("olof-player-probe-inode-");
            let dir = folder.path();
            let original = frame(1, 1, 1);
            let replacement = frame(1, 1, 2);
            let second = frame(1, 1, 3);
            let start = 100;
            let next = start + SEGMENT_MS;
            Writer::write_frames(dir, vec![(original.clone(), start, true), (second.clone(), next, true)]).unwrap();
            let initial = index_dir(dir);
            let mut player = OwnedPlayer::new(initial.clone());
            assert_eq!(player.at(start), Some((start, &original)));
            if valid_probe {
                assert_eq!(player.frame_chain_sizes(next), Some(vec![(1, 1)]));
            } else {
                let next_path = segment_path(dir, next);
                let saved = std::fs::read(&next_path).unwrap();
                std::fs::write(&next_path, MAGIC).unwrap();
                assert_eq!(player.frame_chain_sizes(next), None);
                std::fs::write(&next_path, saved).unwrap();
            }

            let other = crate::test_dir::new("olof-player-replacement-");
            Writer::write_frames(other.path(), vec![(replacement.clone(), start, true)]).unwrap();
            std::fs::rename(segment_path(other.path(), start), segment_path(dir, start)).unwrap();
            let updated = index_dir(dir);
            assert_eq!(updated, initial, "the replacement has identical frame marks and offsets");
            player.update(updated);
            assert_eq!(player.at(start), Some((start, &replacement)));
            assert_eq!(player.at(next), Some((next, &second)));
        }
    }

    #[test]
    fn astra_f21_header_only_empty_segment_does_not_hide_later_frames() {
        let folder = crate::test_dir::new("olo-codec-f21-empty-seg-");
        let dir = folder.path();
        let f1 = frame(64, 64, 33);
        let f2 = frame(64, 64, 44);
        Writer::write_frames(dir, vec![(f1.clone(), 100, true), (f2.clone(), 100 + 2 * SEGMENT_MS, true)]).unwrap();
        // Insert a header-only empty segment sorted strictly between the two valid ones.
        let empty_path = dir.join(format!("frames-{:016}.olof", 100 + SEGMENT_MS));
        std::fs::write(&empty_path, MAGIC).unwrap();

        let segs_raw = vec![
            Segment { path: segments_in(dir)[0].clone(), frames: index_segment(&segments_in(dir)[0]).unwrap() },
            Segment { path: empty_path.clone(), frames: vec![] },
            Segment { path: segments_in(dir)[2].clone(), frames: index_segment(&segments_in(dir)[2]).unwrap() },
        ];
        // Direct Player / OwnedPlayer with an empty segment in the middle.
        let mut p = Player::new(&segs_raw);
        assert_eq!(p.at(100 + 2 * SEGMENT_MS + 50), Some(&f2));
        let mut op = OwnedPlayer::new(segs_raw);
        assert_eq!(op.at(100 + 2 * SEGMENT_MS + 50), Some((100 + 2 * SEGMENT_MS, &f2)));

        // Also index_dir must find f2 cleanly.
        let mut op2 = OwnedPlayer::new(index_dir(dir));
        assert_eq!(op2.at(100 + 2 * SEGMENT_MS + 50), Some((100 + 2 * SEGMENT_MS, &f2)));
    }

    #[test]
    fn review2_f19_fifo_and_symlink_olof_never_hang_or_follow() {
        let folder = crate::test_dir::new("olo-codec-r2-f19-fifo-");
        let dir = folder.path();

        // Create a real FIFO named `frames-0001.olof` with no writer; opening it
        // without O_NONBLOCK hangs indefinitely!
        let fifo = dir.join("frames-0001.olof");
        let status = std::process::Command::new("mkfifo").arg(&fifo).status().expect("mkfifo");
        assert!(status.success());

        // Also create a symlink pointing to a real segment outside `dir`.
        let outside_folder = crate::test_dir::new("olo-codec-r2-f19-outside-");
        let outside = outside_folder.path();
        let f_out = frame(64, 64, 55);
        Writer::write_frames(outside, vec![(f_out.clone(), 500, true)]).unwrap();
        let outside_seg = segments_in(outside)[0].clone();
        let link = dir.join("frames-0002.olof");
        std::os::unix::fs::symlink(&outside_seg, &link).unwrap();

        // Run inside a worker thread with a strict timeout so a failing unfixed
        // implementation fails promptly instead of wedging the test runner.
        let dir_c = dir.to_owned();
        let link_c = link.clone();
        let fifo_c = fifo.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let segs = index_dir(&dir_c);
            let mut known = HashMap::new();
            let segs2 = index_known_in(&dir_c, &mut known);
            let direct_fifo = vec![Segment { path: fifo_c, frames: vec![Entry { at: 100, key: true, offset: 8 }] }];
            let ls_fifo = last_size(&direct_fifo);
            let fa_fifo = frame_at(&direct_fifo, 100);
            let direct_link = vec![Segment { path: link_c, frames: vec![Entry { at: 500, key: true, offset: 8 }] }];
            let ls_link = last_size(&direct_link);
            let fa_link = frame_at(&direct_link, 500);
            let _ = tx.send((segs.len(), segs2.len(), ls_fifo, fa_fifo.is_some(), ls_link, fa_link.is_some()));
        });
        let (n1, n2, ls_fifo, fa_fifo, ls_link, fa_link) = rx.recv_timeout(Duration::from_secs(2)).expect("olof hung on FIFO!");
        assert_eq!(n1, 0, "index_dir must skip FIFOs and symlinks");
        assert_eq!(n2, 0, "index_known_in must skip FIFOs and symlinks");
        assert_eq!(ls_fifo, None, "last_size must reject FIFO");
        assert!(!fa_fifo, "frame_at must reject FIFO");
        assert_eq!(ls_link, None, "last_size must reject symlink");
        assert!(!fa_link, "frame_at must reject symlink");
    }

    #[test]
    fn review2_f39_resize_is_marked_keyframe_and_legacy_resize_plays_back() {
        let folder = crate::test_dir::new("olo-codec-r2-f39-resize-");
        let dir = folder.path();
        let f1 = frame(64, 64, 10);
        let f2 = frame(128, 64, 20);
        let mut f3 = f2.clone();
        f3.rgba[0] = 99;

        // 1. New Writer::add on resize within 30s must mark the resize record as keyframe.
        let mut w = Writer::new(dir.to_owned(), 512 << 20);
        w.add(f1.clone(), 1_000).unwrap();
        w.add(f2.clone(), 2_000).unwrap();
        w.add(f3.clone(), 3_000).unwrap();
        let segs = index_dir(dir);
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].frames.len(), 3);
        assert!(segs[0].frames[1].key, "Writer::add must mark dimension change as keyframe");
        assert_eq!(frame_at(&segs, 2_000), Some((2_000, f2.clone())));
        assert_eq!(frame_at(&segs, 3_000), Some((3_000, f3.clone())));

        // 2. Legacy recording: full-grid resize with key flag = 0 must still play back,
        //    while a partial (non-full-grid) mismatched-size delta must still be rejected.
        let legacy_dir_folder = crate::test_dir::new("olo-codec-r2-f39-legacy-");
        let legacy_dir = legacy_dir_folder.path();
        let seg_path = segments_in(dir)[0].clone();
        let mut raw = std::fs::read(&seg_path).unwrap();
        // Flip the key byte of record #1 (offset + 4 + 16) from 1 to 0.
        let rec1_key_pos = segs[0].frames[1].offset as usize + 4 + 16;
        assert_eq!(raw[rec1_key_pos], 1);
        raw[rec1_key_pos] = 0;
        std::fs::write(legacy_dir.join("frames-0000000000001000.olof"), raw).unwrap();

        let lsegs = index_dir(legacy_dir);
        assert!(!lsegs[0].frames[1].key);
        let mut p = OwnedPlayer::new(lsegs.clone());
        assert_eq!(p.at(1_000), Some((1_000, &f1)));
        assert_eq!(p.at(2_000), Some((2_000, &f2)), "legacy full-grid resize with key=0 must play back");
        assert_eq!(p.at(3_000), Some((3_000, &f3)), "delta after legacy resize must play back");
    }

    #[test]
    fn review2_f34_and_f41_incremental_cache_and_empty_player_reset() {
        let folder = crate::test_dir::new("olo-codec-r2-f34-cache-");
        let dir = folder.path();
        let f1 = frame(64, 64, 1);
        let f2 = frame(64, 64, 2);
        let f3 = frame(128, 64, 3);
        let mut w = Writer::new(dir.to_owned(), 512 << 20);
        w.add(f1.clone(), 100).unwrap();
        w.add(f2.clone(), 200).unwrap();

        let mut cache = SegmentCache::new();
        let s1 = cache.scan(dir);
        assert!(s1.changed);
        assert_eq!(s1.scanned_records, 2);
        assert_eq!(s1.last_size, Some((64, 64)));

        // Unchanged scan does zero record reads.
        let s1_again = cache.scan(dir);
        assert!(!s1_again.changed);
        assert_eq!(s1_again.scanned_records, 0);

        // Appending 1 frame scans ONLY that 1 newly added record (not all 3).
        w.add(f3.clone(), 300).unwrap();
        let s2 = cache.scan(dir);
        assert!(s2.changed && !s2.replaced);
        assert_eq!(s2.scanned_records, 1, "append must scan only the new record, not rescan the whole segment");
        assert_eq!(s2.last_size, Some((128, 64)));
        assert_eq!(s2.segments[0].frames.len(), 3);

        // Equal-size inode replacement is detected cleanly.
        let seg_path = s2.segments[0].path.clone();
        let tmp_dir = dir.join("tmp");
        let g1 = frame(64, 64, 9);
        Writer::write_frames(&tmp_dir, vec![(g1.clone(), 100, true)]).unwrap();
        let repl = segments_in(&tmp_dir)[0].clone();
        std::fs::rename(&repl, &seg_path).unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let s3 = cache.scan(dir);
        assert!(s3.changed && s3.replaced, "replaced segment inode must be flagged");
        assert_eq!(s3.last_size, Some((64, 64)));

        // Empty update clears OwnedPlayer completely (never serves stale pixels).
        let mut player = OwnedPlayer::new(s3.segments);
        assert_eq!(player.at(100), Some((100, &g1)));
        player.update(Vec::new());
        assert_eq!(player.at(100), None);
        assert!(player.frame.rgba.is_empty());
    }
}
