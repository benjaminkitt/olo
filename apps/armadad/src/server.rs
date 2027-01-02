//! Local Unix-socket JSON-lines server & client for `olo-armadad` + `oa` CLI,
//! plus `SIGURG` hot-upgrade FD handoff handling.

use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use olo_armada_core::ArmadaEngine;
use olo_armada_proto::{CallerContext, ENV_SOCK, RpcEnvelope, RpcReply, SOCKET_NAME, ServerPush};
use olo_armada_pty::pty::write_handoff_file;

static RELOAD_REQUESTED: AtomicBool = AtomicBool::new(false);

/// The pipe the signal's handler writes to, to wake the thread that tells the main one.
static RELOAD_PIPE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

extern "C" fn handle_sigurg(_sig: libc::c_int) {
    RELOAD_REQUESTED.store(true, Ordering::SeqCst);
    let fd = RELOAD_PIPE.load(Ordering::SeqCst);
    if fd >= 0 {
        // SAFETY: write(2) is async-signal-safe; the pipe's end is never closed while the
        // daemon runs, and it doesn't block (a full pipe has a waking pending already). The
        // interrupted code's errno is put back.
        unsafe {
            let errno = *libc::__errno_location();
            libc::write(fd, b"r".as_ptr().cast(), 1);
            *libc::__errno_location() = errno;
        }
    }
}

/// The self-pipe a reload's signal wakes the daemon through: its reading end.
fn reload_pipe() -> Result<std::fs::File, String> {
    use std::os::fd::FromRawFd as _;
    let mut ends = [0 as libc::c_int; 2];
    // SAFETY: pipe2 fills the two descriptors; each is owned from here (the reading end by
    // the file returned, the writing end by the handler for as long as the daemon runs).
    unsafe {
        if libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
            return Err(format!("pipe: {}", std::io::Error::last_os_error()));
        }
        let flags = libc::fcntl(ends[1], libc::F_GETFL);
        libc::fcntl(ends[1], libc::F_SETFL, flags | libc::O_NONBLOCK);
        RELOAD_PIPE.store(ends[1], Ordering::SeqCst);
        Ok(std::fs::File::from_raw_fd(ends[0]))
    }
}

/// Default state directory for `olo-armadad` under `$HOME/.local/state/olo-armada`.
pub fn default_state_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("OLO_ARMADA_STATE_DIR")
        && !d.is_empty()
    {
        return PathBuf::from(d);
    }
    // (No HOME: a path nothing is at. The daemon refuses to start without one, saying so,
    // and a client finds no daemon there.)
    let home = std::env::var_os("HOME").map(PathBuf::from).filter(|h| h.is_absolute()).unwrap_or_else(|| "/nonexistent".into());
    home.join(".local/state/olo-armada")
}

/// Default Unix socket path (`$OLO_ARMADA_SOCK` or `$STATE_DIR/armadad.sock`).
pub fn default_socket_path() -> PathBuf {
    if let Some(s) = std::env::var_os(ENV_SOCK)
        && !s.is_empty()
    {
        return PathBuf::from(s);
    }
    default_state_dir().join(SOCKET_NAME)
}

const JOB_SOCKET_ADVICE: &str = "Background jobs do not inherit the agent’s OLO_ARMADA_SOCK. Run `oa` from the agent’s terminal.";

/// An agent's process may have lost its socket or started without one.
/// With no explicit state folder, refuse locally instead of asking the
/// operator socket. A named state folder still selects its own daemon.
pub fn client_socket_path() -> Result<PathBuf, String> {
    let set = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
    if !set(ENV_SOCK) && !set("OLO_ARMADA_STATE_DIR") && (set(olo_armada_proto::ENV_AGENT) || set(olo_armada_proto::ENV_TREE)) {
        let who = [olo_armada_proto::ENV_TREE, olo_armada_proto::ENV_AGENT].iter().filter_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty())).collect::<Vec<_>>().join("/");
        return Err(format!("This process has no socket for agent `{who}`. `oa` will not use the operator socket. {JOB_SOCKET_ADVICE}"));
    }
    Ok(default_socket_path())
}

/// Why `oa` couldn't reach the daemon at `sock_path` (`e`), in words. In an agent's process
/// asking on its own socket (`OLO_ARMADA_SOCK`), what it means for the agent: its socket
/// gone (its run's folder removed) or not answered, it can't reach the daemon till it is
/// started again, and a person is to be told; never another socket to try (the daemon
/// answers an agent only on its own, and the people's would refuse it).
pub fn connect_failed(sock_path: &Path, e: &std::io::Error) -> String {
    let set = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
    let own = std::env::var_os(ENV_SOCK).is_some_and(|s| Path::new(&s) == sock_path);
    if own && (set(olo_armada_proto::ENV_AGENT) || set(olo_armada_proto::ENV_TREE)) {
        let what = match e.kind() {
            std::io::ErrorKind::NotFound => "is gone: its run's sockets were removed",
            std::io::ErrorKind::ConnectionRefused => "doesn't answer: nothing listens on it now (the daemon stopped, or its sockets were replaced)",
            _ => "can't be reached",
        };
        return format!(
            "this agent's own socket to the daemon ({}) {what} ({e}). Until it is started again it can't reach the daemon: no `oa` (messages, slots, the board, files) and no SSH agent. Tell a person, in your answer, that it must be started again. Don't look for another socket: the daemon answers an agent on its own alone",
            sock_path.display()
        );
    }
    format!("cannot connect to `olo-armadad` at {}: {e}", sock_path.display())
}

/// Send one RPC request over the local Unix socket and read its reply.
pub fn unix_rpc(sock_path: &Path, env: &RpcEnvelope) -> Result<RpcReply, String> {
    unix_rpc_at(sock_path, env, olo_armada_proto::WIRE_LEVEL)
}

/// [`unix_rpc`] for a reader of wire `level`: a bridge's for its client, as the client said it.
/// Its answer waited for as long as the request may take (`oa wait`'s time).
pub fn unix_rpc_at(sock_path: &Path, env: &RpcEnvelope, level: u32) -> Result<RpcReply, String> {
    unix_rpc_default(sock_path, env, level, env.request.answered_within())
}

