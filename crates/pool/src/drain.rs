//! Upgrading the pool without cutting anyone off. When a new olo-pool is
//! installed, the app starts a copy of the new version beside the running
//! one, handing it the listening sockets (`for_a_copy`): the copy answers
//! every new request at once while this one, retired (`retire`), stops
//! accepting, lets the requests under way run to their end (streams too),
//! closes its connections as they fall idle, and then goes (olo-pool's
//! `ui::hand_over`). Both alive at once, sign-ins are renewed under the
//! store's lock and read again first (`overlapping`). If no copy can be
//! started, the old way: new connections wait in the kernel's queue (as
//! if the pool were only slow to answer) until nothing is under way, then
//! the process becomes the new version (the kit re-executes it) with the
//! sockets handed over (`hand_over`). A tunnel (a host the pool doesn't
//! look into) counts as under way while bytes cross it. Waiting has a
//! limit (`MAX_DRAIN`, or `MAX_RETIRED` for a retired copy) except while a Codex response is in flight.

use olo_sync::Mutex;
use std::{
    collections::VecDeque,
    io::{self, Write as _},
    os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd},
    os::unix::net::UnixStream,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use serde_json::{Value, json};

/// The environment variable the listening sockets are handed over in:
/// `PORT=FD`, comma separated.
pub const LISTENERS_ENV: &str = "OLO_POOL_LISTENERS";

/// A tunnel with nothing crossing it for this long isn't under way.
const TUNNEL_IDLE: Duration = Duration::from_secs(10);
/// The longest an upgrade waits for what is under way.
const MAX_DRAIN: Duration = Duration::from_secs(10 * 60);
/// The longest a copy that handed over finishes what it has.
const MAX_RETIRED: Duration = Duration::from_secs(20 * 60);

pub struct Drain {
    draining: AtomicBool,
    began: Mutex<Option<tokio::time::Instant>>,
    clock: Instant,
    requests: AtomicUsize,
    responses: AtomicUsize,
    tunnels: AtomicUsize,
    /// When a byte last crossed a tunnel (ms after `clock`).
    tunnel_byte: AtomicU64,
    stop: tokio::sync::watch::Sender<bool>,
    /// Copies of the listening sockets, by port, to hand over.
    listeners: Mutex<Vec<(u16, OwnedFd)>>,
    /// This copy handed over to a new one (`retire`): it only finishes
    /// what it has, saving nothing but a sign-in it had to renew.
    retired: AtomicBool,
    /// The copy this one took over from, while it's still finishing.
    predecessor: Mutex<Option<Predecessor>>,
    /// Retired: the end of the pipe this copy keeps until it has finished
    /// (`finishing`), which is how the new copy knows it's still at work.
    finishing: Mutex<Option<(Arc<Finishing>, UnixStream)>>,
    /// A later successful record cannot replace an earlier lost one.
    missed: AtomicBool,
    #[cfg(test)]
    retired_after: std::sync::OnceLock<Duration>,
}

/// Keep the byte budget of 128 atomic writes. Most records are much
/// smaller, but a single turn can exceed the maximum atomic write.
pub(crate) const HANDOVER_BYTES: usize = 128 * libc::PIPE_BUF;
const PIPE_WAIT: Duration = Duration::from_secs(3);

struct Finishing {
    pipe: std::fs::File,
    // Drain keeps the other end until the final flush. Closing it
    // wakes a stalled writer even if the successor never reads again.
    stopped: UnixStream,
    pending: Mutex<Pending>,
    empty: olo_sync::Condvar,
}

#[derive(Default)]
struct Pending {
    bytes: VecDeque<u8>,
    failed: bool,
}

impl Finishing {
    fn send(self: &Arc<Self>, line: &str) -> bool {
        let mut q = self.pending.lock().unwrap();
        if q.failed || line.len() >= HANDOVER_BYTES - q.bytes.len() {
            return false;
        }
        if q.bytes.is_empty() {
            if line.len() < libc::PIPE_BUF {
                let record = [line.as_bytes(), b"\n"].concat();
                match (&self.pipe).write(&record) {
                    Ok(n) if n == record.len() => return true,
                    Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
                    _ => return false,
                }
            }
            // Only this worker can write until the queue empties. Even
            // a line split across several writes stays consecutive.
            let out = self.clone();
            if std::thread::Builder::new().name("pool-handover".into()).spawn(move || out.flush()).is_err() {
                return false;
            }
        }
        q.bytes.extend(line.as_bytes());
        q.bytes.push_back(b'\n');
        true
    }

