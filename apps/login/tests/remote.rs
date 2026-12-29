//! Remote Desktop before sign-in, and the login screen coming back,
//! through `olo-login --daemon --test DIR` (unprivileged, a stand-in PAM
//! stack as in `flow.rs`): this test plays the greeter, the person's
//! Remote Desktop service and the login screen's app_server.

mod support;
#[path = "../../../tools/dev/test_faillock.rs"]
mod test_faillock;

use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

use olo_greet::{
    Event, PromptKind, Request, Way,
    remote::{FromLogin, Refusal, RemoteDevice, ToLogin},
};
use support::Daemon;

/// Only ends a broken test.
const HANG_GUARD: Duration = Duration::from_secs(75);
const OTHER: &str = "olo-test-other";
const RIGHT: &str = "open sesame";
const OLO_LOGIN: &str = env!("CARGO_BIN_EXE_olo-login");

/// How a stand-in for olo-session does `--exec PROGRAM ARGS…`: it starts
/// the program with the login's pipe closed, or says down the pipe why it
/// couldn't (`olo_system::fds::exec_failed`). The pipe's number is the first
/// in its environment, as `getenv` finds it. With a `dies` in the test's
/// folder the next one is killed before it starts the program, while
/// another process still has the pipe open. (That process gives up the
/// worker's output, which `--test` leaves a session with. A session on a
/// seat never has it.)
const EXEC: &str = r#"
  number=$(tr '\0' '\n' < /proc/$$/environ | grep -m1 ^OLO_EXEC_FAILED_FD=)
  number=${number#*=}
  if rm "$dir/dies" 2> /dev/null; then
    read -r line < "$dir/gate" > /dev/null &
    kill -9 $$
  fi
  if [ ! -x "$1" ]; then
    printf '%s:\nnot there (os error 2)' "$1" >&"$number"
    exit 127
  fi
  exec {number}>&-
  exec "$@"
"#;

/// How an olo-session of an earlier release does it: it knows nothing of
/// the pipe, and the program it starts has whatever it was given.
const OLDER_EXEC: &str = r#"
  exec "$@"
"#;

/// A stand-in for olo-session as the login uses it. With `--exec` it does
/// `exec`. Else it is the login screen's session: it says it is there, and
/// lasts till the test has its greeter quit.
fn olo_session(exec: &str) -> String {
    format!(
        r#"#!/bin/bash
dir=${{0%/programs/olo-session}}
if [ "$1" = --exec ]; then
  shift
{exec}
fi
echo >> "$dir/shown"
read -r line < "$dir/quit"
"#
    )
}

/// Held while a rig writes its programs and starts the daemon: a daemon
/// started meanwhile by another test would have a copy of the file still
/// open for writing for a moment, and starting it fails (ETXTBSY).
static STARTING: Mutex<()> = Mutex::new(());

/// Who runs the test, as its own `root/etc/passwd` names them: a name of
/// the test's for the runner's uid. (The worker reads its account there,
/// so the runner needs no entry in the system's database.)
fn me() -> (String, u32) {
    // SAFETY: getuid has no failure.
    ("olo-test-me".into(), unsafe { libc::getuid() })
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A file the daemon or a session writes, waited for.
fn wait_for(path: &Path) -> bool {
    until_file(path, Path::exists)
}

/// Wait until `ok` holds of `path`, looked at again each time the kernel
/// says it changed (inotify), within [`HANG_GUARD`].
fn until_file(path: &Path, ok: impl Fn(&Path) -> bool) -> bool {
    let (tx, rx) = std::sync::mpsc::channel();
    // (Followed before the first look, so a change between is heard.)
    let _watch = olo_watch::watch([path.to_path_buf()], move |_| {
        let _ = tx.send(());
    });
    let until = Instant::now() + HANG_GUARD;
    while !ok(path) {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() || rx.recv_timeout(left).is_err() {
            return ok(path);
        }
    }
    true
}

/// A FIFO at `path`, held open for reading and writing: opening it never
/// waits, and a line written here ends one `read` of it, whether the
/// reader opened it yet or not.
fn fifo(path: &Path) -> File {
    let c = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
    // SAFETY: a FIFO at a path of ours.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    std::fs::OpenOptions::new().read(true).write(true).open(path).unwrap()
}

struct Greeter {
    out: UnixStream,
    lines: BufReader<UnixStream>,
}

impl Greeter {
    /// Connected, and the daemon has answered it. (The daemon takes greeters
    /// on one thread and devices on another. A device that connected after a
    /// greeter could be taken first, and what the daemon says of it went to
    /// the greeter before.)
    fn connect(dir: &Path) -> Greeter {
        let out = UnixStream::connect(dir.join("greeter.sock")).unwrap();
        out.set_read_timeout(Some(HANG_GUARD)).unwrap();
        let mut greeter = Greeter { lines: BufReader::new(out.try_clone().unwrap()), out };
        greeter.ask(&Request::Sessions);
        greeter.sessions();
        greeter
    }

    fn ask(&mut self, r: &Request) {
        writeln!(self.out, "{}", serde_json::to_string(r).unwrap()).unwrap();
    }

    fn next(&mut self) -> Event {
        let mut line = String::new();
        self.lines.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"))
    }

    /// The people offered, by name, sorted.
    fn users(&mut self) -> Vec<String> {
        let Event::Users { users } = self.next() else { panic!("not the users") };
        let mut names: Vec<String> = users.into_iter().map(|u| u.name).collect();
        names.sort();
        names
    }

    /// The sessions offered, by id, as listed.
    fn sessions(&mut self) -> Vec<String> {
        let Event::Sessions { sessions } = self.next() else { panic!("not the sessions") };
        sessions.into_iter().map(|s| s.id).collect()
    }

    /// What the login says before it asks for a hidden answer.
    fn notices(&mut self) -> Vec<String> {
        std::iter::from_fn(|| match self.next() {
            Event::Prompt { kind: PromptKind::Info, text, .. } => Some(text),
            Event::Prompt { kind: PromptKind::Secret, .. } => None,
            other => panic!("neither a notice nor the password's question: {other:?}"),
        })
        .collect()
    }

    /// `user` signs in with the right password, up to Authenticated.
    fn sign_in(&mut self, user: &str) {
        self.ask(&Request::Begin { login: None, user: user.into() });
        assert!(matches!(self.next(), Event::Prompt { by: Way::Password, kind: PromptKind::Secret, .. }));
        self.ask(&Request::Answer { login: None, text: Some(RIGHT.into()) });
        assert_eq!(self.next(), Event::Authenticated { login: None, by: Way::Password });
    }
}

/// The daemon in a folder of its own, with this test as its greeter, the
/// login screen's app_server and the person's service. Whatever it
/// started ends with it, whichever way the test ends.
struct Rig {
    g: Greeter,
    dir: PathBuf,
    login_screen: UnixListener,
    user: String,
    /// (Ended before the FIFOs close: `Drop`.)
    daemon: Daemon,
    /// What a session waits on: a line ends it.
    end: File,
    /// What a PAM session held open waits on (`gate.sh`): a line lets it
    /// go.
    gate: File,
    /// What the login screen's session waits on: a line has it quit.
    quit: File,
    /// The login screens there have been ([`Rig::next_screen`]).
    screens: usize,
}

impl Rig {
    /// The person running the test and OTHER as its people, a session
    /// called `test` (and Olo's, with `olo`), and a PAM stack that knows
    /// RIGHT.
    fn new(name: &str, olo: bool) -> Rig {
        Rig::start(name, olo, None, Path::new(OLO_LOGIN), &[])
    }

    /// The same with Olo's session, and with the daemon running the login
    /// screen's session and starting each session as on a seat
    /// (`exec`: [`olo_session`]'s). `program`: the daemon's.
    fn with_login_screen(name: &str, exec: &str, program: &Path) -> Rig {
        let mut rig = Rig::start(name, true, Some(exec), program, &[]);
        rig.next_screen();
        rig
    }

    /// `env`: what the daemon has besides the test's own environment (and
    /// PAM speaks English).
    fn start(name: &str, olo: bool, login_screens: Option<&str>, program: &Path, env: &[(&str, &str)]) -> Rig {
        let _starting = STARTING.lock().unwrap_or_else(|e| e.into_inner());
        let folder = support::folder(&format!("login-{name}-"));
        let dir = folder.path().to_owned();
        let (user, uid) = me();
        let check = dir.join("check.sh");
        write(&check, &format!("#!/bin/sh\nread -r p\n[ \"$p\" = \"{RIGHT}\" ]\n"));
        std::fs::set_permissions(&check, std::fs::Permissions::from_mode(0o755)).unwrap();
        let gate = dir.join("gate.sh");
        write(&gate, &format!("#!/bin/sh\n: > {}\nread -r line < {}\n", dir.join("gated").display(), dir.join("gate").display()));
        std::fs::set_permissions(&gate, std::fs::Permissions::from_mode(0o755)).unwrap();
        people(&dir, true);
        // (Whatever ids they have here: root's too.)
        write(&dir.join("root/etc/login.defs"), &format!("UID_MIN 0\nUID_MAX {}\n", uid + 1));
        let (end, gate, quit) = (fifo(&dir.join("end")), fifo(&dir.join("gate")), fifo(&dir.join("quit")));
        session(&dir, "test");
        if olo {
            session(&dir, "olo");
        }
        pam(&dir, "pam_permit.so", "pam_permit.so");
        if let Some(exec) = login_screens {
            write(&dir.join("pam/olo-login-greeter"), "auth required pam_permit.so\naccount required pam_permit.so\nsession required pam_permit.so\n");
            let session = dir.join("programs/olo-session");
            write(&session, &olo_session(exec));
            std::fs::set_permissions(&session, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let login_screen = UnixListener::bind(dir.join("remote-greeter.sock")).unwrap();
        let daemon = Daemon::start(program, folder, env);
        assert!(wait_for(&dir.join("remote-desktop.sock")), "the daemon's socket");
        Rig { g: Greeter::connect(&dir), dir, login_screen, user, daemon, end, gate, quit, screens: 0 }
    }

    /// The greeter quits, as it does once its login's session is starting,
    /// and the login screen's session with it.
    fn greeter_quits(&mut self) {
        self.quit.write_all(b"\n").unwrap();
    }

    /// Another login screen, which the daemon has started, and its greeter.
    fn next_screen(&mut self) {
        self.screens += 1;
        let there = |p: &Path| std::fs::read_to_string(p).is_ok_and(|t| t.lines().count() >= self.screens);
        assert!(until_file(&self.dir.join("shown"), there), "no login screen came");
        self.g = Greeter::connect(&self.dir);
    }

    /// The greeter of the login that was starting quits, and the next one
    /// asks what it does as it comes: why the session didn't start, if it
    /// is told (once).
    fn login_screen_comes_back(&mut self) -> Option<(String, Option<String>)> {
        self.greeter_quits();
        self.next_screen();
        for r in [Request::Users, Request::Users, Request::Sessions] {
            self.g.ask(&r);
        }
        self.g.users();
        let why = match self.g.next() {
            Event::Error { login: None, reason, cause } => {
                self.g.users();
                Some((reason, cause))
            }
            Event::Users { .. } => None,
            other => panic!("not the users: {other:?}"),
        };
        self.g.sessions();
        why
    }

    /// The stack the next worker reads ([`pam`]).
    fn pam(&self, account: &str, session: &str) {
        pam(&self.dir, account, session);
    }

    /// Enrol `user` (in a test, a file anyone may write is enough).
    fn enrol(&self, user: &str) {
        write(&self.dir.join("root/etc/olo/remote-desktop-before-sign-in"), &format!("{user}\n"));
    }

    /// The person's service asking for the login screen: olo-login's
    /// answer, the connection that came with it, and the service's own.
    fn ask(&self) -> (UnixStream, FromLogin, Option<UnixStream>) {
        let stream = UnixStream::connect(self.dir.join("remote-desktop.sock")).unwrap();
        stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
        let device = RemoteDevice { name: "laptop".into(), network: "Tailscale".into() };
        // (Refused as it connects, it may find the connection closed before
        // it asks: the answer is there to read all the same.)
        let _ = (&stream).write_all(&olo_greet::remote::line(&ToLogin::LoginScreen { device }));
        let (line, fd) = olo_protocol::remote_desktop::read_line_with_fd(&stream, 4096).unwrap();
        let said = serde_json::from_slice(&line).unwrap();
        (stream, said, fd.map(UnixStream::from))
    }

    /// Refused, and the connection closed with the refusal.
    fn refused(&self) -> Refusal {
        let (stream, answer, fd) = self.ask();
        assert!(fd.is_none());
        assert!(closed(&stream), "olo-login kept a refused connection open");
        match answer {
            FromLogin::Refused { why } => why,
            other => panic!("not refused: {other:?}"),
        }
    }

    /// The service given the login screen; the greeter told of the device,
    /// and offered Olo's session and the enrolled person alone.
    fn attach(&mut self) -> UnixStream {
        let (service, answer, fd) = self.ask();
        assert_eq!(answer, FromLogin::Attached);
        assert!(fd.is_some(), "no connection to the login screen came with the answer");
        let _ = self.login_screen.accept().unwrap();
        assert_eq!(self.g.next(), Event::Remote { device: Some(RemoteDevice { name: "laptop".into(), network: "Tailscale".into() }) });
        assert_eq!(self.g.sessions(), ["olo"]);
        assert_eq!(self.g.users(), std::slice::from_ref(&self.user));
        service
    }

    /// The running session told to end, and ended.
    fn end_session(&mut self) {
        let _ = std::fs::remove_file(self.dir.join("ended"));
        self.end.write_all(b"\n").unwrap();
        assert!(wait_for(&self.dir.join("ended")), "the session didn't end");
    }

    /// What session `id` said of how it began (its whole line: the file
    /// is there before the line is).
    fn held(&self, id: &str) -> String {
        let path = self.dir.join(format!("held-{id}"));
        let whole = |p: &Path| std::fs::read_to_string(p).is_ok_and(|t| t.ends_with('\n'));
        assert!(until_file(&path, whole), "session {id} didn't start");
        std::fs::read_to_string(&path).unwrap().trim().to_owned()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        // A session, or a PAM session held open, still waiting goes on and
        // ends. Then the daemon ends and its folder goes, and only then do
        // the FIFOs close: one that comes later finds its FIFO gone.
        let _ = self.end.write_all(b"\n\n");
        let _ = self.gate.write_all(b"\n\n");
    }
}

/// The people there are: the person running the test (`me`) and OTHER, and
/// the login screen's own user, who can't log in.
fn people(dir: &Path, me_too: bool) {
    let (user, uid) = me();
    let home = dir.display();
    let mine = if me_too { format!("{user}:x:{uid}:{uid}:The Tester:{home}:/bin/sh\n") } else { String::new() };
    write(&dir.join("root/etc/passwd"), &format!("{mine}{OTHER}:x:{o}:{o}:Someone Else:{home}:/bin/sh\nolo-greeter:x:{uid}:{uid}::{home}:/usr/sbin/nologin\n", o = uid + 1));
}

/// Session `id`'s entry under `dir`'s root: it says whether it began held
/// (`held-ID`), then runs until a line comes on `end`.
fn session(dir: &Path, id: &str) {
    write(
        &dir.join(format!("root/usr/share/wayland-sessions/{id}.desktop")),
        &format!("[Desktop Entry]\nName={id}\nExec=/bin/sh -c \"echo held=$OLO_REMOTE_HELD > {}; read -r line < {}\"\n", dir.join(format!("held-{id}")).display(), dir.join("end").display()),
    );
}

/// The PAM stack the next worker reads: the password checked as
/// `pam_unix` does (a wrong one is PAM_AUTH_ERR), then `account` and
/// `session` as given.
fn pam(dir: &Path, account: &str, session: &str) {
    write(
        &dir.join("pam/olo-login"),
        &format!(
            "auth [success=1 default=ignore] pam_exec.so type=auth expose_authtok quiet {}\nauth requisite pam_deny.so\nauth required pam_permit.so\naccount required {account}\nsession required {session}\nsession required pam_permit.so\n",
            dir.join("check.sh").display()
        ),
    );
}

/// What olo-login says next to the service (None: the connection
/// closed).
fn said(stream: &UnixStream) -> Option<FromLogin> {
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    (!line.is_empty()).then(|| serde_json::from_str(&line).unwrap())
}

/// Whether olo-login has closed the connection after its answer. (Turned
/// away at the door, the request is left unread, which Linux reports to
/// the caller as a reset rather than an end.)
fn closed(stream: &UnixStream) -> bool {
    match (&*stream).read(&mut [0u8; 1]) {
        Ok(n) => n == 0,
        Err(e) => e.kind() == std::io::ErrorKind::ConnectionReset,
    }
}

/// Whether olo-login has said nothing more to the service (and kept the
/// connection open).
fn quiet(stream: &UnixStream) -> bool {
    stream.set_nonblocking(true).unwrap();
    let nothing = matches!((&*stream).read(&mut [0u8; 1]), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock);
    stream.set_nonblocking(false).unwrap();
    nothing
}

/// Invariants 12, 13 and 14 (#152), as `olo-login` keeps them: only the
/// enrolled person's service gets the login screen, as a connection to
/// the login screen's app_server and nothing else, and only while there
/// is Olo's session to sign in to; while its device is there only that
/// person can sign in, and only to Olo's session; a wrong password is
/// all the service hears until the sign-in, and an account PAM refuses
/// after the right one isn't a wrong password; the session begun from
/// it starts held for the device; and nobody else's session is handed
/// over.
#[test]
fn the_login_screen_goes_only_to_the_enrolled_persons_device() {
    let mut rig = Rig::new("only", false);
    let user = rig.user.clone();
    let mut everyone = [user.clone(), OTHER.to_owned()];
    everyone.sort();
    rig.g.ask(&Request::Users);
    assert_eq!(rig.g.users(), everyone);

    // Someone else enrolled: refused.
    rig.enrol(OTHER);
    assert_eq!(rig.refused(), Refusal::NotEnrolled);
    // This person enrolled, but no Olo session to carry a device into.
    rig.enrol(&user);
    assert_eq!(rig.refused(), Refusal::NoOloSession);

    // With Olo's session: a connection to the login screen's app_server,
    // and the login screen is theirs alone, to Olo's session alone.
    session(&rig.dir, "olo");
    let (service, answer, fd) = rig.ask();
    assert_eq!(answer, FromLogin::Attached);
    let (mut accepted, _) = rig.login_screen.accept().unwrap();
    accepted.write_all(b"capture").unwrap();
    let mut passed = fd.expect("a connection with the answer");
    let mut got = [0u8; 7];
    passed.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"capture", "the connection passed isn't the login screen's");
    assert_eq!(rig.g.next(), Event::Remote { device: Some(RemoteDevice { name: "laptop".into(), network: "Tailscale".into() }) });
    assert_eq!(rig.g.sessions(), ["olo"]);
    assert_eq!(rig.g.users(), std::slice::from_ref(&user));
    // (olo-login refuses the others itself, whatever the greeter shows.)
    rig.g.ask(&Request::Begin { login: None, user: OTHER.into() });
    assert_eq!(rig.g.next(), Event::Error { login: None, reason: format!("Only {user} can sign in while a device is connected."), cause: None });

    // The device goes: every session and everyone again.
    drop(service);
    assert_eq!(rig.g.next(), Event::Remote { device: None });
    assert_eq!(rig.g.sessions(), ["olo", "test"]);
    assert_eq!(rig.g.users(), everyone);

    // A password accepted at the computer just before a device came
    // doesn't let the device in: that login stops as it attaches.
    rig.g.sign_in(&user);
    let service = rig.attach();
    rig.g.ask(&Request::Start { login: None, session: "olo".into() });
    assert_eq!(rig.g.next(), Event::Error { login: None, reason: "nobody is logged in yet".into(), cause: None }, "a login from before the device came started");
    // Nor is one the device signed in to there for whoever is at the
    // computer once it has gone: its session opened there, unlocked.
    rig.g.sign_in(&user);
    drop(service);
    assert_eq!(rig.g.next(), Event::Remote { device: None });
    assert_eq!(rig.g.sessions(), ["olo", "test"]);
    assert_eq!(rig.g.users(), everyone);
    rig.g.ask(&Request::Start { login: None, session: "olo".into() });
    assert_eq!(rig.g.next(), Event::Error { login: None, reason: "nobody is logged in yet".into(), cause: None }, "a login of a device that had gone started");
    let service = rig.attach();
    // A wrong password: the service hears it.
    rig.g.ask(&Request::Begin { login: None, user: user.clone() });
    assert!(matches!(rig.g.next(), Event::Prompt { by: Way::Password, kind: PromptKind::Secret, .. }));
    rig.g.ask(&Request::Answer { login: None, text: Some("open sesame!".into()) });
    assert!(matches!(rig.g.next(), Event::Failed { by: Way::Password, wrong: Some(true), .. }));
    assert_eq!(said(&service), Some(FromLogin::WrongPassword));
    // The right one for an account PAM refuses (pam_deny's PAM_AUTH_ERR,
    // as an expired account's): no wrong password, for the greeter or for
    // the service. (PAM's words are those of a wrong one.)
    rig.pam("pam_deny.so", "pam_permit.so");
    rig.g.ask(&Request::Begin { login: None, user: user.clone() });
    assert!(matches!(rig.g.next(), Event::Prompt { by: Way::Password, .. }));
    rig.g.ask(&Request::Answer { login: None, text: Some(RIGHT.into()) });
    assert!(matches!(rig.g.next(), Event::Failed { by: Way::Password, wrong: Some(false), .. }));
    assert!(quiet(&service), "an account refused after the right password counted as a wrong password");
    rig.pam("pam_permit.so", "pam_permit.so");

    // It has gone by the time its wrong password is told. (The daemon finds
    // out as it writes.) Whoever is at the computer hears of no refusal.
    rig.g.ask(&Request::Begin { login: None, user: user.clone() });
    assert!(matches!(rig.g.next(), Event::Prompt { by: Way::Password, .. }));
    service.shutdown(std::net::Shutdown::Read).unwrap();
    rig.g.ask(&Request::Answer { login: None, text: Some("open sesame!".into()) });
    assert_eq!(rig.g.next(), Event::Remote { device: None });
    assert_eq!(rig.g.sessions(), ["olo", "test"]);
    assert_eq!(rig.g.users(), everyone);
    rig.g.sign_in(&user);
    let service = rig.attach();

    // Signed in: Olo's session alone starts, held, and the service hears
    // so once it has started.
    rig.g.sign_in(&user);
    rig.g.ask(&Request::Start { login: None, session: "test".into() });
    assert_eq!(rig.g.next(), Event::Error { login: None, reason: "Only Olo's session can start while a device is connected.".into(), cause: None });
    rig.g.ask(&Request::Start { login: None, session: "olo".into() });
    assert_eq!(rig.g.next(), Event::Started);
    assert_eq!(said(&service), Some(FromLogin::SignedIn));
    assert_eq!(said(&service), None, "olo-login kept the connection open after the sign-in");
    assert_eq!(rig.held("olo"), "held=1");

    // Someone is signed in now: no login screen.
    assert_eq!(rig.refused(), Refusal::SomeoneSignedIn);
    rig.end_session();
}

/// A session starting is never stopped for a device (#152), and a device
/// hears it signed in only once its session has started. A device that
/// comes while a password typed at the computer is starting its session
/// is turned away (before, the daemon stopped that session's worker as
/// the device attached, and the computer was left with neither a
/// desktop nor a login screen). A session that fails to start lets its
/// device go without its being told it signed in, and the login screen
/// takes the next. So does one whose program can't be started.
#[test]
fn a_session_starting_is_never_stopped_for_a_device() {
    let mut rig = Rig::new("starting", true);
    let user = rig.user.clone();
    rig.enrol(&user);

    // Signed in at the computer, its PAM session held open as the device
    // asks: turned away, and the session starts once let go.
    rig.pam("pam_permit.so", &format!("pam_exec.so type=open_session quiet {}", rig.dir.join("gate.sh").display()));
    rig.g.sign_in(&user);
    rig.g.ask(&Request::Start { login: None, session: "olo".into() });
    assert_eq!(rig.g.next(), Event::Started);
    assert!(wait_for(&rig.dir.join("gated")), "the session's PAM didn't begin");
    assert_eq!(rig.refused(), Refusal::Busy);
    rig.gate.write_all(b"\n").unwrap();
    assert_eq!(rig.held("olo"), "held=", "the session signed in to at the computer didn't start, or started held");
    rig.end_session();

    // Nor for one that goes: the session it signed in to starts, held.
    for left in ["gated", "held-olo"] {
        std::fs::remove_file(rig.dir.join(left)).unwrap();
    }
    let service = rig.attach();
    rig.g.sign_in(&user);
    rig.g.ask(&Request::Start { login: None, session: "olo".into() });
    assert_eq!(rig.g.next(), Event::Started);
    assert!(wait_for(&rig.dir.join("gated")), "the session's PAM didn't begin");
    drop(service);
    assert_eq!(rig.g.next(), Event::Remote { device: None });
    rig.g.sessions();
    rig.g.users();
    rig.gate.write_all(b"\n").unwrap();
    assert_eq!(rig.held("olo"), "held=1", "the session of a device that had gone didn't start, or started unlocked");
    rig.end_session();

    // A device signs in, and the session can't open: the device goes,
    // never told it signed in, and the login screen is everyone's again.
    rig.pam("pam_permit.so", "pam_deny.so");
    let service = rig.attach();
    rig.g.sign_in(&user);
    rig.g.ask(&Request::Start { login: None, session: "olo".into() });
    assert_eq!(rig.g.next(), Event::Started);
    assert_eq!(said(&service), None, "a device was told it signed in to a session that never started");
    assert_eq!(rig.g.next(), Event::Remote { device: None });
    assert_eq!(rig.g.sessions(), ["olo", "test"]);
    rig.g.users();
    rig.pam("pam_permit.so", "pam_permit.so");
    let service = rig.attach();

    // A device signs in, and the session's program can't be started (it
    // isn't there): the same. The worker said the session had started
    // once it had forked, before the exec failed, and the device was
    // told it signed in to a session that had already ended.
    write(&rig.dir.join("root/usr/share/wayland-sessions/olo.desktop"), &format!("[Desktop Entry]\nName=olo\nExec={}\n", rig.dir.join("no-such-olo-session").display()));
    rig.g.sign_in(&user);
    rig.g.ask(&Request::Start { login: None, session: "olo".into() });
    assert_eq!(rig.g.next(), Event::Started);
    assert_eq!(said(&service), None, "a device was told it signed in to a session that couldn't start");
    assert_eq!(rig.g.next(), Event::Remote { device: None });
}

/// A session starts once the login screen's has gone. Where it doesn't,
/// the login screen comes back and says why, once: the greeter that asked
/// for the session was told, as it quit, and the next one asked for a
/// password as if nothing had happened. A session started through
/// olo-session, as on a seat, was taken for started whether or not its
/// program was there, and a device was told it had signed in.
#[test]
fn a_session_that_doesnt_start_brings_the_login_screen_back_with_the_reason() {
    let mut rig = Rig::with_login_screen("unstarted", EXEC, Path::new(OLO_LOGIN));
    let user = rig.user.clone();
    rig.enrol(&user);
    let start = |rig: &mut Rig| {
        rig.g.sign_in(&user);
        rig.g.ask(&Request::Start { login: None, session: "olo".into() });
        assert_eq!(rig.g.next(), Event::Started);
    };
    // (The whole sentence, for a greeter of an earlier build, and the cause
    // alone, for its own words over it.)
    let says = |why: Option<(String, Option<String>)>, reason: &str, cause: &str| {
        assert_eq!(why, Some((reason.to_owned(), Some(cause.to_owned()))));
    };

    // PAM refuses its session.
    rig.pam("pam_permit.so", "pam_deny.so");
    start(&mut rig);
    says(rig.login_screen_comes_back(), "the session couldn't open: Cannot make/remove an entry for the specified session", "Cannot make/remove an entry for the specified session");
    rig.pam("pam_permit.so", "pam_permit.so");

    // The account has gone since the password passed.
    start(&mut rig);
    people(&rig.dir, false);
    says(rig.login_screen_comes_back(), &format!("{user} has no account"), &format!("{user} has no account"));
    people(&rig.dir, true);

    // Its program isn't there, and a device signed in to it.
    let service = rig.attach();
    write(&rig.dir.join("root/usr/share/wayland-sessions/olo.desktop"), "[Desktop Entry]\nName=olo\nExec=/nonexistent/olo-session\n");
    start(&mut rig);
    let not_there = ("the session couldn't start: /nonexistent/olo-session: not there (os error 2)", "/nonexistent/olo-session: not there");
    says(rig.login_screen_comes_back(), not_there.0, not_there.1);
    assert_eq!(said(&service), None, "a device was told it signed in to a session whose program isn't there");
    // The same where the computer's environment for a login (pam_env) has
    // a number of its own for the pipe.
    write(&rig.dir.join("env.conf"), "OLO_EXEC_FAILED_FD DEFAULT=1\n");
    rig.pam("pam_permit.so", &format!("pam_env.so conffile={} readenv=0", rig.dir.join("env.conf").display()));
    start(&mut rig);
    says(rig.login_screen_comes_back(), not_there.0, not_there.1);
    rig.pam("pam_permit.so", "pam_permit.so");
    session(&rig.dir, "olo");

    // olo-session is killed before it starts the program, and the pipe is
    // open still, in another program that has it.
    write(&rig.dir.join("dies"), "");
    start(&mut rig);
    says(rig.login_screen_comes_back(), "the session couldn't start: olo-session ended (signal: 9 (SIGKILL))", "olo-session ended (signal: 9 (SIGKILL))");

    // Its worker ends without a word, before the greeter has gone.
    start(&mut rig);
    let daemon = rig.daemon.child.id();
    let children = std::fs::read_to_string(format!("/proc/{daemon}/task/{daemon}/children")).unwrap();
    let is_login = |pid: &i32| std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|c| c.split(|b| *b == 0).any(|a| a == b"password"));
    let worker = children.split_whitespace().map(|pid| pid.parse().unwrap()).find(is_login).expect("the login's worker");
    // SAFETY: a worker of this test's own daemon, which waits for it.
    assert_eq!(unsafe { libc::kill(worker, libc::SIGKILL) }, 0);
    says(rig.login_screen_comes_back(), "the session couldn't start: olo-login ended (signal: 9 (SIGKILL))", "olo-login ended (signal: 9 (SIGKILL))");

    // And one that starts: at its end the login screen has nothing to say.
    start(&mut rig);
    rig.greeter_quits();
    assert_eq!(rig.held("olo"), "held=");
    rig.end_session();
    rig.next_screen();
    rig.g.ask(&Request::Users);
    rig.g.ask(&Request::Sessions);
    rig.g.users();
    rig.g.sessions();
}

/// Where the login screen can't be started again (olo-login's program is
/// away for a moment as an upgrade replaces it; no process to be had), the
/// daemon ends, for systemd to start it again: it went on with neither a
/// desktop nor a login screen on the seat. Never while a person's session
/// is there. A login that can't be started is refused, not left waiting.
#[test]
fn a_daemon_that_cant_start_the_login_screen_ends() {
    // (A name of the test's own for the daemon's program, to take away.)
    let program = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("olo-login-{}", std::process::id()));
    let there = || match std::fs::hard_link(OLO_LOGIN, &program) {
        // stay-home --populated mounts Cargo's temporary folder separately.
        Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
            std::fs::copy(OLO_LOGIN, &program).unwrap();
        }
        result => result.unwrap(),
    };
    let gone = || std::fs::remove_file(&program).unwrap();
    let _ = std::fs::remove_file(&program);
    there();
    let mut rig = Rig::with_login_screen("ends", EXEC, &program);
    let user = rig.user.clone();
    gone();
    rig.g.ask(&Request::Begin { login: Some(1), user: user.clone() });
    assert!(matches!(rig.g.next(), Event::Failed { login: Some(1), by: Way::Password, wrong: Some(false), .. }));
    there();

    rig.g.sign_in(&user);
    rig.g.ask(&Request::Start { login: None, session: "olo".into() });
    assert_eq!(rig.g.next(), Event::Started);
    rig.greeter_quits();
    // (The daemon has heard so: until then a device is told `Busy`.)
    assert!(wait_for(&rig.dir.join("started")), "the session didn't start");
    gone();
    rig.enrol(&user);
    assert_eq!(rig.refused(), Refusal::SomeoneSignedIn);
    rig.end.write_all(b"\n").unwrap();
    // (Its end closes the greeter's connection, which nobody else has.)
    let ended = rig.g.lines.read_to_string(&mut String::new());
    assert!(ended.is_ok(), "the daemon runs on without a login screen: {ended:?}");
    assert_eq!(rig.daemon.child.wait().unwrap().code(), Some(1));
}

