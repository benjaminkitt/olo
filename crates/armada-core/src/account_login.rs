//! One private sign-in per program. The terminal has no agent, transcript,
//! subscription or handover entry. Only its worker can ask the pool to save.
use super::ArmadaEngine;
use olo_armada_proto::activity::AccountStep;
use olo_armada_proto::{
    AccountReason, CliKind, UserIdentity,
    account_login::{self as wire, Failure, Kind, Open},
};
use olo_armada_pty::SpawnedPty;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::{self, BufReader, Read, Write},
    net::Shutdown,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

const DEADLINE: Duration = Duration::from_secs(600);
const SCREEN: usize = 8 * wire::MAX_BYTES;
// How many events a sign-in's queue holds.
const EVENTS: usize = 16;
type Bytes = Zeroizing<Vec<u8>>;

#[derive(Default)]
pub(super) struct Sessions(Mutex<Book>);

#[derive(Default)]
struct Book {
    live: HashMap<CliKind, Arc<Session>>,
    // Programs whose sign-in has ended and whose outcome the app has yet
    // to be sent: free for a new sign-in, not yet for a replacement.
    replying: Vec<CliKind>,
    choosing: HashSet<CliKind>,
    pending: bool,
    replacing: bool,
    // Run by the worker between freeing the program and the reply.
    #[cfg(test)]
    between: Option<Box<dyn FnOnce() + Send>>,
    // Run once agy's help has ended, before the sign-in hears of it.
    #[cfg(test)]
    help_ended: Option<Box<dyn FnOnce() + Send>>,
    // Run by the worker just before it asks the pool to save.
    #[cfg(test)]
    before_save: Option<Box<dyn FnOnce() + Send>>,
}

impl Book {
    // Nothing a replacement or a switch waits for.
    fn idle(&self) -> bool {
        self.live.is_empty() && self.replying.is_empty() && self.choosing.is_empty()
    }
}

struct Session {
    owner: UserIdentity,
    key: Zeroizing<[u8; wire::KEY_BYTES]>,
    events: SyncSender<Event>,
    stop: AtomicBool,
    pool: Mutex<Option<UnixStream>>,
    visit: Mutex<Visit>,
    recheck: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

#[derive(Default)]
enum Visit {
    #[default]
    Away,
    Attached,
    // Dropping the socket wakes the previous reader on reattachment
    // or when the sign-in finishes. Each disconnect gets its own pair.
    Waiting(Arc<UnixStream>),
}

// Only a direct connection identifies the app's process. A bridge
// can exit while the app still has the means to reconnect.
enum LocalClient {
    Held(olo_armada_proto::Asker),
    Pid(u32),
}

impl Session {
    fn attach(&self) -> bool {
        let mut visit = self.visit.lock().unwrap();
        if matches!(*visit, Visit::Attached) {
            return false;
        }
        *visit = Visit::Attached;
        true
    }

    fn detach(self: Arc<Self>, peer: Option<LocalClient>, pair: fn() -> io::Result<(UnixStream, UnixStream)>) {
        if self.events.send(Event::Disconnect).is_err() {
            return;
        }
        let (peer, wait, wake) = match peer {
            Some(LocalClient::Held(peer)) => match pair() {
                Ok((wait, wake)) => (peer, wait, wake),
                Err(_) => return self.without_watch(local_client_exited(peer, None)),
            },
            Some(LocalClient::Pid(pid)) => {
                // ESRCH proves the original process is gone. A reused PID,
                // a zombie or a permission error leaves reconnect available.
                // SAFETY: peer_cred returned a positive PID. Signal zero
                // checks existence without delivering a signal.
                let gone = unsafe { libc::kill(pid as libc::pid_t, 0) } < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
                return self.without_watch(gone);
            }
            None => return self.without_watch(false),
        };
        let wake = Arc::new(wake);
        let mine = Arc::downgrade(&wake);
        *self.visit.lock().unwrap() = Visit::Waiting(wake);
        // Waiting must not keep the session or its key alive.
        let login = Arc::downgrade(&self);
        drop(self);
        if !local_client_exited(peer, Some(wait)) {
            return;
        }
        let Some(login) = login.upgrade() else { return };
        {
            let mut visit = login.visit.lock().unwrap();
            // A new process might already have attached and gone away.
            if !matches!(&*visit, Visit::Waiting(current) if mine.ptr_eq(&Arc::downgrade(current))) {
                return;
            }
            // Reserve this visit until the worker has discarded the sign-in.
            *visit = Visit::Attached;
        }
        login.cancel();
    }

    // The old visit is still reserved. Release it for reconnect only
    // when the daemon cannot confirm that its owner exited.
    fn without_watch(&self, gone: bool) {
        if gone {
            self.cancel();
        } else {
            *self.visit.lock().unwrap() = Visit::Away;
        }
    }

