//! Stand in for sudo. Hold the bus handshake open, then let it fail
//! and check which threads can take the caller's signals in both cases.

#[path = "../src/worker.rs"]
mod worker;

use std::{
    fs,
    os::{fd::AsRawFd, unix::net::UnixListener},
    process,
    time::Duration,
};

const HANG_GUARD: Duration = Duration::from_secs(75);

fn field(status: &str, name: &str) -> u64 {
    let value = status.lines().find_map(|line| line.strip_prefix(name)).unwrap();
    u64::from_str_radix(value.trim(), 16).unwrap()
}

fn check_threads(caller: &str) {
    let tasks = fs::read_dir("/proc/self/task").unwrap();
    for task in tasks {
        let path = task.unwrap().path();
        let status = match fs::read_to_string(path.join("status")) {
            Ok(s) => s,
            // A pool thread can exit between the directory read and open.
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => continue,
            Err(e) => panic!("{path:?}: {e}"),
        };
        assert_eq!(field(&status, "SigCgt:"), field(caller, "SigCgt:"), "signal handlers changed");
        let mask = field(&status, "SigBlk:");
        if path.ends_with(process::id().to_string()) {
            assert_eq!(mask, field(caller, "SigBlk:"), "caller's signal mask changed");
        } else {
            // Linux won't block KILL or STOP. glibc reserves signals
            // between the standard signals and SIGRTMIN for pthreads.
            for sig in (1..=31).chain(libc::SIGRTMIN()..=libc::SIGRTMAX()) {
                if !matches!(sig, libc::SIGKILL | libc::SIGSTOP) {
                    assert_ne!(mask & (1 << (sig - 1)), 0, "{} can take signal {sig}", status.lines().next().unwrap());
                }
            }
        }
    }
}

fn main() {
    let scratch = tempfile::tempdir().unwrap();
    let path = scratch.path().join("bus");
    let listener = UnixListener::bind(&path).unwrap();
    // On its first pthread, glibc installs its private handler for
    // signal 33 (setxid). Compare all handlers after that one-time setup.
    std::thread::spawn(|| {}).join().unwrap();
    let caller = fs::read_to_string("/proc/thread-self/status").unwrap();
    let request = worker::start(Some(format!("unix:path={}", path.display())), "garden".into()).unwrap();
    let mut fd = libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: one live descriptor and a writable pollfd.
    let n = unsafe { libc::poll(&mut fd, 1, HANG_GUARD.as_millis() as i32) };
    assert!(n >= 0, "poll: {}", std::io::Error::last_os_error());
    assert_ne!(n, 0, "hit the hang guard waiting for the bus connection");
    let (peer, _) = listener.accept().unwrap();
    check_threads(&caller);
    drop(peer);
    assert_eq!(request.wait(|| panic!("no camera")), None);
    check_threads(&caller);

    // Like sudo, block SIGCHLD on the caller alone before starting a
    // child. The signal must still be waiting when the child has exited.
    // SAFETY: this standalone process owns its signal mask.
    unsafe {
        let mut set = std::mem::zeroed();
        assert_eq!(libc::sigemptyset(&mut set), 0);
        assert_eq!(libc::sigaddset(&mut set, libc::SIGCHLD), 0);
        assert_eq!(libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()), 0);
        assert!(process::Command::new("/usr/bin/true").status().unwrap().success());
        assert_eq!(libc::sigpending(&mut set), 0);
        assert_eq!(libc::sigismember(&set, libc::SIGCHLD), 1, "lost the child's exit signal");
    }
}