    fn flush(&self) {
        let mut q = self.pending.lock().unwrap();
        while !q.bytes.is_empty() && !q.failed {
            match (&self.pipe).write(q.bytes.as_slices().0) {
                Ok(n) if n != 0 => {
                    q.bytes.drain(..n);
                }
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {
                    drop(q);
                    let ready = self.writable();
                    q = self.pending.lock().unwrap();
                    q.failed |= !ready;
                }
                _ => q.failed = true,
            }
        }
        let lost = q.bytes.len();
        q.bytes.clear();
        self.empty.notify_all();
        drop(q);
        if lost != 0 {
            tracing::warn!("pool: the successor stopped reading with {lost} handover bytes left");
        }
    }

    fn writable(&self) -> bool {
        let mut fds = [libc::pollfd { fd: self.pipe.as_raw_fd(), events: libc::POLLOUT, revents: 0 }, libc::pollfd { fd: self.stopped.as_raw_fd(), events: libc::POLLIN, revents: 0 }];
        loop {
            // A Codex reply can outlast MAX_RETIRED. Drain owns the
            // shutdown deadline and closes the stop socket when it ends.
            // SAFETY: both descriptors stay open for the duration of poll.
            let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, -1) };
            if n >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return n > 0 && fds[1].revents == 0 && fds[0].revents == libc::POLLOUT;
            }
        }
    }

    fn finish(&self, stop: UnixStream) -> bool {
        // The host can exit as soon as this returns. Give a slow
        // reader time to catch up, even if nobody sends another line.
        let q = self.pending.lock().unwrap();
        let (mut q, _) = self.empty.wait_timeout_while(q, PIPE_WAIT, |q| !q.bytes.is_empty()).unwrap();
        let lost = q.bytes.len();
        if lost != 0 {
            q.failed = true;
            q.bytes.clear();
        }
        // The worker can also have emptied the queue after a write
        // failure. Its failure still belongs to this handover.
        let flushed = !q.failed;
        drop(q);
        drop(stop);
        if lost != 0 {
            tracing::warn!("pool: the handover ended with {lost} bytes still waiting");
        }
        flushed
    }
}

/// The copy a new one took over from.
enum Predecessor {
    /// Status can see the pipe close before a request or a save.
    /// Keep the last vault read due until it succeeds under the file lock.
    Finished,
    /// The pipe it holds the other end of until it has finished
    /// ([`Drain::finishing`]).
    Pipe(OwnedFd),
    /// A copy from before the pipe (it named its pid: `PREDECESSOR_ENV`):
    /// its pid, when that started, and when this copy did. It finishes
    /// within `MAX_RETIRED`; its pid may stay for good after (the keeper).
    Pid(i32, u64, Instant),
}

impl Default for Drain {
    fn default() -> Drain {
        Drain {
            draining: AtomicBool::new(false),
            began: Mutex::new(None),
            clock: Instant::now(),
            requests: AtomicUsize::new(0),
            responses: AtomicUsize::new(0),
            tunnels: AtomicUsize::new(0),
            tunnel_byte: AtomicU64::new(0),
            stop: tokio::sync::watch::channel(false).0,
            listeners: Mutex::new(Vec::new()),
            retired: AtomicBool::new(false),
            predecessor: Mutex::new(predecessor_from_env()),
            finishing: Mutex::new(None),
            missed: AtomicBool::new(false),
            #[cfg(test)]
            retired_after: Default::default(),
        }
    }
}

/// The environment variable naming, to a new copy, the descriptor by which
/// it knows the copy it took over from is still finishing: the read end
/// of a pipe ([`Drain::finishing`]).
pub const FINISHING_ENV: &str = "OLO_POOL_FINISHING";

/// The environment variable by which copies from before `FINISHING_ENV`
/// named themselves (their pid) to the copy they handed over to.
pub const PREDECESSOR_ENV: &str = "OLO_POOL_PREDECESSOR";

/// When process `pid` started (clock ticks after boot), to know it again.
pub(crate) fn started(pid: i32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')?.1.split_whitespace().nth(19)?.parse().ok()
}

