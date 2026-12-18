//! A pseudo-terminal, opened in one step ([`open`]): both its ends are close-on-exec from
//! the moment they exist, so a program another thread of the process starts meanwhile is
//! never given them. Opened by `openpty` and then marked, a program forked between the two
//! kept the terminal open after its own program had ended, where it didn't close what it
//! wasn't given: an agent's end went untold (Armada's terminals, d9e293127), and a capture's
//! or a shell's would. Every Olo program that opens a terminal opens it here: Armada's
//! agents (`olo-armada-pty`), Token Manager's captures, Terminal's shells.

use std::{
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
};

/// A new terminal of size `ws`: its master and its other end, each close-on-exec. (A program
/// given the other end as its standard input, output and error has it by `dup2`, whose
/// copies are not close-on-exec.)
pub fn open(ws: &libc::winsize) -> io::Result<(OwnedFd, OwnedFd)> {
    // SAFETY: opens a new master; the descriptor is ours.
    let master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
    if master < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: just opened, and owned from here.
    let master = unsafe { OwnedFd::from_raw_fd(master) };
    // SAFETY: plain calls on a master we hold.
    if unsafe { libc::grantpt(master.as_raw_fd()) } != 0 || unsafe { libc::unlockpt(master.as_raw_fd()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // (Its other end, opened from the master itself: no path looked up again.)
    // SAFETY: TIOCGPTPEER on a master we hold opens its other end, with the flags given.
    let slave = unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCGPTPEER, libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
    if slave < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: just opened, and owned from here.
    let slave = unsafe { OwnedFd::from_raw_fd(slave) };
    // SAFETY: TIOCSWINSZ with a winsize of ours.
    if unsafe { libc::ioctl(slave.as_raw_fd(), libc::TIOCSWINSZ, ws) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((master, slave))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    /// A terminal opened as another thread starts a program is never that program's: both
    /// ends are close-on-exec from the moment they exist. Opened by `openpty` and marked
    /// after, a program forked between the two kept the terminal open after its own had
    /// ended (its end never told). Here another thread forks in a loop as terminals are
    /// opened, and each child looks for a terminal it would keep across an exec.
    #[test]
    fn a_terminal_opened_as_another_thread_forks_is_never_inherited() {
        const ALONE: &str = "OLO_PTY_TEST_ALONE";
        if std::env::var_os(ALONE).is_none() {
            // (Run again in a process of its own, one test at a time: no terminal another
            // test opens, or hands over, is counted.)
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "tests::a_terminal_opened_as_another_thread_forks_is_never_inherited", "--nocapture", "--test-threads=1"])
                .env(ALONE, "1")
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && said.contains("1 passed"), "{said}{}", String::from_utf8_lossy(&out.stderr));
            return;
        }
        // (What this process was given open is not its own: marked, so it isn't counted.)
        // SAFETY: marks this process's descriptors from 3 up close-on-exec; none is closed.
        assert_eq!(unsafe { libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, libc::CLOSE_RANGE_CLOEXEC) }, 0, "{}", io::Error::last_os_error());
        let opening = Arc::new(AtomicBool::new(true));
        let forker = {
            let opening = opening.clone();
            std::thread::spawn(move || {
                let (mut forks, mut kept) = (0u32, 0u32);
                while opening.load(Ordering::Relaxed) {
                    // SAFETY: the child calls only fcntl, isatty and _exit.
                    let pid = unsafe { libc::fork() };
                    if pid == 0 {
                        // A terminal's end open here and not close-on-exec: what an exec keeps.
                        let kept = (3..1024).any(|fd| {
                            // SAFETY: plain calls on a descriptor number, open or not.
                            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
                            flags >= 0 && flags & libc::FD_CLOEXEC == 0 && unsafe { libc::isatty(fd) } == 1
                        });
                        // SAFETY: ends the child at once.
                        unsafe { libc::_exit(i32::from(kept)) };
                    }
                    assert!(pid > 0, "fork: {}", io::Error::last_os_error());
                    let mut status = 0;
                    // SAFETY: waits for the child just forked.
                    unsafe { libc::waitpid(pid, &mut status, 0) };
                    forks += 1;
                    kept += u32::from(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 1);
                }
                (forks, kept)
            })
        };
        let ws = libc::winsize { ws_row: 24, ws_col: 80, ws_xpixel: 0, ws_ypixel: 0 };
        for _ in 0..OPENS {
            let (master, slave) = open(&ws).unwrap();
            drop((master, slave));
        }
        opening.store(false, Ordering::Relaxed);
        let (forks, kept) = forker.join().unwrap();
        assert!(forks > 0, "nothing forked while the terminals were opened");
        assert_eq!(kept, 0, "{kept} of {forks} programs started as terminals were opened were given one");
    }

    /// How many terminals the test opens.
    const OPENS: u32 = 3000;
}