/// olo-login and olo-session are replaced one after the other, and an
/// upgrade that is cut short between them leaves an olo-session that knows
/// nothing of olo-login's pipe. The desktop then had it open for as long as
/// it ran, olo-login waited for it to close, and a device that signed in
/// never heard so.
#[test]
fn a_session_started_by_an_older_olo_session_is_heard_to_start() {
    let mut rig = Rig::with_login_screen("older", OLDER_EXEC, Path::new(OLO_LOGIN));
    let user = rig.user.clone();
    rig.enrol(&user);
    let service = rig.attach();
    rig.g.sign_in(&user);
    rig.g.ask(&Request::Start { login: None, session: "olo".into() });
    assert_eq!(rig.g.next(), Event::Started);
    rig.greeter_quits();
    assert_eq!(rig.held("olo"), "held=1");
    assert_eq!(said(&service), Some(FromLogin::SignedIn));
    rig.end_session();
}

/// The PAM module `tools/dev/pam_asks.rs`, which Cargo builds as an example
/// with these tests.
fn pam_asks() -> String {
    let module = Path::new(OLO_LOGIN).with_file_name("examples").join("libpam_asks.so");
    assert!(module.exists(), "{} isn't there: test the whole package (jato cargo test -p olo-login)", module.display());
    module.display().to_string()
}