    fn cancel(&self) {
        let _ = self.events.send(Event::Command(Kind::Cancel, Zeroizing::new(Vec::new())));
    }
}

// Socket EOF alone is not proof of a crash. A dying process can close its
// files before its pidfd signals exit, so wait for the first of the two
// descriptors. A failed wait leaves the ordinary reconnect deadline intact.
fn local_client_exited(peer: olo_armada_proto::Asker, wait: Option<UnixStream>) -> bool {
    use std::os::fd::AsRawFd;
    // Without the wake socket we can check once, never wait.
    let wake = wait.as_ref().map_or(-1, AsRawFd::as_raw_fd);
    let mut fds = [libc::pollfd { fd: peer.0.as_raw_fd(), events: libc::POLLIN, revents: 0 }, libc::pollfd { fd: wake, events: libc::POLLIN, revents: 0 }];
    let by = Instant::now() + if wait.is_some() { DEADLINE } else { Duration::ZERO };
    loop {
        let remaining = by.saturating_duration_since(Instant::now());
        // SAFETY: each descriptor stays open. poll ignores a negative
        // descriptor and can only fill these two entries.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, remaining.as_millis() as i32) };
        if ready >= 0 {
            return ready > 0 && fds[0].revents & libc::POLLIN != 0 && fds[1].revents == 0;
        }
        if remaining.is_zero() || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return false;
        }
    }
}

enum Event {
    Connect(UnixStream, u8),
    Disconnect,
    Command(Kind, Bytes),
    Output(Bytes),
    Eof,
    // Whether the program exited with 0.
    Exit(bool),
    // Whether agy signs in on plain lines, as its help said.
    Help(bool),
    Stop,
    #[cfg(test)]
    Time(Instant),
}

// A choice includes publishing the selected generation and reopening it.
// The worker can lend this permit across I/O without holding the book lock.
pub(super) struct Choice(std::sync::Weak<ArmadaEngine>, CliKind);

impl Drop for Choice {
    fn drop(&mut self) {
        if let Some(engine) = self.0.upgrade() {
            let mut book = engine.sign_ins.0.lock().unwrap();
            book.choosing.remove(&self.1);
            if book.pending && book.idle() {
                engine.ptys.wake_forker();
            }
        }
    }
}

impl Sessions {
    pub(super) fn active(&self, cli: CliKind) -> bool {
        let book = self.0.lock().unwrap();
        book.live.contains_key(&cli) || book.replying.contains(&cli)
    }
}

struct Lease {
    engine: Arc<ArmadaEngine>,
    program: CliKind,
    // The session taken off the book, once the program is free.
    released: Option<Option<Arc<Session>>>,
}

impl Lease {
    // Frees the program for the next sign-in, before the app hears the
    // outcome, so that its Try Again finds it free. Keep the program
    // reserved until the staging peer has closed. Until the outcome is
    // sent the program is `replying`: no replacement, switch or run starts.
    fn release(&mut self) {
        if self.released.is_some() { return }
        let roster = self.engine.pool.roster(self.program);
        let mut book = self.engine.sign_ins.0.lock().unwrap();
        self.released = Some(book.live.remove(&self.program));
        book.replying.push(self.program);
        // Verify the roster in sign-in order. Try Again can start another
        // sign-in before the previous reply has finished.
        self.engine.login_finished(self.program, roster.ok());
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.release();
        let session = self.released.take().flatten();
        // Reopen even on cancel. A reset may have arrived in the meantime.
        // (After the app has heard, so a replacement waits for that.)
        let mut book = self.engine.sign_ins.0.lock().unwrap();
        if let Some(at) = book.replying.iter().position(|p| *p == self.program) {
            book.replying.swap_remove(at);
        }
        // A selection made while the reply was pending could not take
        // its permit. The last reply must wake it even if the children's
        // deadline has already passed and no quota check is due.
        let released = !book.live.contains_key(&self.program) && !book.replying.contains(&self.program);
        if book.pending && book.idle() {
            self.engine.ptys.wake_forker();
        }
        drop(book);
        if released {
            self.engine.login_replied(self.program);
        }
        self.engine.account_view_changed();
        if let Some(s) = session && let Some(recheck) = s.recheck.lock().unwrap().take() {
            recheck();
        } else {
            self.engine.quota_writer_released(self.program);
        }
    }
}

pub struct Replacing<'a>(&'a Sessions);

impl Drop for Replacing<'_> {
    fn drop(&mut self) {
        self.0.0.lock().unwrap().replacing = false;
    }
}

impl ArmadaEngine {
    pub(super) fn choose_account(self: &Arc<Self>, cli: CliKind) -> Option<Choice> {
        // The mode worker drops its permit while it waits for handoffs.
        // Check its saved intent after taking the same permit.
        let permit = self.mode_permit(cli)?;
        (!self.changing_mode(cli)).then_some(permit)
    }

    pub(super) fn mode_permit(self: &Arc<Self>, cli: CliKind) -> Option<Choice> {
        let mut book = self.sign_ins.0.lock().unwrap();
        if book.live.contains_key(&cli) || book.replying.contains(&cli) || book.replacing || !book.choosing.insert(cli) {
            return None;
        }
        Some(Choice(Arc::downgrade(self), cli))
    }

