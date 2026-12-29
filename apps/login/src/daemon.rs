//! The display manager: the seat's terminal, the greeter's session, the
//! workers of a login, and the person's session once they're in.
//!
//! One loop, fed by a thread for each thing that talks (the greeter's
//! connection, each worker's output, Remote Desktop's service), so
//! nothing waits on another.
//!
//! Before sign-in, the enrolled person's Remote Desktop service may take
//! a device to the login screen (`olo_greet::remote`). This daemon checks
//! who asks, passes it a connection to the login screen's app_server,
//! keeps the login screen to that person and Olo's session while the
//! device is there, and tells the service of each wrong password and,
//! once the session has started, of the sign-in. A session starting is
//! never stopped for a device. It never reads the Remote Desktop
//! password.

use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    os::{
        fd::{AsFd, AsRawFd, RawFd},
        unix::net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
        mpsc,
    },
    time::{Duration, Instant},
};

use olo_greet::{
    AnswerText, Event, FromWorker, PromptKind, Request, Session, ToWorker, Way,
    remote::{self, FromLogin, Refusal, RemoteDevice, ToLogin},
    sessions::OLO,
};

/// How the daemon runs.
pub struct Config {
    /// A test (`--test DIR`): no seat or terminal; PAM's stack from
    /// `DIR/pam`, the people, sessions and Remote Desktop's enrolled
    /// person from `DIR/root`, the sockets `DIR/greeter.sock` and
    /// `DIR/remote-desktop.sock`, and the login screen's app_server's
    /// socket at `DIR/remote-greeter.sock` (the test's own). The test is
    /// the greeter; the greeter's session runs only where the test has a
    /// stand-in for olo-session (`DIR/programs/olo-session`).
    pub test: Option<PathBuf>,
    /// Where Olo's programs are (the greeter's session runs
    /// `olo-session` from there, as the greeter's user).
    pub programs: PathBuf,
    /// The seat's terminal.
    pub vt: u32,
}

/// A session to start: its worker, its command and its environment.
type Launch = (u64, Vec<String>, Vec<(String, String)>);

/// The greeter's own user (data/sysusers).
const GREETER_USER: &str = "olo-greeter";
/// The longest Plymouth's boot splash waits for the login screen before
/// it gives the console back (`plymouth.rs`).
const SPLASH_WAITS: std::time::Duration = std::time::Duration::from_secs(30);

enum Msg {
    Greeter(UnixStream),
    Asked(u64, Request),
    GreeterGone(u64),
    /// Remote Desktop's service connected (holding one of
    /// [`MOST_CALLERS`] places), asked, went.
    Remote(UnixStream, Slot),
    RemoteAsked(u64, ToLogin),
    RemoteGone(u64),
    Worker(u64, FromWorker),
    WorkerGone(u64),
    /// The login screen hasn't come since Plymouth let go of the screen.
    SplashLate,
}

/// Plymouth's boot splash, as the login screen takes over from it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Splash {
    /// Gone (or never there: a test, a restart of the daemon).
    Gone,
    /// Showing the boot.
    Showing,
    /// Told to let go of the screen for the login screen's session.
    LetGo,
}

/// What a worker is for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Role {
    /// The greeter's own session.
    GreeterSession,
    /// The greeter assigns a number to each attempt on its connection.
    Login(Way, Option<u64>),
}

struct Worker {
    role: Role,
    child: Child,
    /// It has asked something.
    asked: bool,
    /// It began while the account was locked and refuses any password. The
    /// answer to this, its first question, goes to another login
    /// (`Daemon::answer`).
    outdated: Option<String>,
    /// The question the person was answering and the password they typed for
    /// it, kept until this login asks something or lets them in. Until then a
    /// lockout it tells of shows with its refusal, not before.
    held: Option<(String, AnswerText)>,
    /// It said the person is in.
    authenticated: bool,
    /// Its session was asked for (now, or once the greeter's session
    /// has gone): from then on nothing stops it, and the greeter that
    /// asked is told no more of it.
    launching: bool,
    /// Its session started.
    started: bool,
}

struct Daemon {
    config: Config,
    tx: mpsc::Sender<Msg>,
    workers: HashMap<u64, Worker>,
    next: u64,
    /// The greeter connected now (its number and where to write).
    greeter: Option<(u64, UnixStream)>,
    /// The person logging in.
    user: Option<String>,
    /// The session to start once the greeter has gone: the winning
    /// worker, the command and its environment.
    pending: Option<Launch>,
    /// The greeter's session, to start once its worker is in.
    pending_greeter: Option<Launch>,
    /// Why the last session asked for didn't start ([`Event::Error`]), for
    /// the next greeter (the one that asked has gone by then).
    unstarted: Option<Event>,
    splash: Splash,
    /// The greeter's sessions in a row that ended with no greeter ever
    /// connecting (Olo can't draw here: no GPU it can render on).
    failed_greeters: u32,
    /// A greeter connected in the session now.
    greeter_seen: bool,
    /// Remote Desktop's services connected now, by number: where each
    /// is answered, till it asks.
    callers: HashMap<u64, UnixStream>,
    /// The device at the login screen now.
    remote: Option<Attached>,
}

/// A device at the login screen, through the enrolled person's service.
struct Attached {
    id: u64,
    /// The service's connection.
    stream: UnixStream,
    device: RemoteDevice,
    /// The enrolled person: who alone may sign in meanwhile.
    user: String,
    /// The worker whose session the device signed in to, once its
    /// password passed: the service hears [`FromLogin::SignedIn`] when
    /// that session has started.
    winner: Option<u64>,
}

