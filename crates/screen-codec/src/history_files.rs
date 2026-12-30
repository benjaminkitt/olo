//! Files that belong to an Agent Screen's history.

use rustix::fs::{self, AtFlags, Dir, FileType, FlockOperation, Mode, OFlags, RenameFlags};
use rustix::io::Errno;
use serde::{Deserialize, Serialize, ser::SerializeMap};
use std::{
    collections::{HashSet, VecDeque},
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, Write},
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
        unix::{
            ffi::OsStrExt as _,
            fs::{FileExt as _, MetadataExt as _},
        },
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

const ACTIONS: &str = "actions.jsonl";
pub const MAX_ACTION_LOG_READ_BYTES: usize = 16 * 1024 * 1024;
pub const CHECKED_ACTION_TAIL_LIMIT: u64 = 4 * 1024 * 1024;
const DIRECT_ACTION_TAIL_LIMIT: u64 = 32 * 1024 * 1024;
const GENERATION: &str = ".actions-generation";
const STAGE_PREFIX: &str = ".clear-stage-";
pub const STOP_TO_CLEAR: &str = "Stop the screen first, then clear its history.";

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FillOutcome {
    Completed(FillComplete),
    Refused(olo_screen_fill_wire::Refusal),
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FillComplete {
    Dispatched,
}

pub type ActionStamp = (u64, u64, u64, i64, i64);

/// Return whether an incremental reader needs the whole log again. An
/// in-place rewrite can leave both the inode and the byte count unchanged.
pub fn action_log_replaced(previous: Option<&std::fs::Metadata>, current: &std::fs::Metadata) -> bool {
    let Some(old) = previous else { return true };
    let times = |m: &std::fs::Metadata| (m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec());
    old.dev() != current.dev() || old.ino() != current.ino() || current.len() < old.len() || (old.len() == current.len() && times(old) != times(current))
}

#[derive(Debug)]
pub enum ClearError {
    NewerActivity,
    Files(io::Error),
}

impl From<io::Error> for ClearError {
    fn from(error: io::Error) -> Self {
        Self::Files(error)
    }
}

impl From<Errno> for ClearError {
    fn from(error: Errno) -> Self {
        Self::Files(error.into())
    }
}

fn directory_at(parent: BorrowedFd<'_>, name: &OsStr) -> rustix::io::Result<OwnedFd> {
    fs::openat(parent, name, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())
}

/// Use the same lock as the recorder so Clear can tell if it has finished.
pub fn lock_recorder(screen: BorrowedFd<'_>) -> io::Result<OwnedFd> {
    lock_file(screen, "recorder.lock", FlockOperation::NonBlockingLockExclusive)
}

/// What must still belong to the stopped screen after its recorder
/// finishes. The recorder can add frames while holding its lock.
#[derive(PartialEq, Eq)]
pub struct StoppedHistory {
    directory: FileIdentity,
    settings: Option<ActionStamp>,
    actions: Option<ActionStamp>,
    generation: Option<ActionStamp>,
    recorder: Option<ActionStamp>,
}

impl StoppedHistory {
    fn read(screen: BorrowedFd<'_>) -> io::Result<Self> {
        Ok(Self {
            directory: file_identity(screen)?,
            settings: file_stamp(screen, "screen.json")?,
            actions: action_stamp(screen)?,
            generation: file_stamp(screen, GENERATION)?,
            recorder: file_stamp(screen, "recorder.lock")?,
        })
    }

    pub fn unchanged(&self, current: BorrowedFd<'_>) -> io::Result<bool> {
        Ok(*self == Self::read(current)?)
    }
}

/// Stop can return while the recorder is closing its last segment.
/// Only on contention, release the lifecycle locks and give it up to
/// two seconds. The caller must then take the lifecycle locks again
/// and check both the session and the history at its current name.
pub fn lock_stopped_recorder(screen: BorrowedFd<'_>, deadline: Instant, release: impl FnOnce()) -> io::Result<(OwnedFd, Option<StoppedHistory>)> {
    match lock_recorder(screen) {
        Ok(lock) => return Ok((lock, None)),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
        Err(error) => return Err(error),
    }
    let file = open_lock_file(screen, "recorder.lock")?;
    let before = StoppedHistory::read(screen)?;
    release();
    let until = deadline.min(Instant::now() + Duration::from_secs(2));
    let mut delay = Duration::from_millis(2);
    loop {
        match fs::flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok((file, Some(before))),
            Err(Errno::AGAIN) if Instant::now() < until => {
                std::thread::sleep(delay.min(until.saturating_duration_since(Instant::now())));
                delay = (delay * 2).min(Duration::from_millis(32));
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// Serialize appends and replacements of the action log across processes.
/// The stable lock file survives replacement of actions.jsonl.
pub fn lock_actions(screen: BorrowedFd<'_>, wait: bool) -> io::Result<OwnedFd> {
    let operation = if wait { FlockOperation::LockExclusive } else { FlockOperation::NonBlockingLockExclusive };
    lock_file(screen, "actions.lock", operation)
}

fn lock_file(screen: BorrowedFd<'_>, name: &str, operation: FlockOperation) -> io::Result<OwnedFd> {
    let file = open_lock_file(screen, name)?;
    fs::flock(&file, operation)?;
    Ok(file)
}

fn open_lock_file(screen: BorrowedFd<'_>, name: &str) -> io::Result<OwnedFd> {
    let file = fs::openat(screen, name, OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::RUSR | Mode::WUSR)?;
    let metadata = fs::fstat(&file)?;
    if FileType::from_raw_mode(metadata.st_mode) != FileType::RegularFile || metadata.st_nlink != 1 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{name} is not a singly linked regular file")));
    }
    Ok(file)
}

fn open_action_log(screen: BorrowedFd<'_>) -> io::Result<(File, u64)> {
    let flags = OFlags::RDWR | OFlags::CREATE | OFlags::APPEND | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = File::from(fs::openat(screen, ACTIONS, flags, Mode::from_raw_mode(0o644))?);
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "actions.jsonl is not a singly linked regular file"));
    }
    Ok((file, metadata.len()))
}

fn append_action_line(mut file: File, len: u64, line: &[u8]) -> io::Result<()> {
    let mut payload = Vec::with_capacity(line.len() + 2);
    if len > 0 {
        let mut last = [0u8; 1];
        file.read_exact_at(&mut last, len - 1)?;
        if last[0] != b'\n' {
            payload.push(b'\n');
        }
    }
    payload.extend_from_slice(line);
    payload.push(b'\n');
    file.write_all(&payload)
}