#[test]
fn only_an_expired_password_can_be_changed_before_sign_in() {
    let mut rig = Rig::new("expired", true);
    let module = pam_asks();
    let secret = |text: &str| Event::Prompt { login: None, by: Way::Password, kind: PromptKind::Secret, text: text.into() };
    let answer = |text: Option<&str>| Request::Answer { login: None, text: text.map(Into::into) };
    for (account, confirm) in [("acct_expired", None), ("new_authtok_reqd", None), ("new_authtok_reqd", Some("different")), ("new_authtok_reqd", Some("second"))] {
        write(
            &rig.dir.join("pam/olo-login"),
            &format!(
                "auth required {module} hidden [asks=Password:] want=first\n\
                 account required pam_debug.so acct={account}\n\
                 password requisite {module} hidden [asks=New password:] want=second\n\
                 password required {module} hidden [asks=Retype new password:] want=second\n\
                 session required pam_permit.so\n"
            ),
        );
        rig.g.ask(&Request::Begin { login: None, user: rig.user.clone() });
        assert_eq!(rig.g.next(), secret("Password: "));
        rig.g.ask(&answer(Some("first")));
        // pam_debug announces the result it was asked to return.
        assert!(matches!(rig.g.next(), Event::Prompt { kind: PromptKind::Info, .. }));
        if account == "new_authtok_reqd" {
            assert_eq!(rig.g.next(), secret("New password:"));
            rig.g.ask(&answer(Some("second")));
            assert_eq!(rig.g.next(), secret("Retype new password:"));
            rig.g.ask(&answer(confirm));
        }
        if confirm == Some("second") {
            assert_eq!(rig.g.next(), Event::Authenticated { login: None, by: Way::Password });
            rig.g.ask(&Request::Start { login: None, session: "olo".into() });
            assert_eq!(rig.g.next(), Event::Started);
            rig.end_session();
        } else {
            assert!(matches!(rig.g.next(), Event::Failed { wrong: Some(false), .. }));
        }
    }
}

