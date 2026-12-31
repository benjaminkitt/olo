//! Each running agent's own sockets: the daemon's for it (`d.sock`), whose every request
//! is that agent's (the daemon knows who asks by which socket it came in on, never by
//! anything in the request), and its SSH agent (`k.sock`). They are in a folder named for
//! that run of the agent (`ROOT/e/ID`, the root as [`crate::screens::agents_root`] chooses
//! it), beside a runtime folder of its own (`ROOT/r/ID`, its `XDG_RUNTIME_DIR`). With no
//! sandbox, any process of the account can reach any of them, and the daemon's own socket,
//! the people's: each answers only its own ([`Whose`]), a check against mistakes.
//!
//! With them, the channel to the run's supervisor ([`Supervisor`]), a process of the run's
//! init: what the daemon runs for the agent (its screens) runs there, in its run.

use std::collections::HashMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::fd::{AsRawFd, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use olo_armada_proto::{CallerContext, Principal, RpcEnvelope, RpcReply};
use olo_armada_pty::{SuperviseAnswer, SuperviseAsk};

use crate::engine::ArmadaEngine;
use crate::engine::runs::HeldDir;

/// The longest request line a socket of the daemon's reads (a manifest with its brief).
pub const MAX_REQUEST_LINE: usize = 4 * 1024 * 1024;
/// The most connections an agent's socket keeps open at once.
const MAX_CONNECTIONS: usize = 64;

/// A line of at most `max` bytes from `reader`, without its newline; None at its end, or
/// for one too long (the connection is then dropped: nothing is read past the limit).
pub fn read_line_bounded(reader: &mut impl std::io::BufRead, max: usize) -> Option<Vec<u8>> {
    read_line_or_end(reader, max).ok()
}

/// Why a reader has no next line.
pub enum LineEnd {
    Closed,
    TooLong,
    Failed(std::io::Error),
}

/// [`read_line_bounded`], or why there is none.
pub(crate) fn read_line_or_end(reader: &mut impl std::io::BufRead, max: usize) -> Result<Vec<u8>, LineEnd> {
    let mut line = Vec::new();
    match reader.take(max as u64 + 1).read_until(b'\n', &mut line) {
        Ok(0) => return Err(LineEnd::Closed),
        Ok(n) if n > max => return Err(LineEnd::TooLong),
        Ok(_) => {}
        Err(e) => return Err(LineEnd::Failed(e)),
    }
    if line.last() == Some(&b'\n') {
        line.pop();
    }
    Ok(line)
}

/// Whether `dir` is a folder fit to keep sockets in: a real folder (not a link), the
/// account's, that nobody else can enter.
pub fn private_dir(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    std::fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_dir() && m.uid() == me && m.mode() & 0o077 == 0)
}

/// `dir` made (or found) as a private folder: [`private_dir`], or an error saying why not.
pub fn make_private_dir(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt as _;
    if std::fs::symlink_metadata(dir).is_err() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    if !private_dir(dir) {
        return Err(format!("{} isn't a folder of this account's that only it can enter", dir.display()));
    }
    Ok(())
}

/// The channel to a run's supervisor, the daemon's end: one request at a time.
pub struct Supervisor {
    stream: Mutex<Option<(UnixStream, BufReader<UnixStream>)>>,
    // Wait here for another request, so its time limit cannot replace our own.
    busy: Mutex<bool>,
    ready: Condvar,
    /// Two creators must not both count the same free screen in this run.
    pub(crate) screen_start: Mutex<()>,
    next: AtomicU64,
    /// Handed to the daemon's next build: no exchange is begun on it (one begun after its
    /// copy was made left its answer for the next build, which took it for its own first).
    frozen: AtomicBool,
}

struct Turn<'a>(&'a Supervisor);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        *self.0.busy.lock().unwrap_or_else(|e| e.into_inner()) = false;
        self.0.ready.notify_all();
    }
}

impl Supervisor {
    /// The daemon's end of a run's supervisor channel (the other is the run's init's
    /// [`olo_armada_pty::init::SUPERVISE_FD`]).
    pub fn new(stream: UnixStream) -> Option<Self> {
        let reader = BufReader::new(stream.try_clone().ok()?);
        Some(Self { stream: Mutex::new(Some((stream, reader))), busy: Mutex::new(false), ready: Condvar::new(), screen_start: Mutex::new(()), next: AtomicU64::new(1), frozen: AtomicBool::new(false) })
    }

    /// Runs `argv` in the run, with `env` added and `stdin` given; what it answered.
    pub fn run(&self, argv: &[String], env: &[(String, String)], stdin: Option<&str>, timeout: Duration) -> Result<SuperviseAnswer, String> {
        let deadline = Instant::now() + timeout;
        let ask = SuperviseAsk { id: 0, argv: argv.to_vec(), env: env.to_vec(), stdin: stdin.map(ToOwned::to_owned), timeout_ms: 0, attach: false, once: false };
        self.ask(ask, None, deadline)
    }

    /// Starts `argv` in the run on the connection `io` (its input and output), where
    /// it runs till that connection ends; or, `once`, runs it to its end (two minutes at
    /// most) and writes how it went on `io` as one [`SuperviseAnswer`] line.
    pub fn attach(&self, argv: &[String], env: &[(String, String)], io: &impl AsRawFd, once: bool) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let ask = SuperviseAsk { id: 0, argv: argv.to_vec(), env: env.to_vec(), stdin: None, timeout_ms: if once { 120_000 } else { 0 }, attach: true, once };
        let said = self.ask(ask, Some(io.as_raw_fd()), deadline)?;
        if said.code == 0 { Ok(()) } else { Err(said.stderr) }
    }

    /// A copy of the channel's descriptor while it is open (for a hand-over), under the
    /// lock its exchanges take: none once it has been closed.
    fn copy(&self) -> Option<OwnedFd> {
        let guard = self.stream.lock().unwrap_or_else(|e| e.into_inner());
        let copy = guard.as_ref().and_then(|(stream, _)| stream.try_clone().ok()).map(OwnedFd::from);
        // (From now on it is the next build's: see `frozen`.)
        self.frozen.store(copy.is_some(), Ordering::SeqCst);
        copy
    }

    fn ask(&self, mut ask: SuperviseAsk, pass: Option<RawFd>, deadline: Instant) -> Result<SuperviseAnswer, String> {
        let expired = || "the request to the agent's run timed out".to_string();
        let busy = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        let (mut busy, _) = self.ready.wait_timeout_while(busy, deadline.saturating_duration_since(Instant::now()), |busy| *busy).unwrap_or_else(|e| e.into_inner());
        if *busy || Instant::now() >= deadline {
            return Err(expired());
        }
        *busy = true;
        drop(busy);
        let _turn = Turn(self);
        let mut guard = self.stream.lock().unwrap_or_else(|e| e.into_inner());
        if self.frozen.load(Ordering::SeqCst) {
            return Err("the daemon is being updated: ask again in a moment".into());
        }
        let Some((stream, reader)) = guard.as_mut() else { return Err("the agent's run has ended".into()) };
        // A command gets the time left after queuing. Keep the existing five seconds
        // for its final reply if the supervisor has to stop it. Attach replies at once.
        let answer_by = if ask.attach {
            deadline
        } else {
            ask.timeout_ms = deadline.saturating_duration_since(Instant::now()).as_millis().max(1) as u64;
            deadline + Duration::from_secs(5)
        };
        ask.id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut line = serde_json::to_vec(&ask).map_err(|e| e.to_string())?;
        line.push(b'\n');
        if Instant::now() >= deadline {
            return Err(expired());
        }
        let sent = match pass {
            Some(fd) => send_with_fd(stream, &line, fd, deadline),
            None => write_all_by_deadline(stream, &line, deadline).is_ok(),
        };
        let answer = if sent { read_line_by(reader, 16 * 1024 * 1024, answer_by).and_then(|l| serde_json::from_slice::<SuperviseAnswer>(&l).ok()) } else { None };
        match answer {
            Some(answer) if answer.id == ask.id => Ok(answer),
            _ => {
                // (Out of step or gone: never used again.)
                *guard = None;
                Err("the helper in the agent's run didn't answer".into())
            }
        }
    }
}

/// A line of at most `max` bytes from `reader`, its newline left off, read by `deadline`:
/// none past it, at its end, or longer.
pub(crate) fn read_line_by(reader: &mut BufReader<UnixStream>, max: usize, deadline: Instant) -> Option<Vec<u8>> {
    use std::io::BufRead as _;
    let mut line = Vec::new();
    loop {
        let left = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())?;
        reader.get_ref().set_read_timeout(Some(left)).ok()?;
        let buf = match reader.fill_buf() {
            Ok(buf) => buf,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        if buf.is_empty() {
            return None;
        }
        if let Some(end) = buf.iter().position(|b| *b == b'\n') {
            line.extend_from_slice(&buf[..end]);
            reader.consume(end + 1);
            return (line.len() <= max).then_some(line);
        }
        let n = buf.len();
        line.extend_from_slice(buf);
        reader.consume(n);
        if line.len() > max {
            return None;
        }
    }
}

/// A blocking Unix socket write can get a fresh timeout each time the peer
/// makes room, even within one call. Try one nonblocking send at a time.
/// Only wait for space when needed, without changing the shared socket flags.
fn send_once_by(out: &UnixStream, deadline: Instant, mut send: impl FnMut(RawFd, libc::c_int) -> isize) -> std::io::Result<usize> {
    use std::io::{Error, ErrorKind};

    let fd = out.as_raw_fd();
    let timeout = || Error::new(ErrorKind::TimedOut, "daemon write timed out");
    while Instant::now() < deadline {
        let sent = send(fd, libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT);
        if sent > 0 {
            return Ok(sent as usize);
        }
        if sent == 0 {
            return Err(Error::new(ErrorKind::WriteZero, "daemon closed connection"));
        }
        let err = Error::last_os_error();
        match err.kind() {
            ErrorKind::Interrupted => continue,
            ErrorKind::WouldBlock => {}
            _ => return Err(err),
        }
        let left = deadline.checked_duration_since(Instant::now()).ok_or_else(timeout)?;
        let ms = left.as_millis().clamp(1, i32::MAX as u128) as i32;
        let mut socket = libc::pollfd { fd, events: libc::POLLOUT, revents: 0 };
        // SAFETY: out holds the socket open for this one pollfd.
        let ready = unsafe { libc::poll(&mut socket, 1, ms) };
        if ready < 0 {
            let err = Error::last_os_error();
            if err.kind() != ErrorKind::Interrupted {
                return Err(err);
            }
        }
        if ready > 0 && socket.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return Err(out.take_error()?.unwrap_or_else(|| Error::from_raw_os_error(libc::EPIPE)));
        }
    }
    Err(timeout())
}

/// Write the entire request to the local daemon by `deadline` without
/// changing the socket's blocking mode or timeouts. On error the peer
/// may have received a prefix, so the caller must discard this connection.
pub fn write_all_by_deadline(out: &mut UnixStream, mut line: &[u8], deadline: Instant) -> std::io::Result<()> {
    while !line.is_empty() {
        // SAFETY: line stays readable throughout send, and send_once_by holds the socket.
        let n = send_once_by(out, deadline, |fd, flags| unsafe { libc::send(fd, line.as_ptr().cast(), line.len(), flags) })?;
        line = &line[n..];
    }
    Ok(())
}

/// `bytes` written to `stream`, the descriptor `fd` passed with their first.
fn send_with_fd(stream: &mut UnixStream, bytes: &[u8], fd: RawFd, deadline: Instant) -> bool {
    let mut control = [0u64; 4];
    let mut iov = libc::iovec { iov_base: bytes.as_ptr() as *mut libc::c_void, iov_len: bytes.len() };
    // SAFETY: a zeroed msghdr is a valid empty one; the control message is built by the
    // kernel's own macros in a buffer of ours big enough for one descriptor.
    let sent = send_once_by(stream, deadline, |socket, flags| unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) as _;
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as u32) as _;
        (libc::CMSG_DATA(c) as *mut libc::c_int).write_unaligned(fd);
        libc::sendmsg(socket, &msg, flags)
    });
    // The first successful send passed the descriptor. Send only data from here.
    sent.is_ok_and(|n| write_all_by_deadline(stream, &bytes[n..], deadline).is_ok())
}

/// One run of one agent's sockets.
pub struct Endpoint {
    pub tree_id: String,
    pub handle: String,
    pub agent_id: String,
    /// Which run of the agent: a request on an older run's socket is nobody's.
    pub spawn: u64,
    /// The sockets' folder (`d.sock`, `k.sock`) and the agent's runtime folder.
    pub dir: PathBuf,
    pub run: PathBuf,
    /// Its two sockets as they are served now, and what became of them.
    listening: Mutex<Listening>,
    closed: AtomicBool,
    /// Each open connection (a copy, to cut it when the run ends), by a number of its own,
    /// taken out as its worker ends: kept till then, a closed one is no different from an
    /// open one (`peer_addr` holds), and every call an agent made kept a descriptor.
    connections: Mutex<HashMap<u64, UnixStream>>,
    next_connection: AtomicU64,
    open: AtomicUsize,
    pub supervisor: Option<Supervisor>,
    /// The run's end of the supervisor's channel, until the run is started with it.
    supervised: Mutex<Option<Arc<OwnedFd>>>,
    /// Keep the listeners in the plan even if a repair replaces them.
    handed: Mutex<Option<HandedSockets>>,
    /// Claude Code's waiting hook of this run, held: one at a time, ended with it
    /// ([`crate::engine::deliver`]).
    pub waiter: Mutex<Option<crate::engine::deliver::Waiter>>,
}

struct HandedSockets {
    daemon: Arc<UnixListener>,
    keys: Arc<UnixListener>,
    supervisor: Option<OwnedFd>,
}

/// A run's two sockets as the daemon serves them: made again where they were removed
/// ([`Endpoints::mend`]).
struct Listening {
    daemon: Arc<UnixListener>,
    keys: Arc<UnixListener>,
    /// Each socket's file (`d.sock`, `k.sock`) as it was made, its device and inode: a file
    /// at its path that isn't this is not the daemon's (none: not known, as for sockets
    /// handed over whose folder was already gone).
    files: [Option<(u64, u64)>; 2],
    /// When they were made again, within the last [`REMADE_WITHIN`].
    remade: Vec<Instant>,
    /// Why the run can't reach the daemon, where its sockets couldn't be made again where it
    /// looks for them: shown on its row till it ends.
    cut_off: Option<String>,
}

/// How many times a run's sockets are made again within [`REMADE_WITHIN`] (its own agent
/// can remove them, again and again); past it, the run is cut off, in words that say so.
pub const REMADE_MOST: usize = 3;
/// The time [`REMADE_MOST`] counts in.
pub const REMADE_WITHIN: Duration = Duration::from_secs(60);

/// What became of a run's sockets as they were looked at again ([`Endpoints::mend`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mended {
    /// As they were made: nothing to do.
    Kept,
    /// Made again at the same paths: `replaced`, something not the daemon's was at a path
    /// (a link, another socket), and was taken away; `seen`, whether the run's process sees
    /// the new ones where it looks (none: it couldn't be checked).
    Remade { replaced: bool, seen: Option<bool> },
    /// Not made again, and why, in words: the run can't reach the daemon.
    CutOff(String),
}