/// Append an action, advancing the latest action's end time. The caller
/// holds the action lock.
pub fn append_action_locked(screen: BorrowedFd<'_>, line: &str) -> io::Result<()> {
    append_action_with_tail_limit(screen, line, DIRECT_ACTION_TAIL_LIMIT)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionTimestamp {
    Empty,
    Placeholder,
    ActionEnd(u64),
    HeaderEnd(u64),
    Invalid,
}

/// Return the UTF-8 text of an object row, or None for JSON whitespace alone.
/// The caller still needs to deserialize and validate the object.
pub fn action_object_text(line: &[u8]) -> io::Result<Option<&str>> {
    match line.iter().copied().find(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r')) {
        None => Ok(None),
        Some(b'{') => std::str::from_utf8(line).map(Some).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
        Some(_) => Err(io::Error::new(io::ErrorKind::InvalidData, "action must be a JSON object")),
    }
}

/// Older logs can contain a real action at zero. Confirmation requests
/// reserve zero for an empty log, and current writers start at one.
pub fn action_last_used(at: u64, ms: u64) -> u64 {
    at.saturating_add(ms).max(1)
}

/// Recognize complete action objects and the timestamp fallback used by
/// history readers. Reject malformed JSON before using its timestamp.
pub fn action_timestamp_end(line: &[u8]) -> ActionTimestamp {
    let line = match action_object_text(line) {
        Ok(Some(line)) => line,
        Ok(None) => return ActionTimestamp::Empty,
        Err(_) => return ActionTimestamp::Invalid,
    };
    #[derive(Deserialize)]
    struct Action {
        at: u64,
        #[serde(default)]
        ms: u64,
        kind: String,
        #[serde(default)]
        args: Vec<String>,
        result: Option<serde_json::Value>,
        error: Option<String>,
        #[serde(rename = "actor")]
        _actor: Option<String>,
        #[serde(rename = "outcome")]
        _outcome: Option<FillOutcome>,
    }
    if let Ok(action) = serde_json::from_str::<Action>(line) {
        let placeholder = action.kind == "oversized" && action.at == 0 && action.ms == 0 && action.args.is_empty() && action.result.is_none() && action.error.is_none();
        return if placeholder { ActionTimestamp::Placeholder } else { ActionTimestamp::ActionEnd(action_last_used(action.at, action.ms)) };
    }
    #[derive(Deserialize)]
    struct Head {
        at: u64,
        ms: u64,
        #[serde(default)]
        kind: String,
    }
    match serde_json::from_str::<Head>(line) {
        Ok(head) if head.kind == "oversized" => ActionTimestamp::Invalid,
        Ok(head) => ActionTimestamp::HeaderEnd(action_last_used(head.at, head.ms)),
        Err(_) => ActionTimestamp::Invalid,
    }
}

#[derive(Clone, Copy)]
enum InvalidTail {
    Refuse,
    Skip,
}

fn timestamp_for_tail(line: &[u8], invalid: InvalidTail) -> io::Result<Option<u64>> {
    match action_timestamp_end(line) {
        ActionTimestamp::ActionEnd(end) | ActionTimestamp::HeaderEnd(end) => Ok(Some(end)),
        ActionTimestamp::Invalid if matches!(invalid, InvalidTail::Refuse) => Err(io::Error::new(io::ErrorKind::InvalidData, "invalid action record")),
        _ => Ok(None),
    }
}

/// Find the latest activity in the snapshotted length of an action log.
/// A checked lookup refuses corrupt records before the latest valid action.
pub fn last_action_end_checked(file: &File, len: u64) -> io::Result<Option<u64>> {
    checked_end(scan_action_tail(len, CHECKED_ACTION_TAIL_LIMIT, InvalidTail::Refuse, |buf, start| file.read_exact_at(buf, start))?)
}

fn tail_action_end(file: &File, len: u64, cap: u64) -> io::Result<Option<u64>> {
    checked_end(scan_action_tail(len, cap, InvalidTail::Skip, |buf, start| file.read_exact_at(buf, start))?)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionTail {
    End(u64),
    Absent,
    Limit,
}

fn checked_end(tail: ActionTail) -> io::Result<Option<u64>> {
    match tail {
        ActionTail::End(end) => Ok(Some(end)),
        ActionTail::Absent => Ok(None),
        ActionTail::Limit => Err(io::Error::new(io::ErrorKind::InvalidData, "couldn't verify the action log's latest timestamp")),
    }
}

/// Check the log's latest action within the caller's remaining read budget.
/// Charge every byte read, including reads before a failed or incomplete scan.
pub fn last_action_end_checked_budgeted(file: &File, len: u64, budget: &mut u64, bytes_read: &mut u64) -> io::Result<ActionTail> {
    let cap = (*budget).min(CHECKED_ACTION_TAIL_LIMIT);
    scan_action_tail(len, cap, InvalidTail::Refuse, |mut buf, mut start| {
        while !buf.is_empty() {
            match file.read_at(buf, start) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "action log changed while reading")),
                Ok(n) => {
                    *budget -= n as u64;
                    *bytes_read = bytes_read.saturating_add(n as u64);
                    start += n as u64;
                    buf = &mut buf[n..];
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    })
}

fn scan_action_tail(len: u64, cap: u64, invalid: InvalidTail, mut read_at: impl FnMut(&mut [u8], u64) -> io::Result<()>) -> io::Result<ActionTail> {
    const CHUNK: u64 = 64 * 1024;
    let floor = len.saturating_sub(cap);
    let mut end = len;
    let mut chunk = vec![0; len.min(cap).min(CHUNK) as usize];
    // Carry an incomplete line in reverse order across chunk boundaries.
    // A complete line within one chunk can be parsed without copying.
    let mut carry = Vec::new();
    while end > floor {
        let start = end.saturating_sub(CHUNK).max(floor);
        let buf = &mut chunk[..(end - start) as usize];
        read_at(buf, start)?;
        let mut remaining = &buf[..];
        while let Some(split) = remaining.iter().rposition(|&b| b == b'\n') {
            let suffix = &remaining[split + 1..];
            let line = if carry.is_empty() {
                suffix
            } else {
                carry.extend(suffix.iter().rev().copied());
                carry.reverse();
                &carry[..]
            };
            if let Some(timestamp) = timestamp_for_tail(line, invalid)? {
                return Ok(ActionTail::End(timestamp));
            }
            carry.clear();
            remaining = &remaining[..split];
        }
        carry.extend(remaining.iter().rev().copied());
        end = start;
    }
    if floor != 0 {
        return Ok(ActionTail::Limit);
    }
    carry.reverse();
    Ok(timestamp_for_tail(&carry, invalid)?.map_or(ActionTail::Absent, ActionTail::End))
}

fn append_action_with_tail_limit(screen: BorrowedFd<'_>, line: &str, cap: u64) -> io::Result<()> {
    #[derive(Deserialize)]
    struct Timestamp {
        at: u64,
        #[serde(default)]
        ms: u64,
    }
    if !line.trim_start().starts_with('{') {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "action must be a JSON object"));
    }
    let timestamp: Timestamp = serde_json::from_str(line)?;
    let (file, len) = open_action_log(screen)?;
    let previous_end = tail_action_end(&file, len, cap)?.unwrap_or(0);
    if timestamp.at.saturating_add(timestamp.ms) <= previous_end {
        let next_end = previous_end.checked_add(1).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "action log timestamp exhausted"))?;
        // A delayed action's duration fits before next_end, so its original
        // duration can be preserved while advancing the latest activity.
        let mut row: serde_json::Map<String, serde_json::Value> = serde_json::from_str(line)?;
        row.insert("at".into(), (next_end - timestamp.ms).into());
        let mut encoded = Vec::new();
        let mut serializer = serde_json::Serializer::new(&mut encoded);
        let mut object = serde::Serializer::serialize_map(&mut serializer, Some(row.len()))?;
        for key in ["at", "ms", "kind", "actor", "outcome"] {
            if let Some(value) = row.remove(key) {
                object.serialize_entry(key, &value)?;
            }
        }
        for (key, value) in row {
            object.serialize_entry(&key, &value)?;
        }
        object.end()?;
        append_action_line(file, len, &encoded)
    } else {
        append_action_line(file, len, line.as_bytes())
    }
}

