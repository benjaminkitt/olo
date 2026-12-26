//! A process to be acted on later: after a click in a window that showed it
//! a while ago, an alert, or a password prompt.
//!
//! The kernel gives a process's number to another one once the first has
//! ended, and `kill` then ends whatever has the number by that time. So what
//! is kept of a process is its number and when it started ([`Id`]), and what
//! acts on it takes hold of it first ([`Id::hold`]): a pidfd, which never
//! comes to mean another process.

use std::{
    fmt, io,
    os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd},
    path::Path,
    str::FromStr,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

/// Which process: its number, and when it started. As text it is
/// "12@8812", or "12" where the start isn't said.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Id {
    pub pid: i32,
    /// In clock ticks after boot, as the kernel counts it. (Two processes
    /// that start in the same hundredth of a second have the same.) None
    /// where whoever named the process didn't say, as no Olo before this
    /// field did: nothing is done to that one.
    #[serde(default)]
    pub start: Option<u64>,
}

impl Id {
    pub fn new(pid: i32, start: u64) -> Id {
        Id { pid, start: Some(start) }
    }

    /// The process that has the number `pid` now. Its start is None where
    /// there is no such process, and where that can't be told.
    pub fn now(pid: i32) -> Id {
        Id::now_in(Path::new("/"), pid)
    }

    /// [`Id::now`], on the computer whose files are in `root`.
    pub fn now_in(root: &Path, pid: i32) -> Id {
        Id { pid, start: olo_protocol::program::started_in(root, pid).ok().flatten() }
    }

    /// Whether it says which process: a number that is one's, and a start.
    /// (0 is what a file or a message has where nothing was known. As a
    /// number it and those below it are no process's: [`NotAnId`].)
    pub fn is_known(self) -> bool {
        self.pid > 0 && self.start.is_some_and(|start| start > 0)
    }

    /// Takes hold of the process. None: it has ended. One that isn't
    /// [known](Id::is_known) is an error, whatever has its number.
    pub fn hold(self) -> io::Result<Option<Held>> {
        let Some(start) = self.start.filter(|_| self.is_known()) else {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "which process it is wasn't said"));
        };
        // SAFETY: pidfd_open takes a number and flags, and returns a new
        // descriptor or -1.
        let process = match unsafe { libc::syscall(libc::SYS_pidfd_open, self.pid, 0) } {
            -1 => Err(io::Error::last_os_error()),
            // SAFETY: nothing else has this descriptor.
            fd => Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) }),
        };
        // (Read after that: if the process still has its number now, it had
        // it when the pidfd was opened. If it doesn't, an error of
        // `pidfd_open` only says that the number is free, or a thread's.)
        if olo_protocol::program::started(self.pid)? != Some(start) {
            return Ok(None);
        }
        process.map(|process| Some(Held(process)))
    }
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.pid)?;
        self.start.map_or(Ok(()), |start| write!(f, "@{start}"))
    }
}

/// Not a process's number and start. (0 and the numbers below it are none:
/// to `kill` they are groups of processes, and -1 is every one there is.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotAnId;

impl FromStr for Id {
    type Err = NotAnId;

    fn from_str(text: &str) -> Result<Id, NotAnId> {
        let (pid, start) = match text.trim().split_once('@') {
            Some((pid, start)) => (pid, Some(start.parse().map_err(|_| NotAnId)?)),
            None => (text.trim(), None),
        };
        let id = Id { pid: pid.parse().map_err(|_| NotAnId)?, start };
        if id.pid > 0 && start != Some(0) { Ok(id) } else { Err(NotAnId) }
    }
}

/// A process that is held: what is done through this is done to it or to
/// none.
#[derive(Debug)]
pub struct Held(OwnedFd);

impl Held {
    /// Sends it `signal`. False: it has ended, and its number is free. (Until
    /// its parent has waited for it, one that has ended still takes a
    /// signal.)
    pub fn signal(&self, signal: i32) -> io::Result<bool> {
        // SAFETY: the descriptor is open, and no siginfo is given.
        if unsafe { libc::syscall(libc::SYS_pidfd_send_signal, self.0.as_raw_fd(), signal, std::ptr::null::<libc::siginfo_t>(), 0) } == 0 {
            return Ok(true);
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::ESRCH) { Ok(false) } else { Err(e) }
    }

    /// Whether it still has its number: what was read or opened by the
    /// number since it was held is then its own. For what the kernel does by
    /// number alone (a nice, the cores, a limit) this is asked right before.
    pub fn has_its_number(&self) -> io::Result<bool> {
        match self.signal(0) {
            // (Another account's process, which is there.)
            Err(e) if e.raw_os_error() == Some(libc::EPERM) => Ok(true),
            there => there,
        }
    }

    /// Whether it ends within `time`.
    pub fn ended_within(&self, time: Duration) -> io::Result<bool> {
        // (None: longer than the clock can count.)
        let until = Instant::now().checked_add(time);
        let left = || until.map_or(Duration::MAX, |until| until.saturating_duration_since(Instant::now()));
        let mut ended = libc::pollfd { fd: self.0.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        loop {
            // (`poll` waits 24 days at most, and for ever if told less than 0.)
            let wait = i32::try_from(left().as_micros().div_ceil(1000)).unwrap_or(i32::MAX);
            // SAFETY: one descriptor, open for the whole call.
            match unsafe { libc::poll(&mut ended, 1, wait) } {
                0 if left().is_zero() => return Ok(false),
                0 => {}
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
}