/// The device and inode of the socket file at `path`, not through a link: none where there
/// is none, or it is something else.
fn socket_file(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
    std::fs::symlink_metadata(path).ok().filter(|m| m.file_type().is_socket()).map(|m| (m.dev(), m.ino()))
}

/// Older `oa job wait` clients watch the socket folder after a disconnect.
/// An inherited listener keeps its name and inode. Touch the socket to send
/// IN_ATTRIB to those clients, even when the folder has no other changes.
pub fn wake_old_waiters(path: &Path, file: (u64, u64)) {
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _};
    let Ok(fd) = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_NOFOLLOW).open(path) else { return };
    let Ok(m) = fd.metadata() else { return };
    if m.file_type().is_socket() && (m.dev(), m.ino()) == file {
        // SAFETY: AT_EMPTY_PATH targets the checked descriptor even if the
        // path changes. A null times pointer sets both times to now.
        unsafe { libc::utimensat(fd.as_raw_fd(), c"".as_ptr(), std::ptr::null(), libc::AT_EMPTY_PATH) };
    }
}

/// A socket bound at `dir/file`, made for this account alone (`0600`, set through a handle
/// on the file itself, never through a link put at its path meanwhile), and its file's
/// device and inode. `dir` is a private folder of the daemon's ([`make_private_dir`]). Where
/// the path is longer than a socket's may be, it is bound through a handle on `dir`. (A build
/// before may have made the run by a shorter path, from the folder the daemon runs in.)
fn bind_socket(dir: &Path, file: &str) -> Result<(UnixListener, (u64, u64)), String> {
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
    let path = dir.join(file);
    let held = HeldDir::open(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let at = if path.as_os_str().len() > SOCKET_PATH_MAX { PathBuf::from(format!("/proc/self/fd/{}/{file}", held.0.as_raw_fd())) } else { path.clone() };
    let listener = UnixListener::bind(at).map_err(|e| format!("{}: {e}", path.display()))?;
    let handle = held.at(file, libc::O_PATH, 0).map_err(|e| format!("{}: {e}", path.display()))?;
    let proc = PathBuf::from(format!("/proc/self/fd/{}", handle.as_raw_fd()));
    let meta = std::fs::metadata(&proc).map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.file_type().is_socket() {
        return Err(format!("{} isn't the socket just made there", path.display()));
    }
    {
        use std::os::unix::fs::PermissionsExt as _;
        // (Through the handle: the file it names, whatever is at its path by now.)
        std::fs::set_permissions(&proc, std::fs::Permissions::from_mode(0o600)).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok((listener, (meta.dev(), meta.ino())))
}

impl Endpoint {
    /// Why the run can't reach the daemon, where it can't ([`Mended::CutOff`]).
    pub fn cut_off(&self) -> Option<String> {
        self.listening.lock().unwrap_or_else(|e| e.into_inner()).cut_off.clone()
    }

    fn listeners(&self) -> (Arc<UnixListener>, Arc<UnixListener>) {
        let l = self.listening.lock().unwrap_or_else(|e| e.into_inner());
        (l.daemon.clone(), l.keys.clone())
    }

    fn sockets_in_place(&self, listening: &Listening) -> bool {
        private_dir(&self.dir) && RUN_SOCKETS.into_iter().zip(listening.files).all(|(name, file)| file.is_some() && socket_file(&self.dir.join(name)) == file)
    }

    /// The run's end of the supervisor's channel, for the run being started (the daemon
    /// keeps no copy: when the run ends, its end of the channel says so).
    pub fn take_supervised(&self) -> Option<Arc<OwnedFd>> {
        self.supervised.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    pub fn daemon_socket(&self) -> PathBuf {
        self.dir.join("d.sock")
    }

    pub fn keys_socket(&self) -> PathBuf {
        self.dir.join("k.sock")
    }

    /// The principal a request on this run's daemon socket is.
    pub fn principal(&self) -> Principal {
        Principal::Agent { agent_id: self.agent_id.clone(), spawn: self.spawn }
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Stop both listeners and cut open connections once, even if two callers race.
    fn stop_serving(&self) -> bool {
        // (Marked closed under the registry's lock: a connection is registered under it only
        // while open, so none taken as it closed is missed by the cut below.)
        let mut connections = self.connections.lock().unwrap_or_else(|e| e.into_inner());
        if self.closed.swap(true, Ordering::SeqCst) {
            return false;
        }
        let (daemon, keys) = self.listeners();
        // SAFETY: shutting down listening sockets we own wakes their accept().
        unsafe {
            libc::shutdown(daemon.as_raw_fd(), libc::SHUT_RDWR);
            libc::shutdown(keys.as_raw_fd(), libc::SHUT_RDWR);
        }
        for (_, conn) in connections.drain() {
            let _ = conn.shutdown(std::net::Shutdown::Both);
        }
        true
    }

    /// End this run's sockets and supervisor channel, then remove the run's folders.
    pub fn close(&self) {
        if !self.stop_serving() {
            return;
        }
        if let Some(waiter) = self.waiter.lock().unwrap_or_else(|e| e.into_inner()).take() {
            waiter.end();
        }
        if let Some(sup) = &self.supervisor {
            *sup.stream.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        let _ = std::fs::remove_dir_all(&self.dir);
        if let Err(e) = remove_run(&self.run)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("{}: a run's folder was left: {e}", self.run.display());
        }
    }

    /// What the daemon's next build needs to take these sockets up as they are (the agent's
    /// programs know them by their paths): the listening descriptors and
    /// the supervisor's, kept open across the exec.
    pub fn handoff(&self) -> EndpointHandoff {
        let mut handed = self.handed.lock().unwrap_or_else(|e| e.into_inner());
        let HandedSockets { daemon, keys, supervisor } = handed.get_or_insert_with(|| {
            let supervisor = self.supervisor.as_ref().and_then(Supervisor::copy);
            let (daemon, keys) = self.listeners();
            HandedSockets { daemon, keys, supervisor }
        });
        let supervisor_fd = supervisor.as_ref().map_or(-1, AsRawFd::as_raw_fd);
        for fd in [daemon.as_raw_fd(), keys.as_raw_fd(), supervisor_fd] {
            if fd >= 0 {
                olo_armada_pty::set_cloexec(fd, false);
            }
        }
        EndpointHandoff {
            tree_id: self.tree_id.clone(),
            handle: self.handle.clone(),
            agent_id: self.agent_id.clone(),
            spawn: self.spawn,
            dir: self.dir.clone(),
            run: self.run.clone(),
            daemon_fd: daemon.as_raw_fd(),
            keys_fd: keys.as_raw_fd(),
            supervisor_fd,
        }
    }

    /// The hand-over didn't happen: this daemon's alone again.
    pub fn handoff_undone(&self) {
        if let Some(sockets) = self.handed.lock().unwrap_or_else(|e| e.into_inner()).take() {
            for fd in [sockets.daemon.as_raw_fd(), sockets.keys.as_raw_fd()] {
                olo_armada_pty::set_cloexec(fd, true);
            }
        }
        if let Some(sup) = &self.supervisor {
            sup.frozen.store(false, Ordering::SeqCst);
        }
    }
}

/// An agent's sockets as handed to the daemon's next build.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct EndpointHandoff {
    pub tree_id: String,
    pub handle: String,
    pub agent_id: String,
    pub spawn: u64,
    pub dir: PathBuf,
    pub run: PathBuf,
    pub daemon_fd: RawFd,
    pub keys_fd: RawFd,
    pub supervisor_fd: RawFd,
}

/// The run folder `run`'s screens watched by the runs' watch `fd` (the folder made, private,
/// if it isn't there). (Never through a link the agent put there: `IN_DONT_FOLLOW`.)
fn watch_screens(fd: RawFd, run: &Path) {
    let dir = run.join(SCREENS_DIR);
    if make_private_dir(&dir).is_ok() {
        watch_screen_entries(fd, &dir);
    }
}

fn account_screens_to_watch(runtime: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt as _;

    let parent = std::fs::symlink_metadata(runtime).ok()?;
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if !parent.is_dir() || parent.uid() != uid || parent.mode() & 0o777 != 0o700 {
        return None;
    }
    let dir = runtime.join(SCREENS_DIR);
    let legacy = runtime.join("tabula-screens");
    // Match the runtime lookup in rex-link: a present new entry takes precedence.
    let dir = if std::fs::symlink_metadata(&dir).is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound) && std::fs::symlink_metadata(&legacy).is_ok() { legacy } else { dir };
    match std::fs::symlink_metadata(&dir) {
        // olo-screen may create its directory with the account's umask.
        Ok(meta) if meta.is_dir() && meta.uid() == uid && meta.mode() & 0o022 == 0 => Some(dir),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => make_private_dir(&dir).ok().map(|()| dir),
        _ => None,
    }
}

fn watch_screen_entries(fd: RawFd, dir: &Path) {
    use std::os::unix::ffi::OsStrExt as _;

    let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else { return };
    let mask = libc::IN_CREATE | libc::IN_DELETE | libc::IN_MOVED_TO | libc::IN_MOVED_FROM | libc::IN_CLOSE_WRITE | libc::IN_ONLYDIR | libc::IN_DONT_FOLLOW;
    // SAFETY: a NUL-terminated path and our inotify descriptor. (The watch ends by itself
    // when the run's folder is removed.)
    unsafe { libc::inotify_add_watch(fd, path.as_ptr(), mask) };
}

/// Every running agent's sockets.
pub struct Endpoints {
    /// Where new runs' are made ([`crate::screens::agents_root`]: this daemon's own, its
    /// sockets' paths short enough): an error where none is fit (and no agent is started).
    root: Result<PathBuf, String>,
    /// The daemon's state folder: what marks a root as this daemon's ([`OWNER`]).
    state: PathBuf,
    /// Roots a build before made runs in that new runs aren't put in (a login's runtime
    /// folder), kept while a run of theirs lives: cleaned as the root is, and let go as the
    /// last ends.
    kept: Mutex<Vec<PathBuf>>,
    map: Mutex<HashMap<(String, String), Arc<Endpoint>>>,
    /// Those handed to the daemon's next build, kept till its exec or the hand-over's undoing:
    /// one retired meanwhile closed the descriptors the plan names, for the next build to take
    /// up whatever came to have their numbers.
    handing: Mutex<Vec<Arc<Endpoint>>>,
    spawns: AtomicU64,
    /// The watch on every run's `olo-screens` and sockets' folder ([`watch_runs`]), begun
    /// with the first; where it couldn't be, at a later one's start ([`Self::watch_fd`]).
    watch: Mutex<Option<RunsWatch>>,
    /// Why the watch couldn't be made, while it can't: said once in the log.
    unwatched: Mutex<Option<String>>,
    /// Whose sockets' folder each of its watches is on, by watch descriptor.
    watched: Mutex<HashMap<i32, Weak<Endpoint>>>,
    /// An existing inotify instance could not add a run's folder.
    retry_socket_watches: AtomicBool,
    #[cfg(test)]
    pub(crate) before_socket_watch: Mutex<Option<Box<dyn FnOnce(&Path) -> std::io::Result<()> + Send>>>,
    #[cfg(test)]
    listeners: Mutex<Vec<std::thread::JoinHandle<()>>>,
}

// A daemon hands its listeners to the next build across exec. A unit
// test drops the engine and keeps this process alive for the next test.
// Stop the listeners without removing any run's files on disk.
#[cfg(test)]
impl Drop for Endpoints {
    fn drop(&mut self) {
        for ep in self.map.get_mut().unwrap_or_else(|e| e.into_inner()).values() {
            ep.stop_serving();
        }
        let until = Instant::now() + Duration::from_secs(5);
        for listener in self.listeners.get_mut().unwrap_or_else(|e| e.into_inner()).drain(..) {
            while !listener.is_finished() {
                if Instant::now() >= until {
                    eprintln!("timed out waiting for {:?} to stop accepting connections", listener.thread().name());
                    return;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            let _ = listener.join();
        }
    }
}

/// What a run's screens are kept in, in its runtime folder (`olo-screen`'s own name).
pub(crate) const SCREENS_DIR: &str = "olo-screens";
/// The run's own copies of the skills Antigravity is given (`skill_launch`), in its runtime
/// folder: closed to writing.
pub(crate) const SKILLS_DIR: &str = "skills";

/// The folder of a run's that holds the MCP servers Antigravity is given (`mcp_launch`).
pub(crate) const SERVERS_DIR: &str = "mcp";

/// A run's folder removed with all in it. A folder closed to writing can't be emptied, so its
/// skills' are opened to the account first, each by its descriptor: never through a link the
/// agent left there, which `remove_dir_all` doesn't follow either. Where it can't be removed,
/// the error is of the first that couldn't be opened, if one couldn't.
pub(crate) fn remove_run(dir: &Path) -> std::io::Result<()> {
    fn open_up(dir: &HeldDir, name: &std::ffi::CStr) -> std::io::Result<()> {
        let within = match dir.at_raw(name, libc::O_RDONLY | libc::O_DIRECTORY, 0) {
            // (Nothing there, or what is no folder.)
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)) => return Ok(()),
            found => HeldDir(found?),
        };
        // SAFETY: a descriptor we hold.
        if unsafe { libc::fchmod(within.0.as_raw_fd(), 0o700) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut names = Vec::new();
        let all = within.each(|name| {
            names.push(name.to_owned());
            true
        });
        let opened = names.iter().map(|name| open_up(&within, name)).fold(Ok(()), std::io::Result::and);
        if all { opened } else { opened.and(Err(std::io::Error::other("a folder of its skills couldn't be read"))) }
    }
    let opened = HeldDir::open(dir).and_then(|dir| open_up(&dir, &HeldDir::name(SKILLS_DIR)?));
    std::fs::remove_dir_all(dir).map_err(|e| opened.err().unwrap_or(e))
}

/// The file in a root of agents' sockets that names the daemon it is: its state folder.
/// (Every daemon of an account was given the same folder, `/run/user/UID/olo-armada`, and a
/// scratch daemon's start removed every run there it hadn't made: the account's daemon's
/// agents' sockets, 2026-12-08's reading.)
pub const OWNER: &str = "owner";

/// The bytes a run's folders' name has ([`run_name`]: 8 random bytes in hex).
const RUN_NAME_LEN: usize = 16;
/// The sockets the daemon makes for an agent's run, in its sockets' folder (`ROOT/e/RUN`).
const RUN_SOCKETS: [&str; 2] = ["d.sock", "k.sock"];
/// The longest name a socket has that Olo's own programs make in a run's runtime folder
/// (`ROOT/r/RUN`) whatever a screen is called: a screen's session's, for its display
/// (`olo-session-wayland-N.sock`, app_server trying up to 256 displays). A screen's own bus
/// (`olo-screens/NAME.bus`) is longer where its name is: [`crate::screens::sockets_fit`].
pub const LONGEST_RUN_SOCKET: &str = "olo-session-wayland-256.sock";
/// The most bytes a socket's path may have (`sun_path`'s 108, its closing NUL among them).
pub const SOCKET_PATH_MAX: usize = 107;

/// The longest path of an agent's own sockets, in a run in `root`: `ROOT/e/RUN/d.sock`, 26
/// bytes past it. (A screen's are held to their own bound where one is opened.)
pub fn longest_socket_path(root: &Path) -> usize {
    root.as_os_str().len() + "/e/".len() + RUN_NAME_LEN + "/".len() + RUN_SOCKETS.iter().map(|s| s.len()).max().unwrap_or(0)
}

/// Whether an agent's own sockets in a run in `root` have paths short enough; else why not,
/// in words that say what to set.
fn short_enough(root: &Path) -> Result<(), String> {
    let n = longest_socket_path(root);
    if n <= SOCKET_PATH_MAX {
        return Ok(());
    }
    Err(format!("Agent socket paths in {root} need {n} bytes. The limit is {SOCKET_PATH_MAX} bytes.", root = root.display()))
}

/// At most 4 KiB of the regular file at `path`, not through a link.
fn read_small(path: &Path) -> Option<Vec<u8>> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC).open(path).ok()?;
    let meta = f.metadata().ok()?;
    if !meta.is_file() || meta.len() > 4096 {
        return None;
    }
    let mut said = Vec::new();
    f.take(4096).read_to_end(&mut said).ok()?;
    Some(said)
}

/// `root` taken as the daemon's whose state folder is `state` (written in `ROOT/owner` the
/// first time, the file made only where there is none, through no link), or an error where
/// it is another's.
fn claim(root: &Path, state: &Path) -> Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let mark = root.join(OWNER);
    let state = std::fs::canonicalize(state).unwrap_or_else(|_| state.to_path_buf());
    let me = state.as_os_str().as_encoded_bytes();
    match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(&mark) {
        Ok(mut f) => f.write_all(me).map_err(|e| format!("{}: {e}", mark.display())),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let said = read_small(&mark).unwrap_or_default();
            if said == me {
                Ok(())
            } else {
                Err(format!("{} holds another daemon's agents (its state folder: {})", root.display(), String::from_utf8_lossy(&said)))
            }
        }
        Err(e) => Err(format!("{}: {e}", mark.display())),
    }
}