fn unix_rpc_default(sock_path: &Path, env: &RpcEnvelope, level: u32, ordinary: Duration) -> Result<RpcReply, String> {
    // A confirmed prune can spend much longer removing the agent's
    // files than listing them. Only its reply gets the longer wait.
    let cleanup = matches!(&env.request, olo_armada_proto::Request::AgentPrune { agent_id: Some(id), .. } if !id.is_empty());
    let extra = if cleanup { Duration::from_secs(olo_armada_proto::holds::HOLD_WAIT_DEFAULT_SECS) } else { Duration::ZERO };
    unix_rpc_wait(sock_path, env, level, ordinary, extra).map_err(RpcFailure::message)
}

/// [`unix_rpc_at`], its reply waited for as long as `wait` (a slot asked for, which the
/// daemon may take an hour to give).
pub fn unix_rpc_within(sock_path: &Path, env: &RpcEnvelope, level: u32, wait: Duration) -> Result<RpcReply, String> {
    unix_rpc_tracked(sock_path, env, level, wait).map_err(RpcFailure::message)
}

pub(crate) enum RpcFailure {
    BeforeRequest(String),
    AfterRequest(String),
}

impl RpcFailure {
    fn message(self) -> String {
        match self {
            Self::BeforeRequest(message) | Self::AfterRequest(message) => message,
        }
    }
}

pub(crate) fn unix_rpc_tracked(sock_path: &Path, env: &RpcEnvelope, level: u32, wait: Duration) -> Result<RpcReply, RpcFailure> {
    unix_rpc_wait(sock_path, env, level, wait, Duration::ZERO)
}

fn unix_rpc_wait(sock_path: &Path, env: &RpcEnvelope, level: u32, wait: Duration, extra_reply: Duration) -> Result<RpcReply, RpcFailure> {
    use crate::stdio_bridge::{connect_unix_by_deadline, read_line_by_deadline, write_all_by_deadline};
    let before = |e: std::io::Error| RpcFailure::BeforeRequest(e.to_string());
    let after = |e: std::io::Error| RpcFailure::AfterRequest(e.to_string());
    let deadline = Instant::now() + wait;
    let mut stream = connect_unix_by_deadline(sock_path, deadline).map_err(|e| RpcFailure::BeforeRequest(connect_failed(sock_path, &e)))?;
    let mut line = env.line_at(level).map_err(|e| RpcFailure::BeforeRequest(e.to_string()))?;
    // The daemon reads a complete line. After the terminating newline has
    // been sent, the request may act even if we never get a reply.
    line.push('\n');
    write_all_by_deadline(&mut stream, line.as_bytes(), deadline).map_err(before)?;
    let mut reader = BufReader::new(stream);
    let mut reply_line = String::new();
    read_line_by_deadline(&mut reader, &mut reply_line, deadline + extra_reply).map_err(after)?;
    serde_json::from_str(&reply_line).map_err(|e| RpcFailure::AfterRequest(format!("invalid reply from daemon: {e}")))
}

#[cfg(test)]
mod prune_reply_tests {
    use super::*;
    use olo_armada_proto::{Request, ResponseData, WIRE_LEVEL};

    #[test]
    fn only_a_confirmed_prune_gets_longer_to_finish_after_the_request_is_sent() {
        let dir = crate::test_dir::TestDir::new("prune-wait");
        let prune = |agent_id| Request::AgentPrune { tree_id: "site".into(), handle: "worker".into(), agent_id };
        let plan = Request::AgentPruneWhat { tree_id: "site".into(), handle: "worker".into() };
        for (n, request) in [plan, prune(None), prune(Some("agent-id".into()))].into_iter().enumerate() {
            let sock = dir.join(format!("{n}.sock"));
            let listener = UnixListener::bind(&sock).unwrap();
            listener.set_nonblocking(true).unwrap();
            let peer = std::thread::spawn(move || {
                let end = Instant::now() + Duration::from_secs(5);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < end => std::thread::sleep(Duration::from_millis(5)),
                        Err(e) => panic!("no prune request arrived: {e}"),
                    }
                };
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                let request: RpcEnvelope = serde_json::from_str(&line).unwrap();
                std::thread::sleep(Duration::from_millis(400));
                let answer = RpcReply::ok(request.id, ResponseData::Ok);
                let _ = writeln!(stream, "{}", serde_json::to_string(&answer).unwrap());
            });
            let env = RpcEnvelope { id: 5, caller: CallerContext::operator(), request };
            let got = unix_rpc_default(&sock, &env, WIRE_LEVEL, Duration::from_millis(200));
            peer.join().unwrap();
            assert_eq!(got.is_ok_and(|reply| reply.ok), n == 2, "{:?}", env.request);
        }
    }
}

/// This build's word that it takes the people's socket open from the build before it
/// ([`olo_armada_proto::handover`]): in a section of its executable of its own, where that
/// build reads it before it executes this one. (Kept by the linker as the daemon names it
/// at its start; the build script of the daemon the app carries fails where it isn't there.)
#[used]
#[unsafe(link_section = ".olo.handover")]
static TAKES_PEOPLES_SOCKET: [u8; olo_armada_proto::handover::TAKES_PEOPLES_SOCKET.len()] = *olo_armada_proto::handover::TAKES_PEOPLES_SOCKET;

#[used]
#[unsafe(link_section = ".olo.handover.failed")]
static TAKES_FAILED_TERMINALS: [u8; olo_armada_proto::handover::TAKES_FAILED_TERMINALS.len()] = *olo_armada_proto::handover::TAKES_FAILED_TERMINALS;

/// This build's word that it takes the jobs' terminals from the build before it, as
/// [`TAKES_PEOPLES_SOCKET`] is kept (ARMADA-HOST-8 B-2).
#[used]
#[unsafe(link_section = ".olo.handover.jobs")]
static TAKES_JOB_TERMINALS: [u8; olo_armada_proto::handover::TAKES_JOB_TERMINALS.len()] = *olo_armada_proto::handover::TAKES_JOB_TERMINALS;

#[used]
#[unsafe(link_section = ".olo.handover.state")]
static TAKES_STATE_LOCK: [u8; olo_armada_proto::handover::TAKES_STATE_LOCK.len()] = *olo_armada_proto::handover::TAKES_STATE_LOCK;

