//! `olo-rex-link screen history-stream NAME`: zero-polling history follower and
//! on-demand recorded-frame server (`frame_at`) for one Agent Screen.
//!
//! Architecture (single `poll`, zero polling at rest):
//! - Watches `$XDG_STATE_HOME/olo/screens/NAME` via `inotify` (watching the
//!   deepest existing ancestor with fixed-point step-down when the screen's
//!   folder does not yet exist, removing moved watches explicitly, verifying
//!   directory inodes, and rebuilding the inotify instance on `IN_Q_OVERFLOW`).
//! - Streams incremental `actions.jsonl` lines in bounded batches
//!   (`HistoryMsg::Actions`, with `reset: true` on initial load, clear,
//!   truncation, or inode replacement) and chunked incremental `.olof` frame
//!   index marks (`HistoryMsg::Index`, using a per-segment `(path, dev, ino)`
//!   cursor so appends never re-clone the full index and inode replacements
//!   never serve stale pixels).
//! - Reads NDJSON `{"op":"frame_at","req":N,"at":MS}` lines on stdin chunk by
//!   chunk, enforcing `MAX_HISTORY_REQ_LINE` immediately and keeping only the
//!   latest complete request plus one bounded partial line.
//! - Uses non-blocking cancellable stdout writes so a stalled reader never
//!   defeats stdin EOF or signal exit.
//! - Decodes frames with `olo_screen_codec::olof::OwnedPlayer` and encodes
//!   responses with `olo_screen_codec::tiles::encode_delta` (`PackedStream`,
//!   zstd level 1) after validating physical geometry against wire limits.
//! - Sleeps indefinitely in `poll(..., -1)` at rest (0 wakeups/s, 0% CPU,
//!   0 bytes/s); exits immediately on stdin EOF, broken stdout, or signal.

