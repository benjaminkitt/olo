//! A Chrome already running with the profile folder is handed the
//! command line (a link to open, `--new-window`) directly, as a second
//! Chrome would hand it over, instead of starting one only for that: a
//! second Chrome says "Opening in existing browser session." and, as it
//! goes, its zygote complains of a broken pipe, on the terminal of
//! whatever opened the link (`xdg-open` from a shell, a CLI's sign-in),
//! and it takes a while to start. Chromium's process singleton on Linux:
//! the running Chrome listens on `SingletonSocket` in the profile folder
//! (`SingletonLock` names it, `host-pid`); a client writes `START`, its
//! folder and its arguments, each after a NUL, closes its side and is
//! answered `ACK` (or `SHUTDOWN`: that Chrome is on its way out, so start
//! another). Chrome reads the activation token from
//! `--xdg-activation-token`. A launch token gives the compositor the
//! display and workspace for the new window.

use std::{
    ffi::OsString,
    io::{Read, Write},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// How long the running Chrome has to answer (Chrome's own wait).
const PATIENCE: Duration = Duration::from_secs(20);
const PLACEMENT_PATIENCE: Duration = Duration::from_millis(500);

/// The pid of the Chrome that has profile folder `dir` open on this
/// computer, if one is running.
pub fn holder(dir: &Path) -> Option<u32> {
    let lock = std::fs::read_link(dir.join("SingletonLock")).ok()?;
    let (host, pid) = lock.to_str()?.rsplit_once('-')?;
    let pid: u32 = pid.parse().ok()?;
    let ours = std::fs::read_to_string("/proc/sys/kernel/hostname").ok()?;
    (host == ours.trim() && Path::new(&format!("/proc/{pid}")).exists()).then_some(pid)
}

/// What a second Chrome writes: `START`, the folder it was started in,
/// then its arguments (its program first), each after a NUL.
fn message(cwd: &Path, argv: &[OsString]) -> Vec<u8> {
    let mut out = b"START".to_vec();
    out.push(0);
    out.extend_from_slice(cwd.as_os_str().as_bytes());
    for a in argv {
        out.push(0);
        out.extend_from_slice(a.as_bytes());
    }
    out
}

/// Hand `argv` (Chrome's program, then its arguments) to the Chrome
/// running with profile folder `dir`, with activation `token`. False if
/// none is, or it couldn't take it (then start Chrome as usual).
pub fn hand_over(dir: &Path, argv: &[OsString], token: Option<&str>, new_window: bool) -> bool {
    let Some(pid) = holder(dir) else { return false };
    let launch = new_window.then(|| register_place(pid)).flatten();
    let token = launch.as_deref().or(token);
    let Ok(cwd) = std::env::current_dir() else { return false };
    let mut argv = argv.to_vec();
    if let Some(t) = token {
        argv.push(format!("--xdg-activation-token={t}").into());
    }
    match send(&dir.join("SingletonSocket"), &message(&cwd, &argv), PATIENCE) {
        Ok(answer) => answer.starts_with(b"ACK"),
        Err(e) => {
            tracing::debug!("couldn't hand the link to the running Chrome: {e}");
            false
        }
    }
}

/// Only the Chrome that offered the selected window can accept the link.
/// The picker has already activated it. A lost reply must not trigger a
/// second delivery or a new browser launch.
pub fn hand_over_pick(dir: &Path, argv: &[OsString], pid: u32, still_selected: impl FnOnce() -> bool) -> bool {
    let Ok(cwd) = std::env::current_dir() else { return false };
    let packet = message(&cwd, argv);
    let deadline = Instant::now() + PATIENCE;
    let Ok(stream) = olo_protocol::UnixDeadlineStream::connect_until(&dir.join("SingletonSocket"), deadline) else { return false };
    let socket = stream.into_stream();
    let Ok(peer) = rustix::net::sockopt::socket_peercred(&socket) else { return false };
    if peer.pid.as_raw_nonzero().get() as u32 != pid || holder(dir) != Some(pid) || !still_selected() {
        return false;
    }
    transmit(olo_protocol::UnixDeadlineStream::from_stream_until(socket, deadline), &packet, deadline).is_ok_and(|reply| reply.starts_with(b"ACK"))
}

/// Request a token over the launcher's OLO_SOCKET. Check that the
/// issuer matches the launcher's WAYLAND_DISPLAY before registering it
/// with the browser's proxy.
fn register_place(pid: u32) -> Option<String> {
    use olo_protocol::{Client, Reply, Request};
    use olo_protocol::wlproxy::control_sockets;

    let display = std::env::var_os("WAYLAND_DISPLAY")?;
    let display = Path::new(&display).file_name()?;
    let runtime = olo_xdg::runtime_dir();
    let to = olo_xdg::legacy::runtime_file(&runtime, &format!("olo-{}-proxied", display.to_str()?));
    let browser = i32::try_from(pid).ok()?;
    let deadline = Instant::now() + PLACEMENT_PATIENCE;
    let mut origin = Client::connect_until(deadline).ok()?;
    let Reply::LaunchActivationToken { token, display: issued_by } = origin.request(&Request::LaunchActivationToken { pid: browser }).ok()? else { return None };
    if Path::new(&issued_by).file_name()? != display {
        return None;
    }
    register_proxy(pid, &token, &to, deadline, control_sockets(&runtime).ok()?).then_some(token)
}

fn register_proxy(pid: u32, token: &str, to: &Path, deadline: std::time::Instant, paths: impl IntoIterator<Item = PathBuf>) -> bool {
    use olo_protocol::wlproxy::{UNKNOWN_REQUEST, encode_path, legacy_launch_path, program_locations, request_line_until};
    // Save part of the remaining time for Launch, including its legacy reply.
    let launch_time = (deadline.saturating_duration_since(std::time::Instant::now()) / 2).min(Duration::from_millis(125));
    let line = format!("launch-v4 {pid} {token} {}", encode_path(to));
    let legacy = legacy_launch_path(to).map(|path| format!("launch {pid} {token} {path}"));
    for (path, _) in program_locations(pid, paths, deadline - launch_time) {
        let mut reply = request_line_until(&path, &line, deadline);
        if reply.as_deref().is_ok_and(|answer| answer == UNKNOWN_REQUEST)
            && let Some(legacy) = &legacy
        {
            reply = request_line_until(&path, legacy, deadline);
        }
        match reply.as_deref() {
            Ok("ok") => return true,
            Ok("error: no such program" | "error: no such program or window") => continue,
            _ => return false,
        }
    }
    false
}

/// Write `msg` to the socket at `path`, and read its answer.
fn send(path: &Path, msg: &[u8], patience: Duration) -> std::io::Result<Vec<u8>> {
    let deadline = Instant::now() + patience;
    transmit(olo_protocol::UnixDeadlineStream::connect_until(path, deadline)?, msg, deadline)
}

fn transmit(mut stream: olo_protocol::UnixDeadlineStream, msg: &[u8], deadline: Instant) -> std::io::Result<Vec<u8>> {
    stream.write_all(msg)?;
    let socket = stream.into_stream();
    socket.shutdown(std::net::Shutdown::Write)?;
    let stream = olo_protocol::UnixDeadlineStream::from_stream_until(socket, deadline);
    let mut answer = Vec::new();
    let mut reply = stream.take(64);
    reply.read_to_end(&mut answer)?;
    reply.get_ref().check_deadline()?;
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recorder_cluster_chrome_handoff_times_out_in_connect() {
        use std::os::{
            fd::AsRawFd as _,
            unix::net::{UnixListener, UnixStream},
        };
        use std::sync::mpsc;
        let scratch = tempfile::tempdir().unwrap();
        let directory = std::fs::File::open(scratch.path()).unwrap();
        let path = PathBuf::from(format!("/proc/self/fd/{}/SingletonSocket", directory.as_raw_fd()));
        let server = UnixListener::bind(&path).unwrap();
        // SAFETY: the listening socket remains owned by this test.
        assert_eq!(unsafe { libc::listen(server.as_raw_fd(), 0) }, 0);
        let _waiting = UnixStream::connect(&path).unwrap();
        let (result_tx, result_rx) = mpsc::channel();
        let client = std::thread::spawn(move || {
            let _ = result_tx.send(send(&path, b"test", Duration::from_millis(200)));
        });
        let timed_out_before_accept = result_rx.recv_timeout(Duration::from_secs(2)).is_ok_and(|result| result.is_err_and(|error| error.kind() == std::io::ErrorKind::TimedOut));
        drop(server);
        client.join().unwrap();
        assert!(timed_out_before_accept, "handoff waited beyond its patience before connecting");
    }

    #[test]
    fn safety_fix1_chrome_leaves_time_to_register_on_the_healthy_proxy() {
        use olo_protocol::wlproxy::encode_path;
        use std::{
            io::{BufRead as _, BufReader},
            os::{fd::AsRawFd as _, unix::net::UnixListener},
            time::Instant,
        };

        let scratch = tempfile::tempdir().unwrap();
        let directory = std::fs::File::open(scratch.path()).unwrap();
        let root = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()));
        let silent_path = root.join("olo-wlproxy-1.sock");
        let healthy_path = root.join("olo-wlproxy-2.sock");
        let silent = UnixListener::bind(&silent_path).unwrap();
        let healthy = UnixListener::bind(&healthy_path).unwrap();
        healthy.set_nonblocking(true).unwrap();
        let here = Path::new("/fixture/chrome launch");
        std::thread::scope(|scope| {
            let server = scope.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(2);
                let mut requests = Vec::new();
                while Instant::now() < deadline {
                    let mut connection = match healthy.accept() {
                        Ok((stream, _)) => stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                        Err(error) => panic!("{error}"),
                    };
                    connection.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
                    let mut line = String::new();
                    BufReader::new(&connection).read_line(&mut line).unwrap();
                    let launching = line.starts_with("launch-v4 ");
                    requests.push(line);
                    if launching {
                        connection.write_all(b"ok\n").unwrap();
                        break;
                    }
                    writeln!(connection, "ok {}", encode_path(here)).unwrap();
                }
                requests
            });
            let placed = register_proxy(42, "fixture", here, Instant::now() + PLACEMENT_PATIENCE, [silent_path, healthy_path]);
            assert!(placed, "a silent proxy used the placement budget before the healthy proxy could answer");
            assert_eq!(server.join().unwrap(), ["where-v4 42\n".to_owned(), format!("launch-v4 42 fixture {}\n", encode_path(here))]);
            let (mut peer, _) = silent.accept().unwrap();
            let mut request = String::new();
            peer.read_to_string(&mut request).unwrap();
            assert_eq!(request, "where-v4 42\n");
        });
    }

    #[test]
    fn a_chrome_picker_rechecks_the_running_browser_and_selection_before_delivery() {
        let home = crate::test_dir::with_limit("picked-", 107 - "/SingletonSocket".len());
        let dir = home.path();
        let pid = std::process::id();
        let host = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
        std::os::unix::fs::symlink(format!("{}-{pid}", host.trim()), dir.join("SingletonLock")).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(dir.join("SingletonSocket")).unwrap();
        let argv = ["chrome".into(), "https://example.org/".into()];
        listener.set_nonblocking(true).unwrap();
        let chrome = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut packets = Vec::new();
            while Instant::now() < deadline {
                let (mut socket, _) = match listener.accept() {
                    Ok(client) => client,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(e) => panic!("{e}"),
                };
                socket.set_nonblocking(false).unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut got = Vec::new();
                socket.read_to_end(&mut got).unwrap();
                if !got.is_empty() {
                    socket.write_all(b"ACK").unwrap();
                    packets.push(got);
                    break;
                }
            }
            packets
        });
        assert!(!hand_over_pick(dir, &argv, pid, || false));
        assert!(!hand_over_pick(dir, &argv, pid + 1, || true));
        assert!(hand_over_pick(dir, &argv, pid, || true));
        assert_eq!(chrome.join().unwrap(), [message(&std::env::current_dir().unwrap(), &argv)]);
    }

    #[test]
    fn hands_the_link_over() {
        let scratch = crate::test_dir::with_limit("olo-chrome-singleton-", 107 - "/SingletonSocket".len());
        let dir = scratch.path();
        // Nothing running: no.
        assert!(!hand_over(dir, &["chrome".into()], None, false));
        // A Chrome (this process) holding the folder, and its socket.
        let host = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
        std::os::unix::fs::symlink(format!("{}-{}", host.trim(), std::process::id()), dir.join("SingletonLock")).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(dir.join("SingletonSocket")).unwrap();
        let chrome = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut got = Vec::new();
            s.read_to_end(&mut got).unwrap();
            s.write_all(b"ACK").unwrap();
            got
        });
        let argv: Vec<OsString> = ["/opt/chrome", "--ozone-platform=wayland", "https://example.com/login?a=1&b=2"].map(OsString::from).to_vec();
        assert!(hand_over(dir, &argv, Some("tok-1"), false));
        let got = chrome.join().unwrap();
        let cwd = std::env::current_dir().unwrap();
        let want = format!("START\0{}\0/opt/chrome\0--ozone-platform=wayland\0https://example.com/login?a=1&b=2\0--xdg-activation-token=tok-1", cwd.display());
        assert_eq!(String::from_utf8(got).unwrap(), want);
        // One from another computer (a shared home), or gone: no.
        std::fs::remove_file(dir.join("SingletonLock")).unwrap();
        std::os::unix::fs::symlink("elsewhere-1", dir.join("SingletonLock")).unwrap();
        assert!(!hand_over(dir, &argv, None, false));
    }
}