fn open_generation(screen: BorrowedFd<'_>) -> io::Result<Option<OwnedFd>> {
    let generation = match fs::openat(screen, GENERATION, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty()) {
        Ok(file) => file,
        Err(Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let stat = fs::fstat(&generation)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile || stat.st_nlink != 1 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid action history generation"));
    }
    Ok(Some(generation))
}

type FileIdentity = (u64, u64);

fn file_identity(file: BorrowedFd<'_>) -> io::Result<FileIdentity> {
    let stat = fs::fstat(file)?;
    Ok((stat.st_dev, stat.st_ino))
}

struct QueuedScreen {
    root: PathBuf,
    root_fd: OwnedFd,
    name: String,
    dir: OwnedFd,
    identity: FileIdentity,
    generation: Option<OwnedFd>,
}

impl QueuedScreen {
    fn open(root: PathBuf, name: String) -> io::Result<Self> {
        if Path::new(&name).file_name() != Some(OsStr::new(&name)) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid screen name"));
        }
        let root_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let root_fd = match fs::open(&root, root_flags, Mode::empty()) {
            Ok(root_fd) => root_fd,
            Err(Errno::NOENT) => {
                std::fs::create_dir_all(&root)?;
                fs::open(&root, root_flags, Mode::empty())?
            }
            Err(error) => return Err(error.into()),
        };
        let dir = match directory_at(root_fd.as_fd(), OsStr::new(&name)) {
            Ok(dir) => dir,
            Err(Errno::NOENT) => {
                match fs::mkdirat(&root_fd, name.as_str(), Mode::from_raw_mode(0o777)) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(error) => return Err(error.into()),
                }
                directory_at(root_fd.as_fd(), OsStr::new(&name))?
            }
            Err(error) => return Err(error.into()),
        };
        let identity = file_identity(dir.as_fd())?;
        let generation = open_generation(dir.as_fd())?;
        Ok(Self { root, root_fd, name, dir, identity, generation })
    }

    fn verify_directory(&self) -> io::Result<()> {
        let root = fs::open(&self.root, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())?;
        let dir = directory_at(root.as_fd(), OsStr::new(&self.name))?;
        if file_identity(root.as_fd())? != file_identity(self.root_fd.as_fd())? || file_identity(dir.as_fd())? != self.identity {
            return Err(io::Error::new(io::ErrorKind::NotFound, "screen history folder changed"));
        }
        Ok(())
    }

    fn append(&self, line: &str, deadline: Instant) -> io::Result<()> {
        self.verify_directory()?;
        let _lock = lock_actions(self.dir.as_fd(), false)?;
        self.verify_directory()?;
        let current = open_generation(self.dir.as_fd())?;
        let identity = |file: &OwnedFd| file_identity(file.as_fd());
        if current.as_ref().map(identity).transpose()? != self.generation.as_ref().map(identity).transpose()? {
            return Err(io::Error::new(io::ErrorKind::NotFound, "screen history was cleared"));
        }
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        append_action_with_tail_limit(self.dir.as_fd(), line, CHECKED_ACTION_TAIL_LIMIT)
    }
}

pub type ActionReceipt = mpsc::Receiver<io::Result<()>>;

struct QueueCapacity {
    outstanding: AtomicUsize,
    limit: usize,
}

struct QueueSlot(Arc<QueueCapacity>);

impl Drop for QueueSlot {
    fn drop(&mut self) {
        self.0.outstanding.fetch_sub(1, Ordering::Relaxed);
    }
}

struct QueuedAction {
    screen: QueuedScreen,
    line: String,
    deadline: Instant,
    done: mpsc::Sender<io::Result<()>>,
    slot: QueueSlot,
}

impl QueuedAction {
    fn finish(self, result: io::Result<()>) {
        drop(self.slot);
        let _ = self.done.send(result);
    }
}

struct ActionQueue {
    send: mpsc::SyncSender<QueuedAction>,
    capacity: Arc<QueueCapacity>,
}

fn action_channel(capacity: usize) -> (ActionQueue, mpsc::Receiver<QueuedAction>) {
    let (send, receive) = mpsc::sync_channel(capacity);
    let capacity = Arc::new(QueueCapacity { outstanding: AtomicUsize::new(0), limit: capacity });
    (ActionQueue { send, capacity }, receive)
}

fn run_action_writer(receive: mpsc::Receiver<QueuedAction>) {
    const RETRY: Duration = Duration::from_millis(10);
    let mut pending = VecDeque::new();
    loop {
        if pending.is_empty() {
            match receive.recv() {
                Ok(job) => pending.push_back(job),
                Err(_) => return,
            }
        }
        pending.extend(receive.try_iter());
        let mut blocked = HashSet::new();
        for _ in 0..pending.len() {
            let job = pending.pop_front().unwrap();
            if Instant::now() >= job.deadline {
                job.finish(Err(io::ErrorKind::TimedOut.into()));
            } else if blocked.contains(&job.screen.identity) {
                pending.push_back(job);
            } else {
                match job.screen.append(&job.line, job.deadline) {
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock || error.kind() == io::ErrorKind::Interrupted => {
                        blocked.insert(job.screen.identity);
                        pending.push_back(job);
                    }
                    result => job.finish(result),
                }
            }
        }
        if let Some(deadline) = pending.iter().map(|job| job.deadline).min() {
            let wait = RETRY.min(deadline.saturating_duration_since(Instant::now()));
            match receive.recv_timeout(wait) {
                Ok(job) => pending.push_back(job),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => std::thread::sleep(wait),
            }
        }
    }
}

fn start_action_writer(capacity: usize) -> io::Result<ActionQueue> {
    let (queue, receive) = action_channel(capacity);
    let _ = std::thread::Builder::new().name("screen-actions".into()).spawn(move || run_action_writer(receive))?;
    Ok(queue)
}

fn enqueue_action(queue: &ActionQueue, root: PathBuf, name: String, line: String, deadline: Instant) -> io::Result<ActionReceipt> {
    queue
        .capacity
        .outstanding
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| (n < queue.capacity.limit).then_some(n + 1))
        .map_err(|_| io::Error::new(io::ErrorKind::WouldBlock, "screen action queue is full"))?;
    let slot = QueueSlot(queue.capacity.clone());
    let (done, receipt) = mpsc::channel();
    let screen = match QueuedScreen::open(root, name) {
        Ok(screen) => screen,
        Err(error) => {
            drop(slot);
            let _ = done.send(Err(error));
            return Ok(receipt);
        }
    };
    queue.send.try_send(QueuedAction { screen, line, deadline, done, slot }).map_err(|error| match error {
        mpsc::TrySendError::Full(_) => io::Error::new(io::ErrorKind::WouldBlock, "screen action queue is full"),
        mpsc::TrySendError::Disconnected(_) => io::Error::new(io::ErrorKind::BrokenPipe, "screen action writer has stopped"),
    })?;
    Ok(receipt)
}

#[derive(Default)]
struct ActionWriter {
    queue: OnceLock<ActionQueue>,
    init: Mutex<()>,
}

impl ActionWriter {
    fn queue(&self, start: impl FnOnce() -> io::Result<ActionQueue>) -> io::Result<&ActionQueue> {
        if let Some(queue) = self.queue.get() {
            return Ok(queue);
        }
        let _init = self.init.lock().map_err(|_| io::Error::other("screen action writer initialization failed"))?;
        if let Some(queue) = self.queue.get() {
            return Ok(queue);
        }
        let queue = start()?;
        Ok(self.queue.get_or_init(|| queue))
    }
}

