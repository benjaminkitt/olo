//! A bus of a test's own.

use std::{
    io::{BufRead as _, BufReader},
    os::unix::fs::DirBuilderExt as _,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::Duration,
};

/// Cargo's target path alone can use most of a Unix socket's 107 bytes.
/// Give each test a private folder under its runtime or temporary directory.
pub fn socket(name: &str) -> String {
    let folder = format!("ob-{:016x}", fastrand::u64(..));
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    for root in std::iter::once(std::env::temp_dir()).chain(runtime).chain([PathBuf::from("/var/tmp")]) {
        let dir = root.join(&folder);
        let path = dir.join(name);
        let Some(path) = path.to_str() else { continue };
        // We pass the path verbatim in a D-Bus address. A comma would end
        // the path that olo-bus removes before it binds the socket.
        if !root.is_absolute() || path.len() > 107 || !path.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_./".contains(&c)) {
            continue;
        }
        if std::fs::DirBuilder::new().mode(0o700).create(dir).is_ok() {
            return path.to_owned();
        }
    }
    panic!("set TMPDIR or XDG_RUNTIME_DIR to a short writable path for the test bus")
}

pub fn remove_socket(path: &str) {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_dir(Path::new(path).parent().unwrap());
}

/// A running `olo-bus` and its socket's file: ended and removed with it.
pub struct Bus(pub Child, pub String);

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        remove_socket(&self.1);
    }
}

/// A bus on a socket of its own and its address, once it says it is
/// ready; None if it hasn't `within` (it is ended then). Never a wait
/// without an end: a bus that didn't say it once held a whole run of the
/// workspace's tests for 25 minutes (2026-11-26).
pub fn bus(name: &str, within: Duration) -> Option<(Bus, String)> {
    let socket = socket(name);
    let address = format!("unix:path={socket}");
    let mut child = Command::new(env!("CARGO_BIN_EXE_olo-bus")).args([address.as_str(), "--ready"]).stdout(Stdio::piped()).spawn().expect("olo-bus");
    let out = child.stdout.take().unwrap();
    let bus = Bus(child, socket);
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = BufReader::new(out).read_line(&mut line);
        let _ = tx.send(line);
    });
    (rx.recv_timeout(within).ok()?.trim() == "ready").then_some((bus, address))
}
