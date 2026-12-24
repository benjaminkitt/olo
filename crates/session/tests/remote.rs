//! A session begun from a login over Remote Desktop notes its hold for an
//! app_server that restarts (`olo_protocol::remote_desktop::restart_marker`).
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::fs::PermissionsExt,
    process::{Command, Stdio},
    sync::mpsc,
    time::Duration,
};

#[path = "../../../tools/dev/test_dir.rs"]
pub mod test_dir;

const HANG_GUARD: Duration = Duration::from_secs(75);

/// The first app_server's note can't be written (a folder has its name);
/// the app_server that follows a crash finds it written, and so comes back
/// locked and dark. Before, the hold was forgotten with the failed write,
/// and that app_server started unlocked on the computer's own displays.
#[test]
fn a_hold_the_session_couldnt_note_is_noted_before_the_next_app_server() {
    let dir = test_dir::with_limit("remote-", 107 - "/olo-session-wayland-256.sock".len());
    let home = dir.path();
    let session = home.join("olo-session");
    let exe = env!("CARGO_BIN_EXE_olo-session");
    if fs::hard_link(exe, &session).is_err() {
        fs::copy(exe, &session).unwrap();
    }
    // A stand-in for app_server: it says what it was given, then ends as
    // a crash when the test writes a line. (No PATH: the shell's own
    // `read` reads the note.)
    let server = home.join("olo-app-server");
    fs::write(
        &server,
        "#!/bin/sh\ntrap 'exit 0' TERM\nnote=\nread -r note 2>/dev/null < \"$XDG_RUNTIME_DIR/olo-remote-$WAYLAND_DISPLAY\"\necho \"held=${OLO_REMOTE_HELD:-} note=$note\"\nread -r line\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&server, fs::Permissions::from_mode(0o700)).unwrap();
    // (The session's display in a runtime folder of its own: the first.)
    let note = home.join("olo-remote-wayland-1");
    fs::create_dir(&note).unwrap();
    let bus = format!("unix:path={}/bus", home.display());
    let mut child = Command::new(&session)
        .args(["--headless", "1280x800", "--no-shell"])
        .env_clear()
        .env("HOME", home)
        .env("TMPDIR", home)
        .env("XDG_RUNTIME_DIR", home)
        .env("DBUS_SYSTEM_BUS_ADDRESS", &bus)
        .env("DBUS_SESSION_BUS_ADDRESS", &bus)
        .env("OLO_NO_WAYLAND_PROXY", "1")
        .env(olo_protocol::remote_desktop::HELD_ENV, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let mut gate = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let (tx, rx) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let mut started = || lines.by_ref().map(Result::unwrap).find(|l| l.starts_with("held=")).expect("an app_server");
        assert_eq!(started(), "held=1 note=", "the first app_server");
        fs::remove_dir(&note).unwrap();
        writeln!(gate, "crash").unwrap();
        let next = started();
        // SAFETY: our own child, not yet reaped.
        unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        tx.send(next).unwrap();
    });
    let next = rx.recv_timeout(HANG_GUARD);
    if next.is_err() {
        let _ = child.kill();
    }
    let _ = child.wait();
    worker.join().unwrap();
    assert_eq!(next.expect("the session stalled"), format!("held= note={pid}"), "the app_server after the crash");
}