/// Takes away what is at `path` where it isn't a folder of this account's (a link, a file),
/// never through a link: whether there was something. A folder of the account's that others
/// can enter is closed to them again, through a handle on the folder itself; one of another
/// account's is an error.
fn clear_unless_private(path: &Path) -> Result<bool, String> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    if meta.is_dir() {
        if private_dir(path) {
            return Ok(false);
        }
        // SAFETY: geteuid has no preconditions.
        if meta.uid() != unsafe { libc::geteuid() } {
            return Err(format!("{} is another account's", path.display()));
        }
        let dir = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC).open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        dir.set_permissions(std::fs::Permissions::from_mode(0o700)).map_err(|e| format!("{}: {e}", path.display()))?;
        return Ok(false);
    }
    std::fs::remove_file(path).map(|_| true).map_err(|e| format!("{} isn't the daemon's, and couldn't be taken away: {e}", path.display()))
}

/// A private folder at `path`, its parent one already: made by itself (never through a link
/// at its path; nothing above it made), or found.
fn make_one_private_dir(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt as _;
    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("{}: {e}", path.display())),
    }
    if private_dir(path) { Ok(()) } else { Err(format!("{} isn't a folder of this account's that only it can enter", path.display())) }
}

/// The thread holds both descriptors until it exits. The eventfd wakes
/// it to retry missed watches, or to stop once the engine has gone.
struct RunsWatch {
    inotify: Arc<OwnedFd>,
    wakeup: Arc<OwnedFd>,
}

impl RunsWatch {
    fn wake(&self) {
        let one: u64 = 1;
        loop {
            // SAFETY: 8 bytes of ours written to our own eventfd.
            let n = unsafe { libc::write(self.wakeup.as_raw_fd(), (&raw const one).cast(), 8) };
            if n >= 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                return;
            }
        }
    }
}

impl Drop for RunsWatch {
    fn drop(&mut self) {
        self.wake();
    }
}

/// One inotify for every run's `olo-screens` (where its screens say they run, as each starts
/// and ends: an agent may start one itself) and sockets' folder, and a thread that, once a
/// change has settled (300 ms with nothing more, or 2 s of changes), has the runs whose
/// sockets' folder changed looked at ([`ArmadaEngine::sockets_changed`]), and the people
/// told of every screen again: at most once a second, and nothing at rest. The thread ends
/// when the watch is dropped, its engine gone, and with it the watch's descriptors. Made
/// `late` (one couldn't be made before), its thread first watches every run open then and
/// has each looked at once ([`Endpoints::watch_open`]). Where it can't be made, why.
fn watch_runs(engine: Weak<ArmadaEngine>, late: bool) -> Result<RunsWatch, String> {
    let owned = |fd: libc::c_int, what: &str| -> Result<Arc<OwnedFd>, String> {
        if fd < 0 {
            let e = std::io::Error::last_os_error();
            let whose = if what == "inotify" && e.raw_os_error() == Some(libc::EMFILE) { " (the account's inotify instances, fs.inotify.max_user_instances, or the daemon's descriptors used up)" } else { "" };
            return Err(format!("{what}: {e}{whose}"));
        }
        // SAFETY: just made, ours alone.
        Ok(Arc::new(unsafe { OwnedFd::from_raw_fd(fd) }))
    };
    // SAFETY: inotify_init1 has no preconditions.
    let inotify = owned(unsafe { libc::inotify_init1(libc::IN_CLOEXEC) }, "inotify")?;
    // SAFETY: eventfd takes a count and flags.
    let wakeup = owned(unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) }, "its eventfd")?;
    let watch = RunsWatch { inotify: inotify.clone(), wakeup: wakeup.clone() };
    std::thread::Builder::new()
        .name("agent-runs-watch".into())
        .spawn(move || {
            let (fd, wake) = (inotify.as_raw_fd(), wakeup.as_raw_fd());
            let mut buf = [0u8; 4096];
            let mut told: Option<std::time::Instant> = None;
            // (Whether inotify has events within `ms`, -1 till it has; None once the watch is
            // dropped, or inotify can't be waited on.)
            let wait = |ms: libc::c_int| -> Option<bool> {
                loop {
                    let mut fds = [libc::pollfd { fd, events: libc::POLLIN, revents: 0 }, libc::pollfd { fd: wake, events: libc::POLLIN, revents: 0 }];
                    // SAFETY: two pollfds of ours.
                    let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, ms) };
                    if ready < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    if ready < 0 || fds.iter().any(|f| f.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0) {
                        return None;
                    }
                    if fds[1].revents & libc::POLLIN != 0 {
                        let mut count = 0u64;
                        // SAFETY: this thread owns the eventfd and reads one u64.
                        let n = unsafe { libc::read(wake, (&raw mut count).cast(), 8) };
                        if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        if n != 8 {
                            return None;
                        }
                        let engine = engine.upgrade()?;
                        let runs = engine.endpoints.watch_open(fd);
                        engine.sockets_changed(&runs);
                    }
                    return Some(fds[0].revents & libc::POLLIN != 0);
                }
            };
            // (The watch and what befell it, of each event read: `struct inotify_event`.)
            let read = |buf: &mut [u8], events: &mut Vec<(i32, u32)>| -> isize {
                // SAFETY: reads into a buffer of ours from the inotify descriptor, which lives as
                // long as this thread.
                let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
                let mut at = 0;
                while n > 0 && at + 16 <= n as usize {
                    let field = |i: usize| [buf[at + i], buf[at + i + 1], buf[at + i + 2], buf[at + i + 3]];
                    events.push((i32::from_ne_bytes(field(0)), u32::from_ne_bytes(field(4))));
                    at += 16 + u32::from_ne_bytes(field(12)) as usize;
                }
                n
            };
            // (Made late: every run open now watched, then each looked at once and the screens
            // told again, as at a queue that overflowed, so what befell a run while nothing
            // watched is seen: its sockets removed, made again; its folder gone, cut off. Here,
            // never on the start that made the watch, which may be a run's mend, under its lock.)
            if late {
                let Some(engine) = engine.upgrade() else { return };
                let runs = engine.endpoints.watch_open(fd);
                if !runs.is_empty() {
                    engine.sockets_changed(&runs);
                }
                engine.screens_changed();
                told = Some(std::time::Instant::now());
            }
            loop {
                let mut events = Vec::new();
                match wait(-1) {
                    None => return,
                    Some(false) => continue,
                    Some(true) => {}
                }
                if read(&mut buf, &mut events) <= 0 {
                    if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return;
                }
                let began = std::time::Instant::now();
                loop {
                    match wait(300) {
                        None => return,
                        Some(false) => break,
                        Some(true) if began.elapsed() > Duration::from_secs(2) => break,
                        Some(true) => {}
                    }
                    read(&mut buf, &mut events);
                }
                let Some(engine) = engine.upgrade() else { return };
                let (runs, screens) = engine.endpoints.sort_events(&events);
                if !runs.is_empty() {
                    engine.sockets_changed(&runs);
                }
                if !screens {
                    continue;
                }
                if let Some(at) = told
                    && at.elapsed() < Duration::from_secs(1)
                {
                    std::thread::sleep(Duration::from_secs(1) - at.elapsed());
                }
                engine.screens_changed();
                told = Some(std::time::Instant::now());
            }
        })
        // (Not begun: the watch let go here with no thread to tell, its descriptors closed.)
        .map_err(|e| format!("its thread: {e}"))?;
    Ok(watch)
}