    /// Leave the fork loop available to the daemon while sign-in finishes.
    /// The last worker wakes it. Hold this permit through exec.
    pub fn replace_after_login(&self, requested: bool) -> Option<Replacing<'_>> {
        let mut book = self.sign_ins.0.lock().unwrap();
        book.pending |= requested;
        if !book.pending || !book.idle() || book.replacing {
            return None;
        }
        book.pending = false;
        book.replacing = true;
        Some(Replacing(&self.sign_ins))
    }

    /// The scheduler records a new reading immediately. If signing in,
    /// defer its wake until the final outcome. Later readings coalesce.
    pub fn after_private_login(&self, program: CliKind, recheck: impl FnOnce() + Send + 'static) {
        let book = self.sign_ins.0.lock().unwrap();
        if let Some(s) = book.live.get(&program) {
            *s.recheck.lock().unwrap() = Some(Box::new(recheck));
        } else {
            drop(book);
            recheck();
        }
    }

    /// The scheduler's hard stop takes priority even with a full input queue.
    /// It interrupts pool reads except for the bounded reply to a save
    /// already requested. The worker can request no more saves after this.
    pub fn stop_private_login(&self, program: CliKind) {
        if let Some(s) = self.sign_ins.0.lock().unwrap().live.get(&program) {
            let pool = s.pool.lock().unwrap();
            s.stop.store(true, Ordering::Release);
            if let Some(socket) = pool.as_ref() {
                let _ = socket.shutdown(Shutdown::Read);
            }
            drop(pool);
            let _ = s.events.try_send(Event::Stop);
        }
    }

    pub(crate) fn private_login(self: &Arc<Self>, line: &str, mut reader: BufReader<UnixStream>, out: UnixStream) {
        if line.len() > wire::MAX_HEADER { return }
        let Ok(mut open) = serde_json::from_str::<Open>(line) else { return };
        // (A local app's uid is the kernel's word, checked before this, never the
        // header's. Older apps send 0, newer ones their real uid. The daemon
        // records the same owner for both, so a client that still holds the
        // reconnect key can return with either header.)
        if let olo_armada_proto::AuthLevel::LocalPeer { uid } = &mut open.user.auth_level {
            // SAFETY: getuid has no preconditions.
            *uid = unsafe { libc::getuid() };
        }
        if !(wire::VERSION..=wire::ANY_REASON).contains(&open.version) || !self.login_person(&open) || !crate::pool::PROGRAMS.contains(&open.program) {
            return;
        }
        let within = Some(Duration::from_secs(5));
        if out.set_read_timeout(within).is_err() || out.set_write_timeout(within).is_err() {
            return;
        }
        let Ok((action, bytes)) = Kind::read(&mut reader) else { return };
        if out.set_read_timeout(None).is_err() || !self.login_person(&open) {
            return;
        }
        // Pin a local client before replying. Before Linux 6.5 the
        // socket gives only its PID, which pidfd_open can still pin.
        let peer = match &open.user.auth_level {
            olo_armada_proto::AuthLevel::LocalPeer { .. } => crate::endpoints::peer_pidfd(&out).map(LocalClient::Held).or_else(|| {
                let (pid, _) = crate::endpoints::peer_cred(&out)?;
                Some(match super::waits::exit_fd(pid) {
                    Some(fd) => LocalClient::Held(olo_armada_proto::Asker(fd)),
                    None => LocalClient::Pid(pid),
                })
            }),
            _ => None,
        };
        let session = match action {
            Kind::Start => self.begin_login(&open, &out),
            Kind::Attach => self.sign_ins.0.lock().unwrap().live.get(&open.program).filter(|s| s.owner == open.user && bytes[..] == s.key[..]).cloned(),
            _ => None,
        };
        let Some(s) = session else { return };
        drop(bytes);
        if !s.attach() {
            return;
        }
        if s.events.send(Event::Connect(out, open.version)).is_err() {
            return;
        }
        while let Ok((kind, data)) = Kind::read(&mut reader) {
            if !self.login_person(&open) || s.events.send(Event::Command(kind, data)).is_err() {
                break;
            }
        }
        drop(reader);
        s.detach(peer, UnixStream::pair);
    }

    fn begin_login(self: &Arc<Self>, open: &Open, out: &UnixStream) -> Option<Arc<Session>> {
        let program = open.program;
        let refuse = |why: Failure| {
            not_added(program, Some(why));
            // An app that can't read this reason expects a disconnect
            // before the first key.
            if let Some(why) = why.told(open.version) {
                let _ = Kind::NoAccount.send(out, &[why]);
            }
            None
        };
        if !self.account_holds().iter().any(|h| h.reason == AccountReason::Managed && h.programs.contains(&program)) {
            return refuse(Failure::NotReady);
        }
        let Some(bin) = self.agy_auth.find_cli_binary(program) else { return refuse(Failure::CouldNotStart) };
        let mut key = Zeroizing::new([0; wire::KEY_BYTES]);
        if getrandom::fill(&mut *key).is_err() {
            return refuse(Failure::CouldNotStart);
        }
        let (tx, rx) = mpsc::sync_channel(EVENTS);
        let session = Arc::new(Session { owner: open.user.clone(), key, stop: false.into(), pool: Mutex::default(), visit: Mutex::default(), recheck: Mutex::default(), events: tx });
        {
            let mut book = self.sign_ins.0.lock().unwrap();
            if book.pending || book.replacing || book.choosing.contains(&program) || book.live.contains_key(&program) {
                drop(book);
                return refuse(Failure::Busy);
            }
            book.live.insert(program, session.clone());
        }
        let mut lease = Lease { engine: self.clone(), program, released: None };
        if self.changing_mode(program) {
            // (Freed first, so the app's Try Again finds it free.)
            drop(lease);
            return refuse(Failure::Busy);
        }
        let s = session.clone();
        let started = thread::Builder::new().name("private-sign-in".into()).spawn(move || {
            lease.engine.account_view_changed();
            let mut terminal = Terminal::new();
            let deadline = Instant::now() + DEADLINE;
            let result = terminal.run(&lease, &s, bin, rx, deadline).unwrap_or_else(|_| {
                // (What ended it gave no better reason.)
                terminal.reason.get_or_insert(Failure::Unfinished);
                Kind::NoAccount
            });
            if s.stop.load(Ordering::Acquire) {
                terminal.reason = Some(Failure::Stopped);
            } else if Instant::now() >= deadline {
                terminal.reason = Some(Failure::TimedOut);
            }
            s.pool.lock().unwrap().take();
            terminal.child.take();
            lease.release();
            #[cfg(test)]
            lease.engine.sign_ins.before_reply();
            if matches!(result, Kind::NoAccount) {
                not_added(program, terminal.reason);
            }
            terminal.dispose(result);
            let (step, words) = match result {
                Kind::Added => (AccountStep::Added { replaced: false }, "Account added."),
                Kind::Replaced => (AccountStep::Added { replaced: true }, "Saved sign-in replaced."),
                _ => (AccountStep::NotAdded, "No account added."),
            };
            lease.engine.account_news(program, &olo_armada_proto::new_id(), step, words);
        });
        if started.is_err() {
            return refuse(Failure::CouldNotStart);
        }
        Some(session)
    }
}