use std::ffi::CString;
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{FileExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use olo_rex_link::screen_wire::{HistoryFrameMark, HistoryMsg, HistoryRequest, MAX_DIM, MAX_FRAME_PIXELS, MAX_HISTORY_REQ_LINE, MAX_SERVER_PAYLOAD, MSG_HISTORY_FRAME, encode_history_msg};
use olo_screen_codec::checked_net_frame_bytes;
use olo_screen_codec::history_files::{ActionTimestamp, MAX_ACTION_LOG_READ_BYTES, action_object_text, action_timestamp_end};
use olo_screen_codec::olof::{Frame, OwnedPlayer, Segment, SegmentCache};
use olo_screen_codec::tiles::{DeltaEncoder, TileEncoding};
use serde_json::Value;

use crate::screens::{CancelFd, OwnedFd, open_regular_at, open_verified_subdir, screens_state_dir, set_nonblocking, timeout_ms_ceil, valid_name, write_all_cancellable};

/// Brief coalesce window after `inotify` writes so multi-write `.olof` records
/// and rapid action bursts flush cleanly without extra messages, then return
/// immediately to infinite `poll(..., -1)`.
const COALESCE_DELAY: Duration = Duration::from_millis(25);

/// Bounded action batch limits per `HistoryMsg::Actions` message.
const ACTIONS_BATCH_BYTES: usize = 2 * 1024 * 1024;
const ACTIONS_BATCH_LINES: usize = 10_000;
/// Maximum size of a single JSON action line read intact (independently of the
/// 2 MiB batch read buffer, staying well under `MAX_HISTORY_ACTIONS_PAYLOAD`).
pub(crate) const MAX_ACTION_RECORD_BYTES: usize = 8 * 1024 * 1024;
/// Index-preserving placeholder for a valid action that exceeds the wire row limit.
/// The index matches `olo-screen history --export --part`.
const OVERSIZED_ACTION_PLACEHOLDER: &str = r#"{"at":0,"ms":0,"kind":"oversized","args":[]}"#;

/// Bounded frame mark chunk size per `HistoryMsg::Index` message (~590 KiB),
/// so recordings exceeding 1,000,000 frames stream cleanly in reset+append chunks.
const INDEX_CHUNK_MARKS: usize = 65_536;

const DIR_MASK: u32 =
    libc::IN_CREATE | libc::IN_DELETE | libc::IN_MODIFY | libc::IN_CLOSE_WRITE | libc::IN_MOVED_FROM | libc::IN_MOVED_TO | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_ONLYDIR;

const ANCESTOR_MASK: u32 = libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_ONLYDIR;

fn dir_dev_ino(path: &Path) -> Option<(u64, u64)> {
    // Finding 6: never follow symlink screen directories when verifying watch identity.
    let meta = std::fs::symlink_metadata(path).ok()?;
    meta.file_type().is_dir().then_some((meta.dev(), meta.ino()))
}

fn is_permanent_watch_err(err: &io::Error) -> bool {
    matches!(err.raw_os_error(), Some(libc::ENOSPC | libc::EMFILE | libc::ENFILE | libc::ENOMEM | libc::EACCES | libc::EPERM))
}

/// Single-target `inotify` watcher with fixed-point ancestor step-down,
/// ancestor directory watching (up to 2 levels above `target` so moving
/// `$XDG_STATE_HOME/olo/screens` or `olo` never strands the follower, Finding 49),
/// directory `(dev, ino)` tracking, explicit removal of moved watches, and
/// full rebuild on `IN_Q_OVERFLOW`.
struct TargetWatch {
    ifd: OwnedFd,
    target: PathBuf,
    wd: Option<i32>,
    watched: Option<PathBuf>,
    dev_ino: Option<(u64, u64)>,
    want_child: Option<String>,
    /// Up to 2 existing parent directories above `watched` (`screens`, `olo`),
    /// stored as `(dir_path, expected_child_name, wd, dev_ino)`.
    ancestors: Vec<(PathBuf, String, i32, (u64, u64))>,
}

impl TargetWatch {
    fn new(target: PathBuf) -> io::Result<Self> {
        // SAFETY: creates a non-blocking, close-on-exec inotify descriptor.
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { ifd: OwnedFd::new(fd), target, wd: None, watched: None, dev_ino: None, want_child: None, ancestors: Vec::new() })
    }

    fn rebuild(&mut self) -> io::Result<()> {
        let fresh = Self::new(self.target.clone())?;
        self.ifd = fresh.ifd;
        self.wd = None;
        self.watched = None;
        self.dev_ino = None;
        self.want_child = None;
        self.ancestors.clear();
        Ok(())
    }

    fn fd(&self) -> i32 {
        self.ifd.raw()
    }

    fn is_at_target(&self) -> bool {
        self.want_child.is_none() && self.watched.as_deref() == Some(self.target.as_path())
    }

    fn clear_watch(&mut self) {
        if let Some(wd) = self.wd.take() {
            // SAFETY: `self.ifd` is valid and `wd` came from `inotify_add_watch`.
            unsafe {
                libc::inotify_rm_watch(self.ifd.raw(), wd);
            }
        }
        for (_, _, awd, _) in self.ancestors.drain(..) {
            // SAFETY: `self.ifd` is valid and `awd` came from `inotify_add_watch`.
            unsafe {
                libc::inotify_rm_watch(self.ifd.raw(), awd);
            }
        }
        self.watched = None;
        self.dev_ino = None;
        self.want_child = None;
    }

    /// Explicitly drop a moved/deleted watch descriptor from the kernel
    /// (unless `IN_IGNORED` already dropped it), clearing our active watch
    /// and any descendant watches when either the target or a watched ancestor
    /// was moved/deleted (Finding 49).
    fn handle_self_event(&mut self, wd: i32, already_ignored: bool) -> bool {
        if !already_ignored {
            // SAFETY: drop moved watch so old moved-away inodes never leak watches.
            unsafe {
                libc::inotify_rm_watch(self.ifd.raw(), wd);
            }
        }
        let hit_primary = self.wd == Some(wd);
        let hit_ancestor = self.ancestors.iter().any(|(_, _, awd, _)| *awd == wd);
        if hit_primary || hit_ancestor {
            if hit_primary {
                self.wd = None;
            }
            if hit_ancestor {
                self.ancestors.retain(|(_, _, awd, _)| *awd != wd);
            }
            self.clear_watch();
            true
        } else {
            false
        }
    }

    /// True if `wd` is one of our watched ancestor directories and `fname`
    /// matches the child component leading toward `self.target`.
    fn ancestor_event_matches(&self, wd: i32, fname: &str) -> bool {
        self.ancestors.iter().any(|(_, child, awd, _)| *awd == wd && (child.is_empty() || fname == child))
    }

    /// Desired ancestor directories above `watched` (`screens`, `olo`) that
    /// currently exist as real directories, up to 2 levels.
    fn desired_ancestors(&self, watched: &Path) -> Vec<(PathBuf, String)> {
        let mut out = Vec::with_capacity(2);
        let mut cur = watched;
        for _ in 0..2 {
            let Some(parent) = cur.parent() else { break };
            if parent.as_os_str().is_empty() || parent == Path::new("/") {
                break;
            }
            let child = cur.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if dir_dev_ino(parent).is_some() {
                out.push((parent.to_path_buf(), child));
            }
            cur = parent;
        }
        out
    }

    fn ancestors_current(&self, want_anc: &[(PathBuf, String)]) -> bool {
        if self.ancestors.len() != want_anc.len() {
            return false;
        }
        self.ancestors.iter().zip(want_anc.iter()).all(|((p, c, _, id), (wp, wc))| p == wp && c == wc && dir_dev_ino(p) == Some(*id))
    }

    /// Reconcile watch to `self.target` (or its deepest existing ancestor) PLUS
    /// up to 2 ancestor levels above it, looping to a fixed point to eliminate
    /// `mkdir -p` and ancestor-rename TOCTOU races (Finding 49).
    fn reconcile(&mut self) -> io::Result<bool> {
        let mut changed = false;
        let mut permanent_err: Option<io::Error> = None;
        for _ in 0..16 {
            let (want_path, want_child) = deepest_existing(&self.target);
            let Some(cur_id) = dir_dev_ino(&want_path) else {
                continue;
            };
            let want_anc = self.desired_ancestors(&want_path);
            if self.watched.as_ref() == Some(&want_path) && self.want_child == want_child && self.dev_ino == Some(cur_id) && self.ancestors_current(&want_anc) {
                if let Some(child) = &self.want_child
                    && !child.is_empty()
                    && want_path.join(child).is_dir()
                {
                    // Child appeared after our previous watch install; step down.
                } else {
                    break;
                }
            }
            self.clear_watch();
            let mask = if want_child.is_none() { DIR_MASK } else { ANCESTOR_MASK };
            let Ok(c) = CString::new(want_path.as_os_str().as_bytes()) else { break };
            // SAFETY: `self.ifd` is valid and `c` is NUL-terminated.
            let wd = unsafe { libc::inotify_add_watch(self.ifd.raw(), c.as_ptr(), mask) };
            if wd >= 0 {
                let after_id = dir_dev_ino(&want_path).unwrap_or(cur_id);
                self.wd = Some(wd);
                self.watched = Some(want_path.clone());
                self.dev_ino = Some(after_id);
                self.want_child = want_child.clone();
                changed = true;

                // Install watches on up to 2 ancestor levels (`screens`, `olo`) so
                // renaming an ancestor delivers `IN_MOVE_SELF` immediately.
                let mut ancestor_raced = false;
                for (ap, achild) in &want_anc {
                    let Some(aid_before) = dir_dev_ino(ap) else {
                        ancestor_raced = true;
                        break;
                    };
                    let Ok(ac) = CString::new(ap.as_os_str().as_bytes()) else { continue };
                    // SAFETY: `self.ifd` is valid and `ac` is NUL-terminated.
                    let awd = unsafe { libc::inotify_add_watch(self.ifd.raw(), ac.as_ptr(), ANCESTOR_MASK) };
                    if awd >= 0 {
                        let aid_after = dir_dev_ino(ap).unwrap_or(aid_before);
                        self.ancestors.push((ap.clone(), achild.clone(), awd, aid_after));
                        if aid_after != aid_before {
                            ancestor_raced = true;
                            break;
                        }
                    } else {
                        let err = io::Error::last_os_error();
                        if is_permanent_watch_err(&err) {
                            permanent_err = Some(err);
                            break;
                        }
                        ancestor_raced = true;
                        break;
                    }
                }
                if permanent_err.is_some() {
                    break;
                }
                if after_id != cur_id || ancestor_raced || dir_dev_ino(&want_path) != Some(after_id) {
                    continue;
                }
                // Close TOCTOU window where awaited child appeared between `is_dir()` and `inotify_add_watch`.
                if let Some(child) = &want_child
                    && !child.is_empty()
                    && want_path.join(child).is_dir()
                {
                    continue;
                }
                break;
            }
            let err = io::Error::last_os_error();
            if is_permanent_watch_err(&err) {
                permanent_err = Some(err);
                break;
            }
            // Directory disappeared mid-reconcile; loop to fall back to surviving ancestor.
        }
        if let Some(err) = permanent_err {
            return Err(err);
        }
        Ok(changed)
    }
}

fn deepest_existing(target: &Path) -> (PathBuf, Option<String>) {
    if std::fs::symlink_metadata(target).is_ok_and(|m| m.file_type().is_dir()) {
        return (target.to_path_buf(), None);
    }
    let mut cur = target;
    while let Some(parent) = cur.parent() {
        if parent.as_os_str().is_empty() {
            break;
        }
        if std::fs::symlink_metadata(parent).is_ok_and(|m| m.file_type().is_dir()) {
            let want_child = cur.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            return (parent.to_path_buf(), Some(want_child));
        }
        cur = parent;
    }
    (PathBuf::from("/"), Some(String::new()))
}

