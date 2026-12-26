//! Stop Process, in the watchdog's alert: asks the process that the alert is
//! about to end, and kills it if it hasn't in a few seconds.
//!
//! The alert waits for as long as the person leaves it open, and the process
//! may have ended by then and another one have its number. So both signals go
//! to the process that the look found, or to none (`olo_system::process`).

use std::{io, time::Duration};

use olo_system::process::{Held, Id};

/// How long a process has to end after it is asked to.
const GRACE: Duration = Duration::from_secs(3);

/// What became of a process that was to be stopped.
#[derive(Debug, PartialEq, Eq)]
enum End {
    /// It had ended already: nothing was sent.
    Already,
    /// It ended after it was asked to.
    Asked,
    /// It didn't, and was sent SIGKILL.
    Killed,
}

/// Stops `process` (one of the person's own: it is theirs to stop).
pub fn stop(process: Id, name: String) {
    let what = format!("{name} ({})", process.pid);
    let stopping = std::thread::Builder::new().name("supervisor-stop".into()).spawn({
        let what = what.clone();
        move || match end(process, |process| process.ended_within(GRACE)) {
            Ok(End::Already) => tracing::info!("supervisor: {what} had ended before it was to be stopped"),
            Ok(End::Asked) => {}
            Ok(End::Killed) => tracing::info!("supervisor: {what} didn't end when asked, so it was sent SIGKILL"),
            Err(e) => tracing::warn!("supervisor: {what} couldn't be stopped: {e}"),
        }
    });
    if let Err(e) = stopping {
        tracing::warn!("supervisor: {what} couldn't be stopped, since no thread can be started: {e}");
    }
}

/// Asks that process to end, waits (`grace`: whether it has ended when the
/// wait is over), and kills it if it hasn't.
fn end(process: Id, grace: impl FnOnce(&Held) -> io::Result<bool>) -> io::Result<End> {
    let Some(process) = process.hold()? else { return Ok(End::Already) };
    // (Until its parent has waited for it, one that has ended still takes a
    // signal.)
    if process.ended_within(Duration::ZERO)? || !process.signal(libc::SIGTERM)? {
        return Ok(End::Already);
    }
    if grace(&process)? || !process.signal(libc::SIGKILL)? {
        return Ok(End::Asked);
    }
    Ok(End::Killed)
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
    use crate::{
        fixtures::{self, HANG_GUARD},
        test_pid::{self, let_go, waiting},
    };

    /// A process that waits as [`waiting`]'s do, and takes no notice when it
    /// is asked to end.
    fn stubborn(program: impl AsRef<std::ffi::OsStr>) -> Child {
        let mut command = Command::new(program);
        // SAFETY: signal(2) is async-signal-safe. (What is ignored stays so
        // in the program started.)
        unsafe {
            command.pre_exec(|| if libc::signal(libc::SIGTERM, libc::SIG_IGN) == libc::SIG_ERR { Err(io::Error::last_os_error()) } else { Ok(()) });
        }
        command.stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap()
    }

    fn who(child: &Child) -> Id {
        let id = Id::now(child.id() as i32);
        assert!(id.start.is_some());
        id
    }

    /// `child` is still there and has had no signal: it ends by itself.
    fn assert_untouched(child: Child) {
        assert_eq!(let_go(child).code(), Some(0), "it was signalled");
    }

    fn no_wait(_: &Held) -> io::Result<bool> {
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
        let id = who(&child);
        assert_eq!(std::fs::read(format!("/proc/{}/comm", id.pid)).unwrap(), [name.as_bytes(), b"\n"].concat());
        assert_eq!(end(id, |process| process.ended_within(Duration::ZERO)).unwrap(), End::Killed);
        assert_eq!(fixtures::end_of(&mut child).signal(), Some(libc::SIGKILL));
    }

    /// One that ended while the alert was open is neither signalled nor
    /// waited for, whether or not its parent has waited for it yet.
    #[test]
    fn a_process_that_had_ended_is_not_waited_for() {
        let mut child = waiting();
        let id = who(&child);
        let process = id.hold().unwrap().unwrap();
        drop(child.stdin.take());
        assert!(process.ended_within(HANG_GUARD).unwrap(), "hang guard waiting for {id} to end");
        assert_eq!(Id::now(id.pid), id, "it has been waited for");
        assert_eq!(end(id, no_wait).unwrap(), End::Already);
        assert_eq!(child.wait().unwrap().code(), Some(0));
        assert_eq!(end(id, no_wait).unwrap(), End::Already);
    }

    /// The number is another process's by the time the person chooses.
    #[test]
    fn a_process_that_started_at_another_time_is_left_alone() {
        let child = waiting();
        let Id { pid, start } = who(&child);
        assert_eq!(end(Id::new(pid, start.unwrap() - 1), no_wait).unwrap(), End::Already);
        assert_untouched(child);
    }

    const REUSED: &str = "stop::tests::a_number_is_used_again";

    /// The kernel gives a process's number to another one: before the first
    /// is asked to end, and between the wait for it and SIGKILL. The other
    /// one is left alone.
    #[test]
    fn the_next_process_with_the_number_is_left_alone() {
        test_pid::in_a_namespace(REUSED);
    }

    /// Not a test by itself: what the one above runs in a PID namespace. It
    /// does nothing anywhere else.
    #[test]
    #[ignore = "a program another test starts"]
    fn a_number_is_used_again() {
        let Some(numbers) = test_pid::Numbers::here(REUSED) else { return };

        // While the alert is open.
        let found = waiting();
        let id = who(&found);
        assert_untouched(found);
        let (next, _) = numbers.next_with(id.pid, id.start.unwrap());
        assert_eq!(end(id, no_wait).unwrap(), End::Already);
        assert_untouched(next);

        // After the wait: the first one was there all through it.
        let found = stubborn("cat");
        let id = who(&found);
        let mut next = None;
        let ended = end(id, |_| {
            assert_untouched(found);
            next = Some(numbers.next_with(id.pid, id.start.unwrap()).0);
            Ok(false)
        });
        assert_eq!(ended.unwrap(), End::Asked);
        assert_untouched(next.unwrap());
        numbers.done();
    }
}