/// Remote Desktop's connections open at once, at most: the enrolled
/// person's service needs one.
const MOST_CALLERS: usize = 4;
/// The longest a caller has to send its whole request once connected
/// (the person's service sends it at once): a caller that says nothing
/// gives its place back.
const REQUEST_DEADLINE: Duration = Duration::from_secs(10);
/// How long an accept loop waits after `accept` fails, at first and at
/// most (doubling each time in between).
const ACCEPT_PAUSE: (Duration, Duration) = (Duration::from_millis(10), Duration::from_secs(1));

/// One of the [`MOST_CALLERS`] places, held while its connection is
/// read (by its thread), given back as that ends.
struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, SeqCst);
    }
}

/// After this many greeter sessions in a row that never showed, the seat
/// goes to another login screen for this boot (`hand_over`).
const GREETER_TRIES: u32 = 3;
/// What olo-login exits with having handed over: systemd doesn't start it
/// again for it (`RestartPreventExitStatus`, data/systemd/olo-login.service).
pub const HANDED_OVER: i32 = 75;
/// Where it says why, for Olo Doctor.
pub const HANDED_OVER_NOTE: &str = "/run/olo-login/handed-over";

/// Where the daemon listens for the greeter.
fn greeter_socket(config: &Config) -> PathBuf {
    config.test.as_ref().map_or_else(olo_greet::socket_path, |dir| dir.join("greeter.sock"))
}

pub fn run(config: Config) -> i32 {
    let socket = greeter_socket(&config);
    if let Some(dir) = socket.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::remove_file(&socket);
    let listener = match UnixListener::bind(&socket) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("olo-login: {}: {e}", socket.display());
            return 1;
        }
    };
    if config.test.is_none() {
        // Only the greeter's user may connect.
        give_to_greeter(&socket);
        // What an earlier run left of the greeter's sessions (they're
        // logind's, not this service's: restarted, olo-login started a
        // second greeter beside the first, both drawing): ended.
        if let Some(uid) = greeter_uid()
            && olo_system::power::terminate_user(uid).is_ok()
        {
            eprintln!("olo-login: ended the login screen's sessions left from before");
        }
    }
    let (tx, rx) = mpsc::channel();
    let accept = tx.clone();
    std::thread::spawn(move || accept_each(|| Ok(listener.accept()?.0), std::thread::sleep, |stream| accept.send(Msg::Greeter(stream)).is_ok()));
    // Remote Desktop's service: anyone may connect, and the peer's user
    // is checked against the enrolled person's (here, and again as it
    // asks: `remote_asked`).
    let remote_socket = match &config.test {
        Some(dir) => dir.join("remote-desktop.sock"),
        None => PathBuf::from(remote::SOCKET),
    };
    let _ = std::fs::remove_file(&remote_socket);
    match UnixListener::bind(&remote_socket) {
        Ok(listener) => {
            set_mode(&remote_socket, 0o666);
            let (accept, test, live) = (tx.clone(), config.test.clone(), Arc::new(AtomicUsize::new(0)));
            std::thread::spawn(move || {
                let each = |stream: UnixStream| {
                    // Turned away here, before a thread is spent on them or
                    // their descriptor waits in the loop's queue: anyone but
                    // the enrolled person's service, and any past
                    // MOST_CALLERS at once.
                    let why = if enrolled_caller(&stream, test.as_deref()).is_none() {
                        Some(Refusal::NotEnrolled)
                    } else if live.load(SeqCst) >= MOST_CALLERS {
                        Some(Refusal::Busy)
                    } else {
                        None
                    };
                    if let Some(why) = why {
                        let _ = (&stream).write_all(&remote::line(&FromLogin::Refused { why }));
                        return true;
                    }
                    live.fetch_add(1, SeqCst);
                    accept.send(Msg::Remote(stream, Slot(Arc::clone(&live)))).is_ok()
                };
                accept_each(|| Ok(listener.accept()?.0), std::thread::sleep, each)
            });
        }
        Err(e) => eprintln!("olo-login: {}: {e} (Remote Desktop can't reach the login screen)", remote_socket.display()),
    }
    let splash = if config.test.is_none() && crate::plymouth::Splash::system().running() { Splash::Showing } else { Splash::Gone };
    let mut d = Daemon::new(config, tx, splash);
    d.greeter_session();
    for msg in rx {
        d.handle(msg);
    }
    0
}

/// Each connection `accept` takes, given to `each` (false: stop). Out of
/// descriptors or memory (EMFILE, ENFILE, ENOBUFS, ENOMEM), `accept`
/// fails again at once until something is closed, so after a failure the
/// loop pauses (`wait`), a little longer each time, instead of spinning.
fn accept_each(mut accept: impl FnMut() -> std::io::Result<UnixStream>, mut wait: impl FnMut(Duration), mut each: impl FnMut(UnixStream) -> bool) {
    let mut pause = ACCEPT_PAUSE.0;
    loop {
        match accept() {
            Ok(stream) => {
                pause = ACCEPT_PAUSE.0;
                if !each(stream) {
                    return;
                }
            }
            // (A caller gone before it was taken, or a signal: the next.)
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted || e.raw_os_error() == Some(libc::ECONNABORTED) => {}
            Err(e) => {
                if pause == ACCEPT_PAUSE.0 {
                    eprintln!("olo-login: a connection couldn't be taken: {e}");
                }
                wait(pause);
                pause = (pause * 2).min(ACCEPT_PAUSE.1);
            }
        }
    }
}