#[used]
#[unsafe(link_section = ".olo.account.runs")]
static ACCOUNT_RUNS: [u8; olo_armada_proto::handover::ACCOUNT_RUNS.len()] = if ArmadaEngine::TAKES_ACCOUNT_RUNS {
    *olo_armada_proto::handover::ACCOUNT_RUNS
} else {
    [0; olo_armada_proto::handover::ACCOUNT_RUNS.len()]
};

#[used]
#[unsafe(link_section = ".olo.account.unsettled")]
static TAKES_UNSETTLED_RUNS: [u8; olo_armada_proto::handover::TAKES_UNSETTLED_RUNS.len()] = *olo_armada_proto::handover::TAKES_UNSETTLED_RUNS;

#[used]
#[unsafe(link_section = ".olo.accounts")]
static ACCOUNTS: [u8; olo_armada_proto::handover::ACCOUNT_DAEMON.len()] = *olo_armada_proto::handover::ACCOUNT_DAEMON;

/// The most the daemon waits, handing itself to its next build, for what the people's socket
/// has in service to be answered ([`olo_armada_core::endpoints::Asks`]). What isn't answered
/// by then is cut, as all of it was before.
const ANSWERED_WITHIN: Duration = Duration::from_secs(2);

/// The most the daemon waits, before it hands itself to its next build, for the jobs' steps
/// under way to end ([`olo_armada_core::jobs::UpdateHold`]): a start's two saves, or an end's
/// save and its process waited for, each a write or two to the database; and for the watch's
/// tells of agents' ends under way ([`ArmadaEngine::hold_end_tells`]). The people's socket
/// answers meanwhile. A job's step not done by then is said in its project's events, and left
/// as its record says: nothing of it lost, nor run twice.
const STEPS_WITHIN: Duration = Duration::from_secs(10);

/// The people's socket, and the thread that takes its connections, which can stop and go
/// on again: stopped as the daemon hands itself to a build that takes the socket open, what
/// comes meanwhile waits on the socket for that build.
struct People {
    listener: UnixListener,
    /// The file at the socket's path that is this listener's, as it was bound or taken: the
    /// socket is handed over only while the path is that file still.
    file: Option<crate::handoff::FileId>,
    /// What wakes the taking thread (an `eventfd`).
    wake: OwnedFd,
    taking: Mutex<Taking>,
    changed: Condvar,
    /// What it has in service.
    asks: Arc<olo_armada_core::endpoints::Asks>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Taking {
    Yes,
    /// Asked to stop: it stops at its next wake.
    Stop,
    Stopped,
}

impl People {
    fn new(listener: UnixListener, file: Option<crate::handoff::FileId>) -> std::io::Result<Arc<People>> {
        // (Never waited in on a connection that went before it was taken: the stop is heard.)
        listener.set_nonblocking(true)?;
        // SAFETY: a new eventfd; the descriptor is ours.
        let wake = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if wake < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: just made, and no one else's.
        let wake = unsafe { OwnedFd::from_raw_fd(wake) };
        Ok(Arc::new(People { listener, file, wake, taking: Mutex::new(Taking::Yes), changed: Condvar::new(), asks: Arc::default() }))
    }