/// `path` from `/`, where it was given from the folder the daemon runs in.
fn whole(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// A short random name for a run's folders (a socket's path has room for 107 bytes).
fn run_name() -> String {
    let mut raw = [0u8; 8];
    let _ = getrandom::fill(&mut raw);
    raw.iter().map(|b| format!("{b:02x}")).collect()
}

impl Endpoints {
    /// Every agent's sockets and runtime folder in `root` ([`crate::screens::agents_root`]),
    /// in a folder only this account can enter, this daemon's own (`state`, its state folder,
    /// marks it: [`OWNER`]), where an agent's own sockets have paths short enough; else in
    /// `STATE/run`, where that is all of those; else nowhere, and no agent is started, in
    /// words that say why. (A screen's, longer, are held to their bound where one is opened.)
    /// By a whole path, whichever way it was given: an agent runs in another folder.
    pub fn new(root: &Path, state: &Path) -> Self {
        let (root, fallback) = (whole(root), whole(&state.join("run")));
        let make = |root: &Path| -> Result<PathBuf, String> {
            if !root.parent().is_some_and(private_dir) {
                return Err(format!("the folder {} is in isn't this account's alone, so no agent's sockets are made there", root.display()));
            }
            short_enough(root)?;
            make_private_dir(root)?;
            claim(root, state)?;
            make_private_dir(&root.join("e"))?;
            make_private_dir(&root.join("r"))?;
            Ok(root.to_path_buf())
        };
        let root = match make(&root) {
            Err(why) if root != fallback => {
                let made = make(&fallback).map_err(|e| format!("{why} The fallback folder also failed ({e})."));
                if made.is_ok() {
                    tracing::warn!("The runtime folder is unavailable. Using the state folder for agent sockets.");
                }
                made
            }
            made => made,
        }
        .map_err(|why| format!("No agent can start. {why} Check the state folder (OLO_ARMADA_STATE_DIR) and the runtime folder (XDG_RUNTIME_DIR). For shorter paths, give the daemon its own runtime folder outside the login session."));
        // Keep serving existing runs even when the next one cannot start.
        if root.is_err() {
            tracing::warn!("Armada cannot create sockets for new agents. Run oa status on this host for details.");
        }
        Self {
            root,
            state: state.to_path_buf(),
            kept: Mutex::new(Vec::new()),
            map: Mutex::new(HashMap::new()),
            handing: Mutex::new(Vec::new()),
            spawns: AtomicU64::new(olo_armada_proto::now_ms() as u64),
            watch: Mutex::new(None),
            unwatched: Mutex::new(None),
            watched: Mutex::new(HashMap::new()),
            retry_socket_watches: AtomicBool::new(false),
            #[cfg(test)]
            before_socket_watch: Mutex::new(None),
            #[cfg(test)]
            listeners: Mutex::new(Vec::new()),
        }
    }

    /// What the daemon's next build is to take up of every agent's sockets ([`Endpoint::handoff`]),
    /// those endpoints kept till [`Self::handoff_undone`] or the exec.
    pub fn handoff(&self) -> Vec<EndpointHandoff> {
        let all = self.all();
        let plan = all.iter().map(|ep| ep.handoff()).collect();
        *self.handing.lock().unwrap_or_else(|e| e.into_inner()) = all;
        plan
    }

    /// The hand-over didn't happen: every agent's sockets are this daemon's alone again.
    pub fn handoff_undone(&self) {
        for ep in std::mem::take(&mut *self.handing.lock().unwrap_or_else(|e| e.into_inner())).iter().chain(self.all().iter()) {
            ep.handoff_undone();
        }
    }

    pub fn root(&self) -> Result<&Path, String> {
        self.root.as_deref().map_err(Clone::clone)
    }

    pub fn get(&self, tree_id: &str, handle: &str) -> Option<Arc<Endpoint>> {
        self.map.lock().unwrap_or_else(|e| e.into_inner()).get(&(tree_id.to_owned(), handle.to_owned())).cloned()
    }

    pub fn all(&self) -> Vec<Arc<Endpoint>> {
        self.map.lock().unwrap_or_else(|e| e.into_inner()).values().cloned().collect()
    }

    /// The endpoint of the run `principal` names, if it is still the agent's current one.
    pub fn of_principal(&self, agent_id: &str, spawn: u64) -> Option<Arc<Endpoint>> {
        self.map.lock().unwrap_or_else(|e| e.into_inner()).values().find(|e| e.agent_id == agent_id && e.spawn == spawn && !e.is_closed()).cloned()
    }

    /// How the runs' sockets stand: how many are in a login's runtime folder (and so go with
    /// its last login, where the account doesn't linger), and how many runs are cut off.
    pub fn standing(&self) -> (usize, usize) {
        let logins = Path::new(crate::screens::LOGINS);
        let (mut in_logins, mut cut_off) = (0, 0);
        for ep in self.all().iter().filter(|e| !e.is_closed()) {
            if ep.cut_off().is_some() {
                cut_off += 1;
            } else if crate::screens::within_logins(&ep.dir, logins) {
                in_logins += 1;
            }
        }
        (in_logins, cut_off)
    }

    /// The runs' watch ([`watch_runs`]), made if it isn't yet; where it is made late (it
    /// couldn't be before), every run open now watched and looked at, by the watch's own
    /// thread. None where it can't be made,
    /// why said in the log the first time, and tried again at the next run's start. (Kept
    /// as failed, one moment with no inotify to be had left a daemon that never made a run's
    /// sockets again nor cut a run off for the rest of its life, saying nothing: a release's
    /// machine, its account's 128 inotify instances taken by the suite's tests, 2026-12-09.)
    fn watch_fd(&self, engine: &Arc<ArmadaEngine>) -> Option<RawFd> {
        let mut watch = self.watch.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(made) = watch.as_ref() {
            // (Its descriptor lives as long as this does: never closed for another to take
            // its number while it is added to.)
            return Some(made.inotify.as_raw_fd());
        }
        let mut unwatched = self.unwatched.lock().unwrap_or_else(|e| e.into_inner());
        let made = watch_runs(Arc::downgrade(engine), unwatched.is_some());
        let fd = match made {
            Ok(made) => watch.insert(made).inotify.as_raw_fd(),
            Err(why) => {
                if unwatched.is_none() {
                    tracing::warn!("the runs' folders aren't watched, so a run's sockets removed aren't made again nor a run cut off, till a run's start can watch them: {why}");
                }
                *unwatched = Some(why);
                return None;
            }
        };
        drop(watch);
        if unwatched.take().is_some() {
            tracing::info!("the runs' folders are watched now, and every run open looked at");
        }
        Some(fd)
    }

    /// Every run open now, each in a root of this daemon's watched by the runs' watch `fd`
    /// as it was as it started (its folders private): for a watch made late
    /// ([`watch_runs`]), on its thread, which then has each looked at. (A run whose folder
    /// is gone gets no watch, and is looked at all the same. One started meanwhile is watched
    /// by its own start as well: twice, the same watch.)
    fn watch_open(&self, fd: RawFd) -> Vec<Arc<Endpoint>> {
        let roots = self.roots();
        let open: Vec<Arc<Endpoint>> = self.all().into_iter().filter(|ep| !ep.is_closed()).collect();
        for ep in open.iter().filter(|ep| ep.dir.parent().and_then(Path::parent).is_some_and(|x| roots.iter().any(|r| r == x))) {
            if ep.supervisor.is_some() && private_dir(&ep.run) {
                watch_screens(fd, &ep.run);
            }
            if private_dir(&ep.dir) {
                self.add_sockets_watch(fd, ep);
            }
        }
        open
    }

    /// Why the runs' folders aren't watched, while they can't be ([`Self::watch_fd`]).
    #[cfg(test)]
    pub(crate) fn unwatched(&self) -> Option<String> {
        self.unwatched.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The run folder `run`'s screens watched ([`watch_screens`]).
    fn watch_run(&self, engine: &Arc<ArmadaEngine>, run: &Path) {
        if let Some(fd) = self.watch_fd(engine) {
            watch_screens(fd, run);
        }
    }

    /// The account's own runtime screens folder (`runtime/olo-screens`) watched via the shared
    /// inotify descriptor so stopping an account screen wakes `HostSync` with zero timers.
    pub fn watch_account_screens(&self, engine: &Arc<ArmadaEngine>, runtime: &Path) {
        // Watch the same registry as olo-screen on a test desktop.
        let test =
            std::env::var_os("OLO_TEST_SCREENS_RUNTIME").map(PathBuf::from).filter(|p| p.is_absolute() && std::env::var_os("OLO_TEST_SCREENS_RUNTIME_FOR").as_deref().map(Path::new) == Some(runtime));
        if let Some(dir) = account_screens_to_watch(test.as_deref().unwrap_or(runtime))
            && let Some(fd) = self.watch_fd(engine)
        {
            watch_screen_entries(fd, &dir);
        }
    }

    /// `ep`'s sockets' folder watched ([`Self::add_sockets_watch`]).
    fn watch_sockets(&self, engine: &Arc<ArmadaEngine>, ep: &Arc<Endpoint>) {
        if let Some(fd) = self.watch_fd(engine) {
            self.add_sockets_watch(fd, ep);
        }
    }

    /// `ep`'s sockets' folder watched by the runs' watch `fd`: a socket in it removed or put
    /// there, the folder itself removed or moved, or the file system it is on unmounted (a
    /// login's runtime folder at its last login's end) has the run looked at
    /// ([`Self::mend`]). (Never through a link: `IN_DONT_FOLLOW`. The watch ends by itself
    /// with the folder, `IN_IGNORED`.)
    fn add_sockets_watch(&self, fd: RawFd, ep: &Arc<Endpoint>) {
        use std::os::unix::ffi::OsStrExt as _;
        let Ok(path) = std::ffi::CString::new(ep.dir.as_os_str().as_bytes()) else { return };
        let mask = libc::IN_CREATE | libc::IN_DELETE | libc::IN_MOVED_TO | libc::IN_MOVED_FROM | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_ONLYDIR | libc::IN_DONT_FOLLOW;
        let install = || -> std::io::Result<i32> {
            #[cfg(test)]
            if let Some(before) = self.before_socket_watch.lock().unwrap().take() {
                before(&ep.dir)?;
            }
            // SAFETY: a NUL-terminated path and our inotify descriptor.
            let wd = unsafe { libc::inotify_add_watch(fd, path.as_ptr(), mask) };
            if wd < 0 { Err(std::io::Error::last_os_error()) } else { Ok(wd) }
        };
        // An event can arrive as soon as the kernel accepts this watch.
        // Route it only after the descriptor has its run.
        let mut watched = self.watched.lock().unwrap_or_else(|e| e.into_inner());
        match install() {
            Ok(wd) => {
                watched.insert(wd, Arc::downgrade(ep));
            }
            Err(e) => {
                if !self.retry_socket_watches.swap(true, Ordering::AcqRel) {
                    tracing::warn!("cannot watch {}: {e}. The next run will retry the socket watches", ep.dir.display());
                }
            }
        }
    }

    /// The runs whose sockets' folder `events` (each a watch and its mask) are of, and
    /// whether any is of a screens' folder. (A queue that overflowed, watch -1, may have
    /// lost any: every run is looked at, and the screens told again.)
    fn sort_events(&self, events: &[(i32, u32)]) -> (Vec<Arc<Endpoint>>, bool) {
        let mut watched = self.watched.lock().unwrap_or_else(|e| e.into_inner());
        let (mut runs, mut screens): (Vec<Arc<Endpoint>>, bool) = (Vec::new(), false);
        let mut add = |ep: Arc<Endpoint>| {
            if !runs.iter().any(|r| Arc::ptr_eq(r, &ep)) {
                runs.push(ep);
            }
        };
        for &(wd, mask) in events {
            if wd < 0 {
                screens = true;
                watched.values().filter_map(Weak::upgrade).for_each(&mut add);
                continue;
            }
            match watched.get(&wd) {
                Some(ep) => {
                    if let Some(ep) = ep.upgrade() {
                        add(ep);
                    }
                    if mask & libc::IN_IGNORED != 0 {
                        watched.remove(&wd);
                    }
                }
                None => screens = true,
            }
        }
        (runs, screens)
    }

    /// `ep`'s sockets looked at again, where something may have befallen them: made again at
    /// the same paths where they aren't the daemon's own any more (removed, or something else
    /// put there, which is taken away first: never served, never written through), the same
    /// way [`Self::open`] makes them, and served with the same check of whose each asker is;
    /// or, where that can't be (the folder they were in gone, and not the daemon's to make;
    /// more than [`REMADE_MOST`] times within [`REMADE_WITHIN`]; the run's process shown
    /// another folder at their path, a sandbox's), the run cut off, for good.
    pub fn mend(&self, engine: &Arc<ArmadaEngine>, ep: &Arc<Endpoint>) -> Mended {
        if ep.is_closed() {
            return Mended::Kept;
        }
        let mut l = ep.listening.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(why) = &l.cut_off {
            return Mended::CutOff(why.clone());
        }
        let paths = [ep.daemon_socket(), ep.keys_socket()];
        if ep.sockets_in_place(&l) {
            return Mended::Kept;
        }
        let cut = |l: &mut Listening, why: String| {
            l.cut_off = Some(why.clone());
            Mended::CutOff(why)
        };
        let now = Instant::now();
        l.remade.retain(|at| now.duration_since(*at) < REMADE_WITHIN);
        if l.remade.len() >= REMADE_MOST {
            return cut(&mut l, format!("its sockets were removed again and again ({} times within a minute), and aren't made again any more", REMADE_MOST + 1));
        }
        let _change = engine.changing_runs();
        let made = match self.remake(engine, ep, &l.files) {
            Ok(made) => made,
            Err(why) => return cut(&mut l, why),
        };
        let replaced = made.replaced;
        for (i, new) in made.sockets.into_iter().enumerate() {
            let Some((listener, file)) = new else { continue };
            let listener = Arc::new(listener);
            let old = std::mem::replace(if i == 0 { &mut l.daemon } else { &mut l.keys }, listener.clone());
            l.files[i] = Some(file);
            // (Its own thread for the new; the old, nobody's to reach now, woken to end.)
            serve_one(Arc::downgrade(engine), ep.clone(), i == 1, listener);
            // SAFETY: shutting down a listening socket we own wakes its accept().
            unsafe { libc::shutdown(old.as_raw_fd(), libc::SHUT_RDWR) };
        }
        l.remade.push(now);
        let seen = seen_by_run(engine, ep, &paths, &l.files);
        if seen == Some(false) {
            return cut(&mut l, "its sockets were made again, but its own processes are shown the folder that was removed in their place (its sandbox's), so they can't reach them".into());
        }
        Mended::Remade { replaced, seen }
    }

    /// `ep`'s sockets' folder and the sockets in it that aren't the daemon's (`files`, as
    /// made) made again where they were, what was there instead taken away; its runtime
    /// folder too. An error, in words, where the folder they are in can't be made: the
    /// daemon's root of them gone with the folder it was in, or another's.
    fn remake(&self, engine: &Arc<ArmadaEngine>, ep: &Arc<Endpoint>, files: &[Option<(u64, u64)>; 2]) -> Result<Remade, String> {
        let root = ep.dir.parent().and_then(Path::parent).ok_or_else(|| format!("{} is no run's sockets' folder", ep.dir.display()))?;
        let gone = |why: String| format!("its sockets' folder {} was removed, and can't be made again: {why}", ep.dir.display());
        if !private_dir(root) {
            if !root.parent().is_some_and(private_dir) {
                return Err(gone(format!(
                    "{} is gone, or isn't this account's alone (a login's runtime folder goes with its last login where the account doesn't linger)",
                    root.parent().unwrap_or(root).display()
                )));
            }
            clear_unless_private(root).map_err(gone)?;
            make_one_private_dir(root).map_err(gone)?;
        }
        claim(root, &self.state).map_err(gone)?;
        let mut replaced = false;
        for dir in [root.join("e"), ep.dir.clone(), root.join("r"), ep.run.clone()] {
            replaced |= clear_unless_private(&dir).map_err(gone)?;
            make_one_private_dir(&dir).map_err(gone)?;
        }
        // A second removal can follow the first bind immediately.
        self.watch_sockets(engine, ep);
        let mut sockets: [Option<(UnixListener, (u64, u64))>; 2] = [None, None];
        for (i, file) in RUN_SOCKETS.into_iter().enumerate() {
            let path = ep.dir.join(file);
            let found = socket_file(&path);
            if found.is_some() && found == files[i] {
                continue;
            }
            match std::fs::symlink_metadata(&path) {
                Ok(_) => {
                    replaced = true;
                    // (Unlinked, not followed: a link goes, never what it leads to.)
                    std::fs::remove_file(&path).map_err(|e| gone(format!("{}: {e}", path.display())))?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(gone(format!("{}: {e}", path.display()))),
            }
            sockets[i] = Some(bind_socket(&ep.dir, file).map_err(gone)?);
        }
        if ep.supervisor.is_some() {
            self.watch_run(engine, &ep.run);
        }
        Ok(Remade { replaced, sockets })
    }

    /// The running agent whose run folder is called `run`.
    pub fn of_run(&self, run: &str) -> Option<Arc<Endpoint>> {
        self.map.lock().unwrap_or_else(|e| e.into_inner()).values().find(|e| !e.is_closed() && e.run.file_name().and_then(|n| n.to_str()) == Some(run)).cloned()
    }

    /// The roots this daemon cleans: where new runs are made, and those kept.
    fn roots(&self) -> Vec<PathBuf> {
        self.root().ok().map(Path::to_path_buf).into_iter().chain(self.kept.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned()).collect()
    }

    /// Root `x`, where a build before made runs, kept for them while they live, where it is
    /// a private folder of this daemon's: whether it is (the root of new runs is).
    fn keep(&self, x: &Path) -> bool {
        if self.root().is_ok_and(|r| r == x) {
            return true;
        }
        let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        if kept.iter().any(|k| k == x) {
            return true;
        }
        let ours = private_dir(x) && private_dir(&x.join("e")) && private_dir(&x.join("r")) && claim(x, &self.state).is_ok();
        if ours {
            kept.push(x.to_path_buf());
        }
        ours
    }

    /// Kept roots no running agent has sockets in any more, let go: their folders removed
    /// where nothing else is in them.
    fn release_kept(&self) {
        let live: Vec<PathBuf> = self.all().iter().filter(|e| !e.is_closed()).filter_map(|e| e.dir.parent().and_then(Path::parent).map(Path::to_path_buf)).collect();
        self.kept.lock().unwrap_or_else(|e| e.into_inner()).retain(|x| {
            if live.iter().any(|l| l == x) {
                return true;
            }
            let _ = std::fs::remove_dir(x.join("e"));
            let _ = std::fs::remove_dir(x.join("r"));
            let _ = std::fs::remove_file(x.join(OWNER));
            let _ = std::fs::remove_dir(x);
            false
        });
    }

    /// Run folders (and their sockets) no agent of this daemon's has, in each of its roots:
    /// left by a daemon that ended without handing them over, whose agents ended with it.
    /// Removed; how many. (Called once the daemon knows it is the only one, and has taken up
    /// what was handed over. Only in roots marked as this daemon's: [`OWNER`].)
    pub fn remove_stale(&self) -> usize {
        let live: std::collections::HashSet<std::ffi::OsString> = self.all().iter().filter_map(|e| e.run.file_name().map(ToOwned::to_owned)).collect();
        let mut removed = 0;
        for root in self.roots() {
            if claim(&root, &self.state).is_err() {
                continue;
            }
            for side in ["e", "r"] {
                let Ok(dir) = std::fs::read_dir(root.join(side)) else { continue };
                for entry in dir.flatten() {
                    if !live.contains(&entry.file_name()) && entry.file_type().is_ok_and(|t| t.is_dir()) && remove_run(&entry.path()).is_ok() {
                        removed += 1;
                    }
                }
            }
        }
        self.release_kept();
        removed
    }

    /// Ends `tree_id`/`handle`'s sockets, if it has any.
    pub fn retire(&self, tree_id: &str, handle: &str) {
        let old = self.map.lock().unwrap_or_else(|e| e.into_inner()).remove(&(tree_id.to_owned(), handle.to_owned()));
        if let Some(old) = old {
            old.close();
            self.release_kept();
        }
    }

    /// [`Self::retire`] of run `spawn` only: not one started since in its place (a run's end,
    /// seen late, ended the next run's sockets).
    pub fn retire_run(&self, tree_id: &str, handle: &str, spawn: u64) {
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        let key = (tree_id.to_owned(), handle.to_owned());
        if map.get(&key).is_some_and(|ep| ep.spawn == spawn || spawn == 0)
            && let Some(old) = map.remove(&key)
        {
            drop(map);
            old.close();
            self.release_kept();
        }
    }

    pub(crate) fn last_spawn(&self) -> u64 {
        self.spawns.load(Ordering::SeqCst)
    }

    pub(crate) fn next_spawn(&self) -> u64 {
        self.spawns.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub(crate) fn include_spawn(&self, spawn: u64) {
        self.spawns.fetch_max(spawn, Ordering::SeqCst);
    }

    /// New sockets for a new run of agent `agent_id` (`tree_id`/`handle`), its last run's
    /// ended first; served for `engine`.
    pub fn open(&self, engine: &Arc<ArmadaEngine>, tree_id: &str, handle: &str, agent_id: &str, supervised: bool) -> Result<Arc<Endpoint>, String> {
        self.open_numbered(engine, tree_id, handle, agent_id, supervised, None)
    }

    // The managed worker has already allocated the run. Its endpoint,
    // journal entry and PTY must all name that same incarnation.
    pub(crate) fn open_numbered(
        &self, engine: &Arc<ArmadaEngine>, tree_id: &str, handle: &str, agent_id: &str, supervised: bool, reserved: Option<u64>,
    ) -> Result<Arc<Endpoint>, String> {
        if let Some(number) = reserved {
            if number == 0 || number > i64::MAX as u64 {
                return Err("The managed start has no valid run number.".into());
            }
            // A predecessor can reserve a number without opening a socket.
            // Account for it before another start can see this endpoint.
            self.include_spawn(number);
        }
        self.retire(tree_id, handle);
        let root = self.root()?;
        let name = run_name();
        let dir = root.join("e").join(&name);
        let run = root.join("r").join(&name);
        make_private_dir(&dir)?;
        make_private_dir(&run)?;
        let (daemon, daemon_file) = bind_socket(&dir, "d.sock")?;
        let (keys, keys_file) = bind_socket(&dir, "k.sock")?;
        let (supervisor, supervised) = if supervised {
            let (mine, theirs) = UnixStream::pair().map_err(|e| e.to_string())?;
            (Supervisor::new(mine), Some(Arc::new(OwnedFd::from(theirs))))
        } else {
            (None, None)
        };
        let ep = Arc::new(Endpoint {
            tree_id: tree_id.to_owned(),
            handle: handle.to_owned(),
            agent_id: agent_id.to_owned(),
            spawn: reserved.unwrap_or_else(|| self.next_spawn()),
            dir,
            run,
            listening: Mutex::new(Listening {
                daemon: Arc::new(daemon),
                keys: Arc::new(keys),
                files: [Some(daemon_file), Some(keys_file)],
                remade: Vec::new(),
                cut_off: None,
            }),
            closed: AtomicBool::new(false),
            connections: Mutex::new(HashMap::new()),
            next_connection: AtomicU64::new(0),
            open: AtomicUsize::new(0),
            supervisor,
            supervised: Mutex::new(supervised),
            handed: Mutex::new(None),
            waiter: Mutex::new(None),
        });
        // (One made at once by another start, between this one's retiring and now, is ended
        // too: put out of the map open, its sockets were still served, its run unknown.)
        let displaced = self.map.lock().unwrap_or_else(|e| e.into_inner()).insert((tree_id.to_owned(), handle.to_owned()), ep.clone());
        if let Some(displaced) = displaced {
            displaced.close();
        }
        if ep.supervisor.is_some() {
            self.watch_run(engine, &ep.run);
        }
        let retry = self.retry_socket_watches.swap(false, Ordering::AcqRel);
        self.watch_sockets(engine, &ep);
        serve(Arc::downgrade(engine), ep.clone());
        // A new run needs its listeners to construct the endpoint. Check
        // both names again once the watch can see every later removal.
        if (retry || !ep.sockets_in_place(&ep.listening.lock().unwrap_or_else(|e| e.into_inner())))
            && let Some(watch) = self.watch.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
        {
            watch.wake();
        }
        Ok(ep)
    }

    /// Sockets the daemon's last build handed over, taken up as they were: in its root of
    /// new runs, or in another the plan's runs are in (kept for them: [`Self::keep`]). One
    /// whose folders are gone, or in a root that isn't this daemon's to keep, is taken up
    /// all the same (its agent runs on), its sockets made again where they can be, and else
    /// cut off ([`Self::mend`], which the daemon asks of each it takes up).
    ///
    /// # Safety
    /// The descriptors must be that build's, inherited across its exec.
    pub unsafe fn adopt(&self, engine: &Arc<ArmadaEngine>, h: &EndpointHandoff) -> Option<Arc<Endpoint>> {
        let fd_is = |fd: RawFd, kind: libc::c_int| -> bool {
            let mut ty: libc::c_int = 0;
            let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            // SAFETY: SO_TYPE of a descriptor; fails for one that isn't a socket.
            fd >= 0 && unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_TYPE, (&mut ty as *mut libc::c_int).cast(), &mut len) } == 0 && ty == kind
        };
        // (A run's two folders, `X/e/RUN` and `X/r/RUN`, by one name in one root. Named from
        // `/`, as this build names its root: a build before took its folders as they were given.)
        let (dir, run) = (whole(&h.dir), whole(&h.run));
        let root = dir.file_name().zip(dir.parent().and_then(Path::parent)).filter(|(name, x)| dir == x.join("e").join(name) && run == x.join("r").join(name)).map(|(_, x)| x.to_path_buf());
        if root.is_none() || !fd_is(h.daemon_fd, libc::SOCK_STREAM) || !fd_is(h.keys_fd, libc::SOCK_STREAM) {
            // (Its sockets closed: kept open, no one answered on them, and the descriptors
            // were nobody's to close.)
            for fd in [h.daemon_fd, h.keys_fd, h.supervisor_fd] {
                if fd > 2 && fd_is(fd, libc::SOCK_STREAM) {
                    // SAFETY: the caller's word: a handed-over descriptor, ours, owned by nothing.
                    unsafe { libc::close(fd) };
                }
            }
            return None;
        }
        let ours = root.as_deref().is_some_and(|x| self.keep(x));
        for fd in [h.daemon_fd, h.keys_fd, h.supervisor_fd] {
            if fd >= 0 {
                olo_armada_pty::set_cloexec(fd, true);
            }
        }
        // SAFETY: the caller's word: these are the handed-over descriptors, owned from here.
        let (daemon, keys) = unsafe { (UnixListener::from_raw_fd(h.daemon_fd), UnixListener::from_raw_fd(h.keys_fd)) };
        let supervisor = if fd_is(h.supervisor_fd, libc::SOCK_STREAM) { Supervisor::new(unsafe { UnixStream::from_raw_fd(h.supervisor_fd) }) } else { None };
        self.include_spawn(h.spawn);
        // (The files at their paths, taken for the ones handed over where the root is this
        // daemon's; in one that isn't, none: nothing there is trusted.)
        let files = if ours { [socket_file(&dir.join("d.sock")), socket_file(&dir.join("k.sock"))] } else { [None, None] };
        let ep = Arc::new(Endpoint {
            tree_id: h.tree_id.clone(),
            handle: h.handle.clone(),
            agent_id: h.agent_id.clone(),
            spawn: h.spawn,
            dir,
            run,
            listening: Mutex::new(Listening { daemon: Arc::new(daemon), keys: Arc::new(keys), files, remade: Vec::new(), cut_off: None }),
            closed: AtomicBool::new(false),
            connections: Mutex::new(HashMap::new()),
            next_connection: AtomicU64::new(0),
            open: AtomicUsize::new(0),
            supervisor,
            supervised: Mutex::new(None),
            handed: Mutex::new(None),
            waiter: Mutex::new(None),
        });
        self.map.lock().unwrap_or_else(|e| e.into_inner()).insert((h.tree_id.clone(), h.handle.clone()), ep.clone());
        if ours {
            if ep.supervisor.is_some() && private_dir(&ep.run) {
                self.watch_run(engine, &ep.run);
            }
            if private_dir(&ep.dir) {
                if let Some(file) = files[0] {
                    wake_old_waiters(&ep.daemon_socket(), file);
                }
                self.watch_sockets(engine, &ep);
            }
        }
        serve(Arc::downgrade(engine), ep.clone());
        Some(ep)
    }
}

/// What [`Endpoints::remake`] made: whether something not the daemon's was taken away, and
/// each socket made again (`d.sock`, `k.sock`), with its file.
struct Remade {
    replaced: bool,
    sockets: [Option<(UnixListener, (u64, u64))>; 2],
}

/// Whether run `ep`'s process sees its sockets (`paths`) as the daemon made them (`files`)
/// where it looks for them (through `/proc/PID/root`: a sandbox's folders are its own): none
/// where that can't be read (the process gone, or not the daemon's to look into), or the
/// run has no process the daemon knows.
fn seen_by_run(engine: &Arc<ArmadaEngine>, ep: &Endpoint, paths: &[PathBuf; 2], files: &[Option<(u64, u64)>; 2]) -> Option<bool> {
    use std::os::unix::fs::MetadataExt as _;
    let pid = engine.ptys.get(&ep.tree_id, &ep.handle).filter(|s| olo_armada_pty::pty::same_run(s.run, ep.spawn)).map(|s| s.pid)?;
    let root = PathBuf::from(format!("/proc/{pid}/root"));
    std::fs::read_link(&root).ok()?;
    let mut seen = true;
    for (path, file) in paths.iter().zip(files) {
        match std::fs::symlink_metadata(root.join(path.strip_prefix("/").ok()?)) {
            Ok(m) => seen &= Some((m.dev(), m.ino())) == *file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => seen = false,
            Err(_) => return None,
        }
    }
    Some(seen)
}

/// The process at the other end of `stream` (the one that connected), where it is this
/// account's: the account's alone may use the daemon's sockets (their folders are the
/// account's alone; this says so again). None: another account's, or not known.
pub fn peer_of_mine(stream: &UnixStream) -> Option<i32> {
    let mut cred = libc::ucred { pid: 0, uid: u32::MAX, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: SO_PEERCRED into a ucred of ours; geteuid has no preconditions.
    let mine = unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut cred as *mut libc::ucred).cast(), &mut len) == 0 && cred.uid == libc::geteuid() };
    mine.then_some(cred.pid)
}

