//! The session's copy of `olo-remote-desktop` upgraded in place, as
//! olo-session upgrades it: the program run from a folder of the test's
//! own, with a home, runtime folder and settings of its own and no
//! display or session bus, its file replaced as an upgrade replaces it,
//! and SIGURG sent as olo-session sends it.

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{
    ffi::OsStr,
    io::{BufRead as _, BufReader},
    os::unix::{
        ffi::OsStrExt as _,
        fs::{MetadataExt as _, PermissionsExt as _},
    },
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::Duration,
};

use olo_protocol::remote_desktop::State;

/// Only ends a broken test.
const HANG_GUARD: Duration = Duration::from_secs(75);

/// What the test hears from the service.
enum Heard {
    /// Its state file changed.
    State,
    /// A line it wrote to stderr.
    Said(String),
    /// Its stderr closed: it ended.
    Closed,
}

/// The service, stopped if the test ends before it does.
struct Service(Child);

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// What the service has said, and the rest as it comes.
struct Listen {
    heard: mpsc::Receiver<Heard>,
    said: Vec<String>,
}

impl Listen {
    /// Until `ok` holds, given what the service has said.
    fn until(&mut self, what: &str, mut ok: impl FnMut(&[String]) -> bool) {
        while !ok(&self.said) {
            match self.heard.recv_timeout(HANG_GUARD) {
                Ok(Heard::Said(line)) => self.said.push(line),
                Ok(Heard::State) => {}
                Ok(Heard::Closed) => panic!("the service ended before {what}: {:#?}", self.said),
                Err(_) => panic!("hit the hang guard waiting for {what}: {:#?}", self.said),
            }
        }
    }

    /// Until the service says `line`, failing at once if it says
    /// `instead`.
    fn says(&mut self, line: &str, instead: &str) {
        let from = self.said.len();
        self.until(line, |said| {
            assert!(!said[from..].iter().any(|l| l == instead), "the service said {instead:?} where {line:?} was due: {said:#?}");
            said[from..].iter().any(|l| l == line)
        });
    }

    /// Until the service has ended.
    fn closed(&mut self) {
        loop {
            match self.heard.recv_timeout(HANG_GUARD) {
                Ok(Heard::Said(line)) => self.said.push(line),
                Ok(Heard::State) => {}
                Ok(Heard::Closed) => return,
                Err(_) => panic!("hit the hang guard waiting for the service to end: {:#?}", self.said),
            }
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
    let folder = test_dir::new("olo-rd-upgrade-");
    let dir = folder.path();
    let bin = dir.join(OsStr::from_bytes(b"bin-\xff"));
    let runtime = dir.join("run");
    for d in [&bin, &runtime] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
    let program = bin.join("olo-remote-desktop");
    std::fs::copy(env!("CARGO_BIN_EXE_olo-remote-desktop"), &program).unwrap();
    let state = runtime.join("olo-remote-desktop.json");
    let (tx, heard) = mpsc::channel();
    let on_state = tx.clone();
    let _watch = olo_watch::watch([state.clone()], move |_| {
        let _ = on_state.send(Heard::State);
    })
    .expect("inotify");
    let mut child = Command::new(&program)
        .env_clear()
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_STATE_HOME", dir.join("state"))
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("XDG_CACHE_HOME", dir.join("cache"))
        .env("XDG_RUNTIME_DIR", &runtime)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = child.stderr.take().unwrap();
    let pid = child.id();
    let mut service = Service(child);
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines() {
            let Ok(line) = line else { break };
            let _ = tx.send(Heard::Said(line));
        }
        let _ = tx.send(Heard::Closed);
    });
    let mut listen = Listen { heard, said: Vec::new() };
    // (Published once the service hears signals.)
    let published = |_: &[String]| std::fs::read(&state).ok().and_then(|b| serde_json::from_slice::<State>(&b).ok()).is_some_and(|s| s.pid == pid);
    listen.until("the service's state", published);
    let urg = || {
        // SAFETY: a signal to the test's own child.
        assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGURG) }, 0);
    };

    const STAYS: &str = "olo-remote-desktop: asked to upgrade, but this is the new version already";
    const UPGRADES: &str = "olo-remote-desktop: upgraded: starting again as the new version";
    urg();
    listen.says(STAYS, UPGRADES);

    // The upgrade: a new file renamed over the program's.
    let new = bin.join(".olo-remote-desktop.new");
    std::fs::copy(&program, &new).unwrap();
    std::fs::rename(&new, &program).unwrap();
    urg();
    listen.says(UPGRADES, STAYS);
    // (The old version took its state away as it ended: published again,
    // it is the new one's.)
    listen.until("the new version's state", published);
    let running = std::fs::metadata(format!("/proc/{pid}/exe")).unwrap();
    let installed = std::fs::metadata(&program).unwrap();
    assert_eq!((running.dev(), running.ino()), (installed.dev(), installed.ino()), "the service isn't running the new file");
    let args = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap();
    assert_eq!(args, [program.as_os_str().as_bytes(), b"\0"].concat(), "started again with other arguments: {}", String::from_utf8_lossy(&args));

    // SAFETY: as above.
    assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGTERM) }, 0);
    listen.closed();
    assert!(service.0.wait().unwrap().success(), "{:#?}", listen.said);
}
