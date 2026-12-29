//! A worker: one way in for one person (`olo-login --worker WAY USER`),
//! as GDM's session workers are. Its PAM conversation goes through the
//! daemon (questions out on standard output, answers in on standard
//! input, a line of JSON each). Once in, it waits to be told to start
//! the session; then it opens the person's PAM and logind session,
//! becomes them on the seat's terminal, starts their desktop and waits
//! for it to end. One thread, so forking is safe.
//!
//! The greeter's own session is a worker too (`WAY` greeter): its user
//! is the system's `olo-greeter`, its PAM service lets it in without a
//! question, and its session is `logind`'s greeter class.

use std::{
    cell::{Cell, RefCell},
    ffi::CString,
    io::Write,
    os::fd::AsFd,
    os::unix::process::ExitStatusExt as _,
    path::PathBuf,
    process::ExitStatus,
    rc::Rc,
};

use olo_greet::{FromWorker, PromptKind, ToWorker, pam};

/// Where this worker is.
pub struct Setup {
    /// The PAM service (`olo-login`, or the greeter's `olo-login-greeter`).
    pub service: String,
    pub user: String,
    /// Logind's class for the session: "user", or "greeter".
    pub class: &'static str,
    /// The seat's terminal (`1`: /dev/tty1).
    pub vt: u32,
    /// A test (`OLO_LOGIN_TEST`): PAM's stack from this folder, and the
    /// session run as whoever runs the test, without a terminal, and
    /// through the folder's own `programs/olo-session` if it has one.
    pub test: Option<PathBuf>,
}

impl Setup {
    /// The system's `olo-session`, which starts a session's program
    /// (`--exec`), where it is installed.
    fn trampoline(&self) -> Option<PathBuf> {
        let path = match &self.test {
            Some(dir) => dir.join("programs/olo-session"),
            None => std::env::current_exe().ok()?.parent()?.join("olo-session"),
        };
        path.is_file().then_some(path)
    }
}

/// The session didn't start: `what` happened, and `why`.
fn unstarted(what: &str, why: &str) -> i32 {
    say(&FromWorker::Failed { reason: format!("{what}{why}"), wrong: false, cause: Some(olo_greet::without_code(why).to_owned()) });
    1
}

fn say(m: &FromWorker) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{}", serde_json::to_string(m).unwrap_or_default());
    let _ = out.flush();
}

/// What this login's PAM conversation has come to.
#[derive(Default)]
struct Talk {
    /// A hidden question has been asked (the password's, mostly).
    asked: Cell<bool>,
    /// That the account is locked and when to try again, in pam_faillock's
    /// words, said before a hidden question. Whatever is answered then is
    /// refused.
    lockout: RefCell<String>,
    /// Nobody is there to answer: this login is the login screen's own, or
    /// the session is opening and the greeter has quit for it.
    unattended: Cell<bool>,
    /// The person gave up at a question (or the daemon that would answer has
    /// gone).
    gave_up: Cell<bool>,
}

impl Talk {
    fn hear(&self, kind: PromptKind, text: &str, input: &mut impl Iterator<Item = ToWorker>) -> pam::Answer {
        let question = matches!(kind, PromptKind::Secret | PromptKind::Visible);
        if question && self.unattended.get() {
            // (Not `eprintln!`, which ends the program where its output
            // can't be written.)
            let _ = writeln!(std::io::stderr(), "olo-login: PAM asked {:?} when nobody can answer", text.trim());
            return pam::Answer::GiveUp;
        }
        // (PAM goes on to the modules after the one they gave up at.)
        if question && self.gave_up.get() {
            return pam::Answer::GiveUp;
        }
        if kind == PromptKind::Secret {
            self.asked.set(true);
        } else if !question && !self.asked.get() {
            let mut lockout = self.lockout.borrow_mut();
            if lockout.is_empty() && olo_system::auth::says_locked(text) {
                lockout.push_str(text.trim());
            } else if !lockout.is_empty() && olo_system::auth::says_when_unlocked(text) {
                lockout.push(' ');
                lockout.push_str(text.trim());
            }
        }
        // (In English, PAM's own question for the password is one that every
        // build of the greeter knows for that.)
        let text = if question && olo_system::auth::asks_password(text) { "Password: " } else { text };
        say(&FromWorker::Prompt { kind, text: text.to_owned(), locked: !self.lockout.borrow().is_empty() });
        if !question {
            return pam::Answer::Said(None);
        }
        match input.next() {
            Some(ToWorker::Answer { text: Some(t) }) => pam::Answer::Said(Some(t)),
            _ => {
                self.gave_up.set(true);
                pam::Answer::GiveUp
            }
        }
    }
}

