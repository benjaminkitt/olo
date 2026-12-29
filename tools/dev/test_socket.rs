//! Bound connection and I/O waits on a test server’s Unix sockets.

use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::{Duration, Instant};

pub fn readable(file: &impl AsRawFd, within: Duration, what: &str) {
    let deadline = Instant::now() + within;
    let mut fd = libc::pollfd { fd: file.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    loop {
        let left = deadline.checked_duration_since(Instant::now()).unwrap_or_else(|| panic!("timed out waiting for {what}"));
        // SAFETY: file stays open for the call and fd is one writable pollfd.
        let n = unsafe { libc::poll(&mut fd, 1, left.as_millis().try_into().unwrap_or(i32::MAX)) };
        if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        assert!(n == 1 && fd.revents & libc::POLLIN != 0, "waiting for {what}, poll returned {n} with events {}", fd.revents);
        return;
    }
}

pub fn accept(listener: &UnixListener, what: &str) -> UnixStream {
    let guard = Duration::from_secs(10);
    listener.set_nonblocking(true).unwrap();
    readable(listener, guard, what);
    let (conn, _) = listener.accept().unwrap();
    conn.set_read_timeout(Some(guard)).unwrap();
    conn.set_write_timeout(Some(guard)).unwrap();
    conn
}