// The daemon's log says why a sign-in added no account. It names the
// program, never the account, the person or anything the program printed.
// (None: the person canceled, or an older pool gave no reason.)
fn not_added(program: CliKind, why: Option<Failure>) {
    if let Some(why) = why {
        tracing::warn!(program = program.as_str(), ?why, "Add Account added no account");
    }
}

struct Child(Arc<SpawnedPty>, wire::WriteQueue);
impl Drop for Child {
    fn drop(&mut self) {
        // A helper can keep the terminal open after its leader exits.
        // The watcher uses WNOWAIT, so we still own the group ID until we reap.
        self.0.signal(libc::SIGKILL);
        olo_armada_pty::ended_unwaited(self.0.pid, true);
        self.0.try_wait();
    }
}

struct Terminal {
    app: Option<UnixStream>,
    version: u8,
    reason: Option<Failure>,
    screen: Bytes,
    state: Option<Kind>,
    child: Option<Child>,
}

impl Terminal {
    fn new() -> Self {
        Self { app: None, version: wire::VERSION, reason: None, screen: Zeroizing::new(Vec::with_capacity(SCREEN)), state: None, child: None }
    }

    fn detach(&mut self) {
        if let Some(app) = self.app.take() { let _ = app.shutdown(Shutdown::Both); }
    }

    fn dispose(&mut self, result: Kind) {
        self.child.take();
        // A sign-in can outlive either client. Use the version of the
        // connection receiving the outcome, even after a reconnect.
        let reason = self.reason.filter(|_| result == Kind::NoAccount).and_then(|why| why.told(self.version));
        let told = if result == Kind::Replaced && self.version < wire::ANY_REASON { Kind::Added } else { result };
        self.send(told, reason.as_slice());
        self.detach();
    }

    fn send(&mut self, kind: Kind, data: &[u8]) {
        if let Some(app) = &mut self.app && kind.send(app, data).is_err() {
            self.detach();
        }
    }

    fn connect(&mut self, mut app: UnixStream, version: u8, session: &Session) {
        let mut replay = || -> io::Result<()> {
            app.set_write_timeout(Some(Duration::from_secs(1)))?;
            Kind::Key.send(&mut app, &session.key[..])?;
            for chunk in self.screen.chunks(wire::MAX_BYTES) {
                Kind::Output.send(&mut app, chunk)?;
            }
            if let Some(kind) = self.state { kind.send(&mut app, &[])?; }
            Ok(())
        };
        if replay().is_ok() {
            self.version = version;
            self.app = Some(app);
        } else {
            let _ = app.shutdown(Shutdown::Both);
        }
    }