pub fn run(setup: Setup) -> i32 {
    // (The daemon's unit has the language from `/etc/locale.conf`.)
    // SAFETY: one thread (the worker never starts another).
    unsafe { olo_system::auth::speak_the_computers_language() };
    let talk = Rc::new(Talk { unattended: Cell::new(setup.class == "greeter"), ..Talk::default() });
    // Read the pipe directly. Stdin's own buffer would keep the password
    // for the lifetime of the session.
    let pipe = match std::io::stdin().as_fd().try_clone_to_owned() {
        Ok(pipe) => pipe,
        Err(e) => {
            say(&FromWorker::Failed { reason: olo_greet::without_code(&e.to_string()).to_owned(), wrong: false, cause: None });
            return 1;
        }
    };
    let input = Rc::new(RefCell::new(olo_greet::messages(std::fs::File::from(pipe))));
    let converse: pam::Converse = Box::new({
        let talk = talk.clone();
        let input = input.clone();
        move |kind, text: &str| talk.hear(kind, text, &mut *input.borrow_mut())
    });
    let confdir = setup.test.as_ref().map(|t| t.join("pam"));
    let mut p = match pam::Pam::start(&setup.service, &setup.user, confdir.as_deref(), converse) {
        Ok(p) => p,
        Err(reason) => {
            say(&FromWorker::Failed { reason, wrong: false, cause: None });
            return 1;
        }
    };
    let came = p.authenticate_with_password_change(|| !talk.unattended.get() && !talk.gave_up.get());
    // (Whatever PAM makes of it. An optional module lets them in all the same,
    // and another takes the answer that didn't come for a wrong one.)
    if talk.gave_up.get() {
        say(&FromWorker::Failed { reason: came.err().unwrap_or_else(|| "the login was given up".to_owned()), wrong: false, cause: None });
        return 1;
    }
    if let Err(reason) = came {
        // (A locked account refuses the right password too, in the words of
        // a wrong one.)
        let lockout = talk.lockout.take();
        let locked = !lockout.is_empty();
        say(&FromWorker::Failed { reason: if locked { lockout } else { reason }, wrong: p.wrong_answer() && !locked, cause: None });
        return 1;
    }
    say(&FromWorker::Authenticated);
    // Told to start (or the daemon gone: nothing to do).
    let Some(ToWorker::Start { command, env }) = input.borrow_mut().find(|m| matches!(m, ToWorker::Start { .. })) else { return 0 };
    let tty = format!("tty{}", setup.vt);
    for (k, v) in [("XDG_SESSION_TYPE", "wayland"), ("XDG_SESSION_CLASS", setup.class), ("XDG_SEAT", "seat0")] {
        let _ = p.putenv(k, v);
    }
    if setup.test.is_none() {
        let _ = p.putenv("XDG_VTNR", &setup.vt.to_string());
        let _ = p.set_tty(&tty);
    }
    talk.unattended.set(true);
    if let Err(reason) = p.open_session() {
        return unstarted("the session couldn't open: ", &reason);
    }
    let account = match account(&setup.user, setup.test.as_ref().map(|t| t.join("root")).as_deref()) {
        Some(a) => a,
        None => return unstarted("", &format!("{} has no account", setup.user)),
    };
    // The session's environment: PAM's (XDG_SESSION_ID, XDG_RUNTIME_DIR
    // and the rest), the person's, the session's own.
    let mut vars: Vec<(String, String)> = p.env();
    vars.extend([
        ("HOME".into(), account.home.clone()),
        ("USER".into(), setup.user.clone()),
        ("LOGNAME".into(), setup.user.clone()),
        ("SHELL".into(), account.shell.clone()),
        ("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into()),
        ("XDG_SESSION_TYPE".into(), "wayland".into()),
        ("XDG_SESSION_CLASS".into(), setup.class.into()),
        ("XDG_SEAT".into(), "seat0".into()),
    ]);
    if setup.test.is_none() {
        vars.push(("XDG_VTNR".into(), setup.vt.to_string()));
    }
    // Classify the selected desktop entry before adding our own wrapper.
    let personal_olo = olo_session(setup.class, &command);
    let seat_entry = personal_olo && env.iter().any(|(k, v)| k == "XDG_SESSION_DESKTOP" && v == "olo") && command.iter().skip(1).all(|a| matches!(a.as_str(), "--tty-udev" | "--no-shell"));
    vars.extend(env);
    // (PAM's environment may have the variable from the computer's own
    // settings, and a program reads the first one in the list.)
    vars.retain(|(name, _)| name != olo_system::fds::EXEC_FAILED_ENV);
    // Through the system's olo-session beside us (`--exec`): SELinux moves
    // the session into the person's domain as it starts a system program,
    // as GDM's does through gdm-wayland-session (a fresh Fedora 45: starting
    // ~/.local/bin/olo-session from the login screen's domain was denied).
    let trampoline = setup.trampoline();
    let command: Vec<String> = match &trampoline {
        Some(trampoline) => std::iter::once(trampoline.display().to_string()).chain(std::iter::once("--exec".to_owned())).chain(command).collect(),
        None => command,
    };
    // The person's session divided into the desktop and background work
    // (`olo_system::session_groups`), before anything of it runs. Whatever
    // this says, the login goes on: without the groups it is the session
    // it always was.
    let said = |what: String| {
        // (Written without `eprintln!`, which ends the program where its
        // output can't be written: nothing here may end a login.)
        let _ = std::io::Write::write_all(&mut std::io::stderr(), format!("olo-login: {what}\n").as_bytes());
    };
    let undone = |r: Result<(), String>| r.map_or_else(|left| format!("; and not all of it could be undone: {left}"), |()| " (undone)".into());
    let me = std::process::id();
    let mut groups = (setup.test.is_none() && personal_olo)
        .then(|| {
            let session = vars.iter().find(|(k, _)| k == "XDG_SESSION_ID").map(|(_, v)| v.as_str()).unwrap_or_default();
            let own = olo_system::session_groups::own().ok_or("no group of its own to read")?;
            olo_system::session_groups::prepare(std::path::Path::new(olo_system::session_groups::MOUNT), &own, session, me, account.uid, account.gid)
        })
        .and_then(|made: Result<_, String>| made.map_err(|why| said(format!("the session isn't divided into the desktop and background work: {why}"))).ok());
    // A gate the session's first process waits at until the worker has
    // put it in the desktop's group (and knows that it is there).
    let mut gate = [-1i32; 2];
    // SAFETY: our array of two.
    if groups.is_some() && unsafe { libc::pipe2(gate.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        let why = std::io::Error::last_os_error();
        if let Some(made) = groups.take() {
            said(format!("the session isn't divided into the desktop and background work: no gate for its first process ({why}){}", undone(olo_system::session_groups::abandon(made, me, None))));
        }
    }
    // Whether the session's command started: the child writes why it
    // couldn't down this pipe, and an exec closes it unwritten. The session
    // is said to have started only then: a child that ended before its exec
    // (no such program, the terminal gone) was a session started, and a
    // device that signed in was told so. (Without the pipe, as before.)
    // The trampoline is given the pipe, or its own exec would close it: a
    // person's program that wasn't there was a session started too. An
    // earlier release's isn't (an upgrade cut short can leave one here): it
    // knows nothing of the pipe and would leave it open in the desktop. The
    // pipe closes then as that olo-session starts, so a program that it
    // can't start still counts as a session started.
    let mut told = [-1i32; 2];
    // SAFETY: our array of two.
    let told = (unsafe { libc::pipe2(told.as_mut_ptr(), libc::O_CLOEXEC) } == 0).then_some(told);
    let given = told.filter(|_| trampoline.as_deref().is_some_and(olo_system::fds::says_exec_failed)).map(|[_, write]| write);
    if let Some(fd) = given {
        vars.push((olo_system::fds::EXEC_FAILED_ENV.into(), fd.to_string()));
    }
    // SAFETY: one thread (the worker never starts another), so the child
    // may do anything before it execs.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        let why = std::io::Error::last_os_error();
        if let Some([read, write]) = told {
            // SAFETY: our descriptors.
            unsafe {
                libc::close(read);
                libc::close(write);
            }
        }
        if let Some(made) = groups.take() {
            unsafe {
                libc::close(gate[0]);
                libc::close(gate[1]);
            }
            if let Err(why) = olo_system::session_groups::abandon(made, me, None) {
                said(format!("couldn't undo session groups after fork failed: {why}"));
            }
        }
        return unstarted("the session couldn't start: ", &why.to_string());
    }
    if pid == 0 {
        if let Some([read, _]) = told {
            // SAFETY: the parent's end, ours since the fork.
            unsafe { libc::close(read) };
        }
        if let Some(fd) = given {
            // SAFETY: a flag of our end of the pipe, which this process
            // alone keeps through its exec.
            unsafe { libc::fcntl(fd, libc::F_SETFD, 0) };
        }
        let why = become_and_exec(&setup, &account, &tty, &command, &vars, seat_entry, groups.is_some().then_some(gate));
        eprintln!("olo-login: the session couldn't start: {why}");
        if let Some([_, write]) = told {
            // SAFETY: our end of the pipe and our own bytes. (One write:
            // the reason is far shorter than a pipe holds.)
            unsafe { libc::write(write, why.as_ptr().cast(), why.len()) };
        }
        // SAFETY: the child's own end, without the parent's destructors.
        unsafe { libc::_exit(127) };
    }
    if let Some([_, write]) = told {
        // SAFETY: the child's end, which it has its own copy of.
        unsafe { libc::close(write) };
    }
    // The session's first process into the desktop's group while it waits
    // at the gate; where that fails the division is taken apart again (a
    // session running where the worker is would be one group that looks
    // like two), and either way it is let go.
    if let Some(made) = groups.take() {
        // SAFETY: our descriptors.
        unsafe { libc::close(gate[0]) };
        let failure = olo_system::session_groups::place(&made, pid as u32)
            .err()
            .map(|why| format!("the session isn't divided into the desktop and background work: {why}{}", undone(olo_system::session_groups::abandon(made, me, Some(pid as u32)))));
        // Both placement and any rollback are finished. Release the child before logging.
        unsafe { libc::close(gate[1]) };
        if let Some(why) = failure {
            said(why);
        }
    }
    // (After the gate: the child waits there before it execs.)
    let outcome = told.map_or(Exec::Done, |[read, _]| exec(read, pid));
    if matches!(outcome, Exec::Done) {
        say(&FromWorker::Started { pid });
    }
    let mut status = 0;
    // SAFETY: our child. (It ends at once where its exec failed.)
    while unsafe { libc::waitpid(pid, &mut status, 0) } < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {}
    match outcome {
        Exec::Done => say(&FromWorker::Ended),
        Exec::Failed(why) => return unstarted("the session couldn't start: ", &why),
        Exec::Never => return unstarted("the session couldn't start: ", &format!("olo-session ended ({})", ExitStatus::from_raw(status))),
    }
    // (Dropping the transaction closes the session and its credentials.)
    drop(p);
    0
}

/// The most kept of why a session couldn't start.
const MOST_WHY: usize = 4096;

/// What became of the session's program.
enum Exec {
    Done,
    /// Why it couldn't be started.
    Failed(String),
    /// The child ended without a word while someone else held the pipe.
    Never,
}

/// What became of the exec of the child `pid`, which writes on `read` why
/// it failed. An exec closes the pipe unwritten. So does a trampoline that
/// is killed before its exec, and the two look the same from here: that one
/// is [`Exec::Done`] too. This stops at the child's end even while the pipe
/// is open: the trampoline runs as the person, whose other programs could
/// have opened the pipe and hold it, and then the login screen would never
/// come back. They could write to it too, so control characters become
/// spaces before the text goes in the journal and on the login screen.
/// Closes `read`.
fn exec(read: i32, pid: i32) -> Exec {
    let mut why = Vec::new();
    let mut buf = [0u8; 512];
    // SAFETY: a descriptor for our child, not waited for yet. (Below 0 on a
    // kernel without them: `poll` passes over it.)
    let child = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32;
    let (mut ended, mut closed) = (false, false);
    while why.len() < MOST_WHY {
        let mut ready = [read, child].map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
        // (Once the child has ended, all it wrote is in the pipe, and there
        // is nothing to wait for.)
        // SAFETY: our array of two.
        if unsafe { libc::poll(ready.as_mut_ptr(), 2, if ended { 0 } else { -1 }) } < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
        if ready[0].revents == 0 {
            if ended {
                break;
            }
            // (It may have written since the pipe was looked at.)
            ended = true;
            continue;
        }
        let room = buf.len().min(MOST_WHY - why.len());
        // SAFETY: our descriptor and our buffer.
        match unsafe { libc::read(read, buf.as_mut_ptr().cast(), room) } {
            n if n > 0 => why.extend_from_slice(&buf[..n as usize]),
            n if n < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) => {}
            _ => {
                closed = true;
                break;
            }
        }
    }
    // SAFETY: our descriptors.
    unsafe {
        libc::close(read);
        if child >= 0 {
            libc::close(child);
        }
    }
    if !why.is_empty() {
        Exec::Failed(String::from_utf8_lossy(&why).replace(char::is_control, " "))
    } else if ended && !closed {
        Exec::Never
    } else {
        Exec::Done
    }
}