/// A caller's request: its first line, whole within
/// [`REQUEST_DEADLINE`] of its connecting and at most
/// [`remote::MOST_LINE`] long. None: nothing in time, too much, or
/// nothing olo-login reads.
fn request(stream: &UnixStream) -> Option<ToLogin> {
    let until = Instant::now() + REQUEST_DEADLINE;
    let (mut line, mut chunk) = (Vec::new(), [0u8; 512]);
    loop {
        if let Some(end) = line.iter().position(|&b| b == b'\n') {
            return serde_json::from_slice(&line[..end]).ok().filter(|_| end <= remote::MOST_LINE);
        }
        let left = until.saturating_duration_since(Instant::now());
        if line.len() > remote::MOST_LINE || left.is_zero() {
            return None;
        }
        stream.set_read_timeout(Some(left)).ok()?;
        match (&*stream).read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => line.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
}

/// Whether `stream`'s peer has closed it: a peek finds its end (or an
/// error), not something to read or nothing yet.
fn hung_up(stream: &UnixStream) -> bool {
    let mut byte = 0u8;
    // SAFETY: one byte of ours; MSG_PEEK leaves anything there to read.
    let n = unsafe { libc::recv(stream.as_raw_fd(), (&raw mut byte).cast(), 1, libc::MSG_PEEK | libc::MSG_DONTWAIT) };
    n == 0 || (n < 0 && !matches!(std::io::Error::last_os_error().kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted))
}

fn set_mode(path: &Path, mode: libc::mode_t) {
    let Ok(c) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) else { return };
    // SAFETY: chmod on our own path.
    unsafe { libc::chmod(c.as_ptr(), mode) };
}

/// The peer's user and process (`SO_PEERCRED`): who connected.
fn peer(stream: &UnixStream) -> Option<(u32, i32)> {
    // SAFETY: an all-zero ucred is valid, and getsockopt writes at most
    // `len` bytes into it.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    let got = unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len) };
    (got == 0).then_some((cred.uid, cred.pid))
}

/// User `uid`'s name: the system's (NSS), or a test's own `root/etc/passwd`.
fn name_of(uid: u32, test_root: Option<&Path>) -> Option<String> {
    if let Some(root) = test_root {
        let text = std::fs::read_to_string(root.join("etc/passwd")).ok()?;
        return text.lines().find_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            (f.len() > 2 && f[2].parse() == Ok(uid)).then(|| f[0].to_owned())
        });
    }
    // SAFETY: getpwuid_r into a buffer of ours.
    unsafe {
        let mut pw: libc::passwd = std::mem::zeroed();
        let mut out: *mut libc::passwd = std::ptr::null_mut();
        let mut buf = vec![0 as libc::c_char; 4096];
        (libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr(), buf.len(), &mut out) == 0 && !out.is_null()).then(|| std::ffi::CStr::from_ptr(pw.pw_name).to_string_lossy().into_owned())
    }
}

/// The enrolled person, if `stream`'s peer is their Remote Desktop
/// service: their user (by name: a test's own `root/etc/passwd`), and,
/// on the computer itself, their `olo-remote-desktop.service`. `test`: a
/// test's folder ([`Config::test`]).
fn enrolled_caller(stream: &UnixStream, test: Option<&Path>) -> Option<String> {
    let test_root = test.map(|dir| dir.join("root"));
    let enrolled = remote::enrolled(test_root.as_deref().unwrap_or(Path::new("/")), test_root.is_none())?;
    let (uid, pid) = peer(stream)?;
    let in_unit = test_root.is_some() || olo_system::systemd::user_unit_of(pid).as_deref() == Some("olo-remote-desktop.service");
    (name_of(uid, test_root.as_deref()).as_ref() == Some(&enrolled) && in_unit).then_some(enrolled)
}

/// A new listening socket for the login screen's app_server, which its
/// session inherits: root's alone, so only this daemon can connect.
fn greeter_listener() -> Option<UnixListener> {
    let path = Path::new(remote::GREETER_SOCKET);
    let _ = std::fs::remove_file(path);
    // (Made private before it can be connected to: bound under a mask
    // that leaves nobody else any access.)
    // SAFETY: umask has no failure; set back at once.
    let mask = unsafe { libc::umask(0o177) };
    let bound = UnixListener::bind(path);
    unsafe { libc::umask(mask) };
    bound.map_err(|e| eprintln!("olo-login: {}: {e} (Remote Desktop can't reach the login screen)", path.display())).ok()
}

/// The socket the greeter's user's (it alone may connect).
fn give_to_greeter(path: &Path) {
    let Ok(name) = std::ffi::CString::new(GREETER_USER) else { return };
    let Ok(c) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) else { return };
    // SAFETY: getpwnam's entry read at once; chown and chmod on our path.
    unsafe {
        let pw = libc::getpwnam(name.as_ptr());
        if !pw.is_null() {
            libc::chown(c.as_ptr(), (*pw).pw_uid, (*pw).pw_gid);
        }
        libc::chmod(c.as_ptr(), 0o600);
    }
}

impl Daemon {
    fn new(config: Config, tx: mpsc::Sender<Msg>, splash: Splash) -> Daemon {
        Daemon {
            config,
            tx,
            workers: HashMap::new(),
            next: 1,
            greeter: None,
            user: None,
            pending: None,
            pending_greeter: None,
            unstarted: None,
            splash,
            failed_greeters: 0,
            greeter_seen: false,
            callers: HashMap::new(),
            remote: None,
        }
    }

    fn id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    /// Login numbers belong to one connection. A replacement greeter
    /// can reuse the numbers, but cannot take over a pending login.
    fn set_greeter(&mut self, greeter: Option<(u64, UnixStream)>) {
        // The reader holds a second descriptor. Stop it too, so both
        // the reader and the old greeter see EOF.
        if let Some((_, old)) = self.greeter.take() {
            let _ = old.shutdown(std::net::Shutdown::Both);
        }
        self.stop_logins(None);
        self.greeter = greeter;
    }

    /// Whether there was a greeter to tell.
    fn tell(&mut self, e: &Event) -> bool {
        let Some((_, s)) = &mut self.greeter else { return false };
        let line = serde_json::to_string(e).unwrap_or_default();
        let told = writeln!(s, "{line}").and_then(|_| s.flush()).is_ok();
        if !told {
            self.set_greeter(None);
        }
        told
    }

