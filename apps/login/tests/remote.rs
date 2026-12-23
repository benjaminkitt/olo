//! Remote Desktop before sign-in, through `olo-login --daemon --test DIR`
//! (unprivileged, a stand-in PAM stack as in `flow.rs`): this test plays
//! the greeter, the person's Remote Desktop service and the login
//! screen's app_server.

use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use olo_greet::{
    Event, PromptKind, Request, Way,
    remote::{FromLogin, Refusal, RemoteDevice, ToLogin},
};

/// Only ends a broken test.
const HANG_GUARD: Duration = Duration::from_secs(75);
const OTHER: &str = "olo-test-other";
const RIGHT: &str = "open sesame";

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

    /// `user` signs in with the right password, up to Authenticated.
    fn sign_in(&mut self, user: &str) {
        self.ask(&Request::Begin { user: user.into() });
        assert!(matches!(self.next(), Event::Prompt { by: Way::Password, kind: PromptKind::Secret, .. }));
        self.ask(&Request::Answer { text: Some(RIGHT.into()) });
        assert_eq!(self.next(), Event::Authenticated { by: Way::Password });
    }
}

/// The daemon, and its folder: gone when the test ends, whichever way.
struct Daemon(std::process::Child, PathBuf);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        let _ = std::fs::remove_dir_all(&self.1);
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
    _daemon: Daemon,
    /// What a session waits on: a line ends it.
    end: File,
    /// What a PAM session held open waits on (`gate.sh`): a line lets it
    /// go.
    gate: File,
}

impl Rig {
    /// The person running the test and OTHER as its people, a session
    /// called `test` (and Olo's, with `olo`), and a PAM stack that knows
    /// RIGHT.
    fn new(name: &str, olo: bool) -> Rig {
        let dir = PathBuf::from(format!("/var/tmp/olo-login-remote-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (user, uid) = me();
        let check = dir.join("check.sh");
        write(&check, &format!("#!/bin/sh\nread -r p\n[ \"$p\" = \"{RIGHT}\" ]\n"));
        std::fs::set_permissions(&check, std::fs::Permissions::from_mode(0o755)).unwrap();
        let gate = dir.join("gate.sh");
        write(&gate, &format!("#!/bin/sh\n: > {}\nread -r line < {}\n", dir.join("gated").display(), dir.join("gate").display()));
        std::fs::set_permissions(&gate, std::fs::Permissions::from_mode(0o755)).unwrap();
        write(&dir.join("root/etc/passwd"), &format!("{user}:x:{uid}:{uid}:The Tester:/var/tmp:/bin/sh\n{OTHER}:x:{o}:{o}:Someone Else:/var/tmp:/bin/sh\n", o = uid + 1));
        // (Whatever ids they have here: root's too.)
        write(&dir.join("root/etc/login.defs"), &format!("UID_MIN 0\nUID_MAX {}\n", uid + 1));
        let (end, gate) = (fifo(&dir.join("end")), fifo(&dir.join("gate")));
        session(&dir, "test");
        if olo {
            session(&dir, "olo");
        }
        pam(&dir, "pam_permit.so", "pam_permit.so");
        let login_screen = UnixListener::bind(dir.join("remote-greeter.sock")).unwrap();
        let daemon = Daemon(std::process::Command::new(env!("CARGO_BIN_EXE_olo-login")).args(["--daemon", "--test"]).arg(&dir).spawn().unwrap(), dir.clone());
        assert!(wait_for(&dir.join("remote-desktop.sock")), "the daemon's socket");
        let out = UnixStream::connect(dir.join("greeter.sock")).unwrap();
        out.set_read_timeout(Some(HANG_GUARD)).unwrap();
        Rig { g: Greeter { lines: BufReader::new(out.try_clone().unwrap()), out }, dir, login_screen, user, _daemon: daemon, end, gate }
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
    rig.g.ask(&Request::Begin { user: OTHER.into() });
    assert_eq!(rig.g.next(), Event::Error { reason: format!("Only {user} can sign in while a device is connected.") });

    // The device goes: every session and everyone again.
    drop(service);
    assert_eq!(rig.g.next(), Event::Remote { device: None });
    assert_eq!(rig.g.sessions(), ["olo", "test"]);
    assert_eq!(rig.g.users(), everyone);

    // A password accepted at the computer just before a device came
    // doesn't let the device in: that login stops as it attaches.
    rig.g.sign_in(&user);
    let service = rig.attach();
    rig.g.ask(&Request::Start { session: "olo".into() });
    assert_eq!(rig.g.next(), Event::Error { reason: "nobody is logged in yet".into() }, "a login from before the device came started");
    // A wrong password: the service hears it.
    rig.g.ask(&Request::Begin { user: user.clone() });
    assert!(matches!(rig.g.next(), Event::Prompt { by: Way::Password, kind: PromptKind::Secret, .. }));
    rig.g.ask(&Request::Answer { text: Some("open sesame!".into()) });
    assert!(matches!(rig.g.next(), Event::Failed { by: Way::Password, .. }));
    assert_eq!(said(&service), Some(FromLogin::WrongPassword));
    // The right one for an account PAM refuses (pam_deny's PAM_AUTH_ERR,
    // as an expired account's): no wrong password for the service.
    rig.pam("pam_deny.so", "pam_permit.so");
    rig.g.ask(&Request::Begin { user: user.clone() });
    assert!(matches!(rig.g.next(), Event::Prompt { by: Way::Password, .. }));
    rig.g.ask(&Request::Answer { text: Some(RIGHT.into()) });
    assert!(matches!(rig.g.next(), Event::Failed { by: Way::Password, .. }));
    assert!(quiet(&service), "an account refused after the right password counted as a wrong password");
    rig.pam("pam_permit.so", "pam_permit.so");

    // Signed in: Olo's session alone starts, held, and the service hears
    // so once it has started.
    rig.g.sign_in(&user);
    rig.g.ask(&Request::Start { session: "test".into() });
    assert_eq!(rig.g.next(), Event::Error { reason: "Only Olo's session can start while a device is connected.".into() });
    rig.g.ask(&Request::Start { session: "olo".into() });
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
    rig.g.ask(&Request::Start { session: "olo".into() });
    assert_eq!(rig.g.next(), Event::Started);
    assert!(wait_for(&rig.dir.join("gated")), "the session's PAM didn't begin");
    assert_eq!(rig.refused(), Refusal::Busy);
    rig.gate.write_all(b"\n").unwrap();
    assert_eq!(rig.held("olo"), "held=", "the session signed in to at the computer didn't start, or started held");
    rig.end_session();

    // A device signs in, and the session can't open: the device goes,
    // never told it signed in, and the login screen is everyone's again.
    rig.pam("pam_permit.so", "pam_deny.so");
    let service = rig.attach();
    rig.g.sign_in(&user);
    rig.g.ask(&Request::Start { session: "olo".into() });
    assert_eq!(rig.g.next(), Event::Started);
    assert_eq!(said(&service), None, "a device was told it signed in to a session that never started");
    assert!(matches!(rig.g.next(), Event::Failed { by: Way::Password, .. }));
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
    rig.g.ask(&Request::Start { session: "olo".into() });
    assert_eq!(rig.g.next(), Event::Started);
    assert_eq!(said(&service), None, "a device was told it signed in to a session that couldn't start");
    let Event::Failed { by: Way::Password, reason } = rig.g.next() else { panic!("not a failure") };
    assert!(reason.contains("no-such-olo-session"), "{reason}");
    assert_eq!(rig.g.next(), Event::Remote { device: None });
}