/// A module that asks something as the session opens gets no answer: the
/// greeter that could ask the person has quit for the session. The worker
/// waited for one, with neither a desktop nor a login screen on the seat.
#[test]
fn a_module_that_asks_as_the_session_opens_brings_the_login_screen_back() {
    let mut rig = Rig::with_login_screen("asks", EXEC, Path::new(OLO_LOGIN));
    let user = rig.user.clone();
    rig.pam("pam_permit.so", &pam_asks());
    rig.g.sign_in(&user);
    rig.g.ask(&Request::Start { login: None, session: "olo".into() });
    assert_eq!(rig.g.next(), Event::Started);
    let why = rig.login_screen_comes_back().expect("the next greeter is told why");
    assert!(why.0.starts_with("the session couldn't open: "), "{why:?}");
}

/// The login screen's own PAM service has nobody to ask either. The daemon
/// waited for an answer to a module there, and no login screen came. That
/// login is refused, and the daemon starts another.
#[test]
fn a_module_that_asks_the_login_screen_itself_is_refused() {
    let mut rig = Rig::with_login_screen("screen-asks", EXEC, Path::new(OLO_LOGIN));
    let service = rig.dir.join("pam/olo-login-greeter");
    let permits = std::fs::read_to_string(&service).unwrap();
    // (Its stack is read by the time the gate is reached, so the next one
    // reads another.)
    write(&service, &format!("auth required pam_exec.so quiet {}\nauth required {}\n{permits}", rig.dir.join("gate.sh").display(), pam_asks()));
    rig.greeter_quits();
    assert!(wait_for(&rig.dir.join("gated")), "the login screen's login didn't begin");
    write(&service, &permits);
    rig.gate.write_all(b"\n").unwrap();
    rig.next_screen();
}