/// The predecessor named in the environment (taken out of it, so the
/// programs this one starts don't inherit it), if it's still at work.
fn predecessor_from_env() -> Option<Predecessor> {
    let (pipe, pid) = (std::env::var(FINISHING_ENV).ok(), std::env::var(PREDECESSOR_ENV).ok());
    // SAFETY: read once, as the gateway is made at start-up, before the
    // threads that read the environment.
    unsafe {
        std::env::remove_var(FINISHING_ENV);
        std::env::remove_var(PREDECESSOR_ENV);
    }
    if let Some(fd) = pipe.and_then(|p| p.parse::<RawFd>().ok()) {
        // SAFETY: fstat and fcntl on a descriptor number; it's taken as
        // ours only if it is the pipe handed to us (named once, to this
        // process, and forgotten above).
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            if fd > 2 && libc::fstat(fd, &mut st) == 0 && st.st_mode & libc::S_IFMT == libc::S_IFIFO {
                // (Its own children mustn't hold it.)
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                return Some(Predecessor::Pipe(OwnedFd::from_raw_fd(fd)));
            }
        }
    }
    let pid: i32 = pid?.parse().ok()?;
    Some(Predecessor::Pid(pid, started(pid)?, Instant::now()))
}

/// `fds` (close-on-exec here, and kept open until `cmd` has started)
/// inherited by the program `cmd` starts and by nothing else: their
/// close-on-exec cleared in its process alone, between its fork and its
/// exec, so a program another thread starts meanwhile never has them.
pub fn inherited_by(cmd: &mut std::process::Command, fds: Vec<RawFd>) {
    use std::os::unix::process::CommandExt as _;
    // SAFETY: between fork and exec only fcntl, which is
    // async-signal-safe, on descriptor numbers the parent holds open
    // across the spawn (the child has the same).
    unsafe {
        cmd.pre_exec(move || {
            for &fd in &fds {
                if libc::fcntl(fd, libc::F_SETFD, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
}

/// Whether the other end of pipe `fd` is closed: nobody holds it any more.
fn hung_up(fd: &OwnedFd) -> bool {
    let mut p = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: poll on one descriptor we own, not waiting.
    let n = unsafe { libc::poll(&mut p, 1, 0) };
    n > 0 && p.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
}

impl Drain {
    /// Stop taking connections and close the open ones as they fall
    /// idle: an upgrade is waiting.
    pub fn begin(&self) {
        if self.draining.swap(true, Ordering::SeqCst) {
            return;
        }
        *self.began.lock().unwrap() = Some(tokio::time::Instant::now());
        self.stop.send_replace(true);
        tracing::info!("pool: an upgrade is waiting; finishing {} requests and {} tunnels first", self.requests.load(Ordering::SeqCst), self.tunnels.load(Ordering::SeqCst));
    }

    pub fn draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    /// Handed over to a new copy (started with the listening sockets): take
    /// no more connections (the new copy takes them at once), finish what
    /// is under way, and save nothing but a sign-in renewed meanwhile.
    pub fn retire(&self) {
        self.retired.store(true, Ordering::SeqCst);
        self.begin();
        // Wake watchers even if `begin()` had already set `draining = true`.
        self.stop.send_replace(true);
    }

    pub fn retired(&self) -> bool {
        self.retired.load(Ordering::SeqCst)
    }

    /// Watch channel fired when this pool begins draining or retires, so
    /// long-lived background watchers wake cleanly without polling.
    pub fn stop_watch(&self) -> tokio::sync::watch::Receiver<bool> {
        self.stop.subscribe()
    }

    /// Whether another copy of the pool is at work beside this one: the one
    /// it handed over to (retired), or the one it took over from, until
    /// that has finished. Sign-ins are then renewed under the store's lock
    /// and read again first, and saves keep the other's renewed ones.
    ///
    /// Not for as long as the predecessor's pid lives: the copy olo-session
    /// started stays for good once it has finished, as the keeper, and a
    /// pool that took that for a copy at work ran every request under the
    /// store's lock for the rest of its life (Ben's, 2026-11-18).
    pub fn overlapping(&self) -> bool {
        if self.retired() {
            return true;
        }
        let mut p = self.predecessor.lock().unwrap();
        let still = match &*p {
            None | Some(Predecessor::Finished) => return false,
            Some(Predecessor::Pipe(fd)) => !hung_up(fd),
            Some(Predecessor::Pid(pid, start, since)) => since.elapsed() < MAX_RETIRED + Duration::from_secs(60) && started(*pid) == Some(*start),
        };
        if !still {
            *p = Some(Predecessor::Finished);
        }
        still
    }

    /// The final renewal may be on disk even when no other copy is running.
    pub(crate) fn shares_store(&self) -> bool {
        self.retired() || self.predecessor.lock().unwrap().is_some()
    }

    pub(crate) fn last_renewals_merged(&self) {
        let mut previous = self.predecessor.lock().unwrap();
        if matches!(*previous, Some(Predecessor::Finished)) {
            *previous = None;
        }
    }

    /// Retiring: the descriptor to hand the copy started now (inherited by
    /// it alone, [`inherited_by`], named to it in `FINISHING_ENV`, and let
    /// go here once it has started), by which it knows this copy is still
    /// finishing: the read end of a pipe whose other end is kept here until
    /// [`Drain::finished`], or until this process ends or becomes another
    /// program (the keeper). Both ends close-on-exec here.
    pub fn finishing(&self) -> Option<OwnedFd> {
        let mut fds = [0; 2];
        // SAFETY: pipe2 into two ints, each then owned once; fcntl on one.
        let (r, w) = unsafe {
            if libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
                return None;
            }
            (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))
        };
        // SAFETY: as above. The request thread never waits for space.
        if unsafe { libc::fcntl(w.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } != 0 {
            return None;
        }
        let (stop, stopped) = UnixStream::pair().ok()?;
        let writer = Arc::new(Finishing { pipe: std::fs::File::from(w), stopped, pending: Mutex::new(Pending::default()), empty: olo_sync::Condvar::new() });
        *self.finishing.lock().unwrap() = Some((writer, stop));
        Some(r)
    }

    /// Send one JSON line to the next copy without waiting on its reader.
    /// A full queue or a broken pipe refuses the line.
    pub fn tell(&self, line: &str) -> bool {
        if !self.retired() {
            return false;
        }
        let out = self.finishing.lock().unwrap();
        let accepted = line.len() < HANDOVER_BYTES && !line.contains('\n') && out.as_ref().is_some_and(|(out, _)| out.send(line));
        if !accepted {
            self.missed_line();
        }
        accepted
    }

    /// A response can also be lost after the last save, before the
    /// pipe opens. Defer reporting it until the host has finished.
    pub(crate) fn missed_line(&self) {
        self.missed.store(true, Ordering::Relaxed);
    }

    /// The copy this one took over from, as it tells what finished there
    /// after the handover (`tell`): the pipe to read it from, if it was
    /// handed one.
    pub fn told_by_predecessor(&self) -> Option<OwnedFd> {
        match &*self.predecessor.lock().unwrap() {
            Some(Predecessor::Pipe(fd)) => fd.try_clone().ok(),
            _ => None,
        }
    }

    /// For a test: this copy took over from the one holding `pipe`'s other
    /// end (as `FINISHING_ENV` names it to a copy started for real).
    pub fn took_over_from(&self, pipe: OwnedFd) {
        *self.predecessor.lock().unwrap() = Some(Predecessor::Pipe(pipe));
    }

    /// This copy, retired, has finished (or never handed over after all):
    /// the copy it handed over to has the store to itself.
    /// Returns false if we dropped a record or failed to flush the
    /// pipe. A successful write says nothing about the reader's work.
    pub fn finished(&self) -> bool {
        let out = self.finishing.lock().unwrap().take();
        let flushed = out.is_none_or(|(out, stop)| out.finish(stop));
        !self.missed.swap(false, Ordering::Relaxed) && flushed
    }

    /// The listening sockets as `LISTENERS_ENV` names them (`PORT=FD`,
    /// comma separated), none if there are none.
    pub fn named(&self) -> Option<String> {
        let named: Vec<String> = self.listeners.lock().unwrap().iter().map(|(port, fd)| format!("{port}={}", fd.as_raw_fd())).collect();
        (!named.is_empty()).then(|| named.join(","))
    }

    /// The listening sockets handed to the new copy `cmd` starts: named to
    /// it (`LISTENERS_ENV`) and inherited by it alone ([`inherited_by`]),
    /// never made inheritable here, where a Terminal or any other program
    /// started meanwhile (a sign-in's, a client's) would have kept the
    /// pool's ports open for its life (Astra's review, 2026-11-28, #13).
    /// False: none to hand over. Kept here until the copy has started.
    ///
    /// Their names and descriptors are of one look at them, under one lock
    /// (Astra's review, #24: a listener kept between two looks went to the
    /// copy unnamed).
    pub fn for_a_copy(&self, cmd: &mut std::process::Command) -> bool {
        let (named, fds): (Vec<String>, Vec<RawFd>) = self.listeners.lock().unwrap().iter().map(|(port, fd)| (format!("{port}={}", fd.as_raw_fd()), fd.as_raw_fd())).unzip();
        if named.is_empty() {
            return false;
        }
        cmd.env(LISTENERS_ENV, named.join(","));
        inherited_by(cmd, fds);
        true
    }

    /// The upgrade didn't happen (the new version wouldn't start): take
    /// connections again, as before.
    pub fn end(&self) {
        if !self.draining.swap(false, Ordering::SeqCst) {
            return;
        }
        *self.began.lock().unwrap() = None;
        self.stop.send_replace(false);
        tracing::warn!("pool: the upgrade didn't come; taking connections again");
    }

    /// Draining for longer than an upgrade can take: it isn't coming.
    pub fn overdue(&self) -> bool {
        self.began.lock().unwrap().is_some_and(|t| t.elapsed() > MAX_DRAIN + Duration::from_secs(60))
    }

    /// Another listener on the socket kept for `port` (to take
    /// connections again after `end`).
    pub fn listener(&self, port: u16) -> Option<std::net::TcpListener> {
        let kept = self.listeners.lock().unwrap();
        let fd = kept.iter().find(|(p, _)| *p == port)?.1.try_clone().ok()?;
        let l = std::net::TcpListener::from(fd);
        l.set_nonblocking(true).ok()?;
        Some(l)
    }

    /// Follows `begin`: true once draining.
    pub fn watch(&self) -> tokio::sync::watch::Receiver<bool> {
        self.stop.subscribe()
    }

    /// Requests under way, and whether a tunnel is.
    pub fn under_way(&self) -> (usize, bool) {
        let crossed = self.tunnel_byte.load(Ordering::Relaxed);
        let since = (self.clock.elapsed().as_millis() as u64).saturating_sub(crossed);
        let tunnel = self.tunnels.load(Ordering::SeqCst) > 0 && since < TUNNEL_IDLE.as_millis() as u64;
        (self.requests.load(Ordering::SeqCst), tunnel)
    }

    fn retired_limit(&self) -> Duration {
        #[cfg(test)]
        if let Some(limit) = self.retired_after.get() {
            return *limit;
        }
        MAX_RETIRED
    }

    /// Whether becoming the new version would cut something short (and
    /// the wait isn't over).
    pub fn busy(&self) -> bool {
        // A persistent turn may outlast several upgrades. Its guard ends on
        // completion or disconnect, including while the previous copy drains.
        if self.responses.load(Ordering::SeqCst) != 0 {
            return true;
        }
        let limit = if self.retired() { self.retired_limit() } else { MAX_DRAIN };
        if self.began.lock().unwrap().is_some_and(|t| t.elapsed() > limit) {
            return false;
        }
        let (requests, tunnel) = self.under_way();
        requests > 0 || tunnel
    }

    pub fn request_began(&self) {
        self.requests.fetch_add(1, Ordering::SeqCst);
    }

    /// One ended; true if it was the last while draining.
    pub fn request_ended(&self) -> bool {
        self.requests.fetch_sub(1, Ordering::SeqCst) == 1 && self.draining()
    }

    /// Count an upgraded connection even when its relay is cancelled.
    pub(crate) fn tunnel(&self) -> Tunnel<'_> {
        self.tunnel_opened();
        Tunnel(self)
    }

    pub fn tunnel_opened(&self) {
        self.tunnels.fetch_add(1, Ordering::SeqCst);
        self.tunnel_crossed();
    }

    pub fn tunnel_closed(&self) {
        self.tunnels.fetch_sub(1, Ordering::SeqCst);
    }

    pub fn tunnel_crossed(&self) {
        self.tunnel_byte.store(self.clock.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    /// Keep a copy of `listener` (on `port`) to hand over.
    pub fn keep(&self, port: u16, listener: &impl AsFd) {
        match listener.as_fd().try_clone_to_owned() {
            Ok(fd) => self.listeners.lock().unwrap().push((port, fd)),
            Err(e) => tracing::warn!("pool: can't keep the listener on {port} to hand over: {e}"),
        }
    }

    pub fn status(&self) -> Value {
        let (requests, tunnel) = self.under_way();
        // (`beside`: another copy is at work beside this one, `overlapping`.)
        json!({ "draining": self.draining(), "retired": self.retired(), "beside": self.overlapping(), "requests": requests, "tunnel": tunnel })
    }
}

/// The copies of Token Manager serving the gateway on `port`, this one aside:
/// this user's olo-pool processes holding its listening socket (the one
/// taking requests, and one that handed over, finishing what it has). The
/// session's copy keeps them when it finds one there already (olo-pool's
/// `keeper`), rather than running beside it with no gateway.
#[cfg(feature = "desktop")]
pub fn serving(port: u16) -> Vec<i32> {
    use std::os::unix::fs::MetadataExt as _;
    let me = std::process::id() as i32;
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    let root = std::path::Path::new("/");
    olo_system::listening::holders(root, port, |pid| {
        pid != me && std::fs::metadata(format!("/proc/{pid}")).is_ok_and(|m| m.uid() == uid) && olo_system::listening::program(root, pid).as_deref() == Some("olo-pool")
    })
}

/// (A Rex host's pool hands over to no copy: none is looked for.)
#[cfg(not(feature = "desktop"))]
pub fn serving(_port: u16) -> Vec<i32> {
    Vec::new()
}

/// A listening socket on loopback `port`: the one the version before
/// handed over, if it did, else a new one. (0: any port.)
pub fn listen(port: u16) -> std::io::Result<std::net::TcpListener> {
    if port != 0
        && let Some(fd) = handed_over(port)
    {
        // SAFETY: the descriptor was handed to us for this port, and is
        // taken only once (`handed_over` forgets it).
        let l = unsafe { std::net::TcpListener::from_raw_fd(fd) };
        // Its own children mustn't hold it.
        // SAFETY: fcntl on a descriptor we own.
        unsafe { libc::fcntl(l.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        if l.local_addr().is_ok_and(|a| a.port() == port) {
            l.set_nonblocking(true)?;
            tracing::info!("pool: took over the listener on {port}");
            return Ok(l);
        }
    }
    let l = std::net::TcpListener::bind(("127.0.0.1", port))?;
    l.set_nonblocking(true)?;
    Ok(l)
}

/// The descriptor handed over for `port`, taken out of the environment.
fn handed_over(port: u16) -> Option<RawFd> {
    let all = std::env::var(LISTENERS_ENV).ok()?;
    let mut rest = Vec::new();
    let mut found = None;
    for part in all.split(',') {
        match part.split_once('=').and_then(|(p, f)| Some((p.parse::<u16>().ok()?, f.parse::<RawFd>().ok()?))) {
            Some((p, fd)) if p == port && found.is_none() => found = Some(fd),
            _ => rest.push(part),
        }
    }
    // SAFETY: the environment is read and set at start, before any
    // other thread looks at it.
    unsafe {
        if rest.is_empty() {
            std::env::remove_var(LISTENERS_ENV);
        } else {
            std::env::set_var(LISTENERS_ENV, rest.join(","));
        }
    }
    found
}

pub(crate) struct Tunnel<'a>(&'a Drain);

impl Drop for Tunnel<'_> {
    fn drop(&mut self) {
        self.0.tunnel_closed();
    }
}

/// A request under way, until dropped (its answer sent, or the client
/// gone).
pub struct Underway {
    work: Option<crate::ownership::Work>,
    response: bool,
    drain: Arc<crate::gateway::Shared>,
}

impl Underway {
    pub(crate) fn admitted(mut self, work: crate::ownership::Work) -> Self {
        self.work = Some(work);
        self
    }

    pub fn new(shared: &Arc<crate::gateway::Shared>) -> Underway {
        Self::request(shared, false)
    }

    pub(crate) fn request(shared: &Arc<crate::gateway::Shared>, response: bool) -> Underway {
        if response {
            shared.drain.responses.fetch_add(1, Ordering::SeqCst);
        }
        shared.drain.request_began();
        Underway { drain: shared.clone(), response, work: None }
    }
}

impl Drop for Underway {
    fn drop(&mut self) {
        if self.response {
            self.drain.drain.responses.fetch_sub(1, Ordering::SeqCst);
        }
        if self.drain.drain.request_ended() {
            // The last: the app looks again whether to upgrade.
            self.drain.nudge();
        }
    }
}

/// An answer's body, keeping its request under way until it has gone.
pub struct Counted<B> {
    pub inner: B,
    pub underway: Underway,
}

impl<B: http_body::Body + Unpin> http_body::Body for Counted<B> {
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        std::pin::Pin::new(&mut self.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

/// A tunnel's side, noting each byte that crosses it.
pub struct Crossing<'a, S> {
    pub inner: S,
    pub drain: &'a Drain,
}

impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for Crossing<'_, S> {
    fn poll_read(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, buf: &mut tokio::io::ReadBuf<'_>) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let r = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        if buf.filled().len() > before {
            self.drain.tunnel_crossed();
        }
        r
    }
}

impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for Crossing<'_, S> {
    fn poll_write(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, buf: &[u8]) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Copy both ways between a client and the host, counted as a tunnel.
pub async fn tunnel<A, B>(drain: &Drain, client: A, host: B)
where
    A: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    B: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    drain.tunnel_opened();
    let (mut a, mut b) = (Crossing { inner: client, drain }, Crossing { inner: host, drain });
    let _ = tokio::io::copy_bidirectional(&mut a, &mut b).await;
    drain.tunnel_closed();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_handover_pipe_delivers_the_lines_in_order() {
        full_handover_pipe(true);
    }

    #[test]
    fn a_full_handover_pipe_can_close_if_an_old_copy_never_reads() {
        full_handover_pipe(false);
    }

    #[cfg(target_os = "linux")]
    fn wait_for_pipe(file: &std::fs::File, events: libc::c_short) {
        let mut fd = libc::pollfd { fd: file.as_raw_fd(), events, revents: 0 };
        // SAFETY: the open file outlives this single pollfd.
        assert_eq!(unsafe { libc::poll(&mut fd, 1, 5000) }, 1, "the handover pipe did not become ready");
        assert_ne!(fd.revents & events, 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_blocked_handover_ends_when_either_copy_leaves() {
        for reader_leaves in [false, true] {
            let sender = Drain::default();
            let reader = std::fs::File::from(sender.finishing().unwrap());
            // SAFETY: this test owns the read end of this pipe.
            let capacity = unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_SETPIPE_SZ, 4096) };
            assert!(capacity > 0);
            sender.retire();
            let line = json!({"late":"seen","id":"work","at":1,"windows":[],"model_cooldown":["m".repeat(capacity as usize * 2),300]}).to_string();
            assert!(sender.tell(&line));
            wait_for_pipe(&reader, libc::POLLIN);
            if reader_leaves {
                drop(reader);
                // Once the worker observes the disconnect, it refuses
                // even a short update before shutdown begins.
                let until = Instant::now() + Duration::from_secs(5);
                while sender.tell(r#"{"late":"seen","id":"a","at":2,"windows":[]}"#) {
                    assert!(Instant::now() < until, "the writer never noticed the reader left");
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert!(!sender.finished());
            } else {
                drop(sender);
                wait_for_pipe(&reader, libc::POLLHUP);
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_full_handover_pipe_can_resume_a_partial_record_and_close_the_next_writer() {
        use std::io::Read as _;
        let shared = crate::gateway::Shared::new(Default::default(), None, crate::upstream::Upstreams::fake("http://127.0.0.1:0"), || {});
        let ordinary = Underway::new(&shared);
        let response = Underway::request(&shared, true);
        let sender = &shared.drain;
        sender.retired_after.set(Duration::from_millis(250)).unwrap();
        let pipe = sender.finishing().unwrap();
        sender.retire();
        // SAFETY: this is the private read end. The kernel may round
        // the requested capacity up to its page size.
        let capacity = unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETPIPE_SZ, 4096) };
        assert!(capacity > 0);
        let line = json!({"late":"seen","id":"work","at":1,"windows":[],"model_cooldown":["m".repeat(capacity as usize * 2),300]}).to_string();
        let mut reader = std::fs::File::from(pipe);
        assert!(sender.tell(&line));
        wait_for_pipe(&reader, libc::POLLIN);
        // The successor is still opening its vault. The Codex response
        // can outlast both the ordinary retirement limit and PIPE_WAIT.
        std::thread::sleep(PIPE_WAIT + Duration::from_millis(250));
        assert!(sender.busy(), "the old copy cut off a Codex response");
        let next = r#"{"late":"seen","id":"other","at":2,"windows":[]}"#;
        assert!(sender.tell(next), "a slow reader disabled the rest of the handover");
        let expected = format!("{line}\n{next}\n");
        let mut got = vec![0; expected.len()];
        let (tx, delivered) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            reader.read_exact(&mut got).unwrap();
            let _ = tx.send((reader, got));
        });
        let (reader, got) = delivered.recv_timeout(Duration::from_secs(5)).expect("a record was cut short");
        assert!(got == expected.as_bytes(), "a partial record was repeated or reordered");

        drop(response);
        assert!(!sender.busy(), "an ordinary request held up retirement");
        drop(ordinary);

        // Start another write, this time without resuming the reader.
        assert!(sender.tell(&line));
        wait_for_pipe(&reader, libc::POLLIN);
        let (tx, closed) = std::sync::mpsc::channel();
        let old = shared.clone();
        std::thread::spawn(move || {
            let _ = tx.send(old.drain.finished());
        });
        let flushed = closed.recv_timeout(PIPE_WAIT + Duration::from_secs(5)).expect("shutdown waited for a stalled reader");
        assert!(!flushed, "the writer reported success after dropping a partial record");
        wait_for_pipe(&reader, libc::POLLHUP);
        assert!(!sender.tell(next), "a new request went to the retired writer");
    }

    fn full_handover_pipe(reads: bool) {
        use std::io::Read as _;
        const GUARD: Duration = Duration::from_secs(15);
        let sender = Arc::new(Drain::default());
        let pipe = sender.finishing().unwrap();
        sender.retire();
        let label = "m".repeat(libc::PIPE_BUF / 2);
        let records = (0..128).map(|n| json!({"late":"seen","id":n.to_string(),"at":1,"windows":[],"model_cooldown":[label,300]}).to_string()).collect::<Vec<_>>();
        let expected = records.join("\n") + "\n";
        let (tx, queued) = std::sync::mpsc::channel();
        let old = sender.clone();
        std::thread::spawn(move || {
            let count = records.iter().take_while(|line| old.tell(line)).count();
            let _ = tx.send(count);
        });
        assert_eq!(queued.recv_timeout(GUARD).expect("a request waited for the successor"), 128);
        let (tx, delivered) = std::sync::mpsc::channel();
        if reads {
            let limit = expected.len() + 1;
            std::thread::spawn(move || {
                let mut got = String::new();
                std::fs::File::from(pipe).take(limit as u64).read_to_string(&mut got).unwrap();
                let _ = tx.send(got);
            });
        }
        let (done, closed) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(sender.finished());
        });
        let flushed = closed.recv_timeout(GUARD).expect("the handover never finished");
        if reads {
            assert!(flushed, "a slow reader received a loss warning");
            let got = delivered.recv_timeout(GUARD).expect("the reader never got EOF");
            assert_eq!(got.len(), expected.len(), "the reader missed some records");
            assert!(got == expected, "a handover record was split or reordered");
        }
    }

    #[test]
    fn busy_while_something_is_under_way() {
        let d = Drain::default();
        assert!(!d.busy());
        d.request_began();
        assert!(d.busy());
        assert!(!d.request_ended(), "not draining: nothing to say");
        d.request_began();
        d.begin();
        assert!(d.request_ended(), "the last while draining");
        assert!(!d.busy());
        // A tunnel is under way while bytes cross it.
        d.tunnel_opened();
        assert!(d.busy());
        d.tunnel_closed();
        assert!(!d.busy());
    }

    /// The listening sockets and the finishing pipe go to the copy started
    /// for them and to nothing else: close-on-exec here throughout, so a
    /// program started meanwhile (a Terminal) never holds the pool's ports
    /// (Astra's review, 2026-11-28, #13).
    #[test]
    fn listeners_are_inherited_by_the_copy_alone() {
        let d = Drain::default();
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        d.keep(l.local_addr().unwrap().port(), &l);
        let named = d.named().unwrap();
        let fd: RawFd = named.split_once('=').unwrap().1.parse().unwrap();
        let pipe = d.finishing().unwrap();
        let has = |fds: &[RawFd]| {
            let mut c = std::process::Command::new("/bin/sh");
            c.arg("-c").arg(fds.iter().map(|f| format!("test -e /proc/self/fd/{f}")).collect::<Vec<_>>().join(" && "));
            c
        };
        let mut copy = has(&[fd, pipe.as_raw_fd()]);
        assert!(d.for_a_copy(&mut copy));
        inherited_by(&mut copy, vec![pipe.as_raw_fd()]);
        // SAFETY: fcntl on descriptors this test holds open.
        let cloexec = |fd: RawFd| unsafe { libc::fcntl(fd, libc::F_GETFD) } & libc::FD_CLOEXEC != 0;
        assert!(cloexec(fd) && cloexec(pipe.as_raw_fd()), "made inheritable here");
        assert!(copy.status().unwrap().success(), "the copy hasn't them");
        assert!(cloexec(fd) && cloexec(pipe.as_raw_fd()), "inheritable here after the copy started");
        assert!(!has(&[fd]).status().unwrap().success(), "another program has the listener");
        assert!(!has(&[pipe.as_raw_fd()]).status().unwrap().success(), "another program has the pipe");
    }

    #[test]
    fn listeners_handed_over_by_port() {
        // SAFETY: this test alone uses the variable.
        unsafe { std::env::set_var(LISTENERS_ENV, "17891=7,17892=8") };
        assert_eq!(handed_over(17892), Some(8));
        assert_eq!(std::env::var(LISTENERS_ENV).unwrap(), "17891=7");
        assert_eq!(handed_over(17892), None);
        assert_eq!(handed_over(17891), Some(7));
        assert!(std::env::var(LISTENERS_ENV).is_err());
    }
}
