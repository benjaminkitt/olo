//! File descriptors: one kept in reserve, for the day none is free
//! (app_server's and the Wayland proxy's listening sockets).
//!
//! A listening socket with a connection waiting is readable until the
//! connection is taken, and it can't be taken with no descriptor free
//! (`accept` fails with EMFILE): the loop wakes at once, again and
//! again, saying so each time (a test app_server held to 67 files wrote
//! "accept failed" 171,619 times in a second and a half, and went down:
//! 2026-11-18). With one descriptor held back, the connection is taken
//! with it and closed (its program sees the end, and tries again or
//! says so), and the reserve is taken back. Every Olo program raises
//! its limit as it starts (`olo_crash::raise_open_files`), so this is
//! for what should no longer happen.
//!
//! And the pipe on which `olo-session --exec` tells olo-login that a
//! session's program couldn't be started ([`exec_failed`]).

use std::{
    fs::File,
    io,
    os::{
        fd::{FromRawFd as _, RawFd},
        unix::fs::FileTypeExt as _,
    },
    path::Path,
    time::{Duration, Instant},
};

/// The environment variable with the number of [`exec_failed`]'s pipe.
pub const EXEC_FAILED_ENV: &str = "OLO_EXEC_FAILED_FD";

/// The pipe on which a program that only starts another (`olo-session
/// --exec`) says why it couldn't, given by its number in
/// [`EXEC_FAILED_ENV`]. The exec closes it, and whoever reads the other end
/// takes a pipe closed with nothing written to mean that the program
/// started. None where no pipe was given, or where the number is one of the
/// program's own three descriptors or isn't the writing end of a pipe
/// (SELinux puts `/dev/null` in the place of a descriptor the program may
/// not have). Such a descriptor is left as it is.
///
/// # Safety
/// Called once, as the program begins and before anything in it opens a
/// descriptor. The number then names one that the program was started with
/// and that nothing in it owns.
pub unsafe fn exec_failed() -> Option<File> {
    // (`black_box`: the name stays in the program's file in one piece, where
    // `says_exec_failed` looks for it.)
    let fd = std::env::var(std::hint::black_box(EXEC_FAILED_ENV)).ok()?.parse::<RawFd>().ok().filter(|fd| *fd > 2)?;
    // SAFETY: fcntl only reads of a number that may be no descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || flags & libc::O_ACCMODE != libc::O_WRONLY {
        return None;
    }
    // SAFETY: open (above), and nobody else's (the caller's promise).
    let pipe = std::mem::ManuallyDrop::new(unsafe { File::from_raw_fd(fd) });
    // (One that can't be looked at is taken for the pipe: left to the
    // program that starts, it would have olo-login wait for that to end.)
    if pipe.metadata().is_ok_and(|m| !m.file_type().is_fifo()) {
        return None;
    }
    let pipe = std::mem::ManuallyDrop::into_inner(pipe);
    // SAFETY: a flag of our own descriptor. (Where it can't be set, the pipe
    // is closed here.)
    (unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == 0).then_some(pipe)
}

/// Whether the program at `path` (an olo-session) uses the pipe
/// ([`exec_failed`]): its file has the variable's name in it. One of an
/// earlier release hasn't, and would leave the pipe open in the desktop it
/// starts for as long as that runs. (It can't be asked: given anything but
/// `--exec` it starts a desktop.)
pub fn says_exec_failed(path: &Path) -> bool {
    std::fs::read(path).is_ok_and(|program| memchr::memmem::find(&program, EXEC_FAILED_ENV.as_bytes()).is_some())
}

pub struct Reserve {
    spare: Option<File>,
    said: Option<Instant>,
}

impl Default for Reserve {
    fn default() -> Self {
        Reserve { spare: File::open("/dev/null").ok(), said: None }
    }
}

impl Reserve {
    /// `accept` failed with `error`: if for want of a descriptor, the
    /// waiting connection is taken with the reserve (`take`: the
    /// listener's accept) and let go, and true is answered: there may be
    /// more waiting. False: another error, or nothing could be done; the
    /// caller stops for this turn.
    pub fn refuse<T>(&mut self, error: &io::Error, take: impl FnOnce() -> io::Result<T>) -> bool {
        if !matches!(error.raw_os_error(), Some(libc::EMFILE | libc::ENFILE)) {
            return false;
        }
        // (Said once a second at most.)
        if self.said.is_none_or(|at| at.elapsed() >= Duration::from_secs(1)) {
            self.said = Some(Instant::now());
            tracing::error!("no file descriptor is free: a program's connection is refused (the limit on open files: /proc/self/limits)");
        }
        let had = self.spare.take().is_some();
        let taken = take().is_ok();
        self.spare = File::open("/dev/null").ok();
        had && taken
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a want of descriptors is its business; then the connection
    /// is taken and dropped, and it's ready for the next.
    #[test]
    fn refuses_only_for_want_of_a_descriptor() {
        let mut reserve = Reserve::default();
        let mut asked = 0;
        assert!(!reserve.refuse(&io::Error::from_raw_os_error(libc::ECONNABORTED), || {
            asked += 1;
            Ok(())
        }));
        assert_eq!(asked, 0);
        for _ in 0..3 {
            assert!(reserve.refuse(&io::Error::from_raw_os_error(libc::EMFILE), || {
                asked += 1;
                Ok(())
            }));
            assert!(reserve.spare.is_some());
        }
        assert_eq!(asked, 3);
        // The connection couldn't be taken even so: no spinning on it.
        assert!(!reserve.refuse(&io::Error::from_raw_os_error(libc::ENFILE), || Err::<(), _>(io::Error::from_raw_os_error(libc::ENFILE))));
    }
}
