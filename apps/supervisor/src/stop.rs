//! Stop Process, in the watchdog's alert: asks the process that the alert is
//! about to end, and kills it if it hasn't in a few seconds.
//!
//! The alert waits for as long as the person leaves it open, and the kernel
//! gives a process's number to another one once the first has ended. `kill`
//! would end whatever has the number by then. (Where that is a thread, it
//! ends the whole process that the thread belongs to.) So the alert keeps
//! when the process started beside its number, and both signals go through
//! one pidfd, which never comes to mean another process.

use std::{
    io,
    os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd},
    time::{Duration, Instant},
};

use crate::began;

/// How long a process has to end after it is asked to.
const GRACE: Duration = Duration::from_secs(3);

/// What became of a process that was to be stopped.
#[derive(Debug, PartialEq, Eq)]
enum End {
    /// It had ended already: nothing was sent.
    Already,
    /// It ended after it was asked to.
    Asked,
    Killed,
}

/// Stops the process `pid` that started at `start` (one of the person's own:
/// it is theirs to stop).
pub fn stop(pid: i32, start: u64, name: String) {
    std::thread::spawn(move || match end(pid, start, |process| ended_within(process, GRACE)) {
        Ok(End::Already) => tracing::info!("supervisor: {name} ({pid}) had ended before it was to be stopped"),
        Ok(End::Asked) => {}
        Ok(End::Killed) => tracing::info!("supervisor: {name} ({pid}) didn't end when asked, so it was killed"),
        Err(e) => tracing::warn!("supervisor: {name} ({pid}) couldn't be stopped: {e}"),
    });
}

/// Asks that process to end, waits (`grace`: whether it has ended when the
/// wait is over), and kills it if it hasn't.
fn end(pid: i32, start: u64, grace: impl FnOnce(&OwnedFd) -> io::Result<bool>) -> io::Result<End> {
    let Some(process) = hold(pid, start)? else { return Ok(End::Already) };
    // (Until its parent has waited for it, one that has ended still takes a
    // signal.)
    if ended_within(&process, Duration::ZERO)? || !signal(&process, libc::SIGTERM)? {
        return Ok(End::Already);
    }
    if grace(&process)? || !signal(&process, libc::SIGKILL)? {
        return Ok(End::Asked);
    }
    Ok(End::Killed)
}

/// A pidfd of the process `pid` that started at `start`. None: it has ended.
fn hold(pid: i32, start: u64) -> io::Result<Option<OwnedFd>> {
    // SAFETY: pidfd_open takes a number and flags, and returns a new
    // descriptor or -1.
    let process = match unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } {
        -1 => Err(io::Error::last_os_error()),
        // SAFETY: nothing else has this descriptor.
        fd => Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) }),
    };
    // (Read after that: if the process still has its number now, it had it
    // when the pidfd was opened. If it doesn't, an error of `pidfd_open` only
    // says that the number is free, or a thread's.)
    if began(pid)? != Some(start) {
        return Ok(None);
    }
    process.map(Some)
}