    /// A worker started: `--worker` with its way (or the greeter's
    /// session) and user, its output read on a thread; `keep`, a
    /// descriptor it inherits (the login screen's listening socket). Else
    /// why it couldn't (no process to be had; olo-login's program gone for
    /// a moment, as an upgrade replaces it).
    fn spawn(&mut self, role: Role, user: &str, keep: Option<RawFd>) -> std::io::Result<u64> {
        let way = match role {
            Role::GreeterSession => "greeter",
            Role::Login(Way::Password, _) => "password",
        };
        // (Upgraded since it started: the program in its place now.)
        let exe = std::env::current_exe()?;
        let exe = exe.to_str().and_then(|s| s.strip_suffix(" (deleted)")).map(PathBuf::from).unwrap_or(exe);
        let mut cmd = Command::new(exe);
        cmd.args(["--worker", way, user, "--vt", &self.config.vt.to_string()]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
        if let Some(dir) = &self.config.test {
            cmd.arg("--test").arg(dir);
        }
        if let Some(fd) = keep {
            use std::os::unix::process::CommandExt as _;
            // SAFETY: only fcntl, async-signal-safe, between fork and exec.
            unsafe {
                cmd.pre_exec(move || {
                    if libc::fcntl(fd, libc::F_SETFD, 0) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let mut child = cmd.spawn().inspect_err(|e| eprintln!("olo-login: a worker couldn't start: {e}"))?;
        let id = self.id();
        let output = child.stdout.take().expect("stdout is piped");
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                if let Ok(m) = serde_json::from_str(&line)
                    && tx.send(Msg::Worker(id, m)).is_err()
                {
                    return;
                }
            }
            let _ = tx.send(Msg::WorkerGone(id));
        });
        self.workers.insert(id, Worker { role, child, asked: false, outdated: None, held: None, authenticated: false, launching: false, started: false });
        Ok(id)
    }

    fn send(&mut self, id: u64, m: &ToWorker) {
        if let Some(w) = self.workers.get_mut(&id)
            && let Some(input) = &mut w.child.stdin
            && let Err(e) = olo_greet::write_line(input, m)
        {
            // A worker waiting for an answer or a session command stops at EOF.
            w.child.stdin = None;
            eprintln!("olo-login: couldn't send a message to a worker: {e}");
        }
    }

    /// A login begins for `user`, in the place of any under way. If they
    /// have typed a password, `held` is what they were asked and what they
    /// typed, for the new login to be given.
    ///
    /// The password, typed: it's what opens the person's keyring
    /// (pam_olo_keyring), so a login by face or fingerprint left it locked
    /// (Ben, 2026-11-15: "just make the login require typing the password --
    /// simple"). The face and the fingerprint unlock the lock screen, once
    /// logged in.
    fn begin(&mut self, user: String, login: Option<u64>, held: Option<(String, AnswerText)>) {
        self.stop_logins(None);
        match self.spawn(Role::Login(Way::Password, login), &user, None) {
            Ok(id) => {
                if let Some(w) = self.workers.get_mut(&id) {
                    w.held = held;
                }
            }
            Err(e) => {
                self.tell(&Event::Failed { login, by: Way::Password, reason: format!("the login couldn't start: {}", olo_greet::without_code(&e.to_string())), wrong: Some(false) });
            }
        }
        self.user = Some(user);
    }

    /// The person's answer to the login under way.
    fn answer(&mut self, login: Option<u64>, text: Option<AnswerText>) {
        let Some((&id, w)) = self.workers.iter_mut().find(|(_, w)| w.role == Role::Login(Way::Password, login) && !w.authenticated) else { return };
        // pam_faillock decides as a login begins, long before the person
        // types: one that began while the account was locked refuses the
        // right password after the lock has ended too, with the minutes
        // there were then. Another decides now.
        if text.is_some()
            && let Some(question) = w.outdated.take()
            && let Some(user) = self.user.clone()
        {
            return self.begin(user, login, text.map(|password| (question, password)));
        }
        self.send(id, &ToWorker::Answer { text });
    }

    /// The workers of the login under way stopped (another chosen, given
    /// up, or one of them won: `but`). One whose session is starting or
    /// has started is never stopped.
    fn stop_logins(&mut self, but: Option<u64>) {
        if but.is_none() {
            self.user = None;
        }
        let ids: Vec<u64> = self.workers.iter().filter(|(id, w)| matches!(w.role, Role::Login(..)) && Some(**id) != but && !w.launching).map(|(id, _)| *id).collect();
        for id in ids {
            if let Some(mut w) = self.workers.remove(&id) {
                // SAFETY: our child.
                unsafe { libc::kill(w.child.id() as i32, libc::SIGTERM) };
                let _ = w.child.wait();
            }
        }
    }

    /// The greeter's session, on the seat's terminal, unless a person's
    /// session is on it. (In a test, only where the test has a stand-in
    /// for olo-session.)
    fn greeter_session(&mut self) {
        let session = self.config.programs.join("olo-session");
        let test = self.config.test.is_some();
        if test && !session.is_file() || self.workers.values().any(|w| w.role == Role::GreeterSession || w.started) {
            return;
        }
        if self.splash == Splash::Showing {
            // Plymouth lets go of the screen first; it quits once the login
            // screen shows (or gives the console back if it doesn't).
            crate::plymouth::Splash::system().deactivate();
            self.splash = Splash::LetGo;
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                std::thread::sleep(SPLASH_WAITS);
                let _ = tx.send(Msg::SplashLate);
            });
        }
        if !test {
            crate::vt::activate(self.config.vt);
        }
        // Its app_server takes Remote Desktop's devices on a socket of
        // this session's own, made now; the session has the only copy.
        let listener = if test { None } else { greeter_listener() };
        let id = match self.spawn(Role::GreeterSession, GREETER_USER, listener.as_ref().map(|l| l.as_raw_fd())) {
            Ok(id) => id,
            Err(_) => {
                self.splash_gone(false);
                // Nothing would start it again, and the seat would have
                // neither a desktop nor a login screen: olo-login ends,
                // and systemd starts it again (`Restart=`), or gives the
                // seat to the computer's other login screen where that
                // keeps failing (`OnFailure=`). Never with a person's
                // session there or starting: its end comes back here.
                if !self.workers.values().any(|w| w.launching) {
                    eprintln!("olo-login: the login screen couldn't be started; ending, to be started again");
                    std::process::exit(1);
                }
                return;
            }
        };
        let socket = greeter_socket(&self.config);
        let mut env = vec![
            ("OLO_LOGIN_SOCKET".into(), socket.display().to_string()),
            ("XDG_SESSION_DESKTOP".into(), "olo-greeter".into()),
            ("XDG_CURRENT_DESKTOP".into(), "Olo".into()),
            ("PATH".into(), format!("{}:/usr/local/bin:/usr/bin:/bin", self.config.programs.display())),
        ];
        if let Some(l) = &listener {
            env.push((remote::LISTEN_FD_ENV.into(), l.as_raw_fd().to_string()));
        }
        drop(listener);
        // (Its PAM lets it in without a question.)
        self.pending_greeter = Some((id, vec![session.display().to_string(), "--tty-udev".into(), "--greeter".into()], env));
    }