    // agy 1.6 and later sign in on plain lines, which this terminal shows as
    // they are. Its help is asked in the home's own `tmp`, and removed
    // after, on a thread of its own: the sign-in hears Cancel and a stop
    // meanwhile, and they end the help. The sign-in goes on only once the
    // help has been reaped, or its guard has run out again after the halt.
    // What else the app sends meanwhile is `held` for the program, as many
    // as the event queue holds. None: the sign-in is over.
    fn ask_help(&mut self, lease: &Lease, session: &Session, (bin, root): (&Path, &Path), rx: &mpsc::Receiver<Event>, deadline: Instant, held: &mut VecDeque<Event>) -> io::Result<Option<bool>> {
        // (agy's help ends within its own guard once halted. Its end comes
        // on a channel of its own, which a full event queue can't hold up.)
        struct Halting(crate::agy_auth::Halt, mpsc::Receiver<()>);
        impl Drop for Halting {
            fn drop(&mut self) {
                self.0.now();
                let _ = self.1.recv();
            }
        }
        let (ended, end) = mpsc::channel();
        let halt = Halting(crate::agy_auth::Halt::default(), end);
        let (engine, help, events) = (lease.engine.clone(), halt.0.clone(), session.events.clone());
        let (bin, tmp, path) = (bin.to_owned(), root.join("tmp"), crate::account_path::path(&lease.engine.home_dir, Some(bin), None));
        thread::Builder::new().name("agy-help-wait".into()).spawn(move || {
            let line_mode = engine.agy_auth.agy_line_mode(&bin, &[], &tmp, &path, &help);
            #[cfg(test)]
            {
                let ended = engine.sign_ins.0.lock().unwrap().help_ended.take();
                if let Some(ended) = ended { ended() }
            }
            let _ = ended.send(());
            let _ = events.send(Event::Help(line_mode));
        })?;
        loop {
            let Ok(event) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) else { return Ok(None) };
            match event {
                Event::Help(line_mode) => return Ok(Some(line_mode)),
                Event::Connect(app, version) => self.connect(app, version, session),
                Event::Disconnect => self.detach(),
                Event::Command(Kind::Decline | Kind::Cancel, _) | Event::Stop => return Ok(None),
                #[cfg(test)]
                Event::Time(time) if time >= deadline => {
                    self.reason = Some(Failure::TimedOut);
                    return Ok(None);
                }
                Event::Command(kind, data) => {
                    let joined = kind == Kind::Input
                        && held.back_mut().is_some_and(|e| match e {
                            Event::Command(Kind::Input, last) => wire::append_input(last, &data),
                            _ => false,
                        });
                    if !joined {
                        if held.len() == EVENTS {
                            return Err(io::ErrorKind::WouldBlock.into());
                        }
                        held.push_back(Event::Command(kind, data));
                    }
                }
                _ => {}
            }
            if Instant::now() >= deadline || session.stop.load(Ordering::Acquire) { return Ok(None) }
        }
    }

    // Whether only a clean exit may add the account.
    fn launch(&mut self, lease: &Lease, bin: PathBuf, root: PathBuf, line_mode: bool, tx: SyncSender<Event>) -> io::Result<bool> {
        let path = crate::account_path::path(&lease.engine.home_dir, Some(&bin), None);
        let cfg = crate::agy_auth::private_login_config(lease.program, bin, root, path, line_mode);
        // (Room for every key held while agy's help was asked.)
        let (input, pending) = wire::write_queue();
        let child = Child(Arc::new(SpawnedPty::spawn(&cfg).map_err(|_| io::ErrorKind::Other)?), input);
        let terminal = child.0.clone();
        let mut write = std::fs::File::from(child.0.master.try_clone()?);
        thread::Builder::new().name("login-input".into()).spawn(move || {
            for (kind, data) in pending {
                let sent = if kind == Kind::Size {
                    let size = |i| u16::from_be_bytes([data[i], data[i + 1]]).clamp(1, 500);
                    terminal.resize(size(0), size(2), 0, 0)
                } else {
                    write.write_all(&data)
                };
                if sent.is_err() {
                    break;
                }
            }
        })?;
        let pid = child.0.pid;
        let mut read = std::fs::File::from(child.0.master.try_clone()?);
        let exit = tx.clone();
        thread::Builder::new().name("login-exit".into()).spawn(move || {
            let clean = olo_armada_pty::ended_unwaited(pid, true) == Some((0, None));
            let _ = exit.send(Event::Exit(clean));
        })?;
        thread::Builder::new().name("login-output".into()).spawn(move || {
            let mut buffer = Zeroizing::new([0; wire::MAX_BYTES]);
            loop {
                match read.read(&mut buffer[..]) {
                    Ok(0) => break,
                    Ok(n) => if tx.send(Event::Output(Zeroizing::new(buffer[..n].to_vec()))).is_err() { return },
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let _ = tx.send(Event::Eof);
        })?;
        self.child = Some(child);
        Ok(line_mode)
    }

    fn run(&mut self, lease: &Lease, session: &Session, bin: PathBuf, rx: mpsc::Receiver<Event>, deadline: Instant) -> io::Result<Kind> {
        use Kind::*;
        let Ok(Event::Connect(app, version)) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) else { return Ok(NoAccount) };
        self.connect(app, version, session);
        // The first reply contains only the new key. If that write
        // failed, nobody can return. A later visitor already has the key.
        if self.app.is_none() {
            return Ok(NoAccount);
        }
        if !lease.engine.login_owner(lease.program) {
            self.reason = Some(Failure::NotReady);
            return Ok(NoAccount);
        }
        let Some((mut stage, root)) = Stage::open(lease, deadline, session, &mut self.reason)? else { return Ok(NoAccount) };
        let outcome = self.staged(lease, session, (bin, root), rx, &mut stage, deadline);
        // (The program has ended, and been reaped, before the pool hears the
        // sign-in end, so nothing of it writes in the home the pool removes.)
        self.end_program();
        outcome
    }

    // Ends the program, if it runs, and reaps it.
    fn end_program(&mut self) {
        self.child.take();
    }

    // The sign-in from the pool's staging home on (`root`; none: a save the
    // pool kept for a retry).
    fn staged(&mut self, lease: &Lease, session: &Session, (bin, root): (PathBuf, Option<PathBuf>), rx: mpsc::Receiver<Event>, stage: &mut Stage, deadline: Instant) -> io::Result<Kind> {
        use Kind::*;
        let stopped = || Instant::now() >= deadline || session.stop.load(Ordering::Acquire);
        if stopped() {
            return Ok(NoAccount);
        }
        let retry = root.is_none();
        let (mut strict, mut held) = (false, VecDeque::new());
        if let Some(root) = root {
            let line_mode = lease.program == CliKind::Antigravity
                && match self.ask_help(lease, session, (&bin, &root), &rx, deadline, &mut held).inspect_err(|_| self.reason = Some(Failure::CouldNotStart))? {
                    Some(line_mode) => line_mode,
                    None => {
                        // (A Cancel discards the sign-in. After a stop the pool
                        // hears the end when the stage goes.)
                        if !stopped() {
                            stage.0.write_all(b"X")?;
                        }
                        return Ok(NoAccount);
                    }
                };
            if stopped() {
                return Ok(NoAccount);
            }
            strict = self.launch(lease, bin, root, line_mode, session.events.clone()).inspect_err(|_| self.reason = Some(Failure::CouldNotStart))?;
        } else {
            self.state = Some(SaveFailed);
            self.send(SaveFailed, &[]);
        }
        let (mut closed, mut exited, mut eof, mut clean) = (retry, retry, retry, true);
        let mut replaces = false;
        loop {
            let event = match held.pop_front() {
                Some(event) => event,
                None => {
                    let Ok(event) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) else { return Ok(NoAccount) };
                    event
                }
            };
            #[cfg(test)]
            if let Event::Time(time) = event
                && time >= deadline
            {
                self.reason = Some(Failure::TimedOut);
                return Ok(NoAccount);
            }
            if stopped() {
                return Ok(NoAccount);
            }
            let command = match event {
                Event::Connect(app, version) => {
                    self.connect(app, version, session);
                    continue;
                }
                Event::Disconnect => {
                    self.detach();
                    continue;
                }
                Event::Output(data) => {
                    let excess = (self.screen.len() + data.len()).saturating_sub(SCREEN);
                    self.screen.drain(..excess);
                    self.screen.extend_from_slice(&data);
                    self.send(Output, &data);
                    continue;
                }
                Event::Eof => {
                    eof = true;
                    None
                }
                Event::Exit(well) => {
                    exited = true;
                    clean = well;
                    None
                }
                Event::Command(kind @ (Input | Size), data) if !exited && (!closed || kind == Size) => {
                    if !self.child.as_ref().unwrap().1.push(kind, data) {
                        return Err(io::ErrorKind::WouldBlock.into());
                    }
                    continue;
                }
                Event::Command(Close, _) if !closed => {
                    closed = true;
                    None
                }
                Event::Command(Confirm, _) if matches!(self.state, Some(Standby | Renew)) => {
                    replaces = true;
                    Some(b'Y')
                }
                Event::Command(Retry, _) if self.state == Some(SaveFailed) => Some(b'R'),
                Event::Command(Decline | Cancel, _) => {
                    self.end_program();
                    stage.0.write_all(b"X")?;
                    return Ok(NoAccount);
                }
                Event::Stop => return Ok(NoAccount),
                _ => continue,
            };
            if !(exited && eof) { continue }
            if strict && !clean {
                // (agy in line mode asks for a plan once the code is accepted.
                // After a q there, 1.6.7 exits with 1 and saves nothing. Only
                // an exit with 0 adds the account, whatever another version
                // saves before that. The app keeps what agy printed.)
                self.end_program();
                self.reason = Some(Failure::Unfinished);
                stage.0.write_all(b"X")?;
                return Ok(NoAccount);
            }
            if self.child.take().is_some() {
                self.state = Some(Exited);
                self.send(Exited, &[]);
            }
            if !closed { continue }
            if stopped() { return Ok(NoAccount) }
            zeroize::Zeroize::zeroize(&mut *self.screen);
            #[cfg(test)]
            {
                let before_save = lease.engine.sign_ins.0.lock().unwrap().before_save.take();
                if let Some(before_save) = before_save { before_save() }
            }
            let outcome = stage.capture(command.unwrap_or(b'C'), deadline, session, &mut self.reason)?;
            // (The pool sees only that there is no sign-in. How the program
            // ended says whether it ever claimed one.)
            if self.reason == Some(Failure::NoSignIn) && !clean {
                self.reason = Some(Failure::Unfinished);
            }
            // (An older app can't ask this. The pool discards the sign-in when its socket closes.)
            if outcome == Renew && self.version < wire::ANY_REASON { return Ok(AlreadyActive) }
            // (After its question the pool saves nothing but the replacement.)
            if outcome == Added && replaces { return Ok(Replaced) }
            if !matches!(outcome, Standby | Renew | SaveFailed) { return Ok(outcome) }
            self.state = Some(outcome);
            self.send(outcome, &[]);
        }
    }
}

