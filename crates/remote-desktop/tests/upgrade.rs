//! The program's two copies upgraded in place, as olo-session and systemd
//! upgrade them: the program run from a folder of the test's own, with a
//! home, runtime folder and settings of its own and no display or
//! session bus, its file replaced as an upgrade replaces it, and SIGURG
//! sent as olo-session sends it.

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{
    ffi::OsStr,
    io::{BufRead as _, BufReader},
    os::{
        fd::{AsRawFd as _, FromRawFd as _, OwnedFd},
        unix::{
            ffi::OsStrExt as _,
            fs::{MetadataExt as _, PermissionsExt as _},
            process::CommandExt as _,
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{Mutex, mpsc},
    time::{Duration, Instant},
};

use olo_protocol::remote_desktop::State;

/// Only ends a broken test: counted for the whole test, from its start.
const HANG_GUARD: Duration = Duration::from_secs(75);

const STAYS: &str = "olo-remote-desktop: asked to upgrade, but this is the new version already";
const UPGRADES: &str = "olo-remote-desktop: upgraded: starting again as the new version";
const WAITS: &str = "olo-remote-desktop: another copy is running; this one starts once it ends";

/// Held while a test writes a program's file and while it starts one. A
/// process forked on another test's thread during the write holds the
/// file open for writing until it runs its own program, and until then
/// the kernel refuses to run the file ("Text file busy").
static FILES: Mutex<()> = Mutex::new(());

/// A test's folder: the program's own folder, whose name isn't UTF-8,
/// and a home and runtime folder for its copies. The program's file is
/// named as the kernel names a file once an upgrade has replaced it,
/// which the program doesn't take for a replaced file.
struct Home {
    folder: tempfile::TempDir,
    program: PathBuf,
    deadline: Instant,
}

impl Home {
    fn new() -> Home {
        let deadline = Instant::now() + HANG_GUARD;
        let folder = test_dir::new("olo-rd-upgrade-");
        let bin = folder.path().join(OsStr::from_bytes(b"bin-\xff"));
        let runtime = folder.path().join("run");
        for d in [&bin, &runtime] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        let program = bin.join("olo-remote-desktop (deleted)");
        let _files = FILES.lock().unwrap();
        std::fs::copy(env!("CARGO_BIN_EXE_olo-remote-desktop"), &program).unwrap();
        Home { folder, program, deadline }
    }

    fn state(&self) -> PathBuf {
        self.folder.path().join("run/olo-remote-desktop.json")
    }

    /// A copy of the service, started with `args`.
    fn start(&self, args: &[&str]) -> Copy {
        self.start_with_pending_stop(args, None)
    }

    fn start_with_pending_stop(&self, args: &[&str], blocked: Option<i32>) -> Copy {
        let dir = self.folder.path();
        let (tx, heard) = mpsc::channel();
        let on_state = tx.clone();
        let watch = olo_watch::watch([self.state()], move |_| {
            let _ = on_state.send(Heard::State);
        })
        .expect("inotify");
        let files = FILES.lock().unwrap();
        let mut cmd = Command::new(&self.program);
        if let Some(stop) = blocked {
            // Delay delivery in the child only. A stop can be pending
            // while the service hears the upgrade on another thread.
            // SAFETY: async-signal-safe calls between fork and exec.
            unsafe {
                cmd.pre_exec(move || {
                    let mut set = std::mem::zeroed();
                    libc::sigemptyset(&mut set);
                    libc::sigaddset(&mut set, stop);
                    if libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let bus = format!("unix:path={}", dir.join("missing-bus").display());
        let mut child = cmd
            .args(args)
            .env_clear()
            .env("DBUS_SYSTEM_BUS_ADDRESS", &bus)
            .env("DBUS_SESSION_BUS_ADDRESS", &bus)
            .env("OLO_NM_BUS", &bus)
            .env("HOME", dir)
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("XDG_STATE_HOME", dir.join("state"))
            .env("XDG_DATA_HOME", dir.join("data"))
            .env("XDG_CACHE_HOME", dir.join("cache"))
            .env("XDG_RUNTIME_DIR", dir.join("run"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        drop(files);
        let stderr = child.stderr.take().unwrap();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                let _ = tx.send(Heard::Said(line));
            }
            let _ = tx.send(Heard::Closed);
        });
        Copy { pid: child.id(), child, heard, said: Vec::new(), deadline: self.deadline, _watch: watch }
    }

    /// An upgrade: a new file renamed over the program's.
    fn upgrade(&self) {
        let new = self.program.with_file_name(".olo-remote-desktop.new");
        let _files = FILES.lock().unwrap();
        std::fs::copy(&self.program, &new).unwrap();
        std::fs::rename(&new, &self.program).unwrap();
    }
}

/// What the test hears from a copy.
enum Heard {
    /// The state file changed.
    State,
    /// A line it wrote to stderr.
    Said(String),
    /// Its stderr closed: it ended.
    Closed,
}

/// A copy of the service, stopped if the test ends before it does.
struct Copy {
    child: Child,
    pid: u32,
    heard: mpsc::Receiver<Heard>,
    /// What it has said.
    said: Vec<String>,
    deadline: Instant,
    _watch: olo_watch::Watch,
}

impl Drop for Copy {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Copy {
    fn signal(&self, signal: i32) {
        // SAFETY: a signal to the test's own child.
        assert_eq!(unsafe { libc::kill(self.pid as i32, signal) }, 0);
    }

    /// Until `ok` holds, given what the copy has said.
    fn until(&mut self, what: &str, mut ok: impl FnMut(&[String]) -> bool) {
        while !ok(&self.said) {
            match self.heard.recv_timeout(self.deadline.saturating_duration_since(Instant::now())) {
                Ok(Heard::Said(line)) => self.said.push(line),
                Ok(Heard::State) => {}
                Ok(Heard::Closed) => panic!("the service ended before {what}: {:#?}", self.said),
                Err(_) => panic!("hit the hang guard waiting for {what}: {:#?}", self.said),
            }
        }
    }

    /// Until the copy says `line` (once more than it had), failing at
    /// once if it says `instead`.
    fn says(&mut self, line: &str, instead: &str) {
        let from = self.said.len();
        self.until(line, |said| {
            assert!(!said[from..].iter().any(|l| l == instead), "the service said {instead:?} where {line:?} was due: {said:#?}");
            said[from..].iter().any(|l| l == line)
        });
    }

    /// Until `state` names this copy's process. (Published once it hears
    /// signals.)
    fn published(&mut self, what: &str, state: &Path) {
        let pid = self.pid;
        self.until(what, |_| std::fs::read(state).ok().and_then(|b| serde_json::from_slice::<State>(&b).ok()).is_some_and(|s| s.pid == pid));
    }

    /// The process runs `program`'s file now, started with `args`.
    fn runs(&self, program: &Path, args: &[&str]) {
        let running = std::fs::metadata(format!("/proc/{}/exe", self.pid)).unwrap();
        let installed = std::fs::metadata(program).unwrap();
        assert_eq!((running.dev(), running.ino()), (installed.dev(), installed.ino()), "the service isn't running the new file");
        let mut expected = [program.as_os_str().as_bytes(), b"\0"].concat();
        for a in args {
            expected.extend([a.as_bytes(), b"\0"].concat());
        }
        let cmdline = std::fs::read(format!("/proc/{}/cmdline", self.pid)).unwrap();
        assert_eq!(cmdline, expected, "started again with other arguments: {}", String::from_utf8_lossy(&cmdline));
    }

    /// How it ended, once it has: its stderr closed, then its process
    /// gone (both by the test's deadline).
    fn ended(&mut self) -> ExitStatus {
        loop {
            match self.heard.recv_timeout(self.deadline.saturating_duration_since(Instant::now())) {
                Ok(Heard::Said(line)) => self.said.push(line),
                Ok(Heard::State) => {}
                Ok(Heard::Closed) => break,
                Err(_) => panic!("hit the hang guard waiting for the service to end: {:#?}", self.said),
            }
        }
        // SAFETY: a pidfd for the test's own child, not yet waited for.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, self.pid as libc::pid_t, 0) };
        assert!(fd >= 0, "pidfd_open: {}", std::io::Error::last_os_error());
        // SAFETY: the descriptor just opened, ours alone.
        let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
        let mut ready = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        loop {
            let left = self.deadline.saturating_duration_since(Instant::now()).as_millis();
            // SAFETY: one pollfd, as given.
            let n = unsafe { libc::poll(&mut ready, 1, i32::try_from(left).unwrap_or(i32::MAX)) };
            if n == -1 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            assert!(n == 1 && ready.revents & libc::POLLIN != 0, "hit the hang guard waiting for the process to end after its stderr closed: {:#?}", self.said);
            return self.child.wait().unwrap();
        }
    }
}

/// olo-session's SIGURG. Sent while the program's file is still the one
/// running, it changes nothing. Once an upgrade has replaced the file,
/// the session's copy becomes the new version in the same process, and
/// stays the session's copy (no `--before-sign-in`), also when the
/// install folder's name isn't UTF-8. SIGTERM still stops it after.
#[test]
fn the_sessions_copy_becomes_the_new_version_at_sigurg() {
    let home = Home::new();
    let mut copy = home.start(&[]);
    copy.published("the service's state", &home.state());
    copy.signal(libc::SIGURG);
    copy.says(STAYS, UPGRADES);

    home.upgrade();
    copy.signal(libc::SIGURG);
    copy.says(UPGRADES, STAYS);
    // (The old version took its state away as it ended: published again,
    // it is the new one's.)
    copy.published("the new version's state", &home.state());
    copy.runs(&home.program, &[]);

    copy.signal(libc::SIGTERM);
    let status = copy.ended();
    assert!(status.success(), "{status}: {:#?}", copy.said);
}

/// A stop queued before an upgrade wins even if no listener has
/// processed it. Starting the replacement would fail, so a clean exit
/// proves the old service stopped without handing over.
#[test]
fn a_pending_stop_wins_over_an_upgrade() {
    for stop in [libc::SIGTERM, libc::SIGINT] {
        let home = Home::new();
        let mut copy = home.start_with_pending_stop(&[], Some(stop));
        copy.published("the service's state", &home.state());
        home.upgrade();
        std::fs::set_permissions(&home.program, std::fs::Permissions::from_mode(0o600)).unwrap();
        copy.signal(stop);
        copy.signal(libc::SIGURG);
        let status = copy.ended();
        assert!(status.success(), "stop {stop}: {status}: {:#?}", copy.said);
        assert!(!home.state().exists(), "the stopped service left its state behind");
    }
}

/// olo-session's SIGURG while the program's folder is out of reach (a
/// volume gone for a moment): the copy can't tell whether its file was
/// replaced, and takes olo-session's word for it rather than pass the
/// upgrade over. (Starting the new version fails then, and olo-session
/// starts the copy again.)
#[test]
fn a_sigurg_with_the_program_out_of_reach_is_an_upgrade() {
    let home = Home::new();
    let mut copy = home.start(&[]);
    copy.published("the service's state", &home.state());
    let bin = home.program.parent().unwrap();
    let away = bin.with_file_name("away");
    std::fs::rename(bin, &away).unwrap();
    copy.signal(libc::SIGURG);
    copy.says(UPGRADES, STAYS);
    let status = copy.ended();
    std::fs::rename(&away, bin).unwrap();
    assert_eq!(status.code(), Some(1), "{:#?}", copy.said);
}

/// A copy that waits for its lock while the copy before it ends, through
/// an upgrade: olo-session's SIGURGs come before it listens for them,
/// and go unheard. It becomes the new version once it starts, rather than
/// serve as the old one until olo-session stops it 90 s later.
#[test]
fn a_copy_that_waited_through_an_upgrade_becomes_the_new_version() {
    let home = Home::new();
    let mut first = home.start(&[]);
    first.published("the first copy's state", &home.state());
    let mut next = home.start(&[]);
    next.until("the next copy to wait for its lock", |said| said.iter().any(|l| l == WAITS));

    home.upgrade();
    next.signal(libc::SIGURG);
    next.signal(libc::SIGURG);
    first.signal(libc::SIGTERM);
    let status = first.ended();
    assert!(status.success(), "{status}: {:#?}", first.said);
    next.says(UPGRADES, STAYS);
    next.published("the new version's state", &home.state());
    next.runs(&home.program, &[]);

    next.signal(libc::SIGTERM);
    let status = next.ended();
    assert!(status.success(), "{status}: {:#?}", next.said);
}

/// The unit follows its own file: replaced, the unit becomes the new
/// version by itself, and stays the unit (`--before-sign-in`). The SIGURG
/// olo-session sends after that changes nothing. (The unit stays up while
/// its settings can't be read, as they may still want it.)
#[test]
fn the_unit_becomes_the_new_version_and_stays_the_unit() {
    let home = Home::new();
    let settings = home.folder.path().join("config/olo/remote-desktop.json");
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    std::fs::write(&settings, "not settings").unwrap();
    let mut unit = home.start(&["--before-sign-in"]);
    unit.published("the unit's state", &home.state());

    home.upgrade();
    unit.says(UPGRADES, STAYS);
    unit.published("the new unit's state", &home.state());
    unit.runs(&home.program, &["--before-sign-in"]);
    unit.signal(libc::SIGURG);
    unit.says(STAYS, UPGRADES);

    unit.signal(libc::SIGTERM);
    let status = unit.ended();
    assert!(status.success(), "{status}: {:#?}", unit.said);
}