/// Whether what a worker is about to start is a person's Olo session
/// (not the greeter's, nor another desktop chosen at the login screen):
/// the one kind of session that is divided into the desktop and
/// background work. This is the original selected command, before wrapping.
fn olo_session(class: &str, command: &[String]) -> bool {
    class == "user" && command.first().and_then(|p| p.rsplit('/').next()) == Some("olo-session")
}

/// A stream into the journal (systemd's stdout socket, its header said:
/// `identifier`, info, no level prefixes, nothing forwarded), as a file
/// descriptor; None without one.
fn journal_stream(identifier: &str) -> Option<i32> {
    use std::{io::Write as _, os::fd::IntoRawFd as _};
    let mut s = std::os::unix::net::UnixStream::connect("/run/systemd/journal/stdout").ok()?;
    s.write_all(format!("{identifier}\n\n6\n0\n0\n0\n0\n").as_bytes()).ok()?;
    let _ = s.shutdown(std::net::Shutdown::Read);
    Some(s.into_raw_fd())
}

struct Account {
    uid: libc::uid_t,
    gid: libc::gid_t,
    home: String,
    shell: String,
}

/// `user`'s account: the system's, or in a test the one in its own
/// `root/etc/passwd` (`test_root`), where the daemon finds its people too.
/// (A test's runner may have no entry in the system's database.)
fn account(user: &str, test_root: Option<&std::path::Path>) -> Option<Account> {
    if let Some(root) = test_root {
        let text = std::fs::read_to_string(root.join("etc/passwd")).ok()?;
        let f: Vec<&str> = text.lines().map(|l| l.split(':').collect::<Vec<_>>()).find(|f| f.len() >= 7 && f[0] == user)?;
        return Some(Account { uid: f[2].parse().ok()?, gid: f[3].parse().ok()?, home: f[5].to_owned(), shell: f[6].to_owned() });
    }
    let c = CString::new(user).ok()?;
    // SAFETY: getpwnam's static entry, copied at once.
    unsafe {
        let pw = libc::getpwnam(c.as_ptr());
        if pw.is_null() {
            return None;
        }
        let s = |p: *const libc::c_char| if p.is_null() { String::new() } else { std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned() };
        Some(Account { uid: (*pw).pw_uid, gid: (*pw).pw_gid, home: s((*pw).pw_dir), shell: s((*pw).pw_shell) })
    }
}