// This socket owns the clean folder. Losing it never means "capture".
// The pool's socket for one sign-in, and the sign-in's deadline.
struct Stage(UnixStream, Instant);

impl Drop for Stage {
    // The pool lets go of the program's sign-in (its staging home and its
    // lock) before it closes this socket. Waiting for that here, until the
    // deadline and for 20 s at most, means a Try Again told the outcome
    // finds the program free, unless the pool takes longer. A stop shuts
    // the socket's reading half, which ends the wait at once.
    fn drop(&mut self) {
        let _ = self.0.shutdown(Shutdown::Write);
        let until = Instant::now() + self.1.saturating_duration_since(Instant::now()).min(Duration::from_secs(20));
        let mut rest = [0; 64];
        loop {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() || self.0.set_read_timeout(Some(left)).is_err() { return }
            match self.0.read(&mut rest) {
                Ok(0) => return,
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
    }
}

impl Stage {
    // None: the pool refused the sign-in, and `why` says why.
    fn open(lease: &Lease, deadline: Instant, session: &Session, why: &mut Option<Failure>) -> io::Result<Option<(Self, Option<PathBuf>)>> {
        *why = Some(Failure::NotReady);
        let pool = &lease.engine.pool;
        let mut id = [0; 8];
        getrandom::fill(&mut id).map_err(|_| io::ErrorKind::Other)?;
        let id = format!("{:016x}", u64::from_le_bytes(id));
        let program = lease.program.as_str();
        let root = pool.folder(&lease.engine.home_dir).ok_or(io::ErrorKind::NotFound)?.join("managed").join(program).join(format!(".login-{id}"));
        let mut stream = crate::pool::connect_to(pool.host().ok_or(io::ErrorKind::NotFound)?)?;
        *session.pool.lock().unwrap() = Some(stream.try_clone()?);
        if session.stop.load(Ordering::Acquire) || Instant::now() >= deadline {
            return Err(io::ErrorKind::Interrupted.into());
        }
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        let request = serde_json::json!({"do":"login","provider":program,"operation":id});
        writeln!(stream, "{request}")?;
        let mut stage = Self(stream, deadline);
        let root = match stage.reply(deadline)? {
            b'O' => Some(root),
            b'R' => None,
            b'N' => {
                *why = stage.refusal(deadline);
                return Ok(None);
            }
            // (Not its answer to a sign-in. The pool doesn't manage this
            // program, or doesn't know this daemon.)
            _ => return Ok(None),
        };
        *why = None;
        Ok(Some((stage, root)))
    }

    fn reply(&mut self, deadline: Instant) -> io::Result<u8> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        self.0.set_read_timeout(Some(remaining.min(Duration::from_secs(20))))?;
        let mut reply = [0];
        self.0.read_exact(&mut reply)?;
        Ok(reply[0])
    }

    // Why the pool refused: the letter after its `N`. None: an older pool,
    // which closes the socket there, or a letter from a later one.
    fn refusal(&mut self, deadline: Instant) -> Option<Failure> {
        Some(match self.reply(deadline).ok()? {
            b'm' => Failure::NoSignIn,
            b'u' => Failure::Unreadable,
            b'n' => Failure::Unnamed,
            b'x' => Failure::Mixed,
            b'k' => Failure::OtherKind,
            b't' => Failure::InTokenManager,
            b'c' => Failure::Changed,
            b'b' => Failure::Busy,
            b'f' => Failure::NotReady,
            _ => return None,
        })
    }

    fn capture(&mut self, command: u8, deadline: Instant, session: &Session, why: &mut Option<Failure>) -> io::Result<Kind> {
        // (Asked under the lock a stop takes, so never once a stop has come.)
        let mut pool = session.pool.lock().unwrap();
        if session.stop.load(Ordering::Acquire) { return Ok(Kind::NoAccount) }
        *why = Some(Failure::NotReady);
        self.0.write_all(&[command])?;
        // (From here on it can save the account and still not answer.)
        *why = Some(Failure::NoAnswer);
        // The pool can commit as soon as it reads our command. Leave
        // that reply readable across a stop, including on a retry.
        let socket = pool.take();
        drop(pool);
        let result = self.reply(deadline);
        let mut pool = session.pool.lock().unwrap();
        *pool = socket;
        if session.stop.load(Ordering::Acquire) {
            let _ = self.0.shutdown(Shutdown::Read);
        }
        drop(pool);
        let answer = result?;
        *why = None;
        Ok(match answer {
            b'A' => {
                let _ = self.0.write_all(b"D");
                Kind::Added
            },
            b'?' => Kind::Standby,
            b'R' => Kind::SaveFailed,
            b'B' => Kind::InUse,
            // (An older pool closes the socket here. It can't replace this sign-in.)
            b'=' if self.reply(deadline).is_ok_and(|more| more == b'?') => Kind::Renew,
            b'=' => Kind::AlreadyActive,
            b'N' => {
                *why = self.refusal(deadline);
                Kind::NoAccount
            }
            _ => Kind::NoAccount,
        })
    }
}

#[cfg(test)]
impl Sessions {
    pub(super) fn expire(&self, cli: CliKind) {
        let events = self.0.lock().unwrap().live[&cli].events.clone();
        events.send(Event::Time(Instant::now() + DEADLINE)).unwrap();
    }
    pub(super) fn detached(&self, cli: CliKind) -> bool {
        self.0.lock().unwrap().live.get(&cli).is_some_and(|s| !matches!(*s.visit.lock().unwrap(), Visit::Attached))
    }
    // Runs `then` on the next sign-in's worker once it has freed its
    // program, before the app hears the outcome.
    pub(super) fn between_release_and_reply(&self, then: impl FnOnce() + Send + 'static) {
        self.0.lock().unwrap().between = Some(Box::new(then));
    }
    fn before_reply(&self) {
        let between = self.0.lock().unwrap().between.take();
        if let Some(between) = between {
            between()
        }
    }
    // Runs `then` once the next help of agy has exited and been reaped,
    // before the sign-in that asked it goes on.
    pub(super) fn when_help_ended(&self, then: impl FnOnce() + Send + 'static) {
        self.0.lock().unwrap().help_ended = Some(Box::new(then));
    }
    // Runs `then` on the next sign-in's worker just before it asks the pool
    // to save.
    pub(super) fn before_save(&self, then: impl FnOnce() + Send + 'static) {
        self.0.lock().unwrap().before_save = Some(Box::new(then));
    }
}

#[cfg(test)]
impl ArmadaEngine {
    // Holds the terminal worker at a full command queue, and gives `run`
    // the pool's end of the socket and a second handle on the daemon's.
    // A hard stop ends the daemon's wait on the pool even when the worker
    // can't take another command, and the pool hears nothing yet.
    pub(super) fn with_busy_login(self: &Arc<Self>, program: CliKind, user: UserIdentity, run: impl FnOnce(UnixStream, UnixStream)) {
        let (pool, peer) = UnixStream::pair().unwrap();
        let daemon = pool.try_clone().unwrap();
        let (events, _rx) = mpsc::sync_channel(1);
        events.send(Event::Disconnect).unwrap();
        let session =
            Arc::new(Session { owner: user, key: Zeroizing::new([0; wire::KEY_BYTES]), events, stop: false.into(), pool: Mutex::new(Some(pool)), visit: Mutex::default(), recheck: Mutex::default() });
        assert!(self.sign_ins.0.lock().unwrap().live.insert(program, session).is_none());
        let mut lease = Lease { engine: self.clone(), program, released: None };
        run(peer, daemon);
        lease.release();
        self.sign_ins.before_reply();
    }
}

#[cfg(test)]
#[path = "../../../tools/dev/test_child.rs"]
mod test_child;

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd as _;