    /// Plymouth quit, its last picture left for the login screen
    /// (`keep`), else the console given back.
    fn splash_gone(&mut self, keep: bool) {
        if self.splash != Splash::Gone {
            crate::plymouth::Splash::system().quit(keep);
            self.splash = Splash::Gone;
        }
    }

    fn root(&self) -> PathBuf {
        self.config.test.as_ref().map_or_else(|| PathBuf::from("/"), |d| d.join("root"))
    }

    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Remote(stream, slot) => {
                let id = self.id();
                let Ok(reader) = stream.try_clone() else { return };
                let tx = self.tx.clone();
                std::thread::spawn(move || {
                    // (Its place given back as this ends.)
                    let _slot = slot;
                    if let Some(asked) = request(&reader) {
                        if tx.send(Msg::RemoteAsked(id, asked)).is_err() {
                            return;
                        }
                        // Then only its end: the service gone, or olo-login
                        // done with it (which shuts the connection down).
                        let _ = reader.set_read_timeout(None);
                        let _ = std::io::copy(&mut (&reader).take(remote::MOST_LINE as u64), &mut std::io::sink());
                    }
                    let _ = tx.send(Msg::RemoteGone(id));
                });
                self.callers.insert(id, stream);
            }
            Msg::RemoteAsked(id, asked) => self.remote_asked(id, asked),
            Msg::RemoteGone(id) => {
                self.callers.remove(&id);
                if self.remote.as_ref().is_some_and(|r| r.id == id) {
                    self.remote_gone();
                }
            }
            Msg::Greeter(stream) => {
                self.greeter_seen = true;
                self.failed_greeters = 0;
                let id = self.id();
                let Ok(reader) = stream.try_clone() else { return };
                let tx = self.tx.clone();
                std::thread::spawn(move || {
                    for r in olo_greet::messages(reader) {
                        if tx.send(Msg::Asked(id, r)).is_err() {
                            return;
                        }
                    }
                    let _ = tx.send(Msg::GreeterGone(id));
                });
                self.set_greeter(Some((id, stream)));
                // The login screen is up: the boot splash makes way.
                self.splash_gone(true);
                // (A greeter come back while a device is at the login
                // screen shows it.)
                if let Some(r) = &self.remote {
                    let device = Some(r.device.clone());
                    self.tell(&Event::Remote { device });
                }
            }
            Msg::GreeterGone(id) => {
                if self.greeter.as_ref().is_some_and(|(g, _)| *g == id) {
                    self.set_greeter(None);
                }
            }
            Msg::Asked(id, request) => {
                if self.greeter.as_ref().is_none_or(|(g, _)| *g != id) {
                    return;
                }
                self.asked(request);
            }
            Msg::Worker(id, m) => self.heard(id, m),
            Msg::WorkerGone(id) => self.gone(id),
            Msg::SplashLate => {
                if self.splash == Splash::LetGo {
                    eprintln!("olo-login: the login screen didn't show; the console is back");
                    self.splash_gone(false);
                }
            }
        }
    }

    fn asked(&mut self, request: Request) {
        match request {
            Request::Users => {
                let users = self.users();
                self.tell(&Event::Users { users });
                // (After them: the greeter begins a login as they come,
                // and what it showed before goes. Kept for the next where
                // this one has gone.)
                if let Some(why) = self.unstarted.take()
                    && !self.tell(&why)
                {
                    self.unstarted = Some(why);
                }
            }
            Request::Sessions => {
                let sessions = self.sessions();
                self.tell(&Event::Sessions { sessions });
            }
            Request::Begin { user, login } => {
                // Invariant 13 (#152): while a device is at the login
                // screen, only the enrolled person signs in.
                if let Some(r) = self.remote.as_ref().filter(|r| r.user != user) {
                    let reason = format!("Only {} can sign in while a device is connected.", r.user);
                    self.tell(&Event::Error { login, reason, cause: None });
                    return;
                }
                self.begin(user, login, None);
            }
            Request::Answer { text, login } => self.answer(login, text),
            Request::Cancel => self.stop_logins(None),
            Request::Start { session, login } => {
                // (A session already starting isn't asked for again.)
                let Some((&winner, worker)) = self.workers.iter().find(|(_, w)| w.authenticated && !w.launching && matches!(w.role, Role::Login(..))) else {
                    self.tell(&Event::Error { login, reason: "nobody is logged in yet".into(), cause: None });
                    return;
                };
                if worker.role != Role::Login(Way::Password, login) {
                    return;
                }
                // While a device is at the login screen, Olo's session
                // alone (#152): the device is carried over to it.
                let Some(s) = self.sessions().into_iter().find(|s| s.id == session) else {
                    let reason =
                        if self.remote.is_some() && session != OLO { "Only Olo's session can start while a device is connected.".to_owned() } else { format!("there's no session called {session}") };
                    self.tell(&Event::Error { login, reason, cause: None });
                    return;
                };
                let mut env = vec![("XDG_SESSION_DESKTOP".into(), s.id.clone()), ("DESKTOP_SESSION".into(), s.id.clone()), ("XDG_CURRENT_DESKTOP".into(), s.desktop_names.join(":"))];
                // Signed in over Remote Desktop: the session starts held for
                // the device, and the service is told once it has started
                // (`heard`), to carry the device into it.
                if let Some(r) = &mut self.remote {
                    r.winner = Some(winner);
                    env.push((remote::HELD_ENV.into(), "1".into()));
                }
                if let Some(w) = self.workers.get_mut(&winner) {
                    w.launching = true;
                }
                self.tell(&Event::Started);
                let greeter_on = self.workers.values().any(|w| w.role == Role::GreeterSession);
                if greeter_on {
                    // (Started once the greeter's session has gone, which
                    // it does as the greeter quits.)
                    self.pending = Some((winner, s.command, env));
                } else {
                    self.send(winner, &ToWorker::Start { command: s.command, env });
                }
            }
            Request::Power { action } => {
                if self.config.test.is_some() {
                    eprintln!("olo-login (test): would {action:?}");
                    return;
                }
                let r = match action {
                    olo_greet::Power::Restart => olo_system::power::reboot(),
                    olo_greet::Power::PowerOff => olo_system::power::power_off(),
                    olo_greet::Power::Suspend => olo_system::power::suspend(),
                };
                if let Err(e) = r {
                    self.tell(&Event::Error { login: None, reason: e.to_string(), cause: None });
                }
            }
        }
    }

    fn heard(&mut self, id: u64, m: FromWorker) {
        let Some(role) = self.workers.get(&id).map(|w| w.role) else { return };
        match (role, m) {
            // The greeter's session: in without a question, then started.
            (Role::GreeterSession, FromWorker::Authenticated) => {
                if let Some((gid, command, env)) = self.pending_greeter.take().filter(|(g, ..)| *g == id) {
                    self.send(gid, &ToWorker::Start { command, env });
                }
            }
            (Role::GreeterSession, FromWorker::Failed { reason, .. }) => eprintln!("olo-login: the greeter's session: {reason}"),
            (Role::GreeterSession, _) => {}
            (Role::Login(way, login), FromWorker::Prompt { kind, text, locked }) => {
                let Some(w) = self.workers.get_mut(&id) else { return };
                if matches!(kind, PromptKind::Secret | PromptKind::Visible) {
                    let first = !std::mem::replace(&mut w.asked, true);
                    // (Never for another question than the one it was typed
                    // for, a verification code's for one: the person is asked
                    // that, and types the password again after.)
                    if let Some((_, password)) = w.held.take().filter(|(question, _)| kind == PromptKind::Secret && *question == text) {
                        return self.answer(login, Some(password));
                    }
                    w.outdated = (locked && first && kind == PromptKind::Secret).then(|| text.clone());
                } else if locked && w.held.is_some() && kind == PromptKind::Info {
                    return;
                }
                // (Words from a way the person hasn't set up stay quiet.)
                if way == Way::Password || kind == PromptKind::Info {
                    self.tell(&Event::Prompt { login, by: way, kind, text });
                }
            }
            (Role::Login(way, login), FromWorker::Failed { reason, wrong, cause }) => {
                let Some(w) = self.workers.get_mut(&id) else { return };
                // Its session didn't start: the greeter that asked for it
                // has gone, so the next one says so (`asked`).
                if w.launching {
                    eprintln!("olo-login: {reason}");
                    self.unstarted = Some(Event::Error { login: None, reason, cause });
                    return;
                }
                // (An account PAM refuses after the right password is no
                // wrong password.)
                let wrong = wrong && !w.authenticated;
                // A wrong password from a device at the login screen
                // counts toward its limit: the service is told, and told
                // nothing else.
                if wrong
                    && let Some(r) = &mut self.remote
                    && r.stream.write_all(&remote::line(&FromLogin::WrongPassword)).is_err()
                {
                    // (Nobody at the computer typed that password. Their own
                    // login begins.)
                    return self.remote_gone();
                }
                self.tell(&Event::Failed { login, by: way, reason, wrong: Some(wrong) });
            }
            (Role::Login(way, login), FromWorker::Authenticated) => {
                if self.workers.values().any(|w| w.authenticated) {
                    return;
                }
                if let Some(w) = self.workers.get_mut(&id) {
                    w.authenticated = true;
                    // (Let in without being asked for it.)
                    w.held = None;
                }
                self.stop_logins(Some(id));
                self.tell(&Event::Authenticated { login, by: way });
            }
            (Role::Login(..), FromWorker::Started { pid }) => {
                if let Some(w) = self.workers.get_mut(&id) {
                    w.started = true;
                }
                // The device's sign-in: its session is there now, and the
                // service carries the device into it.
                if self.remote.as_ref().is_some_and(|r| r.winner == Some(id))
                    && let Some(r) = self.remote.take()
                {
                    let mut stream = r.stream;
                    let _ = stream.write_all(&remote::line(&FromLogin::SignedIn));
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                }
                if let Some(dir) = &self.config.test {
                    let _ = std::fs::write(dir.join("started"), format!("{pid}\n"));
                }
            }
            (Role::Login(..), FromWorker::Ended) => {}
        }
    }

    /// The sessions to offer: all, or Olo's alone while a device is at
    /// the login screen.
    fn sessions(&self) -> Vec<Session> {
        let all = olo_greet::sessions::all(&self.root());
        match &self.remote {
            Some(_) => all.into_iter().filter(|s| s.id == OLO).collect(),
            None => all,
        }
    }

    /// The sessions and the people the greeter offers, told again (as
    /// a device comes and goes).
    fn tell_lists(&mut self) {
        let sessions = self.sessions();
        self.tell(&Event::Sessions { sessions });
        let users = self.users();
        self.tell(&Event::Users { users });
    }

    /// Who may log in: everyone, or the enrolled person alone while a
    /// device is at the login screen.
    fn users(&self) -> Vec<olo_greet::User> {
        let users = olo_greet::users::all(&self.root());
        match &self.remote {
            Some(r) => users.into_iter().filter(|u| u.name == r.user).collect(),
            None => users,
        }
    }

    /// Remote Desktop's service asks for the login screen for a device.
    /// Invariant 12 (#152): only the enrolled person's own service gets
    /// it, by the peer's user, and in their unit.
    fn remote_asked(&mut self, id: u64, asked: ToLogin) {
        let Some(mut stream) = self.callers.remove(&id) else { return };
        let ToLogin::LoginScreen { device } = asked;
        // (Closed with the answer, which ends its thread.)
        let refused = |stream: &mut UnixStream, why: Refusal| {
            eprintln!("olo-login: Remote Desktop's service refused the login screen: {why:?}");
            let _ = stream.write_all(&remote::line(&FromLogin::Refused { why }));
            let _ = stream.shutdown(std::net::Shutdown::Both);
        };
        // (Asked again: the enrolment may have changed since it connected.)
        let Some(user) = enrolled_caller(&stream, self.config.test.as_deref()) else {
            return refused(&mut stream, Refusal::NotEnrolled);
        };
        if self.workers.values().any(|w| w.started) {
            return refused(&mut stream, Refusal::SomeoneSignedIn);
        }
        // A session starting (its password passed, the greeter going):
        // nothing may stop it, and the login screen is going.
        if self.workers.values().any(|w| w.launching) {
            return refused(&mut stream, Refusal::Busy);
        }
        // The device before this one has gone though its thread hasn't
        // said so yet: let go now, so the next isn't turned away for it.
        if self.remote.as_ref().is_some_and(|r| hung_up(&r.stream)) {
            self.remote_gone();
        }
        if self.remote.is_some() {
            return refused(&mut stream, Refusal::Busy);
        }
        if !olo_greet::sessions::all(&self.root()).iter().any(|s| s.id == OLO) {
            return refused(&mut stream, Refusal::NoOloSession);
        }
        let path = match &self.config.test {
            Some(dir) => dir.join("remote-greeter.sock"),
            None => PathBuf::from(remote::GREETER_SOCKET),
        };
        let up = self.config.test.is_some() || self.workers.values().any(|w| w.role == Role::GreeterSession);
        let Some(login_screen) = up.then(|| UnixStream::connect(&path).ok()).flatten() else {
            return refused(&mut stream, Refusal::NoLoginScreen);
        };
        // The connection, and nothing else, to the service.
        if let Err(e) = remote::send_with_fd(stream.as_fd(), &remote::line(&FromLogin::Attached), login_screen.as_fd()) {
            eprintln!("olo-login: Remote Desktop's service can't be given the login screen: {e}");
            let _ = stream.shutdown(std::net::Shutdown::Both);
            return;
        }
        drop(login_screen);
        eprintln!("olo-login: a device connected over Remote Desktop is at the login screen");
        // Any login under way stops, the enrolled person's too: a password
        // typed at the computer before the device came must not let the
        // device in. The login screen offers the enrolled person and
        // Olo's session alone, from the start.
        self.stop_logins(None);
        self.remote = Some(Attached { id, stream, device: device.clone(), user, winner: None });
        self.tell(&Event::Remote { device: Some(device) });
        self.tell_lists();
    }

    /// The device left the login screen (or it went, or the session it
    /// signed in to didn't start): everyone may log in again, to any
    /// session. A login it began stops, or whoever is at the computer would
    /// be let in to its session. (One already starting goes on, held.)
    fn remote_gone(&mut self) {
        let Some(r) = self.remote.take() else { return };
        self.stop_logins(None);
        let _ = r.stream.shutdown(std::net::Shutdown::Both);
        eprintln!("olo-login: the device connected over Remote Desktop left the login screen");
        self.tell(&Event::Remote { device: None });
        self.tell_lists();
    }

    fn gone(&mut self, id: u64) {
        let Some(mut w) = self.workers.remove(&id) else { return };
        let ended = w.child.wait();
        match w.role {
            Role::GreeterSession => {
                // (A device at the login screen goes with it, unless it
                // signed in: it waits for its session.)
                if self.remote.as_ref().is_some_and(|r| r.winner.is_none()) {
                    self.remote_gone();
                }
                // The greeter quit for a session to start: it starts now.
                if let Some((winner, command, env)) = self.pending.take() {
                    self.send(winner, &ToWorker::Start { command, env });
                } else {
                    // It ended (it crashed, or was ended): again, the boot
                    // splash gone so its console shows why if this fails too;
                    // but never showing, time after time, the seat goes to
                    // a login screen that can (`hand_over`).
                    self.splash_gone(false);
                    if !std::mem::take(&mut self.greeter_seen) {
                        self.failed_greeters += 1;
                    }
                    if self.failed_greeters >= GREETER_TRIES && self.config.test.is_none() {
                        hand_over(self.failed_greeters);
                    }
                    self.greeter_session();
                }
            }
            Role::Login(..) if w.started => {
                // Logged out: the greeter again.
                self.user = None;
                if let Some(dir) = &self.config.test {
                    let _ = std::fs::write(dir.join("ended"), "");
                }
                self.greeter_session();
            }
            // Its session never started (PAM's session refused, the
            // account gone, no fork, no such program): the login screen
            // again, which says why, and a device that signed in to it is
            // let go, never told it signed in.
            Role::Login(..) if w.launching => {
                eprintln!("olo-login: the session didn't start; back to the login screen");
                self.unstarted.get_or_insert_with(|| {
                    // (Its worker ended without saying why, so how it ended is
                    // all there is to tell.)
                    let how = ended.map_or_else(|e| e.to_string(), |status| status.to_string());
                    let cause = format!("olo-login ended ({how})");
                    Event::Error { login: None, reason: format!("the session couldn't start: {cause}"), cause: Some(cause) }
                });
                if self.pending.as_ref().is_some_and(|(p, ..)| *p == id) {
                    self.pending = None;
                }
                if self.remote.as_ref().is_some_and(|r| r.winner == Some(id)) {
                    self.remote_gone();
                }
                self.user = None;
                self.greeter_session();
            }
            Role::Login(..) => {}
        }
    }
}