    /// Takes connections, each served on a thread of its own and counted in service from
    /// now; asleep in between, and while stopped.
    fn take(&self, engine: &Arc<ArmadaEngine>) {
        loop {
            let mut fds = [libc::pollfd { fd: self.listener.as_raw_fd(), events: libc::POLLIN, revents: 0 }, libc::pollfd { fd: self.wake.as_raw_fd(), events: libc::POLLIN, revents: 0 }];
            // SAFETY: two pollfds of ours, for descriptors that live as long as `self`.
            if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() != std::io::ErrorKind::Interrupted {
                    tracing::warn!("the people's socket: {e}");
                    std::thread::sleep(Duration::from_millis(50));
                }
                continue;
            }
            if fds[1].revents != 0 {
                let mut count = [0u8; 8];
                // SAFETY: an eventfd's count read into 8 bytes of ours.
                unsafe { libc::read(self.wake.as_raw_fd(), count.as_mut_ptr().cast(), count.len()) };
                let mut taking = self.taking.lock().unwrap_or_else(|e| e.into_inner());
                if *taking == Taking::Stop {
                    *taking = Taking::Stopped;
                    self.changed.notify_all();
                    while *taking == Taking::Stopped {
                        taking = self.changed.wait(taking).unwrap_or_else(|e| e.into_inner());
                    }
                }
                continue;
            }
            match self.listener.accept() {
                Ok((stream, _)) => {
                    let ask = self.asks.ask();
                    let engine = engine.clone();
                    std::thread::Builder::new().name("armadad-conn".into()).spawn(move || handle_unix_client(engine, stream, ask)).ok();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => {
                    tracing::warn!("accept error: {e}");
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }

    /// Stops taking connections: whether it has (within a second; else it goes on as it was).
    fn stop(&self) -> bool {
        let mut taking = self.taking.lock().unwrap_or_else(|e| e.into_inner());
        *taking = Taking::Stop;
        let one = 1u64.to_ne_bytes();
        // SAFETY: 8 bytes of ours added to an eventfd's count.
        unsafe { libc::write(self.wake.as_raw_fd(), one.as_ptr().cast(), one.len()) };
        let (mut taking, _) = self.changed.wait_timeout_while(taking, Duration::from_secs(1), |t| *t == Taking::Stop).unwrap_or_else(|e| e.into_inner());
        if *taking == Taking::Stopped {
            return true;
        }
        // (Its wake left counted: read at its next wake, where it finds itself asked to take,
        // and goes on.)
        *taking = Taking::Yes;
        false
    }

    /// Takes connections again (the hand-over didn't happen).
    fn go_on(&self) {
        *self.taking.lock().unwrap_or_else(|e| e.into_inner()) = Taking::Yes;
        self.changed.notify_all();
    }

    /// Waits for what it has in service to be answered, starting what that asks to be
    /// started meanwhile: within [`ANSWERED_WITHIN`], asleep while it waits. Whether all was.
    fn answer_what_is_taken(&self, engine: &Arc<ArmadaEngine>) -> bool {
        let by = Instant::now() + ANSWERED_WITHIN;
        let waking = Arc::downgrade(engine);
        self.asks.wake_when_none(Box::new(move || {
            if let Some(engine) = waking.upgrade() {
                engine.ptys.wake_forker();
            }
        }));
        while !self.asks.none() {
            let left = by.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            engine.ptys.serve_spawns_within(left);
        }
        self.asks.stop_waking();
        self.asks.none()
    }
}

/// Waits for the jobs' steps under way to end ([`olo_armada_core::jobs::UpdateHold`]), and
/// the watch's tells of agents' ends, starting what is asked to be started meanwhile: within
/// [`STEPS_WITHIN`], asleep while it waits. Whether all did.
fn steps_ended(engine: &Arc<ArmadaEngine>, jobs: &olo_armada_core::jobs::UpdateHold, ends: &olo_armada_core::engine::EndTellsHold) -> bool {
    let by = Instant::now() + STEPS_WITHIN;
    while jobs.under_way() > 0 || ends.under_way() > 0 {
        let left = by.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        engine.ptys.serve_spawns_within(left);
    }
    jobs.under_way() == 0 && ends.under_way() == 0
}

/// Where this executable is installed, for re-executing the build that replaced it: once the
/// file a process runs from is renamed over, the kernel calls it "… (deleted)", and executing
/// that name fails, so an upgraded daemon never took its new build up.
fn installed_path(exe: PathBuf) -> PathBuf {
    match exe.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(path) => PathBuf::from(path),
        None => exe,
    }
}

/// Only a socket left by this account can be retired on a fresh start.
fn operator_socket(path: &Path) -> Result<Option<(u64, u64)>, String> {
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_socket() && m.uid() == uid => Ok(Some((m.dev(), m.ino()))),
        Ok(_) => Err(format!("{} is already in use. Choose a different path for --sock.", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot check the socket {}: {e}", path.display())),
    }
}

/// Linux derives the socket file's permissions from the unbound
/// socket. Set them before publishing its name, without changing the
/// file mask of the daemon's other threads. Handover checks this path.
fn bind_operator_socket(path: &Path) -> std::io::Result<UnixListener> {
    use rustix::net::{self, AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
    use std::io::{Error, ErrorKind};
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};

    let address = SocketAddrUnix::new(path)?;
    let fd = net::socket_with(AddressFamily::UNIX, SocketType::STREAM, SocketFlags::CLOEXEC, None)?;
    let file = std::fs::File::from(fd);
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    let socket = OwnedFd::from(file);
    net::bind(&socket, &address)?;
    let file = std::fs::symlink_metadata(path)?;
    if !file.file_type().is_socket() || file.mode() & 0o777 != 0o600 {
        return Err(Error::new(ErrorKind::PermissionDenied, "could not make the daemon socket private"));
    }
    net::listen(&socket, libc::SOMAXCONN)?;
    Ok(UnixListener::from(socket))
}

/// Run the persistent `olo-armadad` Unix socket server with `SIGURG` hot-upgrade handoff.
pub fn run_daemon(state_dir: PathBuf, sock_path: PathBuf) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};

    // (Its home holds its state and the account's temporary folder: a daemon without one
    // stops, saying so, rather than keep either where another account reaches.)
    let home = std::env::var_os("HOME").map(PathBuf::from).filter(|h| h.is_absolute()).ok_or_else(|| "HOME isn’t set (or isn’t a path from /): olo-armadad keeps its state and the account’s temporary folder (~/tmp) in the account’s home, so it needs HOME".to_owned())?;
    let user = std::env::var("USER").unwrap_or_else(|_| olo_armada_proto::DEFAULT_HOST_USER.into());
    // (Said with the folder's name: "io error: Permission denied" in a journal names nothing to mend.)
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&state_dir).map_err(|e| format!("cannot create its state folder {}: {e}", state_dir.display()))?;
    // An alias may lead to the same state folder. Check its owner before
    // opening the lock or taking anything from an earlier build.
    let state = std::fs::metadata(&state_dir).map_err(|e| format!("cannot inspect its state folder {}: {e}", state_dir.display()))?;
    // SAFETY: geteuid has no preconditions.
    if state.uid() != unsafe { libc::geteuid() } {
        return Err(format!("the state folder {} belongs to another account", state_dir.display()));
    }
    if state.mode() & 0o200 == 0 {
        return Err(format!("the state folder {} is read-only", state_dir.display()));
    }
    // (No other process of the account's, an agent's among them, reads this process's memory
    // or its descriptors (`ptrace`, `/proc/PID/mem` and `fd`): the vault's secrets are in it.)
    // SAFETY: a plain prctl of this process.
    unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };

    // This build's words, named where the linker keeps them ([`TAKES_PEOPLES_SOCKET`],
    // [`TAKES_JOB_TERMINALS`]).
    std::hint::black_box(&TAKES_STATE_LOCK);
    std::hint::black_box(&ACCOUNTS);
    std::hint::black_box(&ACCOUNT_RUNS);
    std::hint::black_box(&TAKES_UNSETTLED_RUNS);
    std::hint::black_box(&TAKES_FAILED_TERMINALS);
    std::hint::black_box(&TAKES_PEOPLES_SOCKET);
    std::hint::black_box(&TAKES_JOB_TERMINALS);
    // Named as it is however it was started. (Executed from its descriptor, as a build
    // handing itself over executes the next, a kernel without "exec: fix up /proc/pid/comm
    // in the execveat(AT_EMPTY_PATH) case" (6.14; 6.12 has it from 6.12.14, so every Debian
    // 13) names a program by that descriptor's number: `ps` would show "9" for the daemon,
    // and `pgrep olo-armadad` find none.)
    // SAFETY: a name of fewer than 16 bytes, ended by a zero, for this thread, the process's
    // first (run_daemon is called on it), whose name is the process's.
    unsafe { libc::prctl(libc::PR_SET_NAME, c"olo-armadad".as_ptr(), 0, 0, 0) };
    // What the build before handed over (an update in place), and what it said in this
    // process's environment, read and taken out of it before any thread runs (the engine
    // starts some): the folder its agents' sockets are in believed only where its plan is
    // this start's. (Believed first, a folder named by a service's environment at a cold
    // start had its folders taken for runs, and those not running removed.)
    let token = crate::handoff::given_token();
    let plan = crate::handoff::start_plan(&state_dir, token.as_deref());
    let owner = crate::handoff::lock_state(&state_dir, plan.as_ref())?;
    // (The people's socket, where the build before kept it listening for this one: its
    // asks made meanwhile wait on it.)
    let handed = match crate::handoff::peoples_socket(plan, &sock_path) {
        Some(Ok(listener)) => Some(listener),
        Some(Err(why)) => {
            tracing::warn!(socket = %sock_path.display(), "the people's socket the build before handed over isn't taken ({why}): bound again here");
            None
        }
        None => None,
    };
    // (Another daemon of this account's running: nothing here is touched, its agents'
    // folders and what a build handed it least of all. A build updating in place finds no
    // listener but the one it was handed: one of a build that kept its own closed as it
    // executed.)
    let mut stale_socket = None;
    if handed.is_none() {
        let existing = operator_socket(&sock_path)?;
        // A full listener still belongs to another process. Only a missing
        // socket or one with no listener is available for a fresh start.
        match crate::stdio_bridge::connect_unix_by_deadline(&sock_path, Instant::now() + Duration::from_secs(1)) {
            Ok(_) => return Err(format!("olo-armadad is already listening at {}", sock_path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => stale_socket = existing,
            Err(e) => return Err(format!("cannot check the socket {}: {e}", sock_path.display())),
        }
    }
    let handed_root = std::env::var_os(olo_armada_core::screens::AGENTS_ROOT_ENV).filter(|v| !v.is_empty()).map(PathBuf::from);
    // SAFETY: at the daemon's start, before any thread reads the environment.
    unsafe { std::env::remove_var(olo_armada_core::screens::AGENTS_ROOT_ENV) };
    // (The account's temporary folder, `~/tmp` (or the one a test's daemon is given): this
    // process's own, and so that of everything it starts that doesn't have one of its own.)
    let temp = olo_armada_core::temp::AccountTemp::for_daemon(&home, &state_dir);
    for (k, v) in temp.account_env() {
        // SAFETY: at the daemon's start, before any thread reads the environment.
        unsafe { std::env::set_var(k, v) };
    }
    if let Some(why) = temp.refused() {
        tracing::warn!(folder = %temp.root().display(), "the account's temporary folder isn't used: {why}");
    }
    let handoff_path = state_dir.join("handoff.json");
    let transfer = crate::handoff::take_terminals(&handoff_path, token.is_none());
    let taken = crate::handoff::take(&state_dir, transfer, token);
    // (The account's own daemon asks the account's Token Manager; one with its state elsewhere
    // (a test's, a lint's, a live run's) asks none, unless one is named for it: its agents
    // and requests never reached the account's pool through it.)
    let pool = olo_armada_core::pool::PoolAt::for_daemon(&home, &state_dir);
    tracing::info!(?pool, "Token Manager it asks");
    // (Its state folder as it was given, not from `/`: skill rows, Codex's links and Claude's
    // bundles hold paths in it, compared as words. What an agent is given is made whole where
    // it is made: `Endpoints::new`, `ArmadaEngine::rules_folder`.)
    let engine = ArmadaEngine::open(state_dir.clone(), sock_path.clone(), home.clone(), user, handed_root.as_deref().filter(|_| taken.arrival == crate::handoff::Arrival::Compatible), temp, pool)
        .map_err(|e| format!("cannot open its state in {}: {e}", state_dir.display()))?;
    // (Every run starts under this program as its init, which ends all of it with it and is
    // how the daemon knows whose a process is: a daemon that can't name its own program
    // starts none, saying why, rather than runs nothing ends that count as a person's.)
    let exe = std::env::current_exe().map(installed_path).map_err(|e| format!("cannot find its own program, which every agent's run starts under: {e}"))?;
    engine.set_agent_init(exe);
    engine.jobs.keep_by_retention();

    // (Its socket may be anywhere: another account is kept out by its mode and the uid
    // asked on it, and an agent's process by whose it is (`Whose`). Where it was had to be
    // a folder every agent's sandbox hid, while there were sandboxes.)

    if !taken.terminals.is_empty() {
        engine.take_up_turns(&taken.terminals, taken.codex_turns, taken.agy_turns, taken.pi_turns);
        // SAFETY: entries came from our previous process right before exec.
        let adopted = unsafe { engine.adopt_handoff(&taken.terminals) };
        engine.take_up_submissions(taken.codex_submissions);
        tracing::info!(adopted, "adopted inherited PTYs after SIGURG hot-upgrade");
    }
    // (The jobs' terminals, into the job runner's own table, before it takes up its jobs:
    // each waited for by its terminal, its log kept on.)
    if !taken.jobs.is_empty() {
        // SAFETY: as the terminals above: from our previous process, named by its plan.
        let adopted = unsafe { engine.jobs.adopt_terminals(taken.jobs) };
        tracing::info!(adopted, "took up the jobs' terminals handed over");
    }
    // This thread, the daemon's first, forks every agent's process and is the one that
    // re-executes for an update (`PtyManager::fork_on_this_thread` has why: forked by the
    // thread serving a client, an agent was killed as that client left). It sleeps until
    // there is one to start or a reload is asked for: nothing here polls.
    engine.ptys.fork_on_this_thread();

    // Do this before adopting even the first listening socket. A job
    // can ask for a new launch as soon as that socket starts serving.
    // SAFETY: only a plan authenticated by take can supply inherited streams.
    unsafe { engine.take_account_runs(taken.account_runs, &taken.endpoints) };

    // A job can ask on its agent's socket as soon as we adopt the listener.
    engine.jobs.adopt_agent_children(taken.agent_children);
    let mut adopted = Vec::new();
    for h in &taken.endpoints {
        // SAFETY: the descriptors were this process's before its exec, named by the plan
        // only the build it executed is given.
        let ep = unsafe { engine.endpoints.adopt(&engine, h) };
        if let Some(ep) = ep {
            adopted.push(ep);
        } else {
            // (Its terminal ended with them: running on, it looked alive with sockets no one
            // answered, and its keys asked nobody.)
            if let Some(sess) = engine.ptys.get(&h.tree_id, &h.handle).filter(|s| olo_armada_pty::pty::same_run(s.run, h.spawn)) {
                engine.ptys.remove_this(&h.tree_id, &h.handle, &sess.pty_id);
                sess.terminate(Duration::from_millis(500));
            }
            tracing::warn!(agent = %h.handle, "an agent's sockets couldn't be taken up: it was ended, to be started again");
        }
    }
    // (Each looked at as it is now: a run whose sockets' folder went while no daemon
    // watched (a login's runtime folder, with its last login) is made again where it can
    // be, and else cut off, its people told once; the daemon runs on either way.)
    engine.sockets_changed(&adopted);
    // (Run folders of agents that ended with a daemon that didn't hand them over.)
    let stale = engine.endpoints.remove_stale();
    if stale > 0 {
        tracing::info!(stale, "removed the run folders of agents that ended with the daemon before");
    }
    // (What a build from before started: ended, once; and whenever one handed over, put
    // back for a while, its jobs as well as its terminals.)
    crate::handoff::sweep_legacy(&engine, taken.arrival);
    // (The account's own daemon's to do: its own state folder, the default. A daemon on a
    // state of its own, a test's or the live suite's, leaves the account's `~/.ssh` as it
    // is: the live suite's read-only HOME found one trying, 2026-12-08.)
    if state_dir == home.join(".local/state/olo-armada") {
        crate::handoff::remove_old_keys_link(&home);
    }
    // Reconcile any persisted agents whose terminal did not survive a crash/restart.
    engine.reconcile_after_adopt();
    // (Files left half written as the daemon before ended, and what is older than its tree
    // keeps: on a thread of its own, holding nothing up.)
    {
        let engine = engine.clone();
        let _ = std::thread::Builder::new().name("files-sweep".into()).spawn(move || olo_armada_core::engine::files::sweep_at_start(&engine));
    }
    // (What is old in the temporary folder: looked for now, on a thread of its own, and
    // again as agents end, at most once an hour.)
    engine.clean_temp_if_due();

    let listener = match handed {
        Some(listener) => {
            tracing::info!(socket = %sock_path.display(), "took the people's socket open from the build before: asks made as it handed over waited for this one");
            UnixListener::from(listener)
        }
        None => {
            if let Some(parent) = sock_path.parent() {
                // A custom socket may share a folder with other programs.
                std::fs::DirBuilder::new().recursive(true).mode(0o700).create(parent).map_err(|e| e.to_string())?;
            }
            // Leave anything that arrived while loading the state in place.
            if stale_socket.is_some() && operator_socket(&sock_path)? == stale_socket {
                std::fs::remove_file(&sock_path).map_err(|e| format!("cannot remove the old socket {}: {e}", sock_path.display()))?;
            }
            bind_operator_socket(&sock_path).map_err(|e| format!("bind {}: {e}", sock_path.display()))?
        }
    };
    // (Which file the path is now: this listener's, bound or taken just now.)
    let people = People::new(listener, crate::handoff::file_id(&sock_path)).map_err(|e| format!("the people's socket {}: {e}", sock_path.display()))?;

    // Arm SIGURG for zero-drop hot-upgrade FD handoff: its handler writes to a pipe, and
    // the thread reading it wakes this one.
    let mut reloads = reload_pipe()?;
    let waking = engine.clone();
    std::thread::Builder::new()
        .name("armadad-reload".into())
        .spawn(move || {
            use std::io::Read as _;
            let mut asked = [0u8; 16];
            loop {
                match reloads.read(&mut asked) {
                    Ok(0) => break,
                    Ok(_) => waking.ptys.wake_forker(),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        })
        .map_err(|e| format!("cannot start a thread: {e}"))?;
    unsafe {
        libc::signal(libc::SIGURG, handle_sigurg as *const () as libc::sighandler_t);
    }

    // (Presses an older daemon kept on items since acted on, ended before any app lists
    // them.)
    engine.take_up_acted();
    let (taking, accepting) = (people.clone(), engine.clone());
    std::thread::Builder::new().name("armadad-accept".into()).spawn(move || taking.take(&accepting)).map_err(|e| format!("cannot start a thread: {e}"))?;

    tracing::info!(socket = %sock_path.display(), state = %state_dir.display(), "olo-armadad listening");
    // (What the daemon before this one left, its jobs and what was held as it went, taken up
    // now that this one answers: a holder's 30 s to ask again counted from here, not from a
    // start that may be slow.)
    engine.jobs.take_up();
    // (The pins' sources: each runs when its time comes.)
    engine.take_up_sources();
    engine.take_up_waits();
    // (An older database's history read for Activity, once after an update: begun now that
    // the daemon answers, a step at a time.)
    engine.start_activity_read();
    // (Keep installed host pieces in step with a release daemon on a background worker, after
    // the daemon already answers connections.)
    engine.start_host_sync();
    engine.start_elevation();
    // (Token Manager answers only the daemon that listens at this socket, and may be slow or
    // away: what an account change or the last runs left to do is taken up on a thread of its own.)
    {
        let engine = engine.clone();
        let _ = std::thread::Builder::new().name("accounts".into()).spawn(move || engine.take_up_accounts());
    }

    loop {
        engine.ptys.serve_spawns();
        if let Some(_permit) = engine.replace_after_login(RELOAD_REQUESTED.swap(false, Ordering::SeqCst)) {
            let status = engine.handle(RpcEnvelope { id: 0, caller: CallerContext::operator(), request: olo_armada_proto::Request::DaemonStatus });
            let held = match status.data {
                Some(olo_armada_proto::ResponseData::DaemonStatus(st)) => st.upgrade_hold_until.is_some_and(|until| until > olo_armada_proto::now_ms()),
                _ => false,
            };
            if held {
                tracing::warn!("SIGURG ignored: daemon upgrade hold is active");
            } else if let Ok(exe) = std::env::current_exe().map(installed_path) {
                let asked = Instant::now();
                // (The next build, read once: one that says it takes the people's socket is
                // handed it listening, what it has in service answered first and nothing
                // taken meanwhile; any other binds its own, as every build did, and asks
                // made till it has are refused.)
                let next = crate::handoff::Next::open(&exe);
                let Ok((_lock, required)) = engine.replacement_lock() else {
                    tracing::warn!("Account Pool ownership cannot be checked. Keeping the running daemon.");
                    continue;
                };
                if required && !next.as_ref().is_some_and(|n| n.takes_accounts()) {
                    tracing::warn!("Account Pool needs a compatible daemon. Keeping the running daemon.");
                    continue;
                }
                if required && ArmadaEngine::TAKES_ACCOUNT_RUNS && !next.as_ref().is_some_and(|n| n.takes_account_runs()) {
                    tracing::warn!("The next daemon cannot take managed runs. Keeping the running daemon.");
                    continue;
                }
                // (Only while its path is the socket's file still: one bound there since by
                // another program, the next build binds its own, and asks whether another
                // daemon answers there first.)
                let own = people.file.is_some_and(|file| crate::handoff::file_id(&sock_path) == Some(file));
                // (The jobs held: no job's step begins from now, and those under way are
                // waited for while the people's socket still answers (a job asked meanwhile is
                // answered and saved, still to start, and the next build starts it). Each
                // job's record says where its process is as the exec comes: an exec between a
                // start's two saves left a job running with no process the next build could
                // wait for, and its process nobody's.)
                // Leave exits for the successor unless an accepted start
                // needs the same terminal slot before the handoff.
                let ends = engine.hold_end_tells();
                let jobs = engine.jobs.hold_for_update({
                    let waking = Arc::downgrade(&engine);
                    Arc::new(move || {
                        if let Some(engine) = waking.upgrade() {
                            engine.ptys.wake_forker();
                        }
                    })
                });
                if !steps_ended(&engine, &jobs, &ends) {
                    if ends.under_way() != 0 {
                        ends.retry_when_ready(|| RELOAD_REQUESTED.store(true, Ordering::SeqCst));
                        tracing::warn!("An exit report is still in progress after {} s. Deferring the update.", STEPS_WITHIN.as_secs());
                        continue;
                    }
                    tracing::warn!("The update will continue without {} job steps still running after {} s.", jobs.under_way(), STEPS_WITHIN.as_secs());
                    jobs.went_on_without(STEPS_WITHIN);
                }
                let stepped = asked.elapsed();
                let handing = next.as_ref().is_some_and(|n| n.takes_peoples_socket) && own && people.stop();
                if handing && !people.answer_what_is_taken(&engine) {
                    tracing::warn!("what the people's socket had in service wasn't all answered within {} s: what wasn't is cut", ANSWERED_WITHIN.as_secs());
                }
                if !ends.finish_starts() {
                    ends.retry_when_ready(|| RELOAD_REQUESTED.store(true, Ordering::SeqCst));
                    tracing::info!("Deferring the update until pending starts and exit reports finish.");
                    if handing {
                        people.go_on();
                    }
                    continue;
                }
                // (Each terminal started for another thread in its table first: one forked and
                // answered but not yet put there was left out, closed with the exec, and its
                // run hung up. Nothing is started meanwhile: this is the thread that starts.)
                if !engine.ptys.wait_tabled(Duration::from_secs(2)) {
                    tracing::warn!("a terminal just started wasn't in its table within 2 s: it isn't handed over, and its run is hung up as this build goes");
                }
                // (The jobs' terminals to a build that says it takes them, with the agents',
                // in one bound; to any other (a downgrade), none: each closes as this one
                // executes it, its job hung up, and that build takes its end up by its pid and
                // tells it. Handed to it, a job read by nobody stopped once its terminal's
                // buffer filled, its end never told.)
                let state_fd = next.as_ref().filter(|n| n.takes_state_lock()).map(|_| owner.as_raw_fd());
                let takes_jobs = next.as_ref().is_some_and(|n| n.takes_job_terminals);
                let terminals = engine.ptys.handoff_sessions(takes_jobs);
                let waking = Arc::downgrade(&engine);
                let Some((mut entries, job_entries)) = terminals.prepare_or_retry(&state_dir, move || {
                    if let Some(engine) = waking.upgrade() {
                        RELOAD_REQUESTED.store(true, Ordering::SeqCst);
                        engine.ptys.wake_forker();
                    }
                }) else {
                    if handing {
                        people.go_on();
                    }
                    tracing::info!("Deferring the update until the terminals finish writing accepted input.");
                    continue;
                };
                let kept = if next.as_ref().is_some_and(|n| n.takes_failed_terminals()) { terminals.prepare_failed_terminals(&mut entries) } else { Vec::new() };
                let jobs_path = state_dir.join(crate::handoff::JOBS_FILE);
                let job_entries = if takes_jobs {
                    job_entries
                } else {
                    let jobs = engine.ptys.job_all();
                    for sess in &jobs {
                        if let Some(job) = &sess.job {
                            job.flush();
                        }
                    }
                    if !jobs.is_empty() {
                        tracing::warn!(jobs = jobs.len(), "the build to be executed takes up no job's terminal (an older one): each job on a terminal is hung up as it goes");
                    }
                    Vec::new()
                };
                let takes_unsettled = next.as_ref().is_some_and(|n| n.takes_unsettled_runs());
                // (The terminals file, and the jobs' where any, before the plan, which names them.)
                let token = engine.hold_account_runs(required, &entries, takes_unsettled).map_err(std::io::Error::other).and_then(|runs| {
                    write_handoff_file(&handoff_path, &entries)?;
                    let jobs = if job_entries.is_empty() {
                        None
                    } else {
                        crate::handoff::write_jobs_file(&jobs_path, &job_entries)?;
                        Some(jobs_path.as_path())
                    };
                    let people_handed = people.file.filter(|_| handing).map(|file| (people.listener.as_raw_fd(), file));
                    let token = crate::handoff::write(&state_dir, &engine, &handoff_path, people_handed, state_fd, jobs, runs.as_ref().map(|guard| guard.plan()))?;
                    Ok((token, runs))
                });
                let mut host_sync_paused = false;
                if ends.runs_changed() {
                    // Drop the account hold before undo. A discarded plan
                    // must leave the desktop channels and host sync alone.
                    drop(token);
                } else if let Ok((token, runs)) = token {
                    // (Stop any background host-piece catch-up cleanly before exec.)
                    engine.stop_host_sync();
                    host_sync_paused = true;
                    // (The people's keys channels are opened again to the next build.)
                    engine.keys.close_all();
                    // (Pins' changes counted and not yet written, written now: nothing of
                    // them is held across.)
                    engine.write_counted_pin_changes();
                    // (And what people typed at jobs' terminals, recorded a burst at a time.)
                    engine.record_typing_now();
                    // (Agents' board items taken off and held a moment, put in their queues:
                    // the next build gives them.)
                    engine.tell_dismissals_held();
                    // (A job's process that ended while the steps were held, its end saved as
                    // its own (an agent's is its own code, not the exec's); and what the next
                    // build is to wait for named to it, so nothing is left a zombie of it.)
                    jobs.last_look();
                    jobs.hand_over_children(engine.source_runs());
                    // (The socket stays where it is, listening: handed over, or found
                    // answering nobody by the build that takes over, which binds its own;
                    // and if there is no taking over, this daemon is still the one answering.
                    // Removed first, as it was, a failed exec left a daemon nobody could
                    // reach.)
                    let mut env = vec![(crate::handoff::token_env(), std::ffi::OsString::from(token))];
                    // (And the folder this one chose for its agents' sockets: chosen again, an
                    // account's linger turned on since moved it, and the next build took up
                    // none of them.)
                    if let Ok(root) = engine.endpoints.root() {
                        env.push((olo_armada_core::screens::AGENTS_ROOT_ENV, root.as_os_str().to_owned()));
                    }
                    if handing {
                        olo_armada_pty::set_cloexec(people.listener.as_raw_fd(), false);
                    }
                    tracing::info!(
                        "handing itself to its next build {} ms after it was asked to, {} ms of them waiting for the jobs' steps under way",
                        asked.elapsed().as_millis(),
                        stepped.as_millis()
                    );
                    if let Some(fd) = state_fd {
                        olo_armada_pty::set_cloexec(fd, false);
                    }
                    for screen in &kept {
                        olo_armada_pty::set_cloexec(screen.as_raw_fd(), false);
                    }
                    // (From the very file that said it takes what is handed to it.)
                    let exec = || {
                        ends.exec_if_current(|| match &next {
                            Some(next) => next.exec(required || handing || state_fd.is_some() || !job_entries.is_empty() || !kept.is_empty(), &env),
                            None => crate::handoff::exec_by_path(&exe, &env),
                        })
                        .unwrap_or_else(|| std::io::Error::other("a run changed during the update"))
                    };
                    let err = match runs {
                        Some(guard) => guard.exec(exec),
                        None => exec(),
                    };
                    if handing {
                        olo_armada_pty::set_cloexec(people.listener.as_raw_fd(), true);
                    }
                    if let Some(fd) = state_fd {
                        olo_armada_pty::set_cloexec(fd, true);
                    }
                    if !ends.runs_changed() {
                        tracing::error!("could not re-execute {} for the upgrade: {err}; carrying on as the build that was running", exe.display());
                    }
                } else if let Err(why) = token {
                    tracing::warn!(%why, "The daemon could not prepare the update. Keeping the running daemon.");
                }
                // (Not handed over after all: the terminals and sockets are this one's again,
                // and neither file is left for a start to come.)
                drop(kept);
                let _ = std::fs::remove_file(&handoff_path);
                crate::handoff::undo(&state_dir, &engine);
                terminals.resume(&entries, &job_entries);
                if ends.runs_changed() {
                    ends.retry_when_ready(|| RELOAD_REQUESTED.store(true, Ordering::SeqCst));
                    tracing::info!("A run changed during the update. Preparing a new handoff once it finishes.");
                }
                if handing {
                    people.go_on();
                }
                // (The jobs' steps go on, and the watch's tells.)
                drop(jobs);
                drop(ends);
                if host_sync_paused {
                    engine.resume_host_sync_after_handoff();
                }
            }
        }
    }
}

/// A connection to the daemon's own socket, the people's: each request a person's, a push
/// stream or their app's keys channel opened on it instead. The account's alone; and an
/// agent's process is refused, in words (a person's terminal is a person's): an agent's
/// `oa` uses its own socket, and one that lost it (a script that cleared its environment)
/// would otherwise act as a person without a word. A check against mistakes, not a wall.
fn handle_unix_client(engine: Arc<ArmadaEngine>, stream: UnixStream, ask: olo_armada_core::endpoints::Ask) {
    let Some(pid) = olo_armada_core::endpoints::peer_of_mine(&stream) else { return };
    let whose = engine.whose(pid);
    if !whose.is_a_persons() {
        let why = match whose {
            olo_armada_core::endpoints::Whose::Gone => format!(
                "this is the daemon’s own socket, the people’s, and the process that asked ({pid}) is nobody’s: gone, of a run that has ended, or where the daemon can’t see it (another PID namespace)"
            ),
            olo_armada_core::endpoints::Whose::Job { tree_id, handle } => {
                format!("{} ({pid}) belongs to a job for agent `{tree_id}/{handle}` and cannot use the operator socket. {JOB_SOCKET_ADVICE}", olo_armada_pty::tree::name_of(pid))
            }
            _ => format!(
                "this is the daemon’s own socket, the people’s, and {} ({pid}) is {}, an agent’s: an agent’s `oa` uses the agent’s own socket (`$OLO_ARMADA_SOCK`), which this process’s environment has lost",
                olo_armada_pty::tree::name_of(pid),
                whose.said()
            ),
        };
        tracing::warn!("refused: {why}");
        olo_armada_core::endpoints::serve_refused(&engine, stream, &why);
        return;
    }
    let may_bridge = matches!(whose, olo_armada_core::endpoints::Whose::Other);
    olo_armada_core::endpoints::serve_peoples_with_bridge(&engine, stream, ask, may_bridge);
}

/// Helper to subscribe to push events from a running local `olo-armadad`.
pub fn unix_subscribe_push(sock_path: &Path) -> Result<impl Iterator<Item = ServerPush>, String> {
    let mut stream = UnixStream::connect(sock_path).map_err(|e| connect_failed(sock_path, &e))?;
    stream.write_all(b"SUBSCRIBE_PUSH\n").map_err(|e| e.to_string())?;
    stream.flush().map_err(|e| e.to_string())?;
    let reader = BufReader::new(stream);
    Ok(reader.lines().filter_map(|l| l.ok().and_then(|s| serde_json::from_str::<ServerPush>(&s).ok())))
}