/// Queue a best-effort append without waiting for the action lock. A single
/// worker preserves order per screen and gives each queued row a bounded wait.
/// The receipt reports completion or refusal to callers that need it.
pub fn queue_action(root: PathBuf, name: String, line: String) -> io::Result<ActionReceipt> {
    static WRITER: ActionWriter = ActionWriter { queue: OnceLock::new(), init: Mutex::new(()) };
    let queue = WRITER.queue(|| start_action_writer(32))?;
    enqueue_action(queue, root, name, line, Instant::now() + Duration::from_secs(5))
}

pub fn action_stamp(screen: BorrowedFd<'_>) -> io::Result<Option<ActionStamp>> {
    file_stamp(screen, ACTIONS)
}

fn file_stamp(screen: BorrowedFd<'_>, name: &str) -> io::Result<Option<ActionStamp>> {
    let file = match fs::openat(screen, name, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty()) {
        Ok(file) => File::from(file),
        Err(Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{name} is not a regular file")));
    }
    Ok(Some((meta.dev(), meta.ino(), meta.len(), meta.mtime(), meta.mtime_nsec())))
}

fn digits(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.iter().all(u8::is_ascii_digit)
}

fn numbered_suffix(bytes: &[u8], numbers: usize) -> bool {
    let mut parts = bytes.split(|&b| b == b'-');
    (0..numbers).all(|_| parts.next().is_some_and(digits)) && parts.next().is_none()
}

fn stage_entry(file: &OsStr) -> Option<bool> {
    let name = file.as_bytes();
    if name == b"pictures" || name.strip_prefix(STAGE_PREFIX.as_bytes()).is_some_and(|s| numbered_suffix(s, 2)) {
        return Some(true);
    }
    let segment = crate::olof::segment_start(Path::new(file)).is_some();
    let actions_temp = name.strip_prefix(b".actions.").or_else(|| name.strip_prefix(b".actions-prune.")).and_then(|n| n.strip_suffix(b".tmp")).is_some_and(digits);
    (segment || actions_temp).then_some(false)
}

fn publish_generation(screen: BorrowedFd<'_>, stage: BorrowedFd<'_>) -> io::Result<()> {
    let _old = open_generation(screen)?;
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let _fresh = fs::openat(stage, GENERATION, flags, Mode::RUSR | Mode::WUSR)?;
    if let Err(error) = fs::renameat(stage, GENERATION, screen, GENERATION) {
        fs::unlinkat(stage, GENERATION, AtFlags::empty())?;
        return Err(error.into());
    }
    Ok(())
}

/// Stage the retained files before erasing them. A stale activity stamp
/// restores the staged entries before the caller reports the refusal.
/// The caller holds the screen's lifecycle and recorder locks.
pub fn clear(screen: BorrowedFd<'_>, expected: Option<ActionStamp>, before_actions: impl FnOnce(), before_erasing: impl FnOnce() -> io::Result<()>) -> Result<(), ClearError> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let _actions = lock_actions(screen, false)?;
    let mut entries = Vec::new();
    for entry in Dir::read_from(screen)? {
        let entry = entry?;
        let name = OsStr::from_bytes(entry.file_name().to_bytes());
        let Some(directory_ok) = stage_entry(name) else { continue };
        let stat = fs::statat(screen, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(stat.st_mode) == FileType::Directory && !directory_ok {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{name:?} is a directory")).into());
        }
        entries.push(name.to_os_string());
    }
    let stage_name = loop {
        let name = format!("{STAGE_PREFIX}{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        match fs::mkdirat(screen, name.as_str(), Mode::RWXU) {
            Ok(()) => break name,
            Err(Errno::EXIST) => continue,
            Err(error) => return Err(error.into()),
        }
    };
    let stage = match directory_at(screen, OsStr::new(&stage_name)) {
        Ok(stage) => stage,
        Err(error) => {
            let _ = fs::unlinkat(screen, stage_name.as_str(), AtFlags::REMOVEDIR);
            return Err(error.into());
        }
    };
    let mut moved = Vec::<OsString>::new();
    let mut move_in = |name: &OsStr| -> rustix::io::Result<()> {
        match fs::renameat_with(screen, name, &stage, name, RenameFlags::NOREPLACE) {
            Ok(()) => moved.push(name.to_os_string()),
            Err(Errno::NOENT) => {}
            Err(error) => return Err(error),
        }
        Ok(())
    };
    let staged = (|| {
        for name in entries {
            move_in(&name)?;
        }
        before_actions();
        if action_stamp(screen)? != expected {
            return Err(ClearError::NewerActivity);
        }
        let actions = OsStr::new(ACTIONS);
        if fs::statat(screen, actions, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|m| FileType::from_raw_mode(m.st_mode) == FileType::Directory) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "actions.jsonl is a directory").into());
        }
        move_in(actions)?;
        let check_activity = || {
            if action_stamp(stage.as_fd())? != expected || action_stamp(screen)?.is_some() {
                return Err(ClearError::NewerActivity);
            }
            Ok(())
        };
        check_activity()?;
        before_erasing()?;
        check_activity()?;
        publish_generation(screen, stage.as_fd())?;
        Ok(())
    })();
    if let Err(error) = staged {
        let mut rollback_error = None;
        for name in moved.into_iter().rev() {
            if let Err(error) = fs::renameat_with(&stage, &name, screen, &name, RenameFlags::NOREPLACE) {
                rollback_error.get_or_insert(error);
            }
        }
        if let Some(rollback_error) = rollback_error {
            return Err(io::Error::other(format!("couldn't restore history from {stage_name}: {rollback_error}")).into());
        }
        fs::unlinkat(screen, stage_name.as_str(), AtFlags::REMOVEDIR)?;
        return Err(error);
    }

    // Linux's remove_dir_all ignores symlink targets. The directory descriptor
    // keeps the walk in the same screen folder even if its path changes.
    let path = PathBuf::from(format!("/proc/self/fd/{}", screen.as_raw_fd())).join(stage_name);
    std::fs::remove_dir_all(path)?;
    Ok(())
}

fn unlink_if_present(dir: BorrowedFd<'_>, name: &OsStr) -> io::Result<()> {
    match fs::unlinkat(dir, name, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Screen name in a recorder's temporary directory or older flat capture.
pub fn recorder_capture_screen(file: &OsStr) -> Option<&str> {
    let suffix = file.to_str()?.strip_prefix("record-")?;
    let name = if let Some(name) = suffix.strip_suffix(".rgba").or_else(|| suffix.strip_suffix(".rgba.part")) {
        name
    } else {
        let (name, random) = suffix.rsplit_once('.')?;
        if random.len() != 6 || !random.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            return None;
        }
        name
    };
    (!name.is_empty() && name.len() <= 40 && name.as_bytes()[0].is_ascii_alphanumeric() && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))).then_some(name)
}

