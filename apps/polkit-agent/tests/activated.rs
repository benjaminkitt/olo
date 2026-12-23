//! `olo-polkit-agent --activated`, on a private bus and with a session
//! this test plays.

#[allow(dead_code)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{
    io::{BufRead as _, BufReader, Read as _, Write as _},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::Duration,
};

use olo_protocol::services::{Said, Service, State, socket_path};
use olo_system::keyring_prompt::{PRIVATE_NAME, SYSTEM_NAME};
use zbus::{
    Address,
    address::transport::{Transport, Unix, UnixSocket},
};

/// Ends a broken test, and nothing else.
const HANG_GUARD: Duration = Duration::from_secs(75);
const DISPLAY: &str = "wayland-9";

/// What `wait` gives, or a failure naming `what` it waited for.
fn within<T: Send + 'static>(what: &str, wait: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(wait()));
    rx.recv_timeout(HANG_GUARD).unwrap_or_else(|_| panic!("no {what}"))
}

/// A folder whose path a bus address can say as it is. zbus escapes any other
/// byte, and doesn't undo that when it reads the address. (`TMPDIR` may be any
/// path.)
fn folder(prefix: &str, limit: usize) -> tempfile::TempDir {
    let root = test_dir::root();
    if root.to_str().is_some_and(|r| r.chars().all(|c| c.is_ascii_alphanumeric() || "-_/.*\\".contains(c))) {
        test_dir::with_limit(prefix, limit)
    } else {
        test_dir::create(Path::new("/var/tmp"), prefix, 6)
    }
}

/// The bus and the session, in a runtime folder of their own.
struct Desktop {
    runtime: PathBuf,
    address: String,
    services: UnixListener,
}

impl Desktop {
    fn new(runtime: &Path) -> Desktop {
        let address = Address::new(Transport::Unix(Unix::new(UnixSocket::File(runtime.join("bus"))))).to_string();
        let mut bus = zbus::block_on(olo_bus::bus::Bus::for_address(Some(&address))).unwrap();
        std::thread::spawn(move || zbus::block_on(bus.run()));
        // The real session's mark names a running olo-session.
        std::fs::write("/proc/self/comm", "olo-session").unwrap();
        std::fs::write(runtime.join("olo-real-session"), format!("{DISPLAY}\n{}\n", std::process::id())).unwrap();
        let services = UnixListener::bind(socket_path(runtime, DISPLAY)).unwrap();
        Desktop { runtime: runtime.to_owned(), address, services }
    }

    /// What D-Bus starts for `name`, before there is a display.
    fn start(&self, name: &str) -> Activated {
        let child = Command::new(env!("CARGO_BIN_EXE_olo-polkit-agent"))
            .args(["--activated", name])
            .env_clear()
            .env("HOME", &self.runtime)
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("DBUS_SESSION_BUS_ADDRESS", &self.address)
            .stdout(Stdio::piped())
            .spawn();
        Activated(child.unwrap())
    }

    /// The next one to watch the session's services.
    fn watcher(&self) -> UnixStream {
        let services = self.services.try_clone().unwrap();
        within("watcher of the session's services", move || {
            let (stream, _) = services.accept().unwrap();
            let mut asked = String::new();
            BufReader::new(&stream).read_line(&mut asked).unwrap();
            assert_eq!(asked.trim(), r#"{"do":"watch"}"#);
            stream
        })
    }
}

struct Activated(Child);

impl Activated {
    fn ended(&mut self) -> Option<i32> {
        let mut out = self.0.stdout.take().unwrap();
        within("end of --activated", move || out.read_to_end(&mut Vec::new()).unwrap());
        self.0.wait().unwrap().code()
    }
}

impl Drop for Activated {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn say(mut watcher: &UnixStream, agent: State) {
    let service = Service { program: "olo-polkit-agent".into(), args: Vec::new(), pid: 0, since: 0, restarts: 0, state: agent, retry_pending: false, window_server: false };
    let line = serde_json::to_string(&Said::Services { services: vec![service] }).unwrap();
    writeln!(watcher, "{line}").unwrap();
}

/// D-Bus holds what a program asked until the name has an owner, or fails
/// it when this ends without one. Ending early loses a prompt, and never
/// ending leaves its caller waiting.
#[test]
fn it_waits_for_the_session_s_agent_and_only_for_that() {
    let dir = folder("polkit-activated-", 80);
    let desktop = Desktop::new(dir.path());
    let agent = zbus::blocking::connection::Builder::address(desktop.address.as_str()).unwrap().method_timeout(HANG_GUARD).build().unwrap();

    for name in [SYSTEM_NAME, PRIVATE_NAME] {
        let mut waiting = desktop.start(name);
        let watcher = desktop.watcher();
        say(&watcher, State::Running);
        agent.request_name(name).unwrap();
        assert_eq!(waiting.ended(), Some(0), "{name}: the agent has it");
        assert_eq!(desktop.start(name).ended(), Some(0), "{name}: the agent had it already");
        agent.release_name(name).unwrap();
    }

    // The session dropped its watchers (an upgrade that couldn't keep them).
    let mut waiting = desktop.start(SYSTEM_NAME);
    say(&desktop.watcher(), State::Running);
    let watcher = desktop.watcher();
    say(&watcher, State::Running);
    agent.request_name(SYSTEM_NAME).unwrap();
    assert_eq!(waiting.ended(), Some(0), "watched again");
    agent.release_name(SYSTEM_NAME).unwrap();

    // It drops each one before it says anything.
    let mut waiting = desktop.start(SYSTEM_NAME);
    for _ in 0..3 {
        drop(desktop.watcher());
    }
    assert_eq!(waiting.ended(), Some(1), "a session that doesn't answer");

    for given_up in [State::Stopped, State::GaveUp] {
        let mut waiting = desktop.start(SYSTEM_NAME);
        let watcher = desktop.watcher();
        say(&watcher, State::Running);
        say(&watcher, given_up);
        assert_eq!(waiting.ended(), Some(1), "{given_up:?}");
    }

    assert_eq!(desktop.start("org.example.Other").ended(), Some(1), "a name that isn't the prompter's");

    let mut waiting = desktop.start(SYSTEM_NAME);
    let watcher = desktop.watcher();
    say(&watcher, State::Running);
    std::fs::remove_file(desktop.runtime.join("olo-real-session")).unwrap();
    drop(watcher);
    assert_eq!(waiting.ended(), Some(1), "the session ended");
}