/// A login whose account pam_faillock locks at the first wrong password
/// ([`test_faillock::rules`]), for the person running the test, whom the
/// module looks up in the system's own database: them, and the PAM service's
/// file. None where there is no pam_faillock or no such person.
fn lockout(rig: &mut Rig) -> Option<(String, PathBuf)> {
    let rules = test_faillock::rules(&rig.dir, &rig.dir.join("check.sh"))?;
    let Some(user) = olo_system::auth::current_user() else {
        eprintln!("who runs the test has no account here: pam_faillock's lockout isn't checked");
        return None;
    };
    let passwd = rig.dir.join("root/etc/passwd");
    let people = std::fs::read_to_string(&passwd).unwrap().replace(&rig.user, &user);
    write(&passwd, &people);
    rig.user = user.clone();
    let service = rig.dir.join("pam/olo-login");
    write(&service, &(rules.join("\n") + "\naccount required pam_permit.so\nsession required pam_permit.so\n"));
    // One wrong password, which locks it.
    rig.g.ask(&Request::Begin { login: None, user: user.clone() });
    assert_eq!(rig.g.notices(), [""; 0]);
    rig.g.ask(&Request::Answer { login: None, text: Some("wrong".into()) });
    assert!(matches!(rig.g.next(), Event::Failed { wrong: Some(true), .. }));
    Some((user, service))
}