/// The process at the other end of `stream`, as it connected (`SO_PEERPIDFD`, Linux 6.5),
/// as a pidfd: it reads as ready once that process has ended. None where the kernel can't say.
pub fn peer_pidfd(stream: &UnixStream) -> Option<olo_armada_proto::Asker> {
    const SO_PEERPIDFD: libc::c_int = 77;
    let mut fd: libc::c_int = -1;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: SO_PEERPIDFD into an int of ours; the descriptor it makes is ours to close.
    let r = unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, SO_PEERPIDFD, (&raw mut fd).cast(), &mut len) };
    // SAFETY: a descriptor the kernel just made for us, owned by nothing else.
    (r == 0 && fd >= 0).then(|| olo_armada_proto::Asker(Arc::new(unsafe { OwnedFd::from_raw_fd(fd) })))
}

/// The process at the other end of `stream` and its user, as the kernel says them for its
/// connection (`SO_PEERCRED`): its pid in the daemon's own pid namespace. Every kernel says
/// it; a pid can be taken again once its process has ended, where a pidfd ([`peer_pidfd`])
/// can't.
pub fn peer_cred(stream: &UnixStream) -> Option<(u32, u32)> {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: SO_PEERCRED into a ucred of ours, its length given.
    let r = unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len) };
    (r == 0 && cred.pid > 0).then_some((cred.pid as u32, cred.uid))
}

/// Whose a process asking on one of the daemon's sockets is: what the daemon started that
/// it is below ([`olo_armada_pty::tree::below`]). A run's init is its child subreaper, so
/// nothing a run starts leaves it, a program that forks twice and calls `setsid` included;
/// an agent's job is likewise. A check against mistakes (a script with its environment
/// cleared, an `oa` that lost its socket), not a wall: any process of the account's can
/// reach what another can, by `ptrace` or the daemon's state folder. And where a run's init
/// is killed (`kill -9`; a script's `pkill olo-armadad`, the name the daemon and every init
/// answer to), what the run started goes to a subreaper that is no run's, and is taken for a
/// person's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Whose {
    /// Below run `run` (its sockets' `spawn`) of agent `tree_id`/`handle`; `personal`: a
    /// person's terminal.
    Run { tree_id: String, handle: String, run: u64, personal: bool },
    /// Below a job the daemon runs for agent `tree_id`/`handle`.
    Job { tree_id: String, handle: String },
    /// Below a run of the source of pin `pin`, which is agent `tree_id`/`handle`'s: its
    /// own as its jobs are, but it takes no slot and starts no job.
    Source { tree_id: String, handle: String, pin: String },
    /// Below nothing the daemon started for an agent: a person's own (a shell of the
    /// account's, the app's helper).
    Other,
    /// Gone before it was known (a script that asked and ended), or below a run or a job the
    /// daemon has let go of: nobody's, refused on every socket.
    Gone,
    /// Below run `run` of agent `tree_id`/`handle` as the daemon ends it: taken out at a stop
    /// or a restart, its programs not yet ended (Claude Code's `SessionEnd` hook, run as it
    /// ends). Nobody's to answer: refused at once on every socket, and on that run's own
    /// sockets ([`Whose::is_ending_of`]) quietly, as its own run's.
    Ending { tree_id: String, handle: String, run: u64 },
}

impl Whose {
    /// Whether it is run `spawn` of agent `tree_id`/`handle`, or a job of that agent's, or a
    /// run of one of its pins' sources.
    pub fn is_of(&self, tree_id: &str, handle: &str, spawn: u64) -> bool {
        match self {
            Whose::Run { tree_id: t, handle: h, run, .. } => t == tree_id && h == handle && olo_armada_pty::pty::same_run(*run, spawn),
            Whose::Job { tree_id: t, handle: h } | Whose::Source { tree_id: t, handle: h, .. } => t == tree_id && h == handle,
            Whose::Other | Whose::Gone | Whose::Ending { .. } => false,
        }
    }

    /// Whether it is of run `spawn` of agent `tree_id`/`handle` as the daemon ends that run:
    /// refused all the same, but the run's own, not a stranger's.
    pub fn is_ending_of(&self, tree_id: &str, handle: &str, spawn: u64) -> bool {
        matches!(self, Whose::Ending { tree_id: t, handle: h, run } if t == tree_id && h == handle && olo_armada_pty::pty::same_run(*run, spawn))
    }

    /// Whether it may ask as a person, on the daemon's own socket: a person's own, or a
    /// person's terminal's. An agent's isn't, nor one gone.
    pub fn is_a_persons(&self) -> bool {
        matches!(self, Whose::Other | Whose::Run { personal: true, .. })
    }