/// Whether `process` ends within `time`.
fn ended_within(process: &OwnedFd, time: Duration) -> io::Result<bool> {
    let until = Instant::now() + time;
    let mut ended = libc::pollfd { fd: process.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    loop {
        let left = until.saturating_duration_since(Instant::now()).as_micros().div_ceil(1000);
        // SAFETY: one descriptor, open for the whole call.
        match unsafe { libc::poll(&mut ended, 1, left as i32) } {
            0 => return Ok(false),
            1.. => return Ok(true),
            _ => {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
    }
}

/// Sends `signal` to `process`. False: it has ended.
fn signal(process: &OwnedFd, signal: i32) -> io::Result<bool> {
    // SAFETY: the descriptor is open, and no siginfo is given.
    if unsafe { libc::syscall(libc::SYS_pidfd_send_signal, process.as_raw_fd(), signal, std::ptr::null::<libc::siginfo_t>(), 0) } == 0 {
        return Ok(true);
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::ESRCH) { Ok(false) } else { Err(e) }
}

#[cfg(test)]
mod tests {
    use std::{
        os::unix::{
            ffi::OsStrExt as _,
            process::{CommandExt as _, ExitStatusExt as _},
        },
        process::{Child, Command, Stdio},
    };

    use super::*;
    use crate::fixtures::{self, HANG_GUARD};

    /// A process that waits until its input closes and then ends with 0.
    fn waiting() -> Child {
        Command::new("cat").stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap()
    }

    /// One like it that takes no notice when it is asked to end.
    fn stubborn(program: impl AsRef<std::ffi::OsStr>) -> Child {
        let mut command = Command::new(program);
        // SAFETY: signal(2) is async-signal-safe. (What is ignored stays so
        // in the program started.)
        unsafe {
            command.pre_exec(|| if libc::signal(libc::SIGTERM, libc::SIG_IGN) == libc::SIG_ERR { Err(io::Error::last_os_error()) } else { Ok(()) });
        }
        command.stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap()
    }

    fn who(child: &Child) -> (i32, u64) {
        let pid = child.id() as i32;
        (pid, began(pid).unwrap().unwrap())
    }

    /// `child` is still there and has had no signal: it ends by itself.
    fn assert_untouched(mut child: Child) {
        drop(child.stdin.take());
        assert_eq!(fixtures::end_of(&mut child).code(), Some(0), "it was signalled");
    }

    fn no_wait(_: &OwnedFd) -> io::Result<bool> {
        panic!("a process that had ended was waited for");
    }

    /// A process that takes no notice is killed, whatever it is called.
    #[test]
    fn a_process_that_doesnt_end_when_asked_is_killed() {
        let dir = fixtures::scratch("olo-supervisor-stop-");
        let name = std::ffi::OsStr::from_bytes(b"a) R 1 (\xff");
        let program = dir.path().join(name);
        std::os::unix::fs::symlink("/usr/bin/cat", &program).unwrap();
        let mut child = stubborn(&program);
        let (pid, start) = who(&child);
        assert_eq!(std::fs::read(format!("/proc/{pid}/comm")).unwrap(), [name.as_bytes(), b"\n"].concat());
        assert_eq!(end(pid, start, |process| ended_within(process, Duration::ZERO)).unwrap(), End::Killed);
        assert_eq!(fixtures::end_of(&mut child).signal(), Some(libc::SIGKILL));
    }

    /// One that ended while the alert was open is neither signalled nor
    /// waited for, whether or not its parent has waited for it yet.
    #[test]
    fn a_process_that_had_ended_is_not_waited_for() {
        let mut child = waiting();
        let (pid, start) = who(&child);
        let process = hold(pid, start).unwrap().unwrap();
        drop(child.stdin.take());
        assert!(ended_within(&process, HANG_GUARD).unwrap(), "hang guard waiting for {pid} to end");
        assert_eq!(began(pid).unwrap(), Some(start), "it has been waited for");
        assert_eq!(end(pid, start, no_wait).unwrap(), End::Already);
        assert_eq!(child.wait().unwrap().code(), Some(0));
        assert_eq!(end(pid, start, no_wait).unwrap(), End::Already);
    }

    /// The number is another process's by the time the person chooses.
    #[test]
    fn a_process_that_started_at_another_time_is_left_alone() {
        let child = waiting();
        let (pid, start) = who(&child);
        assert_eq!(end(pid, start - 1, no_wait).unwrap(), End::Already);
        assert_untouched(child);
    }

    const REUSED: &str = "stop::tests::a_number_is_used_again";
    /// What this test program is given to run that one alone.
    const ALONE: [&str; 5] = ["--ignored", "--exact", REUSED, "--nocapture", "--test-threads=1"];

    /// The kernel gives a process's number to another one: before the first
    /// is asked to end, and between the wait for it and SIGKILL. The other
    /// one is left alone. (A number of one's choosing can be had without root
    /// only in a PID namespace of one's own.)
    #[test]
    fn the_next_process_with_the_number_is_left_alone() {
        let in_a_namespace = || {
            let mut command = Command::new("unshare");
            command.args(["--user", "--map-root-user", "--pid", "--fork", "--mount-proc", "--kill-child"]);
            command
        };
        let can = in_a_namespace().arg("true").output();
        if !can.as_ref().is_ok_and(|can| can.status.success()) {
            eprintln!("no PID namespace can be made here ({can:?}): a number used again is not tested");
            return;
        }
        let ran = in_a_namespace().arg(std::env::current_exe().unwrap()).args(ALONE).output().unwrap();
        let said = format!("{}{}", String::from_utf8_lossy(&ran.stdout), String::from_utf8_lossy(&ran.stderr));
        assert!(ran.status.success() && said.contains("1 passed"), "in a namespace of its own:\n{said}");
        assert!(said.contains(DONE), "it wasn't run:\n{said}");
    }

    const DONE: &str = "both numbers were used again";

    /// Not a test by itself: what the one above runs in a PID namespace. It
    /// does nothing anywhere else. (There this program is the first process,
    /// and its parent is outside.)
    #[test]
    #[ignore = "a program another test starts"]
    fn a_number_is_used_again() {
        // SAFETY: plain getters.
        let first = unsafe { (libc::getpid(), libc::getppid()) } == (1, 0);
        if !first || !std::env::args().skip(1).eq(ALONE) {
            return;
        }

        // While the alert is open.
        let mut found = waiting();
        let (pid, start) = who(&found);
        drop(found.stdin.take());
        fixtures::end_of(&mut found);
        let next = next_with(pid, start);
        assert_eq!(end(pid, start, no_wait).unwrap(), End::Already);
        assert_untouched(next);

        // After the wait: the first one was there all through it.
        let mut found = stubborn("cat");
        let (pid, start) = who(&found);
        let mut next = None;
        let ended = end(pid, start, |_| {
            drop(found.stdin.take());
            assert_eq!(fixtures::end_of(&mut found).code(), Some(0));
            next = Some(next_with(pid, start));
            Ok(false)
        });
        assert_eq!(ended.unwrap(), End::Asked);
        assert_untouched(next.unwrap());
        println!("{DONE}");
    }

    /// Another process with the number `pid`, which is free. (Its start is
    /// counted in hundredths of a second. Two that start in the same one
    /// can't be told apart by it, but no look finds a process and sees its
    /// number used again that soon.)
    fn next_with(pid: i32, start: u64) -> Child {
        let guard = Instant::now() + HANG_GUARD;
        loop {
            std::fs::write("/proc/sys/kernel/ns_last_pid", (pid - 1).to_string()).unwrap();
            let next = waiting();
            let (its, began) = who(&next);
            assert_eq!(its, pid, "the number wasn't used again");
            if began != start {
                return next;
            }
            assert!(Instant::now() < guard, "hang guard waiting for the clock to go on");
            assert_untouched(next);
        }
    }
}