/// Incremental bounded `actions.jsonl` reader: opens relative to a verified
/// screen-directory fd (`openat` with `O_NONBLOCK | O_NOFOLLOW | O_CLOEXEC` and
/// `is_file()` — never follows symlink screen dirs or blocks on FIFOs).
#[derive(Default)]
struct ActionsTail {
    previous: Option<std::fs::Metadata>,
    offset: u64,
    /// Everything between offset and here belongs to one unfinished row.
    scanned_to: u64,
}

fn action_wire_line(bytes: &[u8]) -> Option<String> {
    if bytes.len() > MAX_ACTION_RECORD_BYTES {
        return matches!(action_timestamp_end(bytes), ActionTimestamp::ActionEnd(_) | ActionTimestamp::Placeholder).then(|| OVERSIZED_ACTION_PLACEHOLDER.to_owned());
    }
    let line = action_object_text(bytes).ok().flatten()?;
    let line = line.trim_matches(|c| matches!(c, ' ' | '\t' | '\n' | '\r'));
    serde_json::from_str::<Value>(line).ok().filter(Value::is_object).map(|_| line.to_owned())
}

impl ActionsTail {
    fn unavailable(&mut self) -> (Vec<String>, bool, bool) {
        let reset = self.previous.take().is_some();
        self.offset = 0;
        self.scanned_to = 0;
        (Vec::new(), reset, false)
    }