    /// Whose, in words: "`olo/builder-3`’s", "a job’s of `olo/builder-3`", "a person’s
    /// terminal’s (`olo/term`)", "no agent’s".
    pub fn said(&self) -> String {
        match self {
            Whose::Run { tree_id, handle, personal: false, .. } => format!("`{tree_id}/{handle}`’s"),
            Whose::Run { tree_id, handle, personal: true, .. } => format!("a person’s terminal’s (`{tree_id}/{handle}`)"),
            Whose::Job { tree_id, handle } => format!("a job’s of `{tree_id}/{handle}`"),
            Whose::Source { tree_id, handle, pin } => format!("the source’s of `{tree_id}/{handle}`’s pin `{pin}`"),
            Whose::Other => "no agent’s".into(),
            Whose::Gone => "nobody’s: gone, of a run that has ended, or where the daemon can’t see it (another PID namespace)".into(),
            Whose::Ending { tree_id, handle, .. } => format!("`{tree_id}/{handle}`’s, of a run of it being ended"),
        }
    }
}

/// A connection the daemon won't serve, answered with `why` in place of each thing asked:
/// an RPC with its error (`not_yours`), a file's stream with its refusal, a screen's
/// command with `ERR`, a hold and a job's log each with its own refusal (and then ended,
/// as they are: what follows their first line isn't lines); anything else ends it.
pub fn serve_refused(engine: &ArmadaEngine, stream: UnixStream, why: &str) {
    let Ok(read) = stream.try_clone() else { return };
    let mut reader = BufReader::new(read);
    let mut out = stream;
    while let Some(line) = read_line_bounded(&mut reader, MAX_REQUEST_LINE) {
        let text = String::from_utf8_lossy(&line);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let ends = trimmed.starts_with(olo_armada_proto::holds::HOLD_HEADER) || trimmed.starts_with(olo_armada_proto::job_log::JOB_LOG_HEADER);
        let said = if trimmed.starts_with(olo_armada_proto::holds::HOLD_HEADER) {
            serde_json::to_string(&olo_armada_proto::holds::HoldSaid::Refused { why: why.to_owned() }).ok()
        } else if trimmed.starts_with(olo_armada_proto::job_log::JOB_LOG_HEADER) {
            serde_json::to_string(&olo_armada_proto::job_log::JobLogSaid { job: None, refused: Some(why.to_owned()), from: 0, end: None }).ok()
        } else if trimmed.starts_with(olo_armada_proto::files::FILES_HEADER) {
            serde_json::to_string(&olo_armada_proto::files::FileAnswer::refused("not_yours", why)).ok()
        } else if trimmed.starts_with(olo_armada_proto::folders::FOLDERS_HEADER) {
            serde_json::to_string(&olo_armada_proto::folders::FolderSaid::Refused { id: None, code: "not_yours".into(), words: why.into() }).ok()
        } else if trimmed.starts_with(SCREEN_HEADER) {
            Some(format!("ERR {why}"))
        } else {
            serde_json::from_str::<RpcEnvelope>(trimmed).ok().and_then(|env| {
                engine.count_refused_status(&env.request);
                serde_json::to_string(&RpcReply::err(env.id, "not_yours", why)).ok()
            })
        };
        let Some(said) = said else { return };
        if out.write_all(format!("{said}\n").as_bytes()).is_err() || ends {
            return;
        }
    }
}

/// An SSH agent's connection the daemon won't serve: every request answered
/// `SSH_AGENT_FAILURE` (ssh says "agent refused operation"), till it ends.
fn refuse_keys(mut stream: UnixStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    loop {
        let mut len = [0u8; 4];
        if stream.read_exact(&mut len).is_err() {
            return;
        }
        let len = u32::from_be_bytes(len) as u64;
        if len > 256 * 1024 || std::io::copy(&mut (&stream).take(len), &mut std::io::sink()).ok() != Some(len) {
            return;
        }
        if stream.write_all(&[0, 0, 0, 1, 5]).is_err() {
            return;
        }
    }
}

/// Takes connections on both of `ep`'s sockets till it is closed.
fn serve(engine: Weak<ArmadaEngine>, ep: Arc<Endpoint>) {
    let (daemon, keys) = ep.listeners();
    serve_one(engine.clone(), ep.clone(), false, daemon);
    serve_one(engine, ep, true, keys);
}

/// Takes connections on `listener`, `ep`'s daemon socket or (`keys`) its SSH agent, till
/// the run is closed or the socket made again in its place ([`Endpoints::mend`]).
fn serve_one(engine: Weak<ArmadaEngine>, ep: Arc<Endpoint>, keys: bool, listener: Arc<UnixListener>) {
    #[cfg(test)]
    let owner = engine.clone();
    let _serving = std::thread::Builder::new().name(if keys { "agent-keys" } else { "agent-rpc" }.into()).spawn(move || {
        let current = || {
            let l = ep.listening.lock().unwrap_or_else(|e| e.into_inner());
            Arc::ptr_eq(if keys { &l.keys } else { &l.daemon }, &listener)
        };
        {
            loop {
                let stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(_) if ep.is_closed() || !current() => return,
                    Err(e) => {
                        tracing::warn!(agent = %ep.handle, "an agent's socket: {e}");
                        std::thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                };
                if ep.is_closed() {
                    return;
                }
                let Some(pid) = peer_of_mine(&stream) else { continue };
                if ep.open.load(Ordering::SeqCst) >= MAX_CONNECTIONS {
                    continue;
                }
                let Ok(clone) = stream.try_clone() else { continue };
                let id = ep.next_connection.fetch_add(1, Ordering::SeqCst);
                {
                    let mut connections = ep.connections.lock().unwrap_or_else(|e| e.into_inner());
                    // (Closed meanwhile: its cut has passed, and would miss this one.)
                    if ep.is_closed() {
                        return;
                    }
                    connections.insert(id, clone);
                }
                ep.open.fetch_add(1, Ordering::SeqCst);
                // (Its copy and its count let go as its worker ends, or isn't started.)
                let done = {
                    let ep = ep.clone();
                    move || {
                        ep.connections.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                        ep.open.fetch_sub(1, Ordering::SeqCst);
                    }
                };
                let (engine, ep2, done2) = (engine.clone(), ep.clone(), done.clone());
                let started = std::thread::Builder::new().name("agent-conn".into()).spawn(move || {
                    if let Some(engine) = engine.upgrade() {
                        // (A run's sockets are its own: a process of another run's, or of none,
                        // is refused, in words that say whose each is.)
                        let whose = engine.whose(pid);
                        if !whose.is_of(&ep2.tree_id, &ep2.handle, ep2.spawn) {
                            let what = if keys { "SSH agent" } else { "socket" };
                            let why = format!(
                                "this is `{}/{}`’s own {what}, and it answers only that agent’s processes: {} ({pid}) is {}. An agent’s `oa` uses its own (`$OLO_ARMADA_SOCK`), its `ssh` its own (`$SSH_AUTH_SOCK`)",
                                ep2.tree_id,
                                ep2.handle,
                                olo_armada_pty::tree::name_of(pid),
                                whose.said()
                            );
                            // (Its own run's, as the daemon ends it: Claude Code's `SessionEnd`
                            // hook at every stop and restart. Refused as ever, and said below
                            // the log's level: a warning there is for a reach of another's.)
                            if whose.is_ending_of(&ep2.tree_id, &ep2.handle, ep2.spawn) {
                                tracing::debug!(agent = %ep2.handle, "refused: {why}");
                            } else {
                                tracing::warn!(agent = %ep2.handle, "refused: {why}");
                            }
                            if keys {
                                refuse_keys(stream);
                            } else {
                                serve_refused(&engine, stream, &why);
                            }
                        } else if keys {
                            crate::agent_keys::serve(&engine, stream, &ep2);
                        } else {
                            serve_rpc(&engine, stream, ep2.principal(), false);
                        }
                    }
                    done2();
                });
                if started.is_err() {
                    done();
                }
            }
        }
    });
    #[cfg(test)]
    if let (Some(engine), Ok(listener)) = (owner.upgrade(), _serving) {
        engine.endpoints.listeners.lock().unwrap_or_else(|e| e.into_inner()).push(listener);
    }
}

/// What a connection to the daemon's own socket says first to have a command of Olo's
/// helper run on an agent's screens, in its run, on that connection:
/// `SCREEN RUN HELPER-ID ["stream","NAME"]`. Answered `OK` (the helper's own bytes follow)
/// or `ERR why`.
pub const SCREEN_HEADER: &str = "SCREEN";

/// The same for a command run to its end ([`SCREEN_HEADER`]'s words after it): after `OK`,
/// how it went, one [`olo_armada_pty::SuperviseAnswer`] line (its exit, what it said on
/// its output and on its errors), as a command run on the host itself tells them.
pub const SCREEN_ONCE_HEADER: &str = "SCREEN-ONCE";

/// What the people's socket has in service, counted so that the daemon, handing itself to
/// its next build, first answers what it has taken ([`Asks::none`]): a connection from its
/// taking till it waits for its next ask, its last one answered, and each ask as it is
/// answered. Not counted: a connection once it is something that lasts (a push stream, a
/// presence or keys channel, a screen watched, a hold, a job's log followed, a file's bytes,
/// the home's files), and an ask that waits ([`waits`]): both are cut as the daemon
/// executes its next build, their clients told the connection ended.
#[derive(Default)]
pub struct Asks {
    open: Mutex<usize>,
    /// Called each time none is left in service, while it is set ([`Asks::wake_when_none`]).
    when_none: Mutex<Option<Box<dyn Fn() + Send>>>,
}

impl Asks {
    /// A connection just taken, counted from now till its [`Ask`] is dropped or idle.
    pub fn ask(self: &Arc<Self>) -> Ask {
        *self.open.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        Ask { asks: self.clone(), held: true }
    }

    /// Whether none is in service now.
    pub fn none(&self) -> bool {
        *self.open.lock().unwrap_or_else(|e| e.into_inner()) == 0
    }

    /// `wake` is called each time none is left in service, till [`Asks::stop_waking`]: what
    /// a hand-over waits on, asleep meanwhile.
    pub fn wake_when_none(&self, wake: Box<dyn Fn() + Send>) {
        *self.when_none.lock().unwrap_or_else(|e| e.into_inner()) = Some(wake);
    }

    pub fn stop_waking(&self) {
        self.when_none.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    fn up(&self) {
        *self.open.lock().unwrap_or_else(|e| e.into_inner()) += 1;
    }

    fn down(&self) {
        let none = {
            let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
            *open = open.saturating_sub(1);
            *open == 0
        };
        if none && let Some(wake) = &*self.when_none.lock().unwrap_or_else(|e| e.into_inner()) {
            wake();
        }
    }
}

/// One connection's place in [`Asks`]: counted while it holds one.
pub struct Ask {
    asks: Arc<Asks>,
    held: bool,
}

impl Ask {
    fn busy(&mut self) {
        if !self.held {
            self.held = true;
            self.asks.up();
        }
    }