/// Remove one recorder capture while its lifecycle and recorder locks are held.
pub fn remove_recorder_capture(views: BorrowedFd<'_>, file: &OsStr) -> io::Result<()> {
    if recorder_capture_screen(file).is_none() {
        return Ok(());
    }
    if file.as_bytes().ends_with(b".rgba") || file.as_bytes().ends_with(b".rgba.part") {
        return unlink_if_present(views, file);
    }
    let capture = match directory_at(views, file) {
        Ok(capture) => capture,
        Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for name in ["picture.rgba", "picture.rgba.part"] {
        unlink_if_present(capture.as_fd(), OsStr::new(name))?;
    }
    match fs::unlinkat(views, file, AtFlags::REMOVEDIR) {
        Ok(()) | Err(Errno::NOENT | Errno::NOTEMPTY) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Remove the recorder's last capture and the CLI's default history previews.
pub fn clear_runtime(runtime: BorrowedFd<'_>, screen: &str) -> io::Result<()> {
    match directory_at(runtime, OsStr::new("views")) {
        Ok(views) => {
            let mut captures = Vec::new();
            for entry in Dir::read_from(&views)? {
                let entry = entry?;
                let name = OsStr::from_bytes(entry.file_name().to_bytes());
                if recorder_capture_screen(name) == Some(screen) {
                    captures.push(name.to_owned());
                }
            }
            for name in captures {
                remove_recorder_capture(views.as_fd(), &name)?;
            }
        }
        Err(Errno::NOENT) => {}
        Err(error) => return Err(error.into()),
    }
    let stem = format!("{screen}-history-");
    let part_stem = format!(".{stem}");
    let mut previews = Vec::new();
    for entry in Dir::read_from(runtime)? {
        let entry = entry?;
        let file = entry.file_name().to_bytes();
        let preview = file.strip_prefix(stem.as_bytes()).and_then(|f| f.strip_suffix(b".png").or_else(|| f.strip_suffix(b".png.part"))).is_some_and(digits);
        let part = file.strip_prefix(part_stem.as_bytes()).and_then(|f| f.strip_suffix(b".part")).is_some_and(|f| {
            let mut fields = f.split(|&b| b == b'.');
            fields.next().is_some_and(digits) && fields.next() == Some(b"png".as_slice()) && fields.next().is_some_and(|s| numbered_suffix(s, 2)) && fields.next().is_none()
        });
        if preview || part {
            previews.push(OsStr::from_bytes(file).to_os_string());
        }
    }
    for preview in previews {
        unlink_if_present(runtime, &preview)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_fix3_queue_services_other_screens_while_preserving_order() {
        let folder = crate::test_dir::new("history-queue-screens-");
        let root = folder.path();
        std::fs::create_dir(root.join("a")).unwrap();
        let directory = File::open(root.join("a")).unwrap();
        let lock = lock_actions(directory.as_fd(), true).unwrap();
        let queue = start_action_writer(3).unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        let first = r#"{"at":10,"ms":0,"kind":"click","args":[]}"#;
        let second = r#"{"at":20,"ms":0,"kind":"click","args":[]}"#;
        let a1 = enqueue_action(&queue, root.to_owned(), "a".into(), first.into(), deadline).unwrap();
        let a2 = enqueue_action(&queue, root.to_owned(), "a".into(), second.into(), deadline).unwrap();
        let b = enqueue_action(&queue, root.to_owned(), "b".into(), first.into(), deadline).unwrap();
        let prompt = b.recv_timeout(Duration::from_secs(1));
        assert!(!root.join("a/actions.jsonl").exists());
        drop(lock);
        a1.recv_timeout(Duration::from_secs(4)).unwrap().unwrap();
        a2.recv_timeout(Duration::from_secs(4)).unwrap().unwrap();
        let b_prompt = prompt.is_ok();
        prompt.unwrap_or_else(|_| b.recv_timeout(Duration::from_secs(4)).unwrap()).unwrap();
        assert_eq!(std::fs::read_to_string(root.join("a/actions.jsonl")).unwrap(), format!("{first}\n{second}\n"));
        assert_eq!(std::fs::read_to_string(root.join("b/actions.jsonl")).unwrap(), format!("{first}\n"));
        assert!(b_prompt, "screen B must finish while A's lock is held");
    }

    #[test]
    fn history_fix3_queue_discards_pre_clear_and_deleted_screen_rows() {
        let folder = crate::test_dir::new("history-queue-stale-");
        let root = folder.path();
        let row = r#"{"at":10,"ms":0,"kind":"click","args":[]}"#;
        for name in ["cleared", "removed", "recreated"] {
            std::fs::create_dir(root.join(name)).unwrap();
            std::fs::write(root.join(name).join(ACTIONS), format!("{row}\n")).unwrap();
        }
        let previously_cleared = root.join("previously-cleared");
        std::fs::create_dir(&previously_cleared).unwrap();
        let previous = File::open(&previously_cleared).unwrap();
        clear(previous.as_fd(), None, || {}, || Ok(())).unwrap();
        let (queue, receive) = action_channel(4);
        let deadline = Instant::now() + Duration::from_secs(4);
        let receipts: Vec<_> =
            ["cleared", "removed", "recreated", "previously-cleared"].into_iter().map(|name| enqueue_action(&queue, root.to_owned(), name.into(), row.into(), deadline).unwrap()).collect();
        clear(previous.as_fd(), None, || {}, || Ok(())).unwrap();
        let dir = File::open(root.join("cleared")).unwrap();
        clear(dir.as_fd(), action_stamp(dir.as_fd()).unwrap(), || {}, || Ok(())).unwrap();
        for name in ["removed", "recreated"] {
            std::fs::remove_dir_all(root.join(name)).unwrap();
        }
        std::fs::create_dir(root.join("recreated")).unwrap();
        std::fs::write(root.join("recreated").join(ACTIONS), format!("{row}\n")).unwrap();
        drop(queue);
        let worker = std::thread::spawn(move || run_action_writer(receive));
        let refused: Vec<_> = receipts.into_iter().map(|receipt| receipt.recv_timeout(Duration::from_secs(5)).unwrap().is_err()).collect();
        worker.join().unwrap();
        assert_eq!(refused, [true; 4], "stale rows must be refused");
        assert!(!root.join("cleared/actions.jsonl").exists());
        assert!(!previously_cleared.join(ACTIONS).exists());
        assert!(!root.join("removed").exists());
        assert_eq!(std::fs::read_to_string(root.join("recreated/actions.jsonl")).unwrap(), format!("{row}\n"));
        let queue = start_action_writer(1).unwrap();
        let fresh = enqueue_action(&queue, root.to_owned(), "cleared".into(), row.into(), Instant::now() + Duration::from_secs(3)).unwrap();
        fresh.recv_timeout(Duration::from_secs(4)).unwrap().unwrap();
        assert_eq!(std::fs::read_to_string(root.join("cleared/actions.jsonl")).unwrap(), format!("{row}\n"));
    }

    #[test]
    fn history_fix3_queued_time_does_not_precede_tail_end() {
        let folder = crate::test_dir::new("history-queue-time-");
        let root = folder.path();
        std::fs::create_dir(root.join("qa")).unwrap();
        let dir = File::open(root.join("qa")).unwrap();
        let lock = lock_actions(dir.as_fd(), true).unwrap();
        let queue = start_action_writer(1).unwrap();
        let older = r#"{"at":10,"ms":0,"kind":"click","args":[]}"#;
        let receipt = enqueue_action(&queue, root.to_owned(), "qa".into(), older.into(), Instant::now() + Duration::from_secs(3)).unwrap();
        let later = r#"{"at":100,"ms":50,"kind":"click","args":[]}"#;
        append_action_locked(dir.as_fd(), later).unwrap();
        std::fs::OpenOptions::new().append(true).open(root.join("qa").join(ACTIONS)).unwrap().write_all(b"{\"at\":1}\n{partial").unwrap();
        drop(lock);
        receipt.recv_timeout(Duration::from_secs(4)).unwrap().unwrap();
        let lines = std::fs::read_to_string(root.join("qa").join(ACTIONS)).unwrap();
        let lines: Vec<_> = lines.lines().collect();
        assert_eq!(&lines[..3], [later, r#"{"at":1}"#, "{partial"]);
        assert_eq!(lines.len(), 4);
        let row: serde_json::Value = serde_json::from_str(lines[3]).unwrap();
        let mut expected: serde_json::Value = serde_json::from_str(older).unwrap();
        expected["at"] = 151.into();
        assert_eq!(row, expected);
    }

    #[test]
    fn history_timestamp_fix1_tail_reads_disjoint_snapshot_spans() {
        let long = format!(r#"{{"at":150,"ms":7,"kind":"type","args":["{}"]}}"#, "x".repeat(3 * 64 * 1024));
        let mut data = format!("{}\n", long).into_bytes();
        let snapshot = data.len() as u64;
        data.extend_from_slice(b"later concurrent append");
        let scan = |cap| {
            let mut reads = Vec::new();
            let result = scan_action_tail(snapshot, cap, InvalidTail::Skip, |buf, start| {
                let end = start + buf.len() as u64;
                assert!(end <= snapshot);
                reads.push((start, end));
                buf.copy_from_slice(&data[start as usize..end as usize]);
                Ok(())
            });
            (result, reads)
        };
        let (result, reads) = scan(CHECKED_ACTION_TAIL_LIMIT);
        assert_eq!(result.unwrap(), ActionTail::End(157));
        assert_eq!(reads.first().unwrap().1, snapshot);
        assert_eq!(reads.last().unwrap().0, 0);
        assert!(reads.windows(2).all(|pair| pair[1].1 == pair[0].0), "repeated or skipped spans: {reads:?}");
        assert_eq!(reads.iter().map(|(start, end)| end - start).sum::<u64>(), snapshot);

        let cap = 128 * 1024;
        let (result, reads) = scan(cap);
        assert_eq!(result.unwrap(), ActionTail::Limit, "a line crossing the cap must be unverified");
        assert_eq!(reads.iter().map(|(start, end)| end - start).sum::<u64>(), cap);
        assert_eq!(reads.last().unwrap().0, snapshot - cap);
        assert!(reads.windows(2).all(|pair| pair[1].1 == pair[0].0));
    }

    #[test]
    fn history_timestamp_fix1_checked_tail_distinguishes_blank_placeholder_and_corrupt() {
        let folder = crate::test_dir::new("history-checked-tail-");
        let path = folder.path().join(ACTIONS);
        let placeholder = r#"{"at":0,"ms":0,"kind":"oversized","args":[]}"#;
        let valid = r#"{"at":100,"ms":50,"kind":"click"}"#;
        for text in ["".to_owned(), " \t\r\n\n".to_owned(), format!("{placeholder}\n{placeholder}\n")] {
            std::fs::write(&path, text).unwrap();
            let file = File::open(&path).unwrap();
            assert_eq!(last_action_end_checked(&file, file.metadata().unwrap().len()).unwrap(), None);
        }
        for text in [valid.to_owned(), format!("{valid}\n \r\n{placeholder}\n")] {
            std::fs::write(&path, text).unwrap();
            let file = File::open(&path).unwrap();
            assert_eq!(last_action_end_checked(&file, file.metadata().unwrap().len()).unwrap(), Some(150));
        }
        std::fs::write(&path, br#"{"at":0,"kind":"click"}"#).unwrap();
        let file = File::open(&path).unwrap();
        assert_eq!(last_action_end_checked(&file, file.metadata().unwrap().len()).unwrap(), Some(1));
        std::fs::write(&path, format!("{valid}\n\x0c")).unwrap();
        let file = File::open(&path).unwrap();
        let len = file.metadata().unwrap().len();
        assert!(last_action_end_checked(&file, len).is_err());
        assert_eq!(tail_action_end(&file, len, CHECKED_ACTION_TAIL_LIMIT).unwrap(), Some(150));
    }

    #[test]
    fn history_timestamp_fix1_rewritten_headers_precede_all_payload_keys() {
        let folder = crate::test_dir::new("history-ordered-rewrite-");
        let dir = File::open(folder.path()).unwrap();
        let _lock = lock_actions(dir.as_fd(), true).unwrap();
        append_action_locked(dir.as_fd(), r#"{"at":150,"ms":0,"kind":"click"}"#).unwrap();
        let delayed =
            format!(r#"{{"args":["{}"],"extra":true,"outcome":"focus_changed","actor":"dana","kind":"fill","ms":1,"result":{{"ok":false}},"error":"refused","at":100}}"#, "x".repeat(96 * 1024),);
        append_action_locked(dir.as_fd(), &delayed).unwrap();
        let contents = std::fs::read_to_string(folder.path().join(ACTIONS)).unwrap();
        let row = contents.lines().last().unwrap();
        assert!(row.starts_with(r#"{"at":150,"ms":1,"kind":"fill","actor":"dana","outcome":"focus_changed","#));
        let mut expected: serde_json::Value = serde_json::from_str(&delayed).unwrap();
        expected["at"] = 150.into();
        assert_eq!(serde_json::from_str::<serde_json::Value>(row).unwrap(), expected);
    }

    #[test]
    fn history_timestamp_progress_direct_append_preserves_elapsed_time() {
        let folder = crate::test_dir::new("history-timestamp-direct-");
        let dir = File::open(folder.path()).unwrap();
        let _lock = lock_actions(dir.as_fd(), true).unwrap();
        let first = r#"{"at":100,"ms":50,"kind":"click","args":[]}"#;
        let overlapping = r#"{"at":149,"ms":2,"kind":"click","args":[]}"#;
        let delayed = r#"{"at":140,"ms":1,"kind":"click","args":[]}"#;
        for row in [first, overlapping, delayed] {
            append_action_locked(dir.as_fd(), row).unwrap();
        }
        let contents = std::fs::read_to_string(folder.path().join(ACTIONS)).unwrap();
        let lines: Vec<_> = contents.lines().collect();
        assert_eq!(&lines[..2], [first, overlapping], "an advancing end keeps its original bytes");
        assert_eq!(lines.len(), 3);
        let row: serde_json::Value = serde_json::from_str(lines[2]).unwrap();
        assert_eq!(row, serde_json::json!({"at":151,"ms":1,"kind":"click","args":[]}));
    }

    #[test]
    fn history_timestamp_progress_direct_and_queued_refuse_saturation() {
        let folder = crate::test_dir::new("history-timestamp-saturated-");
        let root = folder.path();
        std::fs::create_dir(root.join("qa")).unwrap();
        let dir = File::open(root.join("qa")).unwrap();
        let lock = lock_actions(dir.as_fd(), true).unwrap();
        let last = format!("{{\"at\":{},\"ms\":2,\"kind\":\"click\"}}", u64::MAX - 1);
        append_action_locked(dir.as_fd(), &last).unwrap();
        let delayed = r#"{"at":10,"ms":3,"kind":"click","args":[]}"#;
        let direct = append_action_locked(dir.as_fd(), delayed);
        drop(lock);
        let queue = start_action_writer(1).unwrap();
        let receipt = enqueue_action(&queue, root.to_owned(), "qa".into(), delayed.into(), Instant::now() + Duration::from_secs(3)).unwrap();
        let queued = receipt.recv_timeout(Duration::from_secs(4)).unwrap();
        assert!(direct.is_err() && queued.is_err());
        assert_eq!(std::fs::read_to_string(root.join("qa").join(ACTIONS)).unwrap(), format!("{last}\n"));
    }

    #[test]
    fn history_timestamp_progress_direct_can_read_a_larger_tail_than_the_queue() {
        let folder = crate::test_dir::new("history-timestamp-large-");
        let root = folder.path();
        std::fs::create_dir(root.join("qa")).unwrap();
        let dir = File::open(root.join("qa")).unwrap();
        let lock = lock_actions(dir.as_fd(), true).unwrap();
        let first = serde_json::json!({"at":100,"ms":50,"kind":"click","args":["x".repeat(5 << 20)]}).to_string();
        append_action_locked(dir.as_fd(), &first).unwrap();
        drop(lock);
        let queue = start_action_writer(1).unwrap();
        let delayed = r#"{"at":10,"ms":3,"kind":"click","args":[]}"#;
        let receipt = enqueue_action(&queue, root.to_owned(), "qa".into(), delayed.into(), Instant::now() + Duration::from_secs(3)).unwrap();
        assert!(receipt.recv_timeout(Duration::from_secs(4)).unwrap().is_err());
        let _lock = lock_actions(dir.as_fd(), true).unwrap();
        append_action_locked(dir.as_fd(), delayed).unwrap();
        let contents = std::fs::read_to_string(root.join("qa").join(ACTIONS)).unwrap();
        let mut lines = contents.lines();
        assert_eq!(lines.next(), Some(first.as_str()));
        let last: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(last, serde_json::json!({"at":148,"ms":3,"kind":"click","args":[]}));
        assert!(lines.next().is_none());
    }

    #[test]
    fn history_fix4_tail_skips_json_that_is_not_an_action() {
        let folder = crate::test_dir::new("history-invalid-action-tail-");
        let path = folder.path().join(ACTIONS);
        let valid = r#"{"at":100,"ms":50,"kind":"click","args":[]}"#;
        let invalid = [
            r#"{"at":1}"#,
            r#"{"at":1,"ms":0,"kind":42}"#,
            r#"{"at":1,"ms":"0","kind":"click"}"#,
            r#"{"at":1,"kind":"click","args":[4]}"#,
            r#"{"at":1,"kind":"click","actor":false}"#,
            r#"{"at":1,"kind":"click","outcome":123}"#,
            r#"[1,0,"click"]"#,
        ];
        let observed: Vec<_> = invalid
            .iter()
            .map(|row| {
                std::fs::write(&path, format!("{valid}\n{row}\n")).unwrap();
                let file = File::open(&path).unwrap();
                tail_action_end(&file, file.metadata().unwrap().len(), CHECKED_ACTION_TAIL_LIMIT).unwrap()
            })
            .collect();
        assert_eq!(observed, vec![Some(150); invalid.len()]);

        for (row, expected) in [
            (r#"{"at":10,"kind":"click"}"#, Some(10)),
            (r#"{"at":10,"kind":"fill","outcome":"future_refusal"}"#, Some(10)),
            (r#"{"at":10,"ms":3}"#, Some(13)),
            (r#"{"at":10,"ms":3,"kind":"click","args":[4]}"#, Some(13)),
            // An empty placeholder is skipped. A real action at zero
            // must stay distinct from the empty history confirmation.
            (r#"{"at":0,"ms":0,"kind":"oversized","args":[]}"#, None),
            (r#"{"at":0,"ms":0,"kind":"oversized","args":["actual"]}"#, Some(1)),
        ] {
            std::fs::write(&path, row).unwrap();
            let file = File::open(&path).unwrap();
            assert_eq!(tail_action_end(&file, file.metadata().unwrap().len(), CHECKED_ACTION_TAIL_LIMIT).unwrap(), expected, "{row}");
        }
    }

    #[test]
    fn history_fix4_queued_row_refuses_a_saturated_tail() {
        let folder = crate::test_dir::new("history-saturated-tail-");
        let root = folder.path();
        std::fs::create_dir(root.join("qa")).unwrap();
        let path = root.join("qa").join(ACTIONS);
        let before = format!("{{\"at\":{},\"ms\":2,\"kind\":\"click\"}}\n", u64::MAX - 1);
        std::fs::write(&path, &before).unwrap();
        let queue = start_action_writer(1).unwrap();
        let row = r#"{"at":10,"ms":0,"kind":"click","args":[]}"#;
        let receipt = enqueue_action(&queue, root.to_owned(), "qa".into(), row.into(), Instant::now() + Duration::from_secs(3)).unwrap();
        let result = receipt.recv_timeout(Duration::from_secs(4)).unwrap();
        assert!(result.is_err(), "saturated timestamps cannot mark newer activity");
        assert_eq!(std::fs::read_to_string(path).unwrap(), before);
    }

    #[test]
    fn history_fix4_first_queued_row_advances_past_the_empty_sentinel() {
        let folder = crate::test_dir::new("history-queued-zero-");
        let root = folder.path();
        let queue = start_action_writer(1).unwrap();
        let row = r#"{"at":0,"ms":0,"kind":"click","args":[]}"#;
        let receipt = enqueue_action(&queue, root.to_owned(), "qa".into(), row.into(), Instant::now() + Duration::from_secs(3)).unwrap();
        receipt.recv_timeout(Duration::from_secs(4)).unwrap().unwrap();
        let contents = std::fs::read_to_string(root.join("qa").join(ACTIONS)).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&contents).unwrap();
        assert_eq!(parsed["at"], 1);
    }

    #[test]
    fn history_fix3_writer_start_failure_can_be_retried() {
        let writer = ActionWriter::default();
        let result = writer.queue(|| Err(io::Error::other("test spawn failure")));
        assert!(result.is_err());
        assert!(writer.queue.get().is_none());
        let queue = writer.queue(|| start_action_writer(1)).unwrap();
        assert!(std::ptr::eq(queue, writer.queue(|| panic!("already started")).unwrap()));
        let folder = crate::test_dir::new("history-writer-retry-");
        let row = r#"{"at":10,"kind":"click","args":[]}"#;
        let receipt = enqueue_action(queue, folder.path().to_owned(), "qa".into(), row.into(), Instant::now() + Duration::from_secs(3)).unwrap();
        receipt.recv_timeout(Duration::from_secs(4)).unwrap().unwrap();
        assert_eq!(std::fs::read_to_string(folder.path().join("qa/actions.jsonl")).unwrap(), format!("{row}\n"));
    }

    #[test]
    fn history_fix3_generation_survives_failed_clear_and_refuses_unsafe_files() {
        let folder = crate::test_dir::new("history-generation-");
        let root = folder.path();
        let screen = root.join("qa");
        std::fs::create_dir(&screen).unwrap();
        let dir = File::open(&screen).unwrap();
        let row = r#"{"at":10,"ms":0,"kind":"click","args":[]}"#;
        std::fs::write(screen.join(ACTIONS), format!("{row}\n")).unwrap();
        clear(dir.as_fd(), action_stamp(dir.as_fd()).unwrap(), || {}, || Ok(())).unwrap();
        let old = open_generation(dir.as_fd()).unwrap().unwrap();
        std::fs::write(screen.join(ACTIONS), format!("{row}\n")).unwrap();
        let fail = clear(dir.as_fd(), action_stamp(dir.as_fd()).unwrap(), || {}, || Err(io::Error::other("cleanup failed")));
        assert!(fail.is_err());
        assert_eq!(file_identity(old.as_fd()).unwrap(), file_identity(open_generation(dir.as_fd()).unwrap().unwrap().as_fd()).unwrap());
        assert_eq!(std::fs::read_to_string(screen.join(ACTIONS)).unwrap(), format!("{row}\n"));
        let outside = root.join("outside");
        std::fs::write(&outside, b"keep").unwrap();
        std::fs::remove_file(screen.join(GENERATION)).unwrap();
        std::os::unix::fs::symlink(&outside, screen.join(GENERATION)).unwrap();
        let queue = start_action_writer(1).unwrap();
        let receipt = enqueue_action(&queue, root.to_owned(), "qa".into(), row.into(), Instant::now() + Duration::from_secs(3)).unwrap();
        assert!(receipt.recv_timeout(Duration::from_secs(1)).unwrap().is_err());
        assert_eq!(std::fs::read(outside).unwrap(), b"keep");
        std::fs::remove_file(screen.join(GENERATION)).unwrap();
        assert!(std::process::Command::new("mkfifo").arg(screen.join(GENERATION)).status().unwrap().success());
        let root = root.to_owned();
        let (send, receive) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let receipt = enqueue_action(&queue, root, "qa".into(), row.into(), Instant::now() + Duration::from_secs(3)).unwrap();
            send.send(receipt.recv_timeout(Duration::from_secs(4)).unwrap().is_err()).unwrap();
        });
        let prompt = receive.recv_timeout(Duration::from_secs(1));
        if prompt.is_err() {
            use std::os::unix::fs::OpenOptionsExt as _;
            let _writer = std::fs::OpenOptions::new().read(true).write(true).custom_flags(libc::O_NONBLOCK).open(screen.join(GENERATION)).unwrap();
            receive.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        worker.join().unwrap();
        assert_eq!(prompt, Ok(true));
        assert_eq!(std::fs::read_to_string(screen.join(ACTIONS)).unwrap(), format!("{row}\n"));
    }

    #[test]
    fn history_fix3_clear_refuses_a_busy_action_writer() {
        let folder = crate::test_dir::new("history-clear-locked-");
        let root = folder.path();
        let log = root.join(ACTIONS);
        std::fs::write(&log, b"row").unwrap();
        let dir = File::open(root).unwrap();
        let lock = lock_actions(dir.as_fd(), true).unwrap();
        let (send, receive) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let stamp = action_stamp(dir.as_fd()).unwrap();
            send.send(clear(dir.as_fd(), stamp, || {}, || Ok(()))).unwrap();
        });
        let result = receive.recv_timeout(Duration::from_secs(1));
        drop(lock);
        let prompt = result.is_ok();
        let result = result.unwrap_or_else(|_| receive.recv_timeout(Duration::from_secs(3)).unwrap());
        worker.join().unwrap();
        assert!(prompt);
        assert!(matches!(result, Err(ClearError::Files(error)) if error.kind() == io::ErrorKind::WouldBlock));
        assert_eq!(std::fs::read(&log).unwrap(), b"row");
    }

    #[test]
    fn history_fix2_action_queue_has_a_deadline_and_refuses_overflow() {
        let folder = crate::test_dir::new("history-action-queue-");
        let root = folder.path();
        std::fs::create_dir(root.join("held")).unwrap();
        let directory = File::open(root.join("held")).unwrap();
        let _lock = lock_actions(directory.as_fd(), true).unwrap();
        let queue = start_action_writer(1).unwrap();
        let row = r#"{"at":1,"kind":"click","args":[]}"#;
        let held = enqueue_action(&queue, root.to_owned(), "held".into(), row.into(), Instant::now() + Duration::from_millis(150)).unwrap();
        let error = held.recv_timeout(Duration::from_secs(2)).unwrap().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(!root.join("held/actions.jsonl").exists());
        let next = enqueue_action(&queue, root.to_owned(), "next".into(), row.into(), Instant::now() + Duration::from_secs(3)).unwrap();
        next.recv_timeout(Duration::from_secs(4)).unwrap().unwrap();
        assert_eq!(std::fs::read_to_string(root.join("next/actions.jsonl")).unwrap(), format!("{row}\n"));
        drop(queue);

        // A full queue must refuse the next entry without waiting for a worker.
        let (queue, _receive) = action_channel(1);
        let deadline = Instant::now() + Duration::from_secs(2);
        let _pending = enqueue_action(&queue, root.to_owned(), "held".into(), row.into(), deadline).unwrap();
        let full = enqueue_action(&queue, root.to_owned(), "next".into(), row.into(), deadline).unwrap_err();
        assert_eq!(full.kind(), io::ErrorKind::WouldBlock);
    }

    #[test]
    fn history_fix1_action_lock_refuses_an_alias_of_the_held_recorder_lock() {
        use std::sync::mpsc;
        use std::time::Duration;

        let folder = crate::test_dir::new("history-lock-alias-");
        let directory = File::open(folder.path()).unwrap();
        let recorder = lock_recorder(directory.as_fd()).unwrap();
        std::fs::hard_link(folder.path().join("recorder.lock"), folder.path().join("actions.lock")).unwrap();
        let (send, receive) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            send.send(lock_actions(directory.as_fd(), true).is_err()).unwrap();
        });
        let prompt = receive.recv_timeout(Duration::from_secs(1));
        drop(recorder);
        if prompt.is_err() {
            receive.recv_timeout(Duration::from_secs(3)).unwrap();
        }
        worker.join().unwrap();
        assert_eq!(prompt, Ok(true), "an aliased lock must be refused before waiting");
    }

    #[test]
    fn history_followup_explicit_clear_preserves_unrelated_segment_names() {
        let folder = crate::test_dir::new("history-clear-files-");
        let path = folder.path();
        let kept = [OsStr::new("frames-backup.olof"), OsStr::new("frames-+1.olof"), OsStr::new("frames-.olof"), OsStr::new("frames-18446744073709551616.olof"), OsStr::from_bytes(b"frames-\xff.olof")];
        for name in kept {
            std::fs::write(path.join(name), b"keep").unwrap();
        }
        for name in ["frames-9.olof", "frames-0000000000000100.olof", "actions.jsonl"] {
            std::fs::write(path.join(name), b"erase").unwrap();
        }
        let leftover = path.join(".clear-stage-123-4");
        std::fs::create_dir(&leftover).unwrap();
        std::fs::write(leftover.join("actions.jsonl"), b"an interrupted erase").unwrap();
        let directory = File::open(path).unwrap();
        let expected = action_stamp(directory.as_fd()).unwrap();
        clear(directory.as_fd(), expected, || {}, || Ok(())).unwrap();
        let preserved = kept.map(|name| std::fs::read(path.join(name)).ok());
        assert_eq!(preserved, kept.map(|_| Some(b"keep".to_vec())));
        assert!(!leftover.exists());
        for name in ["frames-9.olof", "frames-0000000000000100.olof", "actions.jsonl"] {
            assert!(!path.join(name).exists());
        }
    }
}
