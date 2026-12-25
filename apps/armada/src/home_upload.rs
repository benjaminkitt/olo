//! Uploads from the File Manager. The FILES worker shares the terminal
//! paste's byte pump, while each upload stages and commits a whole batch.

use std::collections::{HashMap, VecDeque};
use std::ffi::CString;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{BufReader, Cursor};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use olo_armada_proto::files::{self, FileAsk, home_upload as wire};
use olo_folder_view::IncomingFiles;
use olo_kit::widgets::{Alert, Button, StatusBar, StringView};
use olo_kit::{Cx, Element, InteractiveElement as _, IntoElement as _, LocalWindow, Menu, Messenger, ParentElement as _, Styled as _, div, px};
use olo_kit_base::files::format_size;
use olo_kit_base::metrics as m;
use olo_kit_base::tracker::{RemoteScheme, RexPath};
use sha2::{Digest as _, Sha256};

use crate::file_manager::Scope;
use crate::transfers::{self, Progress, Source};
use crate::transport::ArmadaConn;
use crate::{ArmadaApp, MainTab, Msg};

static NEXT: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
pub(crate) struct Target {
    win: u64,
    /// The connection it was asked on, and no other computer's that has the host's name
    /// since.
    scope: Scope,
    from: PathBuf,
    dest: PathBuf,
    rex: RexPath,
}

#[derive(Clone)]
pub(crate) enum Told {
    Chosen(Target, Vec<PathBuf>),
    Scanning(u64),
    Conflict(u64, Vec<String>, bool),
    Choice(u64, wire::Choice),
    Progress(u64, Progress),
    Finishing(u64),
    Done(u64, End),
    Stop(u64),
}

#[derive(Clone)]
pub(crate) enum End {
    /// The names the host has the items by, and those of a Cut's that stay on this computer
    /// though the host has them all.
    Uploaded(Vec<Vec<u8>>, Vec<String>),
    Stopped,
    Failed(String),
    Unknown,
}

#[derive(Default)]
struct Gate {
    stopped: AtomicBool,
    state: Mutex<Control>,
    answered: Condvar,
}

#[derive(Default)]
struct Control {
    socket: Option<UnixStream>,
    quic_cancel: Option<crate::transport::StreamCancel>,
    choice: Option<wire::Choice>,
    committing: bool,
}

impl Gate {
    fn attach(&self, socket: &UnixStream, quic_cancel: crate::transport::StreamCancel) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        if self.stopped.load(Ordering::Relaxed) {
            return Err(String::new());
        }
        state.socket = Some(socket.try_clone().map_err(|e| e.to_string())?);
        state.quic_cancel = Some(quic_cancel);
        Ok(())
    }

    fn stop(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.committing {
            return false;
        }
        self.stopped.store(true, Ordering::Relaxed);
        if let Some(cancel) = state.quic_cancel.take() {
            cancel.cancel();
        }
        if let Some(socket) = state.socket.take() {
            let _ = socket.shutdown(Shutdown::Both);
        }
        self.answered.notify_one();
        true
    }

    fn choose(&self, choice: wire::Choice) {
        let mut state = self.state.lock().unwrap();
        state.choice = Some(choice);
        self.answered.notify_one();
    }

    fn wait_choice(&self) -> Result<wire::Choice, String> {
        let mut state = self.state.lock().unwrap();
        loop {
            if self.stopped.load(Ordering::Relaxed) {
                return Err(String::new());
            }
            if let Some(choice) = state.choice.take() {
                return Ok(choice);
            }
            state = self.answered.wait(state).unwrap();
        }
    }

    fn commit(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if self.stopped.load(Ordering::Relaxed) {
            return false;
        }
        state.committing = true;
        state.socket.take();
        state.quic_cancel.take();
        true
    }

    fn clear_socket(&self) {
        let mut state = self.state.lock().unwrap();
        state.socket.take();
        state.quic_cancel.take();
    }
}

enum Phase {
    Queued,
    Scanning,
    Conflict,
    Sending(Progress),
    Finishing,
    Stopping,
}

pub(crate) struct Upload {
    id: u64,
    target: Target,
    gate: Arc<Gate>,
    phase: Phase,
    alert: Option<LocalWindow<Alert>>,
    /// So many items were cut on this computer: moved to its Trash once every one is on the
    /// host.
    cut: Option<usize>,
}

impl Drop for Upload {
    fn drop(&mut self) {
        self.gate.stop();
    }
}

struct Work {
    id: u64,
    dir: String,
    conn: Arc<ArmadaConn>,
    sources: Vec<Source>,
    cut: bool,
    gate: Arc<Gate>,
    to: Messenger<Msg>,
}

impl Work {
    fn tell(&self, event: Told) {
        self.to.send(Msg::HomeUpload(event));
    }

    fn run(mut self) {
        let sources = std::mem::take(&mut self.sources);
        let result = if self.gate.stopped.load(Ordering::Relaxed) {
            End::Stopped
        } else {
            self.tell(Told::Scanning(self.id));
            match Manifest::read(sources, &self.gate.stopped).and_then(|manifest| self.send(manifest)) {
                Ok(end) => end,
                Err(_) if self.gate.stopped.load(Ordering::Relaxed) => End::Stopped,
                Err(why) => End::Failed(why),
            }
        };
        self.gate.clear_socket();
        self.tell(Told::Done(self.id, result));
    }