/// The greeter's user's uid.
fn greeter_uid() -> Option<u32> {
    let name = std::ffi::CString::new(GREETER_USER).ok()?;
    // SAFETY: getpwnam's static entry, read at once.
    unsafe {
        let pw = libc::getpwnam(name.as_ptr());
        (!pw.is_null()).then(|| (*pw).pw_uid)
    }
}

/// Olo's login screen can't show here (its session ended `tries` times
/// in a row before its greeter ever came: no GPU Olo can render on, a
/// broken install), so nobody would get in: olo-login steps aside for
/// this boot, saying why (`HANDED_OVER_NOTE`, which Olo Doctor reads),
/// and its unit's `OnFailure=` has systemd give the seat to the
/// computer's other login screen (GDM, else SDDM). Not started from here:
/// to SELinux olo-login is a display manager (`xdm_t`), which may neither
/// start those units nor look at their files, so on a stock Fedora 45 it
/// found none and the screen stayed on the console. The next boot tries
/// Olo's again. Never returns.
fn hand_over(tries: u32) -> ! {
    let why = format!("Olo's login screen didn't show {tries} times in a row; the login screen was handed to another for this boot.");
    eprintln!("olo-login: {why}");
    let _ = std::fs::create_dir_all("/run/olo-login");
    let _ = std::fs::write(HANDED_OVER_NOTE, format!("{why}\n"));
    std::process::exit(HANDED_OVER)
}