/// A locked account refuses the right password too. That is no wrong
/// password, at the login screen or for a Remote Desktop device (it was
/// called one, and counted against the device), and the refusal says that
/// the account is locked. The same where the login asked something else
/// before it said so.
#[test]
fn a_lockout_isnt_a_wrong_password() {
    let mut rig = Rig::new("lockout", true);
    let Some((user, service)) = lockout(&mut rig) else { return };
    rig.enrol(&user);
    let device = rig.attach();
    let rules = std::fs::read_to_string(&service).unwrap();
    for asks_first in [false, true] {
        if asks_first {
            write(&service, &format!("auth required {}\n{rules}", pam_asks()));
        }
        rig.g.ask(&Request::Begin { login: None, user: user.clone() });
        if asks_first {
            assert!(matches!(rig.g.next(), Event::Prompt { kind: PromptKind::Visible, .. }));
            rig.g.ask(&Request::Answer { login: None, text: Some("staff".into()) });
        }
        let locked = rig.g.notices();
        assert!(!locked.is_empty(), "the lockout isn't said");
        rig.g.ask(&Request::Answer { login: None, text: Some(RIGHT.into()) });
        match rig.g.next() {
            Event::Failed { reason, wrong: Some(false), .. } => assert!(reason.starts_with(&locked[0]), "{reason}"),
            other => panic!("not refused for the lockout: {other:?}"),
        }
        assert!(quiet(&device), "a lockout counted as a wrong password");
    }
}