    fn send(&self, manifest: Manifest) -> Result<End, String> {
        const MANIFEST_PIPELINE_MAX: usize = 64 * 1024;
        let stop = &self.gate.stopped;
        if stop.load(Ordering::Relaxed) {
            return Ok(End::Stopped);
        }
        let compact = self.conn.daemon_wire() >= olo_armada_proto::COMPACT_BYTES_WIRE;
        // Build at most one bounded 64 KiB batch before opening the stream so small
        // manifests pipeline in 1 RTT while huge manifests never serialize unboundedly
        // or skip Stop checks before streaming.
        let end_line = wire::Ask::EndManifest.to_json_line(compact).map_err(|e| e.to_string())?;
        let mut batch = Vec::with_capacity(manifest.entries.len().min(600).saturating_mul(96).min(MANIFEST_PIPELINE_MAX) + 64);
        let mut next_idx = 0usize;
        let mut overflow_line: Option<String> = None;
        while next_idx < manifest.entries.len() {
            if stop.load(Ordering::Relaxed) {
                return Ok(End::Stopped);
            }
            let line = wire::Ask::Entry(manifest.entries[next_idx].wire.clone()).to_json_line(compact).map_err(|e| e.to_string())?;
            if !batch.is_empty() && batch.len() + line.len() + 1 + end_line.len() + 1 > MANIFEST_PIPELINE_MAX {
                overflow_line = Some(line);
                break;
            }
            batch.extend_from_slice(line.as_bytes());
            batch.push(b'\n');
            next_idx += 1;
            if batch.len() + end_line.len() + 1 > MANIFEST_PIPELINE_MAX {
                break;
            }
        }
        let pipelined = overflow_line.is_none() && next_idx == manifest.entries.len() && batch.len() + end_line.len() < MANIFEST_PIPELINE_MAX;
        if pipelined {
            batch.extend_from_slice(end_line.as_bytes());
            batch.push(b'\n');
        }

        let (stream, quic_cancel) = self.conn.open_files_cancellable(FileAsk::HomePut { dir: self.dir.clone() })?;
        if let Err(e) = self.gate.attach(&stream, quic_cancel.clone()) {
            quic_cancel.cancel();
            return Err(e);
        }
        let _ = stream.set_read_timeout(Some(transfers::STOP_HEARD));
        let _ = stream.set_write_timeout(Some(transfers::STOP_HEARD));
        let mut out = match stream.try_clone() {
            Ok(out) => out,
            Err(e) => {
                quic_cancel.cancel();
                return Err(e.to_string());
            }
        };
        let mut incoming = BufReader::with_capacity(64 * 1024, stream);
        // Declared AFTER `out` and `incoming` so early returns drop `quic_guard` first and
        // reset the QUIC stream before closing the local socketpair signals EOF.
        let mut quic_guard = crate::transport::CancelOnDrop::arm(quic_cancel);
        let write_res = if pipelined {
            transfers::write_bytes(&mut out, &batch, stop)
        } else {
            Ok(true)
        };
        // Always read the server's first FileAnswer before acting on a pipelined write error so
        // an early refusal + socket close surfaces the exact refusal instead of broken pipe.
        match transfers::answer_typed(&mut incoming, transfers::Cancel::user(stop)) {
            Ok(Some(first)) if first.ok => {}
            Ok(Some(first)) => return Err(olo_kit_base::words::of_said(&first.why())),
            Ok(None) => return Ok(End::Stopped),
            Err(transfers::AnswerError::Ended(e)) => {
                return Err(match write_res {
                    Err(w) => w,
                    _ => e,
                });
            }
            Err(transfers::AnswerError::Other(e)) => return Err(e),
        }
        if pipelined {
            if !write_res? {
                return Ok(End::Stopped);
            }
        } else {
            if !batch.is_empty() && !transfers::write_bytes(&mut out, &batch, stop)? {
                return Ok(End::Stopped);
            }
            batch.clear();
            if let Some(line) = overflow_line.take() {
                batch.extend_from_slice(line.as_bytes());
                batch.push(b'\n');
                next_idx += 1;
            }
            for entry in &manifest.entries[next_idx..] {
                if stop.load(Ordering::Relaxed) {
                    return Ok(End::Stopped);
                }
                let line = wire::Ask::Entry(entry.wire.clone()).to_json_line(compact).map_err(|e| e.to_string())?;
                if !batch.is_empty() && batch.len() + line.len() + 1 > MANIFEST_PIPELINE_MAX {
                    if !transfers::write_bytes(&mut out, &batch, stop)? {
                        return Ok(End::Stopped);
                    }
                    batch.clear();
                }
                batch.extend_from_slice(line.as_bytes());
                batch.push(b'\n');
            }
            if !batch.is_empty() && batch.len() + end_line.len() + 1 > MANIFEST_PIPELINE_MAX {
                if !transfers::write_bytes(&mut out, &batch, stop)? {
                    return Ok(End::Stopped);
                }
                batch.clear();
            }
            batch.extend_from_slice(end_line.as_bytes());
            batch.push(b'\n');
            if !transfers::write_bytes(&mut out, &batch, stop)? {
                return Ok(End::Stopped);
            }
        }
        drop(batch);
        let choice = self.conflicts(&manifest, &mut incoming)?;
        write(&mut out, wire::Ask::Choice { choice }, compact, stop)?;
        if choice == wire::Choice::Stop {
            return Ok(End::Stopped);
        }
        let mut take = vec![None; manifest.roots.len()];
        loop {
            match reply(&mut incoming, stop)? {
                wire::Reply::Take { root, name }
                    if root < take.len()
                        && take[root].is_none()
                        && !name.is_empty()
                        && name.len() <= wire::MAX_NAME
                        && !name.contains(&b'/')
                        && !name.contains(&0)
                        && name != b"."
                        && name != b".." =>
                {
                    take[root] = Some(name)
                }
                wire::Reply::Ready => break,
                _ => return Err(unexpected()),
            }
        }

        let mut count = 0;
        let mut total = 0;
        for entry in &manifest.entries {
            if take[entry.wire.root].is_some()
                && let wire::Kind::File { size, .. } = entry.wire.kind
            {
                count += 1;
                total += size;
            }
        }
        let mut done = 0;
        let mut index = 0;
        let mut told = Instant::now();
        let mut reported = None;
        let mut copy_buf = vec![0u8; transfers::COPY_BUF_BYTES];
        for entry in &manifest.entries {
            if take[entry.wire.root].is_none() {
                continue;
            }
            let wire::Kind::File { size, .. } = entry.wire.kind else { continue };
            if stop.load(Ordering::Relaxed) {
                return Ok(End::Stopped);
            }
            index += 1;
            let path = &entry.wire.path;
            let name = String::from_utf8_lossy(path.rsplit(|&b| b == b'/').next().unwrap_or(path)).into_owned();
            let mut tell = |done| {
                if reported != Some((index, done)) {
                    reported = Some((index, done));
                    self.tell(Told::Progress(self.id, Progress { name: name.clone(), count, total, index, done }));
                }
            };
            if index == 1 || told.elapsed() >= Duration::from_millis(100) {
                told = Instant::now();
                tell(done);
            }
            let sent = |digest: &mut Sha256, bytes: &[u8], sent| {
                digest.update(bytes);
                if told.elapsed() >= Duration::from_millis(100) {
                    told = Instant::now();
                    tell(done + sent);
                }
            };
            let mut digest = Sha256::new();
            let root = &manifest.roots[entry.wire.root];
            let mut sent = sent;
            let complete = match &root.source {
                Source::Bytes { bytes, .. } => transfers::send_bytes_with_buf(&mut Cursor::new(bytes.as_ref()), &mut out, size, stop, &mut copy_buf, |bytes, n| sent(&mut digest, bytes, n))?,
                Source::Path(source) => {
                    let stamp = manifest.entries[root.offset].stamp;
                    let mut file = reopen(stamp, entry, source).map_err(|e| file_error(source, e))?;
                    let complete = transfers::send_bytes_with_buf(&mut file, &mut out, size, stop, &mut copy_buf, |bytes, n| sent(&mut digest, bytes, n))?;
                    if complete && entry.stamp != Some(Stamp::of(&file.metadata().map_err(|e| file_error(source, e))?)) {
                        return Err(olo_kit::tr!("“{}” changed while it was read. Start the upload again.", name));
                    }
                    complete
                }
            };
            if !complete {
                return Ok(End::Stopped);
            }
            write(&mut out, wire::Ask::Digest { sha256: files::digest_hex(&digest.finalize()) }, compact, stop)?;
            done += size;
            if index == count {
                tell(done);
            }
        }
        if !matches!(reply(&mut incoming, stop)?, wire::Reply::Prepared) {
            return Err(unexpected());
        }
        if !self.gate.commit() {
            return Ok(End::Stopped);
        }
        self.tell(Told::Finishing(self.id));
        if !matches!(transfers::write_bytes(&mut out, format!("{}\n", files::TAKEN).as_bytes(), stop), Ok(true)) {
            return Ok(End::Unknown);
        }
        Ok(match transfers::read_frame(&mut incoming, stop, wire::MAX_FRAME) {
            Ok(Some(wire::Reply::Committed)) => {
                quic_guard.disarm();
                let stay = if self.cut && take.iter().all(Option::is_some) { manifest.let_go() } else { Vec::new() };
                End::Uploaded(take.into_iter().flatten().collect(), stay)
            }
            Ok(Some(wire::Reply::Refused { error, .. })) => End::Failed(olo_kit_base::words::of_said(&error)),
            _ => End::Unknown,
        })
    }