    /// Read one bounded batch of complete JSON object lines, returning
    /// `(lines, reset, has_more)`.
    fn next_batch(&mut self, dir_fd: Option<&OwnedFd>) -> (Vec<String>, bool, bool) {
        let Some(dfd) = dir_fd else {
            return self.unavailable();
        };
        let Ok((mut f, meta)) = open_regular_at(dfd, "actions.jsonl") else {
            return self.unavailable();
        };
        // The host export reader refuses logs larger than this whole-file limit.
        // Drop any streamed rows so their indices cannot be used for a part export.
        if meta.len() > MAX_ACTION_LOG_READ_BYTES as u64 {
            return self.unavailable();
        }
        let reset = olo_screen_codec::history_files::action_log_replaced(self.previous.as_ref(), &meta);
        self.previous = Some(meta.clone());
        if reset {
            self.offset = 0;
            self.scanned_to = 0;
        }
        // Watch only the new bytes for a newline. Once it arrives, read
        // the whole row from offset to validate it for replay.
        while self.scanned_to > self.offset {
            let mut buf = [0u8; 8192];
            let count = buf.len().min(meta.len().saturating_sub(self.scanned_to) as usize);
            if count == 0 || f.read_exact_at(&mut buf[..count], self.scanned_to).is_err() {
                return (Vec::new(), reset, false);
            }
            if memchr::memchr(b'\n', &buf[..count]).is_some() {
                self.scanned_to = 0;
                break;
            }
            self.scanned_to += count as u64;
        }
        let remaining = meta.len().saturating_sub(self.offset) as usize;
        if remaining == 0 {
            return (Vec::new(), reset, false);
        }
        let to_read = remaining.min(ACTIONS_BATCH_BYTES);
        let mut raw = vec![0u8; to_read];
        if f.seek(SeekFrom::Start(self.offset)).is_err() {
            return (Vec::new(), reset, false);
        }
        let mut filled = 0usize;
        while filled < to_read {
            match f.read(&mut raw[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        raw.truncate(filled);
        // Only whole lines: a half-written trailing line waits for its `\n`.
        let mut whole = memchr::memrchr(b'\n', &raw).map_or(0, |i| i + 1);
        if whole == 0 && filled == to_read && remaining > filled {
            // Read a potentially giant row only as far as the bounded snapshot.
            let mut extra = vec![0u8; 256 * 1024];
            while raw.len() < remaining {
                let ask = extra.len().min(remaining - raw.len());
                match f.read(&mut extra[..ask]) {
                    Ok(0) => break,
                    Ok(n) => {
                        let base = raw.len();
                        raw.extend_from_slice(&extra[..n]);
                        if let Some(rel) = memchr::memchr(b'\n', &raw[base..]) {
                            whole = base + rel + 1;
                            break;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        }
        let mut lines = Vec::new();
        let mut consumed = 0usize;
        for slice in raw[..whole].split_inclusive(|&b| b == b'\n') {
            if lines.len() >= ACTIONS_BATCH_LINES {
                break;
            }
            consumed += slice.len();
            if let Some(line) = action_wire_line(slice) {
                lines.push(line);
            }
        }
        if !f.metadata().is_ok_and(|m| m.len() <= MAX_ACTION_LOG_READ_BYTES as u64) {
            return self.unavailable();
        }
        if whole == 0 {
            self.scanned_to = self.offset + raw.len() as u64;
        }
        self.offset += consumed as u64;
        let has_more = whole > 0 && (consumed < whole || (meta.len() > self.offset && filled == to_read));
        (lines, reset, has_more)
    }
}

fn setup_signals() -> Option<OwnedFd> {
    // SAFETY: single-threaded process signal setup before poll loop.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::sigaddset(&mut set, libc::SIGHUP);
        if libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) != 0 {
            return None;
        }
        let fd = libc::signalfd(-1, &set, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK);
        (fd >= 0).then(|| OwnedFd::new(fd))
    }
}

/// Drain all complete NDJSON lines from `buf`, enforcing `MAX_HISTORY_REQ_LINE`
/// immediately and returning the latest valid `HistoryRequest::FrameAt` if any.
fn drain_latest_request(buf: &mut Vec<u8>) -> Result<Option<(u64, u64)>, String> {
    let mut latest: Option<(u64, u64)> = None;
    let mut start = 0usize;
    while let Some(rel) = memchr::memchr(b'\n', &buf[start..]) {
        let end = start + rel;
        let line_len = end - start + 1;
        if line_len > MAX_HISTORY_REQ_LINE {
            return Err(format!("history request line exceeds {MAX_HISTORY_REQ_LINE} bytes"));
        }
        let mut line = &buf[start..end];
        if line.ends_with(b"\r") {
            line = &line[..line.len() - 1];
        }
        start = end + 1;
        if line.is_empty() {
            continue;
        }
        match serde_json::from_slice::<HistoryRequest>(line) {
            Ok(HistoryRequest::FrameAt { req, at }) => {
                latest = Some((req, at));
            }
            Err(e) => {
                return Err(format!("invalid history request: {e}"));
            }
        }
    }
    if start > 0 {
        buf.drain(..start);
    }
    if buf.len() > MAX_HISTORY_REQ_LINE {
        return Err(format!("history request line exceeds {MAX_HISTORY_REQ_LINE} bytes"));
    }
    Ok(latest)
}

fn send_history_res(msg: &HistoryMsg, cancels: &[CancelFd]) -> io::Result<()> {
    let (tag, payload) = encode_history_msg(msg)?;
    let mut frame = Vec::with_capacity(5 + payload.len());
    frame.push(tag);
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(&payload);
    write_all_cancellable(1, &frame, cancels)
}

fn send_history(msg: &HistoryMsg, cancels: &[CancelFd]) -> bool {
    send_history_res(msg, cancels).is_ok()
}

/// Emit `marks` in bounded `INDEX_CHUNK_MARKS` slices (first chunk carries
/// `reset`, subsequent chunks carry `reset: false`), so recordings with >1M
/// frames never exceed the wire message cap.
fn send_index_chunked(reset: bool, last_size: Option<(u32, u32)>, marks: &[HistoryFrameMark], cancels: &[CancelFd]) -> bool {
    if marks.is_empty() {
        return send_history(&HistoryMsg::Index { reset, last_size, frames: Vec::new() }, cancels);
    }
    for (idx, chunk) in marks.chunks(INDEX_CHUNK_MARKS).enumerate() {
        let is_reset = reset && idx == 0;
        if !send_history(&HistoryMsg::Index { reset: is_reset, last_size, frames: chunk.to_vec() }, cancels) {
            return false;
        }
    }
    true
}

type SegmentMeta = (PathBuf, usize);

struct RefreshResult {
    segs: Vec<Segment>,
    size: Option<(u32, u32)>,
    meta: Vec<SegmentMeta>,
    replaced: bool,
}

/// Check every header needed to decode the indexed target before allocating
/// pixels. An unavailable chain is a miss, and an oversized frame is a
/// per-request error. The same open file and record offsets are used to play it.
fn precheck_frame_at_wire_bounds(player: &mut OwnedPlayer, at: u64) -> Result<bool, String> {
    let Some(sizes) = player.frame_chain_sizes(at) else { return Ok(false) };
    let Some((&(w, h), earlier)) = sizes.split_last() else { return Ok(false) };
    if checked_net_frame_bytes(w, h).is_err() {
        return Err(format!("recorded frame {w}×{h} exceeds wire size limits"));
    }
    for (index, &(w, h)) in earlier.iter().enumerate() {
        if checked_net_frame_bytes(w, h).is_err() {
            let kind = if index == 0 { "keyframe" } else { "frame" };
            return Err(format!("recorded {kind} {w}×{h} exceeds wire size limits"));
        }
    }
    Ok(true)
}

/// Per-segment incremental `.olof` indexer backed by `olo_screen_codec::olof::SegmentCache`
/// (Findings 6, 19, 33, 34): opens only regular files inside the verified
/// screen directory fd, reads `last_size` directly from record headers, and
/// emits `last_size: None` when the last recording exceeds wire dimensions.
#[derive(Default)]
struct IndexTracker {
    cache: SegmentCache,
    sent_segs: Vec<SegmentMeta>,
    sent_size: Option<(u32, u32)>,
    last_mark_at: Option<u64>,
    index_gen: u64,
}

impl IndexTracker {
    fn clear_cache(&mut self) {
        self.cache = SegmentCache::new();
    }

    /// Incrementally refresh `.olof` segments inside the verified `screen_dir`
    /// (empty when the screen directory is absent, a symlink, or fails identity
    /// verification against `dir_fd`).
    fn refresh(&mut self, screen_dir: &Path, dir_fd: Option<&(OwnedFd, (u64, u64))>) -> RefreshResult {
        use std::os::unix::fs::MetadataExt as _;
        let Some((_, expected_id)) = dir_fd else {
            let replaced = !self.sent_segs.is_empty();
            self.cache = SegmentCache::new();
            return RefreshResult { segs: Vec::new(), size: None, meta: Vec::new(), replaced };
        };
        let still_same_dir = || std::fs::symlink_metadata(screen_dir).ok().is_some_and(|m| m.file_type().is_dir() && (m.dev(), m.ino()) == *expected_id);
        if !still_same_dir() {
            let replaced = !self.sent_segs.is_empty();
            self.cache = SegmentCache::new();
            return RefreshResult { segs: Vec::new(), size: None, meta: Vec::new(), replaced };
        }
        let scan = self.cache.scan(screen_dir);
        if !still_same_dir() {
            let replaced = !self.sent_segs.is_empty();
            self.cache = SegmentCache::new();
            return RefreshResult { segs: Vec::new(), size: None, meta: Vec::new(), replaced };
        }
        // Finding 33: if the last recorded frame exceeds wire limits (e.g.
        // 7680x4320@3x = 23040x12960), keep the timestamp index usable with
        // `last_size: None` instead of failing index encoding.
        let new_size = scan.last_size.filter(|&(w, h)| checked_net_frame_bytes(w, h).is_ok()).map(|(w, h)| (w as u32, h as u32));
        let cur_meta: Vec<SegmentMeta> = scan.segments.iter().map(|s| (s.path.clone(), s.frames.len())).collect();
        RefreshResult { segs: scan.segments, size: new_size, meta: cur_meta, replaced: scan.replaced }
    }

    /// Emit either an incremental tail append (O(delta)) or a chunked full reset
    /// directly from segments without copying all marks into an intermediate Vec.
    /// Returns `Some(was_reset)` on success, `None` on write/cancel failure.
    fn emit_diff(&mut self, segs: &[Segment], new_size: Option<(u32, u32)>, cur_meta: Vec<SegmentMeta>, force_reset: bool, cancels: &[CancelFd]) -> Option<bool> {
        let can_append = !force_reset && !self.sent_segs.is_empty() && cur_meta.len() >= self.sent_segs.len() && {
            let last_i = self.sent_segs.len() - 1;
            let prefix_same = self.sent_segs[..last_i].iter().zip(&cur_meta[..last_i]).all(|(a, b)| a == b);
            let tail_grew = cur_meta[last_i].0 == self.sent_segs[last_i].0 && cur_meta[last_i].1 >= self.sent_segs[last_i].1;
            prefix_same && tail_grew
        };

        let last_at = segs.last().and_then(|s| s.frames.last()).map(|f| f.at);
        if can_append {
            let last_i = self.sent_segs.len() - 1;
            let old_tail_len = self.sent_segs[last_i].1;
            let mut added = Vec::new();
            for f in &segs[last_i].frames[old_tail_len..] {
                added.push(HistoryFrameMark { at: f.at, key: f.key });
            }
            for seg in &segs[last_i + 1..] {
                for f in &seg.frames {
                    added.push(HistoryFrameMark { at: f.at, key: f.key });
                }
            }
            if !added.is_empty() || new_size != self.sent_size {
                if !send_index_chunked(false, new_size, &added, cancels) {
                    return None;
                }
                self.sent_segs = cur_meta;
                self.sent_size = new_size;
                self.last_mark_at = last_at;
            }
            return Some(false);
        }

        if !force_reset && cur_meta == self.sent_segs && new_size == self.sent_size {
            return Some(false);
        }

        // Finding 34: stream reset marks in bounded chunks directly from
        // `segs` without building a full `all_marks` vector in memory.
        let mut chunk = Vec::with_capacity(INDEX_CHUNK_MARKS);
        let mut sent_any = false;
        for seg in segs {
            for f in &seg.frames {
                chunk.push(HistoryFrameMark { at: f.at, key: f.key });
                if chunk.len() >= INDEX_CHUNK_MARKS {
                    if !send_history(&HistoryMsg::Index { reset: !sent_any, last_size: new_size, frames: std::mem::take(&mut chunk) }, cancels) {
                        return None;
                    }
                    sent_any = true;
                }
            }
        }
        if (!sent_any || !chunk.is_empty()) && !send_history(&HistoryMsg::Index { reset: !sent_any, last_size: new_size, frames: chunk }, cancels) {
            return None;
        }
        self.sent_segs = cur_meta;
        self.sent_size = new_size;
        self.last_mark_at = last_at;
        self.index_gen += 1;
        Some(true)
    }
}

fn emit_actions_all(actions_tail: &mut ActionsTail, dir_fd: Option<&OwnedFd>, force_initial_reset: bool, cancels: &[CancelFd]) -> Option<bool> {
    emit_actions_to(actions_tail, dir_fd, force_initial_reset, |message| send_history(message, cancels))
}

fn emit_actions_to(actions_tail: &mut ActionsTail, dir_fd: Option<&OwnedFd>, force_initial_reset: bool, mut send: impl FnMut(&HistoryMsg) -> bool) -> Option<bool> {
    let mut first = true;
    let mut any_reset = force_initial_reset;
    loop {
        let (lines, reset, has_more) = actions_tail.next_batch(dir_fd);
        let send_reset = (first && force_initial_reset) || reset;
        any_reset |= send_reset;
        if (send_reset || !lines.is_empty()) && !send(&HistoryMsg::Actions { reset: send_reset, lines }) {
            return None;
        }
        first = false;
        if !has_more {
            break;
        }
    }
    Some(any_reset)
}

pub fn run(args: &[String]) -> ! {
    if args.first().is_none_or(|a| a == "--help" || a == "-h") {
        println!("usage: olo-rex-link screen history-stream NAME");
        std::process::exit(if args.is_empty() { 2 } else { 0 });
    }
    let name = &args[0];
    if !valid_name(name) {
        let _ = olo_rex_link::screen_wire::write_history_msg(&mut io::stdout().lock(), &HistoryMsg::Error { message: format!("invalid screen name {name:?}") });
        std::process::exit(2);
    }
    std::process::exit(history_loop(name))
}

fn history_loop(name: &str) -> i32 {
    let sigfd = setup_signals();
    set_nonblocking(0);
    set_nonblocking(1);
    let mut cancels = vec![CancelFd::StdinEof(0)];
    if let Some(s) = &sigfd {
        cancels.push(CancelFd::Readable(s.raw()));
    }

    let state_root = screens_state_dir();
    let screen_dir = state_root.join(name);

    let mut watch = match TargetWatch::new(screen_dir.clone()) {
        Ok(w) => w,
        Err(e) => {
            let _ = send_history(&HistoryMsg::Error { message: format!("inotify: {e}") }, &cancels);
            return 1;
        }
    };
    // Install watches BEFORE the initial scan so no append slips past startup.
    if let Err(e) = watch.reconcile() {
        let _ = send_history(&HistoryMsg::Error { message: format!("inotify watch failed: {e}") }, &cancels);
        return 1;
    }

    let mut actions_tail = ActionsTail::default();
    let mut tracker = IndexTracker::default();
    let mut actions_gen: u64 = 0;

    // Finding 6: pin `screens/NAME` via verified `openat(O_DIRECTORY | O_NOFOLLOW)`.
    let mut dir_fd: Option<(OwnedFd, (u64, u64))> = open_verified_subdir(&state_root, name).ok().and_then(|fd| {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        (unsafe { libc::fstat(fd.raw(), &mut st) } == 0).then_some((fd, (st.st_dev, st.st_ino)))
    });

    // Initial snapshot: always emit Actions(reset=true), Index(reset=true), and
    // SnapshotDone so reconnect deduplication knows the complete snapshot boundary.
    if emit_actions_all(&mut actions_tail, dir_fd.as_ref().map(|(f, _)| f), true, &cancels).is_none() {
        return 0;
    }
    actions_gen += 1;

    let init = tracker.refresh(&screen_dir, dir_fd.as_ref());
    if tracker.emit_diff(&init.segs, init.size, init.meta, true, &cancels).is_none() {
        return 0;
    }
    if !send_history(&HistoryMsg::SnapshotDone { actions_gen, index_gen: tracker.index_gen }, &cancels) {
        return 0;
    }

    let mut player = OwnedPlayer::new(init.segs);
    let mut prev_sent_frame: Option<Frame> = None;
    let mut encoder = match DeltaEncoder::new(1) {
        Ok(e) => e,
        Err(e) => {
            let _ = send_history(&HistoryMsg::Error { message: format!("encoder init failed: {e}") }, &cancels);
            return 1;
        }
    };
    let mut wire_buf: Vec<u8> = Vec::with_capacity(64 * 1024);

    let mut inotify_buf = vec![0u8; 32 * 1024];
    let mut stdin_buf: Vec<u8> = Vec::with_capacity(1024);
    let mut stdin_chunk = [0u8; 4096];

    let mut actions_dirty = false;
    let mut olof_dirty = false;
    let mut flush_at: Option<Instant> = None;
    let mut pending_req: Option<(u64, u64)> = None;

    let refresh_dir_fd = |dir_fd: &mut Option<(OwnedFd, (u64, u64))>| -> bool {
        let next = open_verified_subdir(&state_root, name).ok().and_then(|fd| {
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            (unsafe { libc::fstat(fd.raw(), &mut st) } == 0).then_some((fd, (st.st_dev, st.st_ino)))
        });
        let changed = dir_fd.as_ref().map(|(_, id)| *id) != next.as_ref().map(|(_, id)| *id);
        if changed {
            *dir_fd = next;
        }
        changed
    };

    let flush_updates = |actions_dirty: &mut bool,
                         olof_dirty: &mut bool,
                         actions_tail: &mut ActionsTail,
                         tracker: &mut IndexTracker,
                         player: &mut OwnedPlayer,
                         dir_fd: &mut Option<(OwnedFd, (u64, u64))>,
                         actions_gen: &mut u64|
     -> bool {
        let dir_changed = refresh_dir_fd(dir_fd);
        if dir_changed {
            tracker.clear_cache();
            player.reset();
        }
        let mut any_reset = false;
        if *actions_dirty || dir_changed {
            *actions_dirty = false;
            match emit_actions_all(actions_tail, dir_fd.as_ref().map(|(f, _)| f), false, &cancels) {
                Some(true) => {
                    *actions_gen += 1;
                    any_reset = true;
                }
                Some(false) => {}
                None => return false,
            }
        }
        if *olof_dirty || dir_changed {
            *olof_dirty = false;
            let refreshed = tracker.refresh(&screen_dir, dir_fd.as_ref());
            match tracker.emit_diff(&refreshed.segs, refreshed.size, refreshed.meta, refreshed.replaced || dir_changed, &cancels) {
                Some(true) => any_reset = true,
                Some(false) => {}
                None => return false,
            }
            if refreshed.replaced || dir_changed {
                player.reset();
            }
            player.update(refreshed.segs);
        }
        !any_reset || send_history(&HistoryMsg::SnapshotDone { actions_gen: *actions_gen, index_gen: tracker.index_gen }, &cancels)
    };

    loop {
        // Compute poll timeout: 0 if a request is ready to decode, ceiling-rounded
        // coalesce window if disk writes just happened (never spinning on sub-ms
        // remainders), else -1 (sleep forever).
        let timeout_ms: i32 = if pending_req.is_some() {
            0
        } else if let Some(deadline) = flush_at {
            timeout_ms_ceil(deadline.saturating_duration_since(Instant::now()))
        } else {
            -1
        };

        let mut pfds = Vec::with_capacity(4);
        pfds.push(libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 });
        // Finding 35: poll stdout with `events: 0` so closing the output reader
        // wakes the idle loop immediately via `POLLERR | POLLHUP`.
        pfds.push(libc::pollfd { fd: 1, events: 0, revents: 0 });
        pfds.push(libc::pollfd { fd: watch.fd(), events: libc::POLLIN, revents: 0 });
        let sig_idx = sigfd.as_ref().map(|s| {
            let idx = pfds.len();
            pfds.push(libc::pollfd { fd: s.raw(), events: libc::POLLIN, revents: 0 });
            idx
        });

        // SAFETY: `pfds` holds valid file descriptors for the duration of `poll`.
        let n = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
        if n < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return 1;
        }

        // 1. Signal received or stdout closed: exit cleanly.
        if let Some(idx) = sig_idx
            && pfds[idx].revents != 0
        {
            return 0;
        }
        if pfds[1].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return 0;
        }

        // 2. Read stdin in bounded chunks, parsing after EVERY chunk so
        //    `stdin_buf` stays <= `MAX_HISTORY_REQ_LINE` and overtaken requests
        //    are dropped immediately.
        if pfds[0].revents != 0 {
            let mut saw_eof = false;
            for _ in 0..16 {
                // SAFETY: non-blocking read from stdin into `stdin_chunk`.
                let got = unsafe { libc::read(0, stdin_chunk.as_mut_ptr().cast(), stdin_chunk.len()) };
                if got > 0 {
                    stdin_buf.extend_from_slice(&stdin_chunk[..got as usize]);
                    match drain_latest_request(&mut stdin_buf) {
                        Ok(Some(req)) => pending_req = Some(req),
                        Ok(None) => {}
                        Err(message) => {
                            let _ = send_history(&HistoryMsg::Error { message }, &cancels);
                            return 0;
                        }
                    }
                } else if got == 0 {
                    saw_eof = true;
                    break;
                } else {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::WouldBlock || err.kind() == io::ErrorKind::Interrupted {
                        break;
                    }
                    saw_eof = true;
                    break;
                }
            }
            if saw_eof {
                return 0;
            }
            if pfds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 && pending_req.is_none() {
                return 0;
            }
        }

        // 3. Drain inotify events.
        let mut need_reconcile = false;
        if pfds[2].revents != 0 {
            loop {
                // SAFETY: non-blocking read from `inotify` descriptor.
                let got = unsafe { libc::read(watch.fd(), inotify_buf.as_mut_ptr().cast(), inotify_buf.len()) };
                if got <= 0 {
                    break;
                }
                let mut at = 0usize;
                let mut rebuilt = false;
                while at + std::mem::size_of::<libc::inotify_event>() <= got as usize {
                    // SAFETY: kernel writes complete `inotify_event` structs into `inotify_buf`.
                    let ev = unsafe { std::ptr::read_unaligned(inotify_buf.as_ptr().add(at).cast::<libc::inotify_event>()) };
                    let name_at = at + std::mem::size_of::<libc::inotify_event>();
                    let name_end = (name_at + ev.len as usize).min(got as usize);
                    let fname = std::ffi::CStr::from_bytes_until_nul(&inotify_buf[name_at..name_end]).ok().and_then(|c| c.to_str().ok()).unwrap_or("");
                    at = name_end;

                    if ev.mask & libc::IN_Q_OVERFLOW != 0 {
                        if let Err(e) = watch.rebuild() {
                            let _ = send_history(&HistoryMsg::Error { message: format!("inotify rebuild: {e}") }, &cancels);
                            return 1;
                        }
                        need_reconcile = true;
                        actions_dirty = true;
                        olof_dirty = true;
                        tracker.clear_cache();
                        rebuilt = true;
                        break;
                    }
                    if ev.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_IGNORED) != 0 {
                        let already_ignored = ev.mask & libc::IN_IGNORED != 0;
                        if watch.handle_self_event(ev.wd, already_ignored) {
                            need_reconcile = true;
                            actions_dirty = true;
                            olof_dirty = true;
                            tracker.clear_cache();
                        }
                        continue;
                    }
                    if watch.ancestor_event_matches(ev.wd, fname) {
                        need_reconcile = true;
                        actions_dirty = true;
                        olof_dirty = true;
                        continue;
                    }
                    if watch.wd != Some(ev.wd) {
                        continue;
                    }
                    if watch.is_at_target() {
                        if fname == "actions.jsonl" {
                            actions_dirty = true;
                        } else if fname.ends_with(".olof") {
                            olof_dirty = true;
                        }
                    } else if let Some(want) = &watch.want_child
                        && (want.is_empty() || fname == want)
                    {
                        need_reconcile = true;
                    }
                }
                if rebuilt {
                    break;
                }
            }
        }

        if need_reconcile {
            match watch.reconcile() {
                Ok(true) => {
                    actions_dirty = true;
                    olof_dirty = true;
                }
                Ok(false) => {}
                Err(e) => {
                    let _ = send_history(&HistoryMsg::Error { message: format!("inotify watch failed: {e}") }, &cancels);
                    return 1;
                }
            }
        }

        // Arm the brief coalesce timer on new disk events; flush immediately if
        // a `frame_at` request is waiting or the coalesce window elapsed.
        if (actions_dirty || olof_dirty) && flush_at.is_none() {
            flush_at = Some(Instant::now() + COALESCE_DELAY);
        }
        let should_flush = (actions_dirty || olof_dirty) && (pending_req.is_some() || flush_at.is_some_and(|d| Instant::now() >= d));
        if should_flush {
            flush_at = None;
            if !flush_updates(&mut actions_dirty, &mut olof_dirty, &mut actions_tail, &mut tracker, &mut player, &mut dir_fd, &mut actions_gen) {
                return 0;
            }
        }

        // 4. Answer the latest pending `frame_at` request (if any).
        if let Some((req, at)) = pending_req.take() {
            // If the caller asks past what we have indexed (or before any frames),
            // refresh once in case a write beat inotify delivery.
            let past_known = tracker.last_mark_at.is_none_or(|last| at > last);
            if past_known && watch.is_at_target() {
                olof_dirty = true;
                if !flush_updates(&mut actions_dirty, &mut olof_dirty, &mut actions_tail, &mut tracker, &mut player, &mut dir_fd, &mut actions_gen) {
                    return 0;
                }
            }
            // Inspect the decode chain before allocating pixels so an
            // oversized recording reports a per-request error.
            let checked = match precheck_frame_at_wire_bounds(&mut player, at) {
                Ok(true) => None,
                Ok(false) => Some(HistoryMsg::Miss { req }),
                Err(message) => Some(HistoryMsg::FrameError { req, message }),
            };
            if let Some(message) = checked {
                if !send_history(&message, &cancels) {
                    return 0;
                }
                continue;
            }
            match player.at(at) {
                Some((when, frame)) => {
                    if frame.width > MAX_DIM as usize || frame.height > MAX_DIM as usize || frame.width.saturating_mul(frame.height) > MAX_FRAME_PIXELS {
                        if !send_history(&HistoryMsg::FrameError { req, message: format!("recorded frame {}×{} exceeds wire size limits", frame.width, frame.height) }, &cancels) {
                            return 0;
                        }
                        continue;
                    }
                    wire_buf.clear();
                    wire_buf.resize(5 + 16, 0);
                    if let Err(e) = encoder.append_wire(frame, prev_sent_frame.as_ref(), TileEncoding::PackedStream, true, &mut wire_buf) {
                        if !send_history(&HistoryMsg::FrameError { req, message: format!("encode frame: {e}") }, &cancels) {
                            return 0;
                        }
                        continue;
                    }
                    let payload_len = wire_buf.len() - 5;
                    if payload_len > MAX_SERVER_PAYLOAD as usize {
                        if !send_history(&HistoryMsg::FrameError { req, message: format!("recorded frame exceeds wire limit: history frame payload {payload_len} exceeds {MAX_SERVER_PAYLOAD}") }, &cancels) {
                            return 0;
                        }
                        continue;
                    }
                    wire_buf[0] = MSG_HISTORY_FRAME;
                    wire_buf[1..5].copy_from_slice(&(payload_len as u32).to_le_bytes());
                    wire_buf[5..13].copy_from_slice(&req.to_le_bytes());
                    wire_buf[13..21].copy_from_slice(&when.to_le_bytes());
                    if write_all_cancellable(1, &wire_buf, &cancels).is_err() {
                        return 0;
                    }
                    // Reuse `prev_sent_frame` pixel buffer when dimensions match.
                    match &mut prev_sent_frame {
                        Some(prev) if prev.width == frame.width && prev.height == frame.height => {
                            prev.rgba.copy_from_slice(&frame.rgba);
                        }
                        slot => {
                            *slot = Some(frame.clone());
                        }
                    }
                }
                None => {
                    if !send_history(&HistoryMsg::Miss { req }, &cancels) {
                        return 0;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_log_remote_replay_rejects_invalid_encoding_in_both_batch_sizes() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::create_dir(folder.path().join("qa")).unwrap();
        let dir = open_verified_subdir(folder.path(), "qa").unwrap();
        let log = folder.path().join("qa/actions.jsonl");
        let valid = r#"{"at":148,"ms":0,"kind":"click"}"#;
        let mut results = Vec::new();
        for size in [1, ACTIONS_BATCH_BYTES + 1] {
            let pad = "x".repeat(size);
            let nbsp = format!("\u{a0}{{\"at\":150,\"ms\":0,\"kind\":\"click\",\"args\":[\"{pad}\"]}}\n");
            let bad_utf8 = [format!("{{\"at\":150,\"kind\":\"click\",\"args\":[\"{pad}").as_bytes(), b"\xff\"]}\n"].concat();
            for invalid in [nbsp.as_bytes(), bad_utf8.as_slice()] {
                std::fs::write(&log, [valid.as_bytes(), b"\n", invalid, valid.as_bytes(), b"\n"].concat()).unwrap();
                let mut tail = ActionsTail::default();
                let mut rows = Vec::new();
                for _ in 0..4 {
                    let (lines, _, more) = tail.next_batch(Some(&dir));
                    rows.extend(lines);
                    if !more {
                        break;
                    }
                }
                results.push(rows == [valid, valid]);
            }
        }
        assert_eq!(results, [true; 4]);
    }

    #[test]
    fn action_log_remote_giant_row_preserves_only_valid_action_indices() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::create_dir(folder.path().join("qa")).unwrap();
        let dir = open_verified_subdir(folder.path(), "qa").unwrap();
        let log = folder.path().join("qa/actions.jsonl");
        let pad = "x".repeat(MAX_ACTION_RECORD_BYTES);
        let click = r#"{"at":151,"kind":"click"}"#;
        let scroll = r#"{"at":152,"kind":"scroll"}"#;
        let array = format!(r#"[150,0,"type",["{pad}"]]"#).into_bytes();
        let header = format!(r#"{{"at":150,"ms":0,"kind":"type","args":[42],"result":"{pad}"}}"#).into_bytes();
        let bad_utf8 = [format!(r#"{{"at":150,"kind":"type","args":["{pad}"#).as_bytes(), b"\xff\"]}"].concat();
        let valid = format!(r#"{{"at":150,"kind":"type","args":["{pad}"]}}"#).into_bytes();
        let mut results = Vec::new();
        for (row, is_action) in [(array, false), (header, false), (bad_utf8, false), (valid, true)] {
            std::fs::write(&log, [row.as_slice(), b"\n", click.as_bytes(), b"\n", scroll.as_bytes(), b"\n"].concat()).unwrap();
            let mut tail = ActionsTail::default();
            let mut rows = Vec::new();
            for _ in 0..4 {
                let (lines, _, more) = tail.next_batch(Some(&dir));
                rows.extend(lines);
                if !more {
                    break;
                }
            }
            let expected = if is_action { vec![OVERSIZED_ACTION_PLACEHOLDER, click, scroll] } else { vec![click, scroll] };
            results.push(rows == expected);
        }
        assert_eq!(results, [true; 4]);

        use std::io::Write as _;
        let beyond_host = format!(r#"{{"at":150,"kind":"type","args":["{}"]}}"#, "x".repeat(MAX_ACTION_LOG_READ_BYTES));
        std::fs::write(&log, beyond_host).unwrap();
        let mut tail = ActionsTail::default();
        assert!(tail.next_batch(Some(&dir)).0.is_empty());
        assert_eq!(tail.offset, 0);
        let mut file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        write!(file, "\n{click}\n{scroll}\n").unwrap();
        assert_eq!(tail.next_batch(Some(&dir)), (Vec::new(), false, false));
        assert_eq!(tail.offset, 0);
    }

    #[test]
    fn action_log_remote_replay_tracks_rewrites_and_complete_rows_at_eof() {
        use std::io::Write as _;
        let folder = tempfile::tempdir().unwrap();
        std::fs::create_dir(folder.path().join("qa")).unwrap();
        let dir = open_verified_subdir(folder.path(), "qa").unwrap();
        let path = folder.path().join("qa/actions.jsonl");
        let mut tail = ActionsTail::default();
        for (at, kind) in [(10, "move"), (11, "type")] {
            let row = format!(r#"{{"at":{at},"kind":"{kind}"}}"#);
            std::fs::write(&path, format!("{row}\n")).unwrap();
            std::fs::File::open(&path).unwrap().set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(at)).unwrap();
            assert_eq!(tail.next_batch(Some(&dir)), (vec![row], true, false));
        }
        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(br#"{"at":12,"kind":"click"}"#).unwrap();
        assert_eq!(tail.next_batch(Some(&dir)), (Vec::new(), false, false));
        file.write_all(b"\n").unwrap();
        assert_eq!(tail.next_batch(Some(&dir)), (vec![r#"{"at":12,"kind":"click"}"#.to_owned()], false, false));
        assert_eq!(tail.next_batch(Some(&dir)), (Vec::new(), false, false));
    }

    #[test]
    fn action_log_remote_follows_a_growing_row_without_rereading_its_prefix() {
        use std::io::Write as _;
        // Linux counts bytes read by this test's thread independently of
        // the other fixtures, even when the file stays in the page cache.
        fn read_bytes() -> u64 {
            std::fs::read_to_string("/proc/thread-self/io").unwrap().lines().find_map(|l| l.strip_prefix("rchar: ")?.parse().ok()).unwrap()
        }

        let folder = tempfile::tempdir().unwrap();
        std::fs::create_dir(folder.path().join("qa")).unwrap();
        let dir = open_verified_subdir(folder.path(), "qa").unwrap();
        let log = folder.path().join("qa/actions.jsonl");
        let click = r#"{"at":151,"kind":"click"}"#;
        let scroll = r#"{"at":152,"kind":"scroll"}"#;
        let pad = " ".repeat(ACTIONS_BATCH_BYTES + 1);
        let mut file = std::fs::File::create(&log).unwrap();
        write!(file, "{pad}{click}").unwrap();
        let mut tail = ActionsTail::default();
        let mut messages = || {
            let mut sent = Vec::new();
            emit_actions_to(&mut tail, Some(&dir), false, |message| {
                sent.push(message.clone());
                true
            })
            .unwrap();
            sent
        };
        assert_eq!(messages(), [HistoryMsg::Actions { reset: true, lines: Vec::new() }]);
        let start = read_bytes();
        for _ in 0..4 {
            file.write_all(b" ").unwrap();
            assert!(messages().is_empty());
        }
        let read = read_bytes() - start;
        writeln!(file).unwrap();
        assert_eq!(messages(), [HistoryMsg::Actions { reset: false, lines: vec![click.into()] }]);
        write!(file, "{pad}").unwrap();
        assert!(messages().is_empty());
        let replacement = folder.path().join("next");
        std::fs::write(&replacement, format!("{scroll}\n")).unwrap();
        std::fs::rename(replacement, &log).unwrap();
        assert_eq!(messages(), [HistoryMsg::Actions { reset: true, lines: vec![scroll.into()] }]);
        assert!(read < ACTIONS_BATCH_BYTES as u64, "read {read} bytes for four single-byte appends");
    }

    #[test]
    fn action_log_remote_resets_the_wire_list_at_the_host_file_limit() {
        use olo_rex_link::screen_wire::{read_history_msg, write_history_msg};
        use std::io::Write as _;
        let folder = tempfile::tempdir().unwrap();
        std::fs::create_dir(folder.path().join("qa")).unwrap();
        let dir = open_verified_subdir(folder.path(), "qa").unwrap();
        let log = folder.path().join("qa/actions.jsonl");
        let click = r#"{"at":151,"kind":"click"}"#;
        let scroll = r#"{"at":152,"kind":"scroll"}"#;
        let giant = format!(r#"{{"at":150,"kind":"type","args":["{}"]}}"#, "x".repeat(MAX_ACTION_LOG_READ_BYTES));
        let nine = format!(r#"{{"at":150,"kind":"type","args":["{}"]}}"#, "x".repeat(9 * 1024 * 1024));
        let messages = |tail: &mut ActionsTail, initial: bool| {
            let mut wire = Vec::new();
            emit_actions_to(tail, Some(&dir), initial, |message| write_history_msg(&mut wire, message).is_ok()).unwrap();
            let mut input = wire.as_slice();
            let mut messages = Vec::new();
            while let Some(message) = read_history_msg(&mut input).unwrap() {
                messages.push(message);
            }
            messages
        };
        let empty_reset = vec![HistoryMsg::Actions { reset: true, lines: Vec::new() }];
        let mut results = Vec::new();
        for contents in [format!("{giant}\n{click}\n{scroll}\n"), format!("{nine}\n{nine}\n{click}\n")] {
            std::fs::write(&log, contents).unwrap();
            let mut tail = ActionsTail::default();
            results.push((messages(&mut tail, true) == empty_reset, messages(&mut tail, false).is_empty()));
        }
        std::fs::write(&log, format!("{click}\n")).unwrap();
        let mut tail = ActionsTail::default();
        assert_eq!(messages(&mut tail, true), [HistoryMsg::Actions { reset: true, lines: vec![click.into()] }]);
        writeln!(std::fs::OpenOptions::new().append(true).open(&log).unwrap(), "{giant}\n{scroll}").unwrap();
        results.push((messages(&mut tail, false) == empty_reset, messages(&mut tail, false).is_empty()));
        std::fs::write(&log, format!("{click}\n{scroll}\n")).unwrap();
        assert_eq!(messages(&mut tail, false), [HistoryMsg::Actions { reset: true, lines: vec![click.into(), scroll.into()] }]);
        assert!(messages(&mut tail, false).is_empty());
        assert_eq!(results, [(true, true); 3]);
    }

    #[test]
    fn drains_multiple_requests_keeping_only_latest() {
        let mut buf = b"{\"op\":\"frame_at\",\"req\":1,\"at\":100}\n{\"op\":\"frame_at\",\"req\":2,\"at\":200}\n{\"op\":\"frame_at\",\"req\":3,\"at\":300}\n{\"op\":\"frame".to_vec();
        assert_eq!(drain_latest_request(&mut buf).unwrap(), Some((3, 300)));
        assert_eq!(buf, b"{\"op\":\"frame");
    }

    #[test]
    fn rejects_oversized_history_request_line() {
        let mut buf = vec![b'x'; MAX_HISTORY_REQ_LINE + 1];
        assert!(drain_latest_request(&mut buf).is_err());
    }
}