#[test]
fn a_new_login_ignores_the_previous_logins_answer() {
    let mut rig = Rig::new("attempt", true);
    let mut next = || {
        let mut line = String::new();
        rig.g.lines.read_line(&mut line).unwrap();
        serde_json::from_str::<serde_json::Value>(&line).unwrap()
    };
    let prompts = [41, 42].map(|login| {
        writeln!(rig.g.out, "{}", serde_json::json!({"type":"begin", "user":rig.user, "login":login})).unwrap();
        let prompt = next();
        assert_eq!(prompt["type"], "prompt");
        prompt["login"].as_u64()
    });
    for (login, text) in [(41, "old"), (42, RIGHT)] {
        writeln!(rig.g.out, "{}", serde_json::json!({"type":"answer", "text":text, "login":login})).unwrap();
    }
    let accepted = next();
    assert_eq!(accepted["type"], "authenticated");
    assert_eq!(accepted["login"], 42);
    assert_eq!(prompts, [Some(41), Some(42)]);
    for login in [41, 42] {
        writeln!(rig.g.out, "{}", serde_json::json!({"type":"start", "session":"missing", "login":login})).unwrap();
    }
    let refused = next();
    assert_eq!(refused["type"], "error");
    assert_eq!(refused["login"], 42);

    // The same number on another connection cannot start this session.
    let mut replacement = Greeter::connect(&rig.dir);
    replacement.ask(&Request::Start { login: Some(42), session: "olo".into() });
    assert!(matches!(replacement.next(), Event::Error { login: Some(42), .. }));
}

/// A module that refuses what the person typed for all to see (their role)
/// was taken for a wrong password: the login screen said so, and Remote
/// Desktop counted it against the device. No password had been asked for.
#[test]
fn a_role_refused_isnt_a_wrong_password() {
    let mut rig = Rig::new("role", true);
    let user = rig.user.clone();
    rig.enrol(&user);
    let device = rig.attach();
    write(&rig.dir.join("pam/olo-login"), &format!("auth required {} want=staff\naccount required pam_permit.so\n", pam_asks()));
    rig.g.ask(&Request::Begin { login: None, user });
    assert!(matches!(rig.g.next(), Event::Prompt { kind: PromptKind::Visible, .. }));
    rig.g.ask(&Request::Answer { login: None, text: Some("guest".into()) });
    assert!(matches!(rig.g.next(), Event::Failed { wrong: Some(false), .. }));
    assert!(quiet(&device), "a role counted as a wrong password");
}

/// A login given up at its second factor, after the first was typed, was a
/// wrong password for the device, though nobody had finished answering. Where
/// the module is optional it let the person in. Nobody is asked what the
/// modules after it ask.
#[test]
fn a_login_given_up_at_its_second_factor_is_neither_wrong_nor_in() {
    let mut rig = Rig::new("given-up", true);
    let user = rig.user.clone();
    rig.enrol(&user);
    let device = rig.attach();
    for (module, next) in [("required", "pam_permit.so"), ("optional", "pam_permit.so"), ("required", &pam_asks())] {
        write(&rig.dir.join("pam/olo-login"), &format!("auth {module} {} factors\nauth required {next}\naccount required pam_permit.so\n", pam_asks()));
        rig.g.ask(&Request::Begin { login: None, user: user.clone() });
        for answer in [Some(RIGHT.into()), None] {
            assert!(matches!(rig.g.next(), Event::Prompt { kind: PromptKind::Secret, .. }));
            rig.g.ask(&Request::Answer { login: None, text: answer });
        }
        let came = rig.g.next();
        assert!(matches!(came, Event::Failed { wrong: Some(false), .. }), "{module}, then {next}: {came:?}");
        assert!(quiet(&device), "{module}, then {next}: it counted as a wrong password");
    }
}