    fn conflicts(&self, manifest: &Manifest, incoming: &mut BufReader<UnixStream>) -> Result<wire::Choice, String> {
        let mut names = Vec::new();
        let mut cannot_replace = false;
        loop {
            match reply(incoming, &self.gate.stopped)? {
                wire::Reply::Conflict { root, replaceable } => {
                    let root = manifest.roots.get(root).ok_or_else(unexpected)?;
                    if names.len() >= manifest.roots.len() {
                        return Err(unexpected());
                    }
                    names.push(String::from_utf8_lossy(&manifest.entries[root.offset].wire.path).into_owned());
                    cannot_replace |= !replaceable;
                }
                wire::Reply::EndConflicts => break,
                _ => return Err(unexpected()),
            }
        }
        if names.is_empty() {
            return Ok(wire::Choice::Skip);
        }
        self.tell(Told::Conflict(self.id, names, cannot_replace));
        self.gate.wait_choice()
    }
}

fn write(out: &mut UnixStream, ask: wire::Ask, compact: bool, stop: &AtomicBool) -> Result<(), String> {
    let mut line = ask.to_json_line(compact).map_err(|e| e.to_string())?.into_bytes();
    line.push(b'\n');
    transfers::write_bytes(out, &line, stop).map(|_| ())
}

fn reply(incoming: &mut BufReader<UnixStream>, stop: &AtomicBool) -> Result<wire::Reply, String> {
    match transfers::read_frame(incoming, stop, wire::MAX_FRAME)? {
        Some(wire::Reply::Refused { error, .. }) => Err(olo_kit_base::words::of_said(&error)),
        Some(value) => Ok(value),
        None => Err(String::new()),
    }
}

fn unexpected() -> String {
    olo_kit::tr!("The host sent an unexpected upload answer. Start the upload again.").into()
}

/// A host has one worker while it has any uploads. Windows talk to their
/// own worker through a messenger even when the work started in another view.
type Queue = HashMap<String, VecDeque<Work>>;
fn queue() -> &'static Mutex<Queue> {
    static QUEUE: OnceLock<Mutex<Queue>> = OnceLock::new();
    QUEUE.get_or_init(Mutex::default)
}

fn enqueue(host: String, work: Work) {
    use std::collections::hash_map::Entry;
    {
        let mut queue = queue().lock().unwrap();
        match queue.entry(host.clone()) {
            Entry::Occupied(mut pending) => {
                pending.get_mut().push_back(work);
                return;
            }
            Entry::Vacant(slot) => {
                slot.insert(VecDeque::from([work]));
            }
        }
    }
    let key = host.clone();
    if let Err(error) = std::thread::Builder::new().name("home-upload".into()).spawn(move || {
        loop {
            let work = {
                let mut queue = queue().lock().unwrap();
                match queue.get_mut(&key).and_then(VecDeque::pop_front) {
                    Some(work) => work,
                    None => {
                        queue.remove(&key);
                        return;
                    }
                }
            };
            work.run();
        }
    }) && let Some(works) = queue().lock().unwrap().remove(&host)
    {
        for work in works {
            work.tell(Told::Done(work.id, End::Failed(error.to_string())));
        }
    }
}