/// While no descriptor is free every accept fails at once: the loop
/// waits, longer each time up to a second, instead of keeping a
/// processor busy, and takes the next connection there is. A caller that
/// has gone meanwhile costs no wait.
#[test]
fn an_accept_that_keeps_failing_waits_longer_each_time() {
    let mut accepts = [[libc::EMFILE; 9].as_slice(), &[0, libc::ENFILE, libc::ECONNABORTED, 0]].concat().into_iter();
    let accept = || match accepts.next().expect("accepted again after it was told to stop") {
        0 => Ok(UnixStream::pair()?.0),
        errno => Err(std::io::Error::from_raw_os_error(errno)),
    };
    let (mut waits, mut taken) = (Vec::new(), 0);
    accept_each(
        accept,
        |wait| waits.push(wait.as_millis()),
        |_| {
            taken += 1;
            taken < 2
        },
    );
    assert_eq!(waits, [10, 20, 40, 80, 160, 320, 640, 1000, 1000, 10]);
}

#[test]
fn replacing_a_greeter_ends_its_connection_and_leaves_the_new_one_open() {
    let config = Config { test: Some("/nonexistent".into()), programs: "/nonexistent".into(), vt: 1 };
    let (tx, rx) = mpsc::channel();
    let mut daemon = Daemon::new(config, tx, Splash::Gone);
    let (first, mut old) = UnixStream::pair().unwrap();
    let (second, mut current) = UnixStream::pair().unwrap();
    let guard = Duration::from_secs(3);
    old.set_read_timeout(Some(guard)).unwrap();
    current.set_read_timeout(Some(guard)).unwrap();
    daemon.handle(Msg::Greeter(first));
    daemon.handle(Msg::Greeter(second));
    assert_eq!(old.read(&mut [0]).unwrap(), 0, "the earlier greeter never got EOF");
    daemon.handle(rx.recv_timeout(guard).expect("the reader of the old greeter stopped"));
    writeln!(current, r#"{{"type":"users"}}"#).unwrap();
    daemon.handle(rx.recv_timeout(guard).expect("the new greeter can still ask for users"));
    let mut reply = String::new();
    BufReader::new(current).read_line(&mut reply).unwrap();
    assert!(matches!(serde_json::from_str::<Event>(&reply), Ok(Event::Users { .. })));
}

/// A greeter that has gone by the time it is told why the last session
/// didn't start took the reason with it, and the next one showed nothing.
#[test]
fn a_greeter_that_went_leaves_the_reason_for_the_next() {
    let config = Config { test: Some("/nonexistent".into()), programs: "/nonexistent".into(), vt: 1 };
    let mut daemon = Daemon::new(config, mpsc::channel().0, Splash::Gone);
    let why = Event::Error { login: None, reason: "the session couldn't start: not there".into(), cause: Some("not there".into()) };
    daemon.unstarted = Some(why.clone());
    let mut told = |stays: bool| {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let theirs = stays.then_some(theirs);
        daemon.greeter = Some((1, ours));
        daemon.asked(Request::Users);
        daemon.greeter = None;
        theirs.map(|theirs| BufReader::new(theirs).lines().map(|line| serde_json::from_str::<Event>(&line.unwrap()).unwrap()).collect::<Vec<_>>())
    };
    let users = Event::Users { users: vec![] };
    assert_eq!(told(false), None);
    assert_eq!(told(true), Some(vec![users.clone(), why]));
    assert_eq!(told(true), Some(vec![users]), "said again");
}
