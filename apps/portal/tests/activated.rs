//! `olo-portal --activated`, on a private bus and with a session this test
//! plays. (How it waits is `olo_system::activated`'s, which
//! olo-polkit-agent's test covers.)

#[allow(dead_code)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{
    io::{BufRead as _, BufReader, Read as _, Write as _},
    os::unix::net::{UnixListener, UnixStream},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::Duration,
};

use olo_protocol::services::{Said, Service, State, socket_path};

/// Ends a broken test, and nothing else.
const HANG_GUARD: Duration = Duration::from_secs(75);
const DISPLAY: &str = "wayland-9";
const NAME: &str = "org.freedesktop.impl.portal.desktop.olo";

/// What `wait` gives, or a failure naming `what` it waited for.
fn within<T: Send + 'static>(what: &str, wait: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(wait()));
    rx.recv_timeout(HANG_GUARD).unwrap_or_else(|_| panic!("no {what}"))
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

/// xdg-desktop-portal's question waits on the bus until olo-portal has its
/// name, and fails when the session says that it isn't coming.
#[test]
fn it_waits_for_the_session_s_portal() {
    // (A bus address says this path as it is.)
    let dir = test_dir::create(Path::new("/var/tmp"), "portal-activated-", 6);
    let runtime = dir.path();
    let address = format!("unix:path={}", runtime.join("bus").display());
    let mut bus = zbus::block_on(olo_bus::bus::Bus::for_address(Some(&address))).unwrap();
    std::thread::spawn(move || zbus::block_on(bus.run()));
    // The real session's mark names a running olo-session.
    std::fs::write("/proc/self/comm", "olo-session").unwrap();
    std::fs::write(runtime.join("olo-real-session"), format!("{DISPLAY}\n{}\n", std::process::id())).unwrap();
    let services = UnixListener::bind(socket_path(runtime, DISPLAY)).unwrap();
    // What D-Bus starts, before there is a display.
    let start = || {
        let child = Command::new(env!("CARGO_BIN_EXE_olo-portal"))
            .arg("--activated")
            .env_clear()
            .env("HOME", runtime)
            .env("XDG_RUNTIME_DIR", runtime)
            .env("DBUS_SESSION_BUS_ADDRESS", &address)
            .stdout(Stdio::piped())
            .spawn();
        Activated(child.unwrap())
    };
    let watcher = || -> UnixStream {
        let services = services.try_clone().unwrap();
        within("watcher of the session's services", move || {
            let (stream, _) = services.accept().unwrap();
            BufReader::new(&stream).read_line(&mut String::new()).unwrap();
            stream
        })
    };
    let say = |mut watcher: &UnixStream, state: State| {
        let service = Service { program: "olo-portal".into(), args: Vec::new(), pid: 0, since: 0, restarts: 0, state, retry_pending: false, window_server: false };
        writeln!(watcher, "{}", serde_json::to_string(&Said::Services { services: vec![service] }).unwrap()).unwrap();
    };
    let portal = zbus::blocking::connection::Builder::address(address.as_str()).unwrap().method_timeout(HANG_GUARD).build().unwrap();

    let mut waiting = start();
    let session = watcher();
    say(&session, State::Running);
    assert!(waiting.0.try_wait().unwrap().is_none(), "nobody has the name yet");
    portal.request_name(NAME).unwrap();
    assert_eq!(waiting.ended(), Some(0), "olo-portal has it");
    assert_eq!(start().ended(), Some(0), "olo-portal had it already");
    portal.release_name(NAME).unwrap();

    let mut waiting = start();
    let session = watcher();
    say(&session, State::Running);
    say(&session, State::Stopped);
    assert_eq!(waiting.ended(), Some(1), "olo-portal was stopped");
}
