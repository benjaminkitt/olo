//! What a process the daemon starts takes of its descriptors: nothing but what it is given.

/// A program for the daemon to start, `program` run with `args` and whatever else its caller
/// sets, made to take nothing of the daemon's but what it is given (its input, output and
/// errors): every descriptor from 3 up is marked close-on-exec in its child, before its
/// exec ([`cloexec_from`]). Every program the daemon starts is made here (a job's, a pin's
/// script, Agent Screens' `olo-screen`, `op`, Codex's probe), and each crate of the daemon's reads its own sources for
/// one made otherwise (`starts_read`): the two that aren't are an agent's run, forked by
/// `olo_armada_pty::SpawnedPty::spawn` with the same close in its child, and the daemon's
/// own exec of its next build. While the daemon hands itself to that build, its descriptors
/// are open across exec for it: every terminal's (each build's), each agent's two sockets
/// (since v2026.12.07) and the people's socket (since 2026-12-09, to a build that says it
/// takes it); a program another thread starts meanwhile would have kept them all, an agent's
/// terminal untold of its end and the people's socket answering, or taking, what was a
/// person's after the daemon had gone. Closed in the child, they are a program's at no
/// moment, and so is a descriptor another thread opens and marks only after (a library's).
pub fn command(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    use std::os::unix::process::CommandExt as _;
    let mut cmd = std::process::Command::new(program);
    // SAFETY: between fork and exec, system calls alone (`cloexec_from`).
    unsafe { cmd.pre_exec(|| cloexec_from(3)) };
    cmd
}

#[cfg(target_os = "linux")]
fn close_range(first: u32, last: u32, flags: u32) -> bool {
    #[cfg(test)]
    if tests::NO_RANGE.load(std::sync::atomic::Ordering::Relaxed) {
        return false;
    }
    // SAFETY: the caller supplies the bounds on its own descriptor table.
    unsafe { libc::syscall(libc::SYS_close_range, first, last, flags) == 0 }
}

/// A child can inherit descriptors above its current hard limit. Walk
/// the kernel's table without allocating between fork and exec. If the
/// kernel won't list it, refuse the launch with the descriptors still open.
#[cfg(target_os = "linux")]
fn each_fd(first: u32, mut visit: impl FnMut(i32) -> std::io::Result<()>) -> std::io::Result<()> {
    use std::os::fd::{FromRawFd, OwnedFd};
    // SAFETY: a constant terminated path. Keep this directory open throughout the walk.
    let dir = unsafe { libc::open(c"/proc/self/fd".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    if dir < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let _held = unsafe { OwnedFd::from_raw_fd(dir) };
    const LEN: usize = std::mem::offset_of!(libc::dirent64, d_reclen);
    const NAME: usize = std::mem::offset_of!(libc::dirent64, d_name);
    let invalid = || std::io::Error::from_raw_os_error(libc::EIO);
    let mut buf = [0u8; 4096];
    loop {
        // SAFETY: getdents64 writes complete variable-length records into this buffer.
        let n = unsafe { libc::syscall(libc::SYS_getdents64, dir, buf.as_mut_ptr(), buf.len()) };
        if n == 0 {
            return Ok(());
        }
        if n < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut entries = &buf[..n as usize];
        while !entries.is_empty() {
            if entries.len() <= NAME {
                return Err(invalid());
            }
            let len = u16::from_ne_bytes([entries[LEN], entries[LEN + 1]]) as usize;
            let (entry, rest) = entries.split_at_checked(len).ok_or_else(invalid)?;
            entries = rest;
            let name = std::ffi::CStr::from_bytes_until_nul(entry.get(NAME..).ok_or_else(invalid)?).map_err(|_| invalid())?.to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            let fd = std::str::from_utf8(name).ok().and_then(|name| name.parse::<i32>().ok()).ok_or_else(invalid)?;
            if fd != dir && fd as u32 >= first {
                visit(fd)?;
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn each_fd(first: u32, mut visit: impl FnMut(i32) -> std::io::Result<()>) -> std::io::Result<()> {
    // The macOS client has no /proc. Keep its full scan even if the limit fell.
    for fd in first..1 << 20 {
        visit(fd as i32)?;
    }
    Ok(())
}

/// A job waiting at its gate keeps only `keep` from `first` upwards.
pub fn close_from_but(first: u32, keep: u32) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    if (keep == first || close_range(first, keep.saturating_sub(1), 0)) && close_range(keep.saturating_add(1), u32::MAX, 0) {
        return Ok(());
    }
    each_fd(first, |fd| {
        // SAFETY: the child owns its inherited descriptors after fork.
        if fd as u32 != keep && unsafe { libc::close(fd) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EBADF) {
                return Err(error);
            }
        }
        Ok(())
    })
}

/// Mark every descriptor from `first` upwards to close on exec, including
/// any terminals and sockets the daemon is handing over to a new build.
pub fn cloexec_from(first: u32) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    if close_range(first, u32::MAX, libc::CLOSE_RANGE_CLOEXEC) {
        return Ok(());
    }
    each_fd(first, |fd| {
        // SAFETY: these requests take an integer descriptor and integer flags.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EBADF) {
                return Err(error);
            }
        } else if flags & libc::FD_CLOEXEC == 0 && unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    pub(super) static NO_RANGE: AtomicBool = AtomicBool::new(false);

    #[test]
    fn a_lowered_limit_cannot_leak_inherited_descriptors() {
        const CHILD: &str = "OLO_FD_LIMIT_TEST_PARENT";
        let args = ["--exact", "fds::tests::a_lowered_limit_cannot_leak_inherited_descriptors", "--test-threads=1", "--nocapture"];
        // SAFETY: getppid has no preconditions. Only the isolated child lowers its hard limit.
        let parent = unsafe { libc::getppid() }.to_string();
        if !std::env::var(CHILD).is_ok_and(|by| by == parent) || !std::env::args().skip(1).eq(args) {
            let out = command(std::env::current_exe().unwrap()).args(args).env(CHILD, std::process::id().to_string()).output().unwrap();
            let said = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && said.contains("1 passed"), "{said}{}", String::from_utf8_lossy(&out.stderr));
            return;
        }
        NO_RANGE.store(true, Ordering::Relaxed);
        // SAFETY: three fresh copies of this subprocess's stdin, above its new limit.
        let [first, gate, last] = std::array::from_fn(|_| unsafe { libc::fcntl(0, libc::F_DUPFD, 64) });
        assert!(first >= 64 && first < gate && gate < last);
        let low = libc::rlimit { rlim_cur: 32, rlim_max: 32 };
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &low) }, 0);
        let flags = |fd| unsafe { libc::fcntl(fd, libc::F_GETFD) };
        cloexec_from(64).unwrap();
        let before_exec = [first, gate, last].map(flags);
        close_from_but(64, gate as u32).unwrap();
        let before_gate = [first, gate, last].map(flags);
        assert_eq!((before_exec, before_gate), ([libc::FD_CLOEXEC; 3], [-1, libc::FD_CLOEXEC, -1]));
    }
}