/// A password given to a login that began while the account was locked goes
/// to another one, whose notices the person has read. What a module says
/// went wrong is new, and was held back with them.
#[test]
fn an_error_is_heard_as_a_password_is_given_again() {
    let mut rig = Rig::new("error-again", true);
    let Some((user, service)) = lockout(&mut rig) else { return };
    let rules = std::fs::read_to_string(&service).unwrap();
    let login = Some(17);
    rig.g.ask(&Request::Begin { login, user });
    assert!(!rig.g.notices().is_empty(), "the lockout isn't said");
    // (pam_nologin says its file as an error: here before the password is
    // asked for, and after it was given.)
    let says = |name: &str, text: &str| {
        let file = rig.dir.join(name);
        write(&file, text);
        format!("auth optional pam_nologin.so file={}\n", file.display())
    };
    let (before, after) = (says("before", "Badge reader offline."), says("after", "Call the help desk."));
    let last = "auth required pam_permit.so\n";
    write(&service, &rules.replacen('\n', &format!("\n{before}"), 1).replacen(last, &format!("{after}{last}"), 1));
    rig.g.ask(&Request::Answer { login, text: Some(RIGHT.into()) });
    for error in ["Badge reader offline.", "Call the help desk."] {
        assert_eq!(rig.g.next(), Event::Prompt { login, by: Way::Password, kind: PromptKind::Error, text: error.into() });
    }
    match rig.g.next() {
        Event::Failed { login: received, reason, wrong: Some(false), .. } if received == login => assert!(!reason.contains("offline"), "{reason}"),
        other => panic!("not refused for the lockout: {other:?}"),
    }
}

/// PAM translates its words only in a program that has set its locale, and
/// olo-login hadn't: a German reader was told in English why they can't sign
/// in. A lockout is known for one in that language too, and the greeter is
/// asked for the password in words it knows. Where the locale isn't
/// installed PAM speaks English. A banner that follows the lockout is no
/// part of the reason.
#[test]
fn pam_speaks_the_computers_language() {
    // SAFETY: a terminated name, and a locale that nothing uses.
    let installed = !unsafe { libc::newlocale(libc::LC_MESSAGES_MASK, c"en_US.UTF-8".as_ptr(), std::ptr::null_mut()) }.is_null();
    if !installed || !Path::new("/usr/share/locale/de/LC_MESSAGES/Linux-PAM.mo").exists() {
        return eprintln!("no locale or no German words of PAM's here: its language isn't checked");
    }
    let german = ("Benutzerkonto ist abgelaufen", "gesperrt");
    let english = ("User account has expired", "locked");
    for (locale, (expired, locked)) in [("en_US.UTF-8", german), ("xx_XX.UTF-8", english)] {
        let mut rig = Rig::start("language", false, None, Path::new(OLO_LOGIN), &[("LC_ALL", locale), ("LANGUAGE", "de")]);
        rig.pam("pam_debug.so acct=acct_expired", "pam_permit.so");
        rig.g.ask(&Request::Begin { login: None, user: rig.user.clone() });
        assert_eq!(rig.g.next(), Event::Prompt { login: None, by: Way::Password, kind: PromptKind::Secret, text: "Password: ".into() });
        rig.g.ask(&Request::Answer { login: None, text: Some(RIGHT.into()) });
        // (pam_debug says first what it was told to do.)
        assert!(matches!(rig.g.next(), Event::Prompt { kind: PromptKind::Info, .. }));
        assert_eq!(rig.g.next(), Event::Failed { login: None, by: Way::Password, reason: expired.into(), wrong: Some(false) });
        let Some((user, service)) = lockout(&mut rig) else { return };
        let banner = rig.dir.join("banner.sh");
        write(&banner, "#!/bin/sh\necho 'Welcome to Example Corp.'\n");
        std::fs::set_permissions(&banner, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let rules = std::fs::read_to_string(&service).unwrap();
        write(&service, &rules.replacen('\n', &format!("\nauth optional pam_exec.so stdout quiet {}\n", banner.display()), 1));
        rig.g.ask(&Request::Begin { login: None, user });
        rig.g.notices();
        rig.g.ask(&Request::Answer { login: None, text: Some(RIGHT.into()) });
        match rig.g.next() {
            Event::Failed { reason, wrong: Some(false), .. } => assert!(reason.contains(locked) && reason.ends_with(')'), "{reason}"),
            other => panic!("not refused for the lockout: {other:?}"),
        }
    }
}

/// The login screen's login begins long before the person types, and
/// pam_faillock refuses every password given to one that began while the
/// account was locked. A person who waited till the lock had ended was
/// refused with the minutes there had been. Their password goes to a login
/// that begins as they give it. If that one asks for something else first,
/// hidden or not, they are asked, and the password goes nowhere.
#[test]
fn a_password_given_after_a_lockout_has_ended_lets_the_person_in() {
    let mut rig = Rig::new("lockout-ended", true);
    let Some((user, service)) = lockout(&mut rig) else { return };
    let begun_while_locked = |rig: &mut Rig| {
        rig.g.ask(&Request::Begin { login: None, user: user.clone() });
        assert!(!rig.g.notices().is_empty(), "the lockout isn't said");
    };
    let password = Request::Answer { login: None, text: Some(RIGHT.into()) };

    let rules = std::fs::read_to_string(&service).unwrap();
    for (module, kind, text) in [(pam_asks(), PromptKind::Visible, "Which role? "), (pam_asks() + " hidden", PromptKind::Secret, "Verification code: ")] {
        begun_while_locked(&mut rig);
        write(&service, &format!("auth required {module}\n{rules}"));
        rig.g.ask(&password);
        assert_eq!(rig.g.next(), Event::Prompt { login: None, by: Way::Password, kind, text: text.into() }, "the password answered another question");
        write(&service, &rules);
    }
    // (Nor the password's, once they have answered that one.)
    begun_while_locked(&mut rig);
    write(&service, &format!("auth required {}\n{rules}", pam_asks()));
    rig.g.ask(&password);
    rig.g.next();
    rig.g.ask(&Request::Answer { login: None, text: Some("staff".into()) });
    assert!(!rig.g.notices().is_empty(), "it answered the next one unasked");
    write(&service, &rules);

    begun_while_locked(&mut rig);
    std::fs::remove_file(rig.dir.join("tally").join(&user)).unwrap();
    rig.g.ask(&password);
    assert_eq!(rig.g.next(), Event::Authenticated { login: None, by: Way::Password });
}