    fn idle(&mut self) {
        if self.held {
            self.held = false;
            self.asks.down();
        }
    }
}

impl Drop for Ask {
    fn drop(&mut self) {
        self.idle();
    }
}

/// Whether `request` is held by the daemon till something happens, however long that is: a
/// wait (`oa wait`), a watch with time to wait, a job waited for, a slot asked for, a hook's
/// answer. Not waited for as the daemon hands itself over ([`Asks`]).
fn waits(request: &olo_armada_proto::Request) -> bool {
    use olo_armada_proto::Request;
    match request {
        Request::Wait { peek, .. } => !peek,
        Request::Watch { timeout_secs, .. } => *timeout_secs > 0,
        Request::VaultSign { .. } | Request::JobWait { .. } | Request::SlotAcquire { .. } | Request::AgentHook { .. } => true,
        _ => false,
    }
}

/// Whether whoever is at the other end of `stream` has closed it whole (`POLLHUP`): gone. One
/// that has only stopped saying (a half-close, as the stdio and QUIC bridges make as their
/// input ends: `POLLRDHUP` alone) still reads the answer.
fn gone(stream: &UnixStream) -> bool {
    let mut end = libc::pollfd { fd: stream.as_raw_fd(), events: 0, revents: 0 };
    // SAFETY: one pollfd of a descriptor `stream` holds open, not waited on.
    unsafe { libc::poll(&mut end, 1, 0) == 1 && end.revents & libc::POLLHUP != 0 }
}

/// Serves one connection of JSON-lines requests, each `principal`'s whatever it says;
/// `people`: the daemon's own socket, where a push stream or a keys channel may be opened
/// instead.
pub fn serve_rpc(engine: &Arc<ArmadaEngine>, stream: UnixStream, principal: Principal, people: bool) {
    serve_counted(engine, stream, principal, people, None, false);
}

/// [`serve_rpc`] of a connection to the people's socket, its asks counted in service by
/// `ask` ([`Asks`]), taken as the connection was.
pub fn serve_peoples(engine: &Arc<ArmadaEngine>, stream: UnixStream, ask: Ask) {
    serve_counted(engine, stream, Principal::Operator, true, Some(ask), false);
}

/// [`serve_peoples`], additionally permitting a trusted local bridge process (`Whose::Other`)
/// to enter persistent `BRIDGE_RPC` mode when `may_bridge` is true.
pub fn serve_peoples_with_bridge(engine: &Arc<ArmadaEngine>, stream: UnixStream, ask: Ask, may_bridge: bool) {
    serve_counted(engine, stream, Principal::Operator, true, Some(ask), may_bridge);
}

fn validate_bridge_identity(ident: &olo_armada_proto::UserIdentity) -> bool {
    if olo_armada_proto::said_in_line(&ident.handle, 128).is_none() {
        return false;
    }
    if ident.display_name.len() > 256 || ident.email.len() > 256 {
        return false;
    }
    if ident.display_name.chars().any(char::is_control) || ident.email.chars().any(char::is_control) {
        return false;
    }
    match &ident.auth_level {
        olo_armada_proto::AuthLevel::VerifiedKey { fingerprint } => !fingerprint.trim().is_empty() && fingerprint.len() <= 256 && !fingerprint.chars().any(char::is_control),
        olo_armada_proto::AuthLevel::ClaimedHandle { handle, email } => handle == &ident.handle && email == &ident.email,
        olo_armada_proto::AuthLevel::LocalPeer { .. } => false,
    }
}

/// Commit a delivery only for the notices in the final wire reply.
/// A peer that stops reading must not keep a batch reserved indefinitely.
fn write_notices<'a>(
    out: &mut UnixStream,
    bytes: &[u8],
    reply: &RpcReply,
    batch: crate::db::NoticeBatch<'a>,
    until: Instant,
    receipt: Option<&mut Option<(crate::db::NoticeBatch<'a>, Instant)>>,
) -> bool {
    use olo_armada_proto::ResponseData;

    let Some(ResponseData::Hello { queued_notifications: items, .. } | ResponseData::Notifications(items)) = reply.data.as_ref() else {
        drop(batch);
        return out.write_all(bytes).is_ok();
    };
    if !reply.ok || !batch.matches(items) {
        drop(batch);
        return out.write_all(bytes).is_ok();
    }
    let Ok(previous) = out.write_timeout() else { return false };
    let deadline = previous.map_or(until, |shorter| until.min(Instant::now() + shorter));
    let written = write_all_by_deadline(out, bytes, deadline).is_ok();
    if written {
        if let Some(waiting) = receipt {
            *waiting = Some((batch, deadline.min(Instant::now() + Duration::from_secs(30))));
        } else if let Err(error) = batch.delivered() {
            tracing::warn!(%error, "could not mark the notices delivered, the next connection may repeat them");
        }
    }
    written
}

fn serve_counted(engine: &Arc<ArmadaEngine>, stream: UnixStream, principal: Principal, people: bool, mut ask: Option<Ask>, may_bridge: bool) {
    let Ok(read) = stream.try_clone() else { return };
    let mut reader = BufReader::new(read);
    let mut out = stream;
    let mut bridge_identity: Option<olo_armada_proto::UserIdentity> = None;
    let mut first_line = true;
    let cached_cred = peer_cred(&out);
    let mut awaiting: Option<(crate::db::NoticeBatch<'_>, Instant)> = None;
    loop {
        // A bridge can accept the local write after its app has gone.
        // Wait only for clients that explicitly request a receipt. A
        // timeout or disconnect releases the reservation for a retry.
        let line = if let Some((_, deadline)) = &awaiting {
            let Ok(previous) = out.read_timeout() else { break };
            let line = read_line_by(&mut reader, 16 * 1024, *deadline);
            if out.set_read_timeout(previous).is_err() {
                break;
            }
            line
        } else {
            read_line_bounded(&mut reader, MAX_REQUEST_LINE)
        };
        let Some(line) = line else { break };
        let text = String::from_utf8_lossy(&line);
        let trimmed = text.trim();
        if awaiting.is_some() && !trimmed.starts_with('{') {
            break;
        }
        if trimmed.is_empty() {
            continue;
        }
        let is_first_line = first_line;
        first_line = false;
        // (An ask whose asker has gone before it was read is not acted on. One made as the
        // daemon handed itself over waits on the people's socket for the next build, which
        // reads it once its state is taken up; where that took longer than its asker waits
        // (the app 30 s), the asker was told it failed, and it isn't done after all.)
        if people && gone(&out) {
            tracing::info!("an ask on the people's socket whose asker had gone before it was read: not acted on");
            break;
        }
        if let Some(ask) = ask.as_mut() {
            ask.busy();
        }
        // Persistent bridge RPC mode: accept a single `BRIDGE_RPC <UserIdentity>` handshake
        // strictly on the first line from a trusted non-agent operator peer of the same UID,
        // then serve raw JSON-line RPC envelopes stamped with that verified identity while
        // refusing any further protocol-upgrade headers.
        if bridge_identity.is_none()
            && let Some(rest) = trimmed.strip_prefix(olo_armada_proto::bridge::BRIDGE_RPC_HEADER).and_then(|s| s.strip_prefix(' '))
        {
            let allowed = is_first_line && people && matches!(principal, Principal::Operator) && may_bridge && peer_of_mine(&out).is_some();
            let parsed = if allowed { serde_json::from_str::<olo_armada_proto::UserIdentity>(rest).ok().filter(validate_bridge_identity) } else { None };
            if let Some(ident) = parsed {
                if out.write_all(b"OK\n").is_err() || out.flush().is_err() {
                    return;
                }
                bridge_identity = Some(ident);
                // Mark idle immediately so a quiet persistent bridge never blocks hot-upgrade.
                if let Some(ask) = ask.as_mut() {
                    ask.idle();
                }
                continue;
            }
            let refused = RpcReply::err(0, "forbidden", "BRIDGE_RPC refused");
            if let Ok(mut json) = serde_json::to_string(&refused) {
                json.push('\n');
                let _ = out.write_all(json.as_bytes());
                let _ = out.flush();
            }
            return;
        }
        if bridge_identity.is_none() {
            // (Anything but a request is something that lasts, or nothing: not counted from now.)
            if !trimmed.starts_with('{') {
                drop(ask.take());
            }
            if let Some(revision) = trimmed.strip_prefix("MCP_PIPE ") {
                if !people && olo_armada_proto::is_full_id(revision) {
                    let caller = CallerContext { principal, ..Default::default() };
                    let _ = engine.mcp_pipe(caller, revision, reader, out);
                }
                return;
            }
            if let Some(header) = trimmed.strip_prefix(olo_armada_proto::helm_preview::HELM_PREVIEW_HEADER).and_then(|rest| rest.strip_prefix(' ')) {
                if people
                    && matches!(principal, Principal::Operator)
                    && let Ok(user) = serde_json::from_str(header)
                {
                    // The first Watch may already be buffered behind the header.
                    engine.preview_socket(user, reader);
                }
                return;
            }
            if let Some(header) = trimmed.strip_prefix(olo_armada_proto::helm::HEADER).and_then(|rest| rest.strip_prefix(' ')) {
                if people && matches!(principal, Principal::Operator) && reader.buffer().is_empty() {
                    engine.serve_helm(header, out);
                }
                return;
            }
            if people && trimmed == "SUBSCRIBE_PUSH" {
                engine.serve_push_stream(out);
                return;
            }
            // (A person watching an agent's screen: the helper's command run in its run, on
            // this connection. Asked once, with nothing sent after it until it is answered.)
            let once = trimmed.strip_prefix(SCREEN_ONCE_HEADER).and_then(|rest| rest.strip_prefix(' '));
            if let Some(asked) = once.or_else(|| trimmed.strip_prefix(SCREEN_HEADER).and_then(|rest| rest.strip_prefix(' '))) {
                if people && reader.buffer().is_empty() {
                    engine.screen_relay(asked, out, once.is_some());
                }
                return;
            }
            // (A slot's places or a lock, held for as long as this connection is open; a job's
            // log, read or followed: `holds`.)
            if let Some(said) = trimmed.strip_prefix(olo_armada_proto::holds::HOLD_HEADER).and_then(|rest| rest.strip_prefix(' ')) {
                crate::holds::serve_hold(engine, said, out, &principal);
                return;
            }
            if let Some(said) = trimmed.strip_prefix(olo_armada_proto::job_log::JOB_LOG_HEADER).and_then(|rest| rest.strip_prefix(' ')) {
                crate::holds::serve_log(engine, said, out, &principal);
                return;
            }
            // (A file's bytes, one way or the other: `files`.)
            if let Some(header) = trimmed.strip_prefix(olo_armada_proto::files::FILES_HEADER).and_then(|rest| rest.strip_prefix(' ')) {
                crate::engine::files::serve(engine, header, reader, out, &principal, people);
                return;
            }
            // (A person's app here: who is here while it is open, pushes as a push stream's.
            // An agent's socket opens none: an agent asks who is here, `oa who`.)
            if let Some(header) = trimmed.strip_prefix(olo_armada_proto::presence::PRESENT_HEADER).filter(|rest| rest.is_empty() || rest.starts_with(' ')) {
                if people {
                    engine.serve_presence(header.trim_start(), reader, out);
                } else {
                    let refused = RpcReply::err(0, "forbidden", "a presence channel is a person’s alone: an agent asks who is here with `oa who`");
                    let _ = serde_json::to_string(&refused).map(|json| out.write_all(format!("{json}\n").as_bytes()));
                }
                return;
            }
            if let Some(line) = trimmed.strip_prefix(olo_armada_proto::account_login::HEADER).and_then(|s| s.strip_prefix(' ')) {
                if people && matches!(principal, Principal::Operator) && peer_of_mine(&out).is_some() {
                    engine.private_login(line, reader, out);
                }
                return;
            }
            if let Some(header) = trimmed.strip_prefix("PORT ") {
                if people && matches!(principal, Principal::Operator) {
                    engine.serve_port(header, reader, out);
                } else {
                    let _ = out.write_all(b"ERR Only a person's app may open a port.\n");
                }
                return;
            }
            // (A person's file manager over the host's home: `home_files`.)
            if let Some(header) = trimmed.strip_prefix(olo_armada_proto::folders::FOLDERS_HEADER).and_then(|rest| rest.strip_prefix(' ')) {
                crate::engine::home_files::serve(engine, header, reader, out, &principal, people);
                return;
            }
            if let Some(writer) = trimmed.strip_prefix(olo_armada_proto::keys::KEYS_HEADER).and_then(|rest| rest.strip_prefix(' ')) {
                if people && olo_armada_proto::keys::writer_ok(writer) {
                    engine.keys.serve(writer, out, reader);
                }
                return;
            }
        } else if !trimmed.starts_with('{') {
            let reply = RpcReply::err(0, "invalid_json", "malformed RPC envelope: expected JSON object");
            if let Ok(mut json) = serde_json::to_string(&reply) {
                json.push('\n');
                let written = out.write_all(json.as_bytes()).is_ok();
                engine.request_answered(written);
                if let Some(ask) = ask.as_mut() {
                    ask.idle();
                }
                if !written {
                    break;
                }
            }
            continue;
        }
        // Parse the RPC envelope and its `"wire"` level in a single JSON pass.
        let mut notices = None;
        let mut require_receipt = false;
        let reply = match RpcEnvelope::from_line(trimmed) {
            Ok((mut env, wire)) => {
                if waits(&env.request)
                    && let Some(ask) = ask.as_mut()
                {
                    ask.idle();
                }
                // (The process asking for a slot, known by its pidfd: its place given back
                // once it has ended, whether it was waiting or holding. And the process a
                // hook's report came from: whose it is, its harness's own or another
                // program's in its run, `follow`. And one waiting, whose wait ends with it,
                // taking nothing.)
                // (Its pid and user too, which every kernel says: a hook's sender where the
                // kernel gives no pidfd, before Linux 6.5.)
                let asker = match &env.request {
                    olo_armada_proto::Request::VaultSign { .. } => {
                        let Ok(socket) = out.try_clone() else { return };
                        Some(olo_armada_proto::Asker(Arc::new(socket.into())))
                    }
                    olo_armada_proto::Request::SlotAcquire { .. } | olo_armada_proto::Request::AgentHook { .. } | olo_armada_proto::Request::Wait { .. } => peer_pidfd(&out),
                    _ => None,
                };
                if let Some(ident) = &bridge_identity {
                    env.caller.user = Some(ident.clone());
                }
                env.caller = CallerContext {
                    principal: principal.clone(),
                    wire: Some(wire),
                    asker,
                    peer_pid: cached_cred.map(|c| c.0),
                    peer_uid: cached_cred.map(|c| c.1),
                    verified_from_socket: cached_cred.is_some(),
                    ..env.caller
                };
                if let Some((batch, _)) = awaiting.take() {
                    let Some(user) = env.caller.user.as_ref() else { break };
                    if !matches!(env.request, olo_armada_proto::Request::DaemonStatus) || !env.caller.notice_receipt.as_ref().is_some_and(|ids| batch.received_by(&user.handle, ids)) {
                        break;
                    }
                    if let Err(error) = batch.delivered() {
                        tracing::warn!(%error, "could not record the app’s notification receipt");
                        break;
                    }
                } else if let Some(ids) = &env.caller.notice_receipt {
                    // An acknowledgment that reached a replacement socket
                    // cannot apply to another user's batch or a later page.
                    if !people || !ids.is_empty() || !matches!(env.request, olo_armada_proto::Request::Hello { .. }) {
                        break;
                    }
                    require_receipt = true;
                }
                if matches!(env.request, olo_armada_proto::Request::Hello { .. } | olo_armada_proto::Request::NotificationsDrain { .. }) {
                    notices = Some((engine.db.notice_batch(), Instant::now() + env.request.answered_within()));
                }
                engine.handle_for_reply(env, notices.as_mut().map(|(batch, _)| batch)).for_wire(wire)
            }
            Err(e) => RpcReply::err(0, "invalid_json", format!("malformed RPC envelope: {e}")),
        };
        let Ok(mut json) = serde_json::to_string(&reply) else {
            drop(notices);
            engine.request_answered(false);
            if let Some(ask) = ask.as_mut() {
                ask.idle();
            }
            continue;
        };
        json.push('\n');
        let written = match notices {
            Some((batch, deadline)) => write_notices(&mut out, json.as_bytes(), &reply, batch, deadline, require_receipt.then_some(&mut awaiting)),
            None => out.write_all(json.as_bytes()).is_ok(),
        };
        // (What a hook's answer handed over is given once it is written, and put back where
        // it wasn't: a hook past its time has gone, its words never read.)
        engine.request_answered(written);
        if let Some(ask) = ask.as_mut() {
            ask.idle();
        }
        if !written {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_armada_proto::Request;

    #[test]
    fn a_supervisor_drops_a_late_request_without_losing_the_next_one() {
        let (our_end, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut reader = BufReader::new(peer.try_clone().unwrap());
        let mut request = || {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            serde_json::from_str::<SuperviseAsk>(&line).unwrap()
        };
        let mut answer = |id| writeln!(peer, "{}", serde_json::to_string(&SuperviseAnswer { id, ..Default::default() }).unwrap()).unwrap();
        let supervisor = Supervisor::new(our_end).unwrap();
        let run = |name: &str| supervisor.run(&[name.to_string()], &[], None, Duration::from_secs(4));
        std::thread::scope(|scope| {
            let first = scope.spawn(|| run("first"));
            let ask = request();
            assert_eq!(ask.argv, ["first"]);
            let (done, result) = std::sync::mpsc::channel();
            let sup = &supervisor;
            scope.spawn(move || {
                let _ = done.send(sup.run(&["late".into()], &[], None, Duration::from_millis(100)));
            });
            let late = result.recv_timeout(Duration::from_secs(2));
            answer(ask.id);
            first.join().unwrap().unwrap();
            let next = scope.spawn(|| run("next"));
            let ask = request();
            answer(ask.id);
            assert_eq!(ask.argv, ["next"], "an expired command still ran");
            next.join().unwrap().unwrap();
            assert!(late.expect("a short request waited for an earlier command").is_err());
        });
    }

    #[test]
    fn a_supervisor_stops_sending_when_the_command_expires() {
        let (our_end, mut peer) = UnixStream::pair().unwrap();
        socket2::SockRef::from(&our_end).set_send_buffer_size(4096).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let sup = Supervisor::new(our_end).unwrap();
        let (done, result) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let _ = done.send(sup.run(&["type".into()], &[], Some(&"x".repeat(512 * 1024)), Duration::from_millis(250)));
            });
            let mut part = [0; 4096];
            peer.read_exact(&mut part).unwrap();
            // Accept another piece every 50 ms. Progress must not buy another timeout.
            let until = Instant::now() + Duration::from_secs(2);
            let sent = loop {
                if let Ok(sent) = result.recv_timeout(Duration::from_millis(50)) {
                    break Some(sent);
                }
                if Instant::now() >= until {
                    break None;
                }
                if !matches!(peer.read(&mut part), Ok(1..)) {
                    break result.recv_timeout(Duration::from_secs(1)).ok();
                }
            };
            drop(peer);
            assert!(sent.expect("blocked writing the rest of the request").is_err());
        });
    }

    #[test]
    fn dropping_the_engine_stops_both_agent_listeners() {
        let dir = crate::engine::tests::short_test_dir("listeners");
        let run = dir.join("run");
        make_private_dir(&run).unwrap();
        let engine = ArmadaEngine::open_in(dir.join("state"), dir.join("armadad.sock"), dir.join("home"), "olo-agent-armada".into(), run).unwrap();
        let endpoint = engine.endpoints.open(&engine, "site", "qa", "test-agent", false).unwrap();
        let sockets = [endpoint.daemon_socket(), endpoint.keys_socket()];
        let run = Arc::downgrade(&endpoint);
        drop(endpoint);
        drop(engine);

        // A watcher can be finishing a request when the test lets go.
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while run.strong_count() != 0 && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(2));
        }
        for socket in sockets {
            assert!(UnixStream::connect(&socket).is_err(), "{} still accepts new clients after its engine is gone", socket.display());
        }
        assert!(run.upgrade().is_none(), "an agent listener still holds the run");
    }

    #[test]
    fn account_screen_watch_requires_a_private_runtime_and_a_safe_child() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let runtime = tempfile::tempdir().unwrap();
        std::fs::set_permissions(runtime.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let dir = runtime.path().join(SCREENS_DIR);
        assert_eq!(account_screens_to_watch(runtime.path()), Some(dir.clone()));

        for mode in [0o755, 0o775, 0o757] {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(account_screens_to_watch(runtime.path()).is_some(), mode == 0o755, "{mode:o}");
        }

        let target = runtime.path().join("target");
        std::fs::rename(&dir, &target).unwrap();
        symlink(&target, &dir).unwrap();
        assert!(account_screens_to_watch(runtime.path()).is_none());

        std::fs::remove_file(&dir).unwrap();
        std::fs::set_permissions(runtime.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(account_screens_to_watch(runtime.path()).is_none());
        assert!(!dir.exists());
    }

    #[test]
    fn issue209_account_screen_watch_does_not_shadow_a_legacy_directory() {
        use std::os::unix::fs::PermissionsExt as _;
        let runtime = tempfile::tempdir().unwrap();
        std::fs::set_permissions(runtime.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let legacy = runtime.path().join("tabula-screens");
        std::fs::create_dir(&legacy).unwrap();
        std::fs::set_permissions(&legacy, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(account_screens_to_watch(runtime.path()), Some(legacy.clone()));
        assert!(!runtime.path().join("olo-screens").exists());
        std::fs::set_permissions(&legacy, std::fs::Permissions::from_mode(0o775)).unwrap();
        assert!(account_screens_to_watch(runtime.path()).is_none());
        assert!(!runtime.path().join("olo-screens").exists());
    }

    /// A bridge can read the daemon's entire reply and then lose the
    /// connection to the app. Only a receipt on that stream completes it.
    #[test]
    fn a_bridge_cannot_consume_notices_the_app_never_received() {
        use olo_armada_proto::{AuthLevel, PROTOCOL_VERSION, ResponseData, UserIdentity};

        let dir = crate::engine::tests::short_test_dir("notice-bridge");
        let run = dir.join("run");
        make_private_dir(&run).unwrap();
        let engine = ArmadaEngine::open_in(dir.join("state"), dir.join("daemon.sock"), dir.join("home"), "olo-agent-armada".into(), run).unwrap();
        let asks = Arc::new(Asks::default());
        let first = engine.db.queue_notification("dana", "site", None, "Site", "First", false).unwrap();
        let other = engine.db.queue_notification("sam", "site", None, "Site", "Other", false).unwrap();
        let last = engine.db.queue_notification("dana", "site", None, "Site", "Last", false).unwrap();
        let visit = |receipt: Option<Vec<u64>>| {
            let (mut bridge, daemon) = UnixStream::pair().unwrap();
            for end in [&bridge, &daemon] {
                end.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                end.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
            }
            std::thread::scope(|s| {
                let engine = &engine;
                let ask = asks.ask();
                s.spawn(move || serve_peoples_with_bridge(engine, daemon, ask, true));
                let auth_level = AuthLevel::ClaimedHandle { handle: "dana".into(), email: String::new() };
                let user = UserIdentity { handle: "dana".into(), email: String::new(), display_name: "Dana".into(), auth_level };
                writeln!(bridge, "BRIDGE_RPC {}", serde_json::to_string(&user).unwrap()).unwrap();
                let mut reader = BufReader::new(bridge.try_clone().unwrap());
                assert_eq!(read_line_bounded(&mut reader, 1024).as_deref(), Some(b"OK".as_slice()));
                let packet = |id: u64, request: Request, ids: Vec<u64>| serde_json::json!({"id":id,"request":request,"wire":olo_armada_proto::WIRE_LEVEL,"caller":{"user":user,"notice_receipt":ids}});
                let hello = Request::Hello { protocol_version: PROTOCOL_VERSION, client_name: "olo-armada".into(), user: user.clone() };
                writeln!(bridge, "{}", packet(1, hello, Vec::new())).unwrap();
                let reply: RpcReply = serde_json::from_slice(&read_line_bounded(&mut reader, 512 * 1024).expect("Hello")).unwrap();
                let Some(ResponseData::Hello { queued_notifications, .. }) = reply.data else { panic!("expected Hello") };
                if let Some(ids) = receipt {
                    writeln!(bridge, "{}", packet(2, Request::DaemonStatus, ids)).unwrap();
                    let _ = read_line_bounded(&mut reader, 512 * 1024);
                }
                bridge.shutdown(std::net::Shutdown::Both).unwrap();
                queued_notifications
            })
        };
        let expected = [first.clone(), last.clone()];
        assert_eq!(visit(None), expected);
        assert_eq!(visit(Some(vec![first.id, other.id])), expected);
        assert_eq!(visit(Some(vec![first.id, last.id])), expected);
        assert!(visit(None).is_empty());
        assert_eq!(engine.db.drain_notifications("sam").unwrap(), [other]);
    }

    #[test]
    fn a_failed_hello_write_keeps_each_users_own_notices() {
        notice_after_failed_write(false);
    }

    #[test]
    fn a_failed_explicit_drain_write_keeps_each_users_own_notices() {
        notice_after_failed_write(true);
    }

    fn notice_after_failed_write(explicit: bool) {
        use olo_armada_proto::{AuthLevel, PROTOCOL_VERSION, ResponseData, UserIdentity};

        let dir = crate::engine::tests::short_test_dir("notices");
        let run = dir.join("run");
        make_private_dir(&run).unwrap();
        let engine = ArmadaEngine::open_in(dir.join("state"), dir.join("daemon.sock"), dir.join("home"), "olo-agent-armada".into(), run).unwrap();
        let asks = Arc::new(Asks::default());
        let queue = |who: &str, words: &str| engine.db.queue_notification(who, "site", Some("lead"), "Site", words, false).unwrap();
        let receive = |who: &str, lose_reply: bool| {
            let user = UserIdentity { handle: who.into(), email: String::new(), display_name: who.into(), auth_level: AuthLevel::LocalPeer { uid: 1000 } };
            let caller = CallerContext { user: Some(user.clone()), ..CallerContext::operator() };
            let request = if explicit { Request::NotificationsDrain { user_handle: who.into() } } else { Request::Hello { protocol_version: PROTOCOL_VERSION, client_name: "test".into(), user } };
            let (mut app, daemon) = UnixStream::pair().unwrap();
            for socket in [&app, &daemon] {
                socket.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            }
            writeln!(app, "{}", serde_json::to_string(&RpcEnvelope { id: 1, caller, request }).unwrap()).unwrap();
            // Keep the request leg open. The daemon accepts this request but
            // cannot deliver its answer to a reader that has already left.
            app.shutdown(if lose_reply { std::net::Shutdown::Read } else { std::net::Shutdown::Write }).unwrap();
            serve_peoples(&engine, daemon, asks.ask());
            assert!(asks.none());
            if lose_reply {
                return Vec::new();
            }
            let line = read_line_bounded(&mut BufReader::new(app), 512 * 1024).expect("daemon reply");
            let reply: RpcReply = serde_json::from_slice(&line).unwrap();
            assert!(reply.ok, "{reply:?}");
            match reply.data {
                Some(ResponseData::Hello { queued_notifications, .. }) if !explicit => queued_notifications,
                Some(ResponseData::Notifications(items)) if explicit => items,
                other => panic!("unexpected reply {other:?}"),
            }
        };

        let earlier = queue("dana", "already shown");
        assert_eq!(receive("dana", false), [earlier]);
        let first = queue("dana", "one");
        let other = queue("sam", "separate");
        let second = queue("dana", "two");
        receive("dana", true);
        let later = queue("dana", "after the failed write");
        assert_eq!(receive("sam", false), [other]);
        assert_eq!(receive("dana", false), [first, second, later]);
        assert!(receive("dana", false).is_empty());
        assert!(receive("sam", false).is_empty());
    }

    #[test]
    fn a_failed_partial_reply_keeps_its_notices_when_a_second_reader_finishes_first() {
        hold_first_notice(false);
    }

    #[test]
    fn a_failed_notice_timeout_releases_the_batch_and_restores_the_shorter_timeout() {
        hold_first_notice(true);
    }

    fn hold_first_notice(stall: bool) {
        use olo_armada_proto::{AuthLevel, PROTOCOL_VERSION, ResponseData, UserIdentity};

        let dir = crate::engine::tests::short_test_dir("notice-pages");
        let run = dir.join("run");
        make_private_dir(&run).unwrap();
        let engine = ArmadaEngine::open_in(dir.join("state"), dir.join("daemon.sock"), dir.join("home"), "olo-agent-armada".into(), run).unwrap();
        let asks = Arc::new(Asks::default());
        let open = |hello: bool| {
            let (mut app, daemon) = UnixStream::pair().unwrap();
            socket2::SockRef::from(&daemon).set_send_buffer_size(8192).unwrap();
            for socket in [&app, &daemon] {
                socket.set_write_timeout(Some(Duration::from_secs(15))).unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
            }
            if stall && hello {
                daemon.set_write_timeout(Some(Duration::from_millis(250))).unwrap();
            }
            let prior = daemon.write_timeout().unwrap();
            let watch = daemon.try_clone().unwrap();
            let user = UserIdentity { handle: "dana".into(), email: String::new(), display_name: "Dana".into(), auth_level: AuthLevel::LocalPeer { uid: 1000 } };
            let caller = CallerContext { user: Some(user.clone()), ..CallerContext::operator() };
            let request = if hello { Request::Hello { protocol_version: PROTOCOL_VERSION, client_name: "test".into(), user } } else { Request::NotificationsDrain { user_handle: "dana".into() } };
            writeln!(app, "{}", serde_json::to_string(&RpcEnvelope { id: 1, caller, request }).unwrap()).unwrap();
            app.shutdown(std::net::Shutdown::Write).unwrap();
            let (engine, ask) = (engine.clone(), asks.ask());
            let (done, finished) = std::sync::mpsc::channel();
            let served = std::thread::spawn(move || {
                serve_peoples(&engine, daemon, ask);
                done.send(watch.write_timeout().unwrap()).unwrap();
            });
            (app, move || {
                let restored = finished.recv_timeout(Duration::from_secs(15)).expect("the reserved reply finished by its deadline");
                served.join().unwrap();
                assert_eq!(restored, prior, "the next request inherited a notice write timeout");
            })
        };
        let receive = || {
            let (app, finish) = open(false);
            let line = read_line_bounded(&mut BufReader::new(app), 512 * 1024).expect("another reader can receive a page");
            finish();
            let reply: RpcReply = serde_json::from_slice(&line).unwrap();
            assert!(reply.ok, "{reply:?}");
            let Some(ResponseData::Notifications(items)) = reply.data else { panic!("expected notices") };
            items
        };

        let put = |body: &str| engine.db.queue_notification("dana", "site", None, "Site", body, false).unwrap();
        let old = put(&"x".repeat(128 * 1024));
        let (mut app, first) = open(true);
        // Reading a byte proves the first reply is on its way. The rest
        // cannot fit in the socket, so a second client can finish first.
        app.read_exact(&mut [0]).unwrap();
        if !stall {
            let newer = put("newer");
            assert_eq!(receive(), [newer]);
            assert!(receive().is_empty());
            let (_, expired, _) = engine.db.purge_retention("site", i64::MAX).unwrap();
            app.shutdown(std::net::Shutdown::Read).unwrap();
            first();
            assert_eq!(expired, 1, "only the delivered notice can expire");
        } else {
            // Keep the reader open and leave the rest of the reply unread.
            first();
        }
        let retried = receive();
        assert_eq!(retried.iter().map(|n| n.id).collect::<Vec<_>>(), [old.id]);
        assert_eq!(retried[0].body.len(), old.body.len());
        assert!(receive().is_empty());
        assert!(asks.none());
    }

    /// An ask made as the daemon handed itself over waits on the people's socket for the
    /// next build: one whose asker gave up on it meanwhile, and was told it failed, isn't
    /// carried out when it is read. One whose asker has only stopped saying (a bridge's
    /// half-close as its input ends) is, and answered.
    #[test]
    fn an_ask_whose_asker_has_gone_before_it_is_read_is_not_acted_on() {
        let dir = crate::engine::tests::short_test_dir("eg");
        let run = dir.join("run");
        std::os::unix::fs::DirBuilderExt::mode(std::fs::DirBuilder::new().recursive(true), 0o700).create(&run).unwrap();
        let eng = ArmadaEngine::open_in(dir.join("state"), dir.join("armadad.sock"), dir.join("home"), "olo-agent-armada".into(), run).unwrap();
        let asks = Arc::new(Asks::default());
        let sized = |name: &str| {
            let env = RpcEnvelope { id: 1, caller: CallerContext::operator(), request: Request::SlotConfigure { name: name.into(), capacity: 2 } };
            format!("{}\n", serde_json::to_string(&env).unwrap())
        };
        let made = |name: &str| eng.jobs.list_slots().iter().any(|slot| slot.name == name);

        let (asker, daemon) = UnixStream::pair().unwrap();
        (&asker).write_all(sized("gone").as_bytes()).unwrap();
        drop(asker);
        // (Gone once every copy of it is closed: a program another test starts holds one from
        // its fork to its exec. Read before then, its asker was there still and its ask was
        // carried out: 1 suite in 180 at a load of 140.)
        let mut end = libc::pollfd { fd: daemon.as_raw_fd(), events: 0, revents: 0 };
        // SAFETY: one pollfd of a descriptor `daemon` holds open.
        let hung_up = unsafe { libc::poll(&mut end, 1, 10_000) } == 1 && end.revents & libc::POLLHUP != 0;
        assert!(hung_up, "its asker's close never came");
        serve_peoples(&eng, daemon, asks.ask());
        assert!(!made("gone"), "an ask carried out whose asker had gone before it was read");
        assert!(asks.none());

        let (asker, daemon) = UnixStream::pair().unwrap();
        (&asker).write_all(sized("said").as_bytes()).unwrap();
        asker.shutdown(std::net::Shutdown::Write).unwrap();
        serve_peoples(&eng, daemon, asks.ask());
        let mut answer = String::new();
        BufReader::new(&asker).read_line(&mut answer).unwrap();
        assert!(serde_json::from_str::<RpcReply>(&answer).unwrap().ok, "{answer}");
        assert!(made("said"), "an ask not carried out whose asker had only stopped saying");
        assert!(asks.none());
    }
}