fn withdraw(host: &str, id: u64) -> bool {
    let mut queue = queue().lock().unwrap();
    let Some(pending) = queue.get_mut(host) else { return false };
    let Some(at) = pending.iter().position(|work| work.id == id) else { return false };
    pending.remove(at);
    true
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Stamp {
    dev: u64,
    ino: u64,
    size: u64,
    mode: u32,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Stamp {
    fn of(meta: &Metadata) -> Self {
        Self { dev: meta.dev(), ino: meta.ino(), size: meta.size(), mode: meta.mode(), modified: (meta.mtime(), meta.mtime_nsec()), changed: (meta.ctime(), meta.ctime_nsec()) }
    }
}

struct Entry {
    wire: wire::Entry,
    stamp: Option<Stamp>,
}

struct Root {
    source: Source,
    offset: usize,
}

#[derive(Default)]
struct Manifest {
    roots: Vec<Root>,
    entries: Vec<Entry>,
    bounds: wire::Bounds,
}

impl Manifest {
    fn read(sources: Vec<Source>, stop: &AtomicBool) -> Result<Self, String> {
        let mut manifest = Self::default();
        for (root, mut source) in sources.into_iter().enumerate() {
            if stop.load(Ordering::Relaxed) {
                return Err(String::new());
            }
            let offset = manifest.entries.len();
            match &mut source {
                Source::Bytes { name, bytes } => {
                    manifest.add(wire::Entry { root, path: files::safe_name(name).into_bytes(), kind: wire::Kind::File { size: bytes.len() as u64, executable: 0 } }, None)?;
                }
                Source::Path(path) => {
                    let name = path.file_name().ok_or_else(|| olo_kit::tr!("Choose the files or folders to upload."))?.to_owned();
                    // A trailing slash tells the kernel to follow the
                    // last link even with O_NOFOLLOW.
                    if let Some(parent) = path.parent() {
                        *path = parent.join(&name);
                    }
                    let opened = open_source(path).map_err(|e| file_error(path, e))?;
                    manifest.scan(root, path, name.as_bytes().to_vec(), opened, stop)?;
                }
            }
            manifest.roots.push(Root { source, offset });
        }
        Ok(manifest)
    }

    /// A Cut's items, every one on the host now, moved to this computer's Trash: the names of
    /// those that stay, each changed since it was read or refused by the Trash.
    fn let_go(&self) -> Vec<String> {
        let trash = olo_files::trash::trash_dir();
        let paths = self.roots.iter().enumerate().filter_map(|(at, root)| if let Source::Path(path) = &root.source { Some((at, path)) } else { None });
        paths.filter(|(at, path)| self.trash(*at, path, &trash).is_err()).map(|(_, path)| olo_folder_view::fs::leaf_name(path)).collect()
    }

    /// Root `at`, read from `path`, moved to `trash` if it is still what was read, with
    /// nothing in it changed, added or gone. It is looked at before it is moved and again
    /// once it is there: what was changed in between goes back.
    fn trash(&self, at: usize, path: &Path, trash: &Path) -> std::io::Result<()> {
        use olo_files::trash::Moved;
        let changed = || std::io::Error::from(std::io::ErrorKind::InvalidData);
        let (parent, name) = path.parent().zip(path.file_name()).ok_or_else(changed)?;
        let dir = File::open(parent)?;
        let end = self.roots.get(at + 1).map_or(self.entries.len(), |next| next.offset);
        let read = &self.entries[self.roots[at].offset..end];
        let is_it = |found: std::io::Result<File>, moved| {
            let mut now = Manifest::default();
            found.is_ok_and(|found| now.scan(at, path, name.as_bytes().to_vec(), found, &AtomicBool::new(false)).is_ok()) && stamps(read, moved) == stamps(&now.entries, moved)
        };
        if !is_it(open_child(&dir, name.as_bytes()), false) {
            return Err(changed());
        }
        #[cfg(test)]
        tests::before_a_move();
        // (By the folder looked in, whatever has its path by now; and what was moved is
        // looked at again, as another may have taken the name since.)
        let origin = std::path::absolute(path)?;
        olo_files::trash::move_to_trash_in(
            trash,
            path,
            name,
            &origin,
            || Ok(()),
            |_, to| {
                olo_files::file::rename_new_from(&dir, name, to).map_err(Moved::Nowhere)?;
                if is_it(open_source(to), true) {
                    return Ok(());
                }
                olo_files::file::rename_new(to, &held_path(&dir).join(name)).map_err(Moved::There)?;
                Err(Moved::Nowhere(changed()))
            },
        )
        .map(drop)
    }

    fn add(&mut self, wire: wire::Entry, stamp: Option<Stamp>) -> Result<(), String> {
        self.bounds.add(&wire).map_err(olo_kit_base::words::of_said)?;
        self.entries.push(Entry { wire, stamp });
        Ok(())
    }

    fn scan(&mut self, root: usize, display: &Path, path: Vec<u8>, file: File, stop: &AtomicBool) -> Result<(), String> {
        if stop.load(Ordering::Relaxed) {
            return Err(String::new());
        }
        let meta = file.metadata().map_err(|e| file_error(display, e))?;
        let stamp = Stamp::of(&meta);
        let kind = if meta.is_dir() {
            wire::Kind::Folder
        } else if meta.is_file() {
            wire::Kind::File { size: meta.len(), executable: meta.mode() & 0o111 }
        } else if meta.file_type().is_symlink() {
            return Err(olo_kit::tr!("“{}” is a link. Remove it from the selection and upload again.", display.display()));
        } else {
            return Err(olo_kit::tr!("“{}” is a special file. Remove it from the selection and upload again.", display.display()));
        };
        self.add(wire::Entry { root, path: path.clone(), kind }, Some(stamp))?;
        if meta.is_dir() {
            let children = fs::read_dir(held_path(&file)).map_err(|e| file_error(display, e))?;
            for child in children {
                if stop.load(Ordering::Relaxed) {
                    return Err(String::new());
                }
                let name = child.map_err(|e| file_error(display, e))?.file_name();
                let display = display.join(&name);
                let child = open_child(&file, name.as_bytes()).map_err(|e| file_error(&display, e))?;
                let path = [&path[..], b"/", name.as_bytes()].concat();
                self.scan(root, &display, path, child, stop)?;
            }
        }
        Ok(())
    }
}

/// `entries` by their paths, each as it was read; `moved`: but for what a move changes, its
/// first's own time of change.
fn stamps(entries: &[Entry], moved: bool) -> HashMap<&[u8], Option<Stamp>> {
    let mut by_path: HashMap<&[u8], Option<Stamp>> = entries.iter().map(|e| (&*e.wire.path, e.stamp)).collect();
    if let Some(Some(root)) = entries.first().and_then(|e| by_path.get_mut(&*e.wire.path)).filter(|_| moved) {
        root.changed = (0, 0);
    }
    by_path
}

fn file_error(path: &Path, error: std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::InvalidData {
        return olo_kit::tr!("“{}” changed while it was read. Start the upload again.", path.display());
    }
    olo_kit::tr!("Couldn’t upload “{}”: {}.", path.display(), error)
}

fn open_source(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_NOFOLLOW).open(path)
}

fn held_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn open_child(dir: &File, name: &[u8]) -> std::io::Result<File> {
    let name = CString::new(name)?;
    // SAFETY: a descriptor held by dir, and a name held through the call.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: fd was just opened and belongs to this file.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn reopen(root: Option<Stamp>, entry: &Entry, source: &Path) -> std::io::Result<File> {
    let mut held = open_source(source)?;
    if Some(Stamp::of(&held.metadata()?)) != root {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let parts = entry.wire.path.split(|&b| b == b'/').skip(1);
    for part in parts {
        if !held.metadata()?.is_dir() {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        held = open_child(&held, part)?;
    }
    let meta = held.metadata()?;
    if !meta.is_file() || Some(Stamp::of(&meta)) != entry.stamp {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    File::open(held_path(&held))
}

const OLDER_UPLOAD: &str = "This host’s Olo Agent Armada is older. Update it to upload files.";

pub(crate) fn offer_has_files() -> bool {
    olo_kit::clipboard::types().iter().any(|t| olo_kit_base::clipboard::FILES.contains(&t.as_str()))
}

impl ArmadaApp {
    pub(crate) fn file_drop_view(&self) -> Option<&olo_kit::Child<olo_folder_view::folder::FolderWin>> {
        self.shown_file_manager()
            .filter(|fm| self.tab == MainTab::Agent && self.files_can_upload(&fm.host))
            .map(|fm| &fm.view)
    }

    pub(crate) fn files_can_upload(&self, host: &str) -> bool {
        self.conn.is_some() && self.connected_host_id.as_deref() == Some(host) && self.status.as_ref().is_some_and(|status| status.home_files && status.home_upload)
    }

    pub(crate) fn files_upload_is_old(&self) -> bool {
        self.shown_file_manager().is_some_and(|fm| self.connected_host_id.as_deref() == Some(fm.host.as_str())) && self.status.as_ref().is_some_and(|status| !status.home_upload)
    }

    pub(crate) fn upload_menu_note(&self, menu: Menu) -> Menu {
        if self.files_upload_is_old() { menu.note(OLDER_UPLOAD) } else { menu }
    }

    fn home_upload_target(&self, win: u64, from: PathBuf, dest: PathBuf) -> Option<Target> {
        let fm = self.file_managers.iter().find(|fm| fm.id == win)?;
        let rex = RexPath::from_remote_path(&dest)?;
        let scope = crate::file_manager::scope(&fm.host).filter(|_| self.files_can_upload(&fm.host))?;
        (rex.scheme == RemoteScheme::Armada && rex.host == fm.host).then_some(Target { win, scope, from, dest, rex })
    }

    pub(crate) fn choose_home_upload(&self, cx: &mut Cx<Self>) {
        let Some(fm) = self.shown_file_manager().filter(|_| self.tab == MainTab::Agent) else { return };
        let view = fm.view.read(cx);
        if !view.pane_takes_items() {
            return;
        }
        let here = view.current_dir();
        let Some(target) = self.home_upload_target(fm.id, here.clone(), here) else { return };
        let to = cx.messenger();
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        let panel = olo_kit::file_panel::FilePanel::open(home).multiple().with_folders("Upload");
        let _ = olo_kit::file_panel::show_here(cx, "Upload Files and Folders", panel, move |answer| {
            use olo_kit::file_panel::PanelResult;
            let paths = match answer.result {
                PanelResult::Chosen(path) => vec![path],
                PanelResult::Several(paths) => paths,
                PanelResult::Cancelled => return,
            };
            to.send(Msg::HomeUpload(Told::Chosen(target, paths)));
        });
    }

    pub(crate) fn upload_incoming(&mut self, win: u64, from: PathBuf, dest: PathBuf, files: IncomingFiles, cx: &mut Cx<Self>) {
        if let Some(target) = self.home_upload_target(win, from, dest) {
            self.enqueue_home_upload(target, files, cx);
        }
    }

    fn enqueue_home_upload(&mut self, target: Target, files: IncomingFiles, cx: &mut Cx<Self>) {
        if !target.scope.is_current() || !self.files_can_upload(&target.scope.host) || !self.file_managers.iter().any(|fm| fm.id == target.win) {
            return;
        }
        let Some(conn) = self.conn.clone() else { return };
        let Some(dir) = olo_armada_proto::folders::relative_to_home(&target.rex.path, &self.host_home()) else { return };
        let cut = if let IncomingFiles::Cut(paths) = &files { Some(paths.len()) } else { None };
        let sources = match files {
            IncomingFiles::Paths(paths) | IncomingFiles::Cut(paths) => paths.into_iter().map(Source::Path).collect::<Vec<_>>(),
            IncomingFiles::Named { name, data } => vec![Source::Bytes { name, bytes: data.into() }],
        };
        if sources.is_empty() {
            return;
        }
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let gate = Arc::new(Gate::default());
        enqueue(target.scope.host.clone(), Work { id, dir, conn, sources, cut: cut.is_some(), gate: gate.clone(), to: cx.messenger() });
        self.home_uploads.push(Upload { id, target, gate, phase: Phase::Queued, alert: None, cut });
        cx.invalidate();
    }

    pub(crate) fn stop_uploads_in(&mut self, win: u64, cx: &mut Cx<Self>) {
        let ids: Vec<_> = self.home_uploads.iter().filter(|upload| upload.target.win == win).map(|upload| upload.id).collect();
        for id in ids {
            self.home_upload_told(Told::Stop(id), cx);
        }
    }

    pub(crate) fn home_upload_told(&mut self, told: Told, cx: &mut Cx<Self>) {
        let id = match &told {
            Told::Chosen(..) => {
                if let Told::Chosen(target, paths) = told {
                    self.enqueue_home_upload(target, IncomingFiles::Paths(paths), cx);
                }
                return;
            }
            Told::Scanning(id) | Told::Conflict(id, ..) | Told::Choice(id, ..) | Told::Progress(id, ..) | Told::Finishing(id) | Told::Done(id, ..) | Told::Stop(id) => *id,
        };
        let Some(at) = self.home_uploads.iter().position(|upload| upload.id == id) else { return };
        let upload = &mut self.home_uploads[at];
        match told {
            Told::Scanning(_) if !matches!(upload.phase, Phase::Stopping) => upload.phase = Phase::Scanning,
            Told::Conflict(_, names, cannot_replace) if !matches!(upload.phase, Phase::Stopping) => {
                upload.phase = Phase::Conflict;
                let count = names.len();
                let shown = names.iter().take(4).map(|name| name.chars().filter(|c| !c.is_control()).take(75).collect::<String>()).collect::<Vec<_>>().join("\n");
                let message = if count == 1 { olo_kit::tr!("“{}” is already taken.", shown) } else { format!("{}\n\n{}", olo_kit::tr!("{} upload names are already taken.", count), shown) };
                let more = count.saturating_sub(4);
                let mut message = message;
                if more > 0 {
                    message.push_str(&format!("\n{}", olo_kit::tr!("and {} more", more)));
                }
                if cannot_replace {
                    message.push_str(&format!("\n\n{}", olo_kit::tr!("Replace applies to files only. It skips the other conflicts.")));
                }
                let to = cx.messenger();
                upload.alert = olo_kit::widgets::open_alert(cx, "Upload Name Conflicts", "warning", &message, &["Stop", "Skip", "Replace", "Keep Both"], move |answer, _| {
                    let choice = match answer {
                        Some(1) => wire::Choice::Skip,
                        Some(2) => wire::Choice::Replace,
                        Some(3) => wire::Choice::KeepBoth,
                        _ => wire::Choice::Stop,
                    };
                    to.send(Msg::HomeUpload(Told::Choice(id, choice)));
                });
                if upload.alert.is_none() {
                    upload.gate.choose(wire::Choice::Stop);
                }
            }
            Told::Choice(_, choice) => {
                upload.alert.take();
                upload.gate.choose(choice);
                upload.phase = if choice == wire::Choice::Stop { Phase::Stopping } else { Phase::Scanning };
            }
            Told::Progress(_, progress) if !matches!(upload.phase, Phase::Stopping) => upload.phase = Phase::Sending(progress),
            Told::Finishing(_) => upload.phase = Phase::Finishing,
            Told::Stop(_) if upload.gate.stop() => {
                if let Some(alert) = upload.alert.take() {
                    alert.close(cx);
                }
                upload.phase = Phase::Stopping;
                if withdraw(&upload.target.scope.host, id) {
                    self.home_uploads.remove(at);
                }
            }
            Told::Done(_, result) => {
                let upload = self.home_uploads.remove(at);
                if let Some(alert) = upload.alert {
                    alert.close(cx);
                }
                match result {
                    End::Uploaded(names, _) if names.is_empty() => self.say(olo_kit::tr!("Nothing was uploaded. Every name was already taken.").to_owned(), false, cx),
                    End::Uploaded(names, stay) => {
                        if upload.cut.is_some_and(|asked| names.len() < asked) {
                            self.say(olo_kit::tr!("Not every item was uploaded, so the originals stay on this computer.").to_owned(), false, cx);
                        } else if !stay.is_empty() {
                            self.say(olo_kit::tr!("Uploaded, but these couldn’t be moved to the Trash here: {}", stay.join(", ")), true, cx);
                        }
                        self.upload_arrived(&upload.target, names, cx);
                    }
                    End::Stopped => self.say(olo_kit::tr!("Upload stopped.").to_owned(), false, cx),
                    End::Failed(why) => self.say(olo_kit::tr!("Upload failed. {}", why), true, cx),
                    End::Unknown => self.say(olo_kit::tr!("The host lost the connection while finishing the upload. Check the folder for the uploaded files.").to_owned(), true, cx),
                }
            }
            _ => {}
        }
        cx.invalidate();
    }

    /// What was uploaded shown where it went: not in the files of another computer, its host's
    /// address having been edited since.
    fn upload_arrived(&mut self, target: &Target, names: Vec<Vec<u8>>, cx: &mut Cx<Self>) {
        if !target.scope.is_current() {
            return;
        }
        let Some(fm) = self.file_managers.iter().find(|fm| fm.id == target.win) else { return };
        let in_front = self.tab == MainTab::Agent && self.selected_files == Some(target.win);
        let paths: Vec<_> = names.iter().map(|name| target.rex.join(&String::from_utf8_lossy(name)).to_path_buf()).collect();
        fm.view.update(cx, |view, cx| {
            if view.column_of(&target.dest).is_some() {
                view.select_paths(&paths);
                cx.invalidate();
            } else if in_front && view.current_dir() == target.from {
                view.go_to(target.dest.clone(), None, cx);
                view.select_paths(&paths);
            }
        });
    }

    pub(crate) fn upload_progress(&self, win: u64, compact: bool, cx: &mut Cx<Self>) -> Option<Element> {
        let first = self.home_uploads.iter().find(|upload| upload.target.win == win)?;
        let can_stop = !matches!(first.phase, Phase::Stopping | Phase::Finishing);
        let editing = self.shown_file_manager().is_some_and(|fm| fm.view.read(cx).editing_location());
        let escape = cx.msg::<olo_kit::KeyDownEvent>(Msg::HomeUpload(Told::Stop(first.id)));
        let stop = Button::new("Stop").small().beside(olo_kit::style::PLAIN_SIZE).enabled(can_stop).on_click(cx.msg(Msg::HomeUpload(Told::Stop(first.id))));
        let bar_height = if compact { 6.0 } else { 8.0 };
        let sending = matches!(first.phase, Phase::Sending(_));
        let content = match &first.phase {
            Phase::Sending(p) => {
                let label = p.upload_label();
                let left = olo_kit::tr!("{} left", format_size(p.total.saturating_sub(p.done)));
                let trailing = if compact { left } else { olo_kit::tr!("{} of {} · {}", format_size(p.done), format_size(p.total), left) };
                let fraction = if p.total == 0 { 0.0 } else { p.done as f32 / p.total as f32 };
                StatusBar::new(fraction).label(label).trailing(trailing).bar_height(bar_height).color(olo_kit::style::neutral_bar(&olo_kit::theme::palette())).into_element()
            }
            phase => {
                let label = match phase {
                    Phase::Queued => "Upload Queued",
                    Phase::Scanning => "Preparing Upload…",
                    Phase::Conflict => "Waiting for Your Choice…",
                    Phase::Finishing => "Finishing Upload…",
                    Phase::Stopping => "Stopping…",
                    Phase::Sending(_) => unreachable!(),
                };
                StringView::new(label).cut(true).into_element()
            }
        };
        let row = div().flex().flex_row().gap(px(m::SPACING)).flex_shrink_0().w_full();
        let content = div().flex_1().min_w_0().child(content);
        let (row, content) = if sending {
            // As in a terminal upload, Stop is centred beside the meter.
            let under_bar = (olo_kit::widgets::SMALL_BUTTON_HEIGHT - bar_height) / 2.0;
            (row.items_end(), content.pb(px(under_bar)))
        } else {
            (row.items_center(), content)
        };
        Some(
            row
                .on_window_key_down(move |event: &olo_kit::KeyDownEvent, cx: &mut olo_kit::WindowCx| {
                    if can_stop && !editing && event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
                        cx.stop_propagation();
                        escape(event, cx);
                    }
                })
                .child(content)
                .child(div().flex_shrink_0().child(stop)).into_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use olo_kit::View as _;

    use super::*;

    const HANG_GUARD: Duration = Duration::from_secs(60);

    thread_local! {
        /// What a test does between a Cut's item being looked at and moved.
        static BETWEEN: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = std::cell::RefCell::default();
    }

    pub(super) fn before_a_move() {
        if let Some(between) = BETWEEN.take() {
            between();
        }
    }

    /// A folder cut here and uploaded, in which a file is written as it goes to the Trash,
    /// stays where it is with what was written. (Fault: it was looked at before the move
    /// alone, and what the host doesn't have went to the Trash.)
    #[test]
    fn a_folder_written_in_as_its_cut_lets_it_go_stays() {
        let scratch = crate::test_dir::TestDir::new("upload-cut");
        let (folder, trash) = (scratch.join("trip"), scratch.join("Trash"));
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("notes.txt"), "sent").unwrap();
        let read = || Manifest::read(vec![Source::Path(folder.clone())], &AtomicBool::new(false)).unwrap();
        let manifest = read();
        let notes = folder.join("notes.txt");
        BETWEEN.set(Some(Box::new(move || fs::write(notes, "sent, and more since").unwrap())));
        assert!(manifest.trash(0, &folder, &trash).is_err(), "an edited folder went to the Trash");
        assert_eq!(fs::read_to_string(folder.join("notes.txt")).unwrap(), "sent, and more since");
        assert_eq!(fs::read_dir(trash.join("files")).unwrap().count(), 0);
        read().trash(0, &folder, &trash).unwrap();
        assert_eq!((folder.exists(), trash.join("files/trip/notes.txt").exists()), (false, true));
    }

    #[test]
    fn an_all_skipped_upload_says_why_in_the_status_line() {
        let _lint = olo_kit::lint::Lint::new();
        let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Olo Agent Armada", 1060.0, 680.0), move |cx| ArmadaApp::with_config(None, config, cx));
        let (shown, read) = std::sync::mpsc::channel();
        window.update(move |app, cx| {
            let rex = RexPath::new("skip-test", "~").with_scheme(RemoteScheme::Armada);
            let path = rex.to_path_buf();
            app.home_uploads.push(Upload {
                id: 1,
                target: Target { win: 1, scope: Scope::for_test(&rex.host), from: path.clone(), dest: path, rex },
                gate: Arc::default(),
                phase: Phase::Finishing,
                alert: None,
                cut: None,
            });
            // The worker reports an empty list when the host commits with no admitted names.
            app.message(Msg::HomeUpload(Told::Done(1, End::Uploaded(Vec::new(), Vec::new()))), cx);
            cx.after_flush(move |cx| {
                let said = cx.agent_nodes().iter().any(|node| node.name.as_ref().is_some_and(|name| name.as_ref() == "Nothing was uploaded. Every name was already taken."));
                let _ = shown.send(said);
            });
        });
        assert!(read.recv_timeout(HANG_GUARD).expect("the File Manager window paints the upload result"));
        window.close();
    }

    /// GO note #4: When a server refuses `FileAsk::HomePut` and immediately closes the socket
    /// BEFORE draining a pipelined small manifest (provoking `EPIPE`/`ECONNRESET` on the
    /// client's write), `Work::send` must read the server's `FileAnswer` refusal and return
    /// that exact refusal text instead of a broken pipe error.
    #[test]
    fn pipelined_home_put_refusal_before_draining_surfaces_exact_server_error() {
        use std::io::{BufRead as _, Write as _};
        let dir = crate::test_dir::TestDir::new("homeput-pipeline-refusal");
        let sock = dir.join("d.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let srv = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut out = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            let refusal = serde_json::to_string(&olo_armada_proto::files::FileAnswer::refused("not_a_folder", "Choose a folder to upload into.")).unwrap();
            let _ = out.write_all(format!("{refusal}\n").as_bytes());
            let _ = out.shutdown(Shutdown::Both);
        });

        let user = olo_armada_proto::UserIdentity { handle: "zoe".into(), email: String::new(), display_name: String::new(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } };
        let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Arc::default(), wait: crate::transport::ANSWER_WAIT });
        conn.set_daemon_wire(olo_armada_proto::WIRE_LEVEL);
        // Build a ~40 KiB pipelined manifest (<= 64 KiB) of 200 entries so it pipelines right after HomePut.
        let sources: Vec<Source> = (0..200).map(|i| Source::Bytes { name: format!("nested_upload_item_{i:04}.txt"), bytes: b"hi".to_vec().into() }).collect();
        let manifest = Manifest::read(sources, &AtomicBool::new(false)).unwrap();
        let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("HomePut Refusal", 320.0, 200.0), move |cx| ArmadaApp::with_config(None, config, cx));
        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |_, cx| {
            let work = Work { id: 1, dir: "not-a-dir".into(), conn, sources: Vec::new(), cut: false, gate: Arc::default(), to: cx.messenger() };
            let _ = tx.send(work);
        });
        let work = rx.recv_timeout(HANG_GUARD).unwrap();
        let Err(err) = work.send(manifest) else { panic!("expected refusal") };
        assert!(err.contains("Choose a folder to upload into."), "expected exact server refusal, got: {err}");
        assert!(!err.to_lowercase().contains("broken pipe"), "must not mask refusal as broken pipe: {err}");
        srv.join().unwrap();
        window.close();
    }

    #[test]
    fn home_put_uses_compact_base64_manifest_on_wire_5_and_legacy_on_wire_4() {
        use std::io::{BufRead as _, Write as _};
        for (wire_level, expect_base64) in [(olo_armada_proto::COMPACT_BYTES_WIRE, true), (olo_armada_proto::COMPACT_BYTES_WIRE - 1, false)] {
            let dir = crate::test_dir::TestDir::new(&format!("homeput-wire-{wire_level}"));
            let sock = dir.join("d.sock");
            let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
            let srv = std::thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                let mut out = stream.try_clone().unwrap();
                let mut reader = BufReader::new(stream);
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                out.write_all(b"{\"ok\":true}\n").unwrap();
                let mut entry_line = String::new();
                reader.read_line(&mut entry_line).unwrap();
                let mut end_line = String::new();
                reader.read_line(&mut end_line).unwrap();
                let _ = out.write_all(b"{\"upload\":\"refused\",\"code\":\"stop\",\"error\":\"done\"}\n");
                entry_line
            });
            let user = olo_armada_proto::UserIdentity { handle: "zoe".into(), email: String::new(), display_name: String::new(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } };
            let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Arc::default(), wait: crate::transport::ANSWER_WAIT });
            conn.set_daemon_wire(wire_level);
            let manifest = Manifest::read(vec![Source::Bytes { name: "hello.txt".into(), bytes: b"ok".to_vec().into() }], &AtomicBool::new(false)).unwrap();
            let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
            let window = olo_kit::open_window(olo_kit::WindowOptions::new("HomePut Wire", 320.0, 200.0), move |cx| ArmadaApp::with_config(None, config, cx));
            let (tx, rx) = std::sync::mpsc::channel();
            window.update(move |_, cx| {
                let _ = tx.send(Work { id: 1, dir: ".".into(), conn, sources: Vec::new(), cut: false, gate: Arc::default(), to: cx.messenger() });
            });
            let work = rx.recv_timeout(HANG_GUARD).unwrap();
            let _ = work.send(manifest);
            let entry_line = srv.join().unwrap();
            window.close();
            if expect_base64 {
                assert!(entry_line.contains("\"path\":\"aGVsbG8udHh0\""), "expected base64 path on wire {wire_level}, got {entry_line}");
            } else {
                assert!(entry_line.contains("\"path\":[104,101,108,108,111,46,116,120,116]"), "expected legacy byte array on wire {wire_level}, got {entry_line}");
            }
        }
    }

    #[test]
    fn large_manifest_checks_stop_before_opening_or_buffering_all_entries() {
        let dir = crate::test_dir::TestDir::new("homeput-large-stop");
        // Missing socket: if Work::send checks `stop` while building the initial bounded batch
        // it returns `Ok(End::Stopped)` without ever calling `open_files` or buffering all entries.
        let sock = dir.join("never-opened.sock");
        let user = olo_armada_proto::UserIdentity { handle: "zoe".into(), email: String::new(), display_name: String::new(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } };
        let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Arc::default(), wait: crate::transport::ANSWER_WAIT });
        conn.set_daemon_wire(olo_armada_proto::WIRE_LEVEL);
        let sources: Vec<Source> = (0..2500).map(|i| Source::Bytes { name: format!("sub_dir_entry_{i:05}_payload.txt"), bytes: b"x".to_vec().into() }).collect();
        let manifest = Manifest::read(sources, &AtomicBool::new(false)).unwrap();
        let gate = Arc::new(Gate::default());
        gate.stopped.store(true, Ordering::Relaxed);
        let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("HomePut Stop", 320.0, 200.0), move |cx| ArmadaApp::with_config(None, config, cx));
        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |_, cx| {
            let _ = tx.send(Work { id: 1, dir: ".".into(), conn, sources: Vec::new(), cut: false, gate, to: cx.messenger() });
        });
        let work = rx.recv_timeout(HANG_GUARD).unwrap();
        let res = work.send(manifest);
        window.close();
        assert!(matches!(res, Ok(End::Stopped)), "stopped Work::send must exit cleanly before opening stream, got err={:?}", res.err());
    }
}