/// In the child: a session of its own on the seat's terminal, the
/// person's groups and ids, their home, then the desktop's command with
/// `vars` only. Returns only if something failed (why).
fn become_and_exec(setup: &Setup, account: &Account, tty: &str, command: &[String], vars: &[(String, String)], seat_entry: bool, gate: Option<[i32; 2]>) -> String {
    // Held at the gate until the worker has put this process in the
    // session's desktop group (or is gone, or gave up: the gate closes
    // either way).
    if let Some([wait, let_go]) = gate {
        // SAFETY: the two ends of the worker's pipe, ours since the fork.
        unsafe {
            libc::close(let_go);
            let mut byte = 0u8;
            while libc::read(wait, (&raw mut byte).cast(), 1) < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {}
            libc::close(wait);
        }
    }
    let Ok(argv) = command.iter().map(|a| CString::new(a.as_str())).collect::<Result<Vec<_>, _>>() else { return "invalid session command".into() };
    if argv.is_empty() {
        return "no command".into();
    }
    let envp: Vec<CString> = vars.iter().filter_map(|(k, v)| CString::new(format!("{k}={v}")).ok()).collect();
    // SAFETY: plain system calls in the forked child, on our own values.
    unsafe {
        if setup.test.is_none() {
            libc::setsid();
            let path = CString::new(format!("/dev/{tty}")).unwrap_or_default();
            let fd = libc::open(path.as_ptr(), libc::O_RDWR | libc::O_NOCTTY);
            if fd < 0 {
                return format!("/dev/{tty}: {}", std::io::Error::last_os_error());
            }
            libc::ioctl(fd, libc::TIOCSCTTY, 1);
            for to in 0..3 {
                libc::dup2(fd, to);
            }
            if fd > 2 {
                libc::close(fd);
            }
            // What it says to the journal, as GDM's sessions do, not to
            // the terminal: on a terminal another took (Fedora 45's
            // kmscon), writing failed and Olo's programs ended; and the
            // journal keeps it (`journalctl -t olo-session`).
            let program = if command.get(1).is_some_and(|a| a == "--exec") { command.get(2) } else { command.first() };
            if let Some(out) = journal_stream(program.and_then(|p| p.rsplit('/').next()).unwrap_or("olo-session")) {
                libc::dup2(out, 1);
                libc::dup2(out, 2);
                libc::close(out);
            }
            // The desktop entry and upgrades may point into the person's home.
            // Drop root credentials normally before executing that command.
            // One capability goes with it where the computer's owner said
            // so (`olo_system::caps::chosen`: a file only root makes, which
            // Olo Doctor offers) and what starts is a person's Olo session,
            // which keeps it for its compositor: kept through the change
            // of user, narrowed to that one, handed on. Where a step
            // fails the session has none, as without the choice.
            use olo_system::caps;
            let chosen = seat_entry && account.uid != 0 && caps::chosen(std::path::Path::new("/"), 0, account.uid);
            let keep = chosen.then(caps::keep_for_login);
            let name = CString::new(setup.user.as_str()).unwrap_or_default();
            if libc::initgroups(name.as_ptr(), account.gid) != 0 || libc::setgid(account.gid) != 0 || libc::setuid(account.uid) != 0 {
                return format!("becoming {}: {}", setup.user, std::io::Error::last_os_error());
            }
            let grant = keep.map(|r| r.and_then(|()| caps::for_exec(caps::SYS_NICE)));
            if !matches!(grant, Some(Ok(()))) {
                if let Err(e) = caps::rest(None) {
                    return format!("could not verify that all login capabilities were dropped: {e}");
                }
                if let Some(Err(e)) = grant {
                    let _ = writeln!(std::io::stderr(), "olo-login: starting without compositor scheduling permission: {e}");
                }
            }
            // (No way back.)
            if libc::setuid(0) == 0 {
                return "root could be taken back".into();
            }
        }
        let home = CString::new(account.home.as_str()).unwrap_or_default();
        if libc::chdir(home.as_ptr()) != 0 {
            libc::chdir(c"/".as_ptr());
        }
        let mut a: Vec<*const libc::c_char> = argv.iter().map(|s| s.as_ptr()).collect();
        a.push(std::ptr::null());
        let mut e: Vec<*const libc::c_char> = envp.iter().map(|s| s.as_ptr()).collect();
        e.push(std::ptr::null());
        // (execvpe: the command found on the session's PATH.)
        libc::execvpe(a[0], a.as_ptr(), e.as_ptr());
    }
    format!("{}: {}", command[0], std::io::Error::last_os_error())
}