    /// A disconnected dialog may return. A local process that has exited
    /// cannot, even if the daemon cannot open a new descriptor to wait.
    #[test]
    fn a_confirmed_local_exit_releases_the_sign_in_without_a_wait_socket() {
        let mut child = std::process::Command::new("/bin/true").env_clear().spawn().unwrap();
        let pid = child.id();
        let pinned = super::super::waits::exit_fd(pid).map(olo_armada_proto::Asker);
        assert!(test_child::wait(&mut child, Instant::now() + Duration::from_secs(5)).success());
        let disconnect = |local: Option<LocalClient>| {
            let (events, worker) = mpsc::sync_channel(2);
            let owner = UserIdentity { handle: "zoe".into(), email: String::new(), display_name: String::new(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } };
            let session =
                Arc::new(Session { owner, key: Zeroizing::new([0; wire::KEY_BYTES]), events, stop: false.into(), pool: Mutex::default(), visit: Mutex::default(), recheck: Mutex::default() });
            assert!(session.attach());
            session.clone().detach(local, || Err(io::Error::from_raw_os_error(libc::EMFILE)));
            assert!(matches!(worker.try_recv(), Ok(Event::Disconnect)));
            let canceled = matches!(worker.try_recv(), Ok(Event::Command(Kind::Cancel, _)));
            assert_eq!(session.attach(), !canceled, "only a disconnected session should accept another visit");
            canceled
        };
        assert!(!disconnect(None), "a lost relay must allow reconnect");
        assert!(!disconnect(Some(LocalClient::Pid(std::process::id()))), "the local process can still return");
        let gone = disconnect(Some(LocalClient::Pid(pid)));
        let seen = pinned.map(|fd| disconnect(Some(LocalClient::Held(fd))));
        assert!(gone && seen != Some(false), "reaped local process left a sign-in open (PID {gone}, pidfd {seen:?})");
    }

    #[test]
    fn ending_a_private_login_stops_helpers_after_the_leader_exits() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::agy_auth::private_login_config(CliKind::Codex, "/bin/sh".into(), dir.path().to_owned(), "/usr/bin:/bin".into(), false);
        cfg.argv = vec!["/bin/sh".into(), "-c".into(), "trap '' HUP; sleep 6 & exit 0".into()];
        let child = Child(Arc::new(SpawnedPty::spawn(&cfg).unwrap()), wire::write_queue().0);
        let master = child.0.master.try_clone().unwrap();
        let hung_up = |within| {
            let mut fd = libc::pollfd { fd: master.as_raw_fd(), events: 0, revents: 0 };
            // SAFETY: one poll entry for the private terminal held by this test.
            assert!(unsafe { libc::poll(&mut fd, 1, within) } >= 0);
            fd.revents & libc::POLLHUP != 0
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while child.0.ended().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(child.0.ended(), Some(0), "the login program did not exit");
        assert!(!hung_up(0), "the helper must still hold the terminal");
        drop(child);
        assert!(hung_up(2000), "a helper survived the end of the private login");
    }
}
