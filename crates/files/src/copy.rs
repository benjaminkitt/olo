//! A file's bytes copied to another: in chunks, kernel-side where the file
//! systems allow (`copy_file_range`: zero-copy, a reflink on btrfs), with
//! progress counted and Stop looked at between chunks.

use std::{
    fs::File,
    io::{self, Read as _, Write as _},
    os::fd::AsRawFd as _,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::progress::{Progress, cancelled};

/// `len` bytes of `src` into `dst` (each at its position, which moves),
/// adding what is copied to `progress.done_bytes`; stopped (an
/// `Interrupted` error, [`cancelled`]) when `cancel` is set. A file that
/// shrank meanwhile ends where it ends.
pub fn copy_data(src: &File, dst: &File, len: u64, progress: &Progress, cancel: &AtomicBool) -> io::Result<()> {
    const CHUNK: usize = 8 << 20;
    let mut left = len;
    let mut kernel = true;
    let mut buf = Vec::new();
    while left > 0 || !kernel {
        if cancel.load(Ordering::Relaxed) {
            return Err(cancelled());
        }
        let n = if kernel {
            // SAFETY: valid fds; null offsets use and advance the file positions.
            let n = unsafe { libc::copy_file_range(src.as_raw_fd(), std::ptr::null_mut(), dst.as_raw_fd(), std::ptr::null_mut(), CHUNK, 0) };
            if n < 0 {
                let e = io::Error::last_os_error();
                match e.raw_os_error() {
                    // Not supported here: fall back to read/write.
                    Some(libc::EXDEV | libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP) if left == len => {
                        kernel = false;
                        buf.resize(1 << 20, 0);
                        continue;
                    }
                    _ => return Err(e),
                }
            }
            n as usize
        } else {
            let n = (&*src).read(&mut buf)?;
            (&*dst).write_all(&buf[..n])?;
            n
        };
        if n == 0 {
            break; // end of file (it may have shrunk meanwhile)
        }
        left = left.saturating_sub(n as u64);
        progress.done_bytes.fetch_add(n as u64, Ordering::Relaxed);
    }
    Ok(())
}

/// `from` copied to `to`, a new file (never over one there): its bytes
/// ([`copy_data`]), its permission bits and its times. Stopped or failed
/// part way, nothing is left at `to`.
pub fn copy_file(from: &Path, to: &Path, md: &std::fs::Metadata, progress: &Progress, cancel: &AtomicBool) -> io::Result<()> {
    copy_file_recorded(from, to, md, progress, cancel).map(drop)
}

/// The same copy, returning the metadata of the file that was published.
/// Undo needs that file even if the name changes hands before the job ends.
pub fn copy_file_recorded(from: &Path, to: &Path, md: &std::fs::Metadata, progress: &Progress, cancel: &AtomicBool) -> io::Result<std::fs::Metadata> {
    let src = File::open(from)?;
    let parent = to.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let name = to.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let (_, published) = crate::trash::save_new_recorded(parent, name, crate::trash::Collision::Refuse, |dst| {
        copy_data(&src, dst, md.len(), progress, cancel)?;
        dst.set_permissions(md.permissions())?;
        let times = std::fs::FileTimes::new().set_modified(md.modified()?).set_accessed(md.accessed()?);
        let _ = dst.set_times(times);
        if cancel.load(Ordering::Acquire) { Err(cancelled()) } else { Ok(()) }
    })?;
    Ok(published)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    /// A full pipe becomes writable on the first read. Hold the end
    /// of the input until the other writer has taken the name.
    pub(crate) fn during_copy<T: Send + 'static>(copy: impl FnOnce(&Path) -> io::Result<T> + Send + 'static, change: impl FnOnce()) -> (io::Result<T>, Vec<u8>) {
        let (source, mut writer) = std::io::pipe().unwrap();
        let fd = writer.as_raw_fd();
        // SAFETY: the pipe descriptor is open. F_GETPIPE_SZ takes no argument.
        let capacity = unsafe { libc::fcntl(fd, libc::F_GETPIPE_SZ) };
        assert!(capacity > 0);
        let mut body = vec![b'x'; capacity as usize];
        writer.write_all(&body).unwrap();
        let from = std::path::PathBuf::from(format!("/proc/self/fd/{}", source.as_raw_fd()));
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || drop(tx.send(copy(&from))));
        let mut poll = libc::pollfd { fd, events: libc::POLLOUT, revents: 0 };
        // SAFETY: poll points to one valid entry for the open writer.
        assert_eq!(unsafe { libc::poll(&mut poll, 1, 10_000) }, 1, "waiting for the first read");
        change();
        // Wake a read that began before Stop, so the copy can check it.
        writer.write_all(b"!").unwrap();
        body.push(b'!');
        drop(writer);
        (rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap(), body)
    }

    #[test]
    fn stopping_a_copy_keeps_the_file_that_took_its_place() {
        use std::{fs, os::unix::fs::MetadataExt as _, sync::Arc};
        let scratch = crate::test_dir::new("tracker-copy-stop-");
        let dir = scratch.path();
        let to = dir.join("Notes.txt");
        let other = dir.join("other");
        fs::write(&other, "Someone else's notes").unwrap();
        let held = File::open(&other).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let target = to.clone();
        // Tracker has already measured the file when copying starts.
        let md = held.metadata().unwrap();
        let (result, _) = during_copy(
            move |from| copy_file(from, &target, &md, &Progress::default(), &cancel),
            || {
                fs::rename(&other, &to).unwrap();
                stop.store(true, Ordering::Release);
            },
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert_eq!(fs::metadata(&to).unwrap().ino(), held.metadata().unwrap().ino());
        assert_eq!(fs::read_to_string(to).unwrap(), "Someone else's notes");
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
    }

    /// A copy stopped leaves nothing at its name (no half a file that looks
    /// whole), and a copy let run has the bytes, mode and date of its source.
    #[test]
    fn cancel_removes_partial_copy() {
        let scratch = crate::test_dir::new("files-copy-");
        let dir = scratch.path();
        let from = dir.join("f.bin");
        std::fs::write(&from, vec![7u8; 1 << 20]).unwrap();
        std::fs::set_permissions(&from, std::fs::Permissions::from_mode(0o640)).unwrap();
        let md = std::fs::metadata(&from).unwrap();
        let progress = Progress::default();

        let stopped = copy_file(&from, &dir.join("stopped.bin"), &md, &progress, &AtomicBool::new(true));
        assert_eq!(stopped.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert!(!dir.join("stopped.bin").exists());

        copy_file(&from, &dir.join("whole.bin"), &md, &progress, &AtomicBool::new(false)).unwrap();
        let whole = std::fs::metadata(dir.join("whole.bin")).unwrap();
        assert_eq!(std::fs::read(dir.join("whole.bin")).unwrap(), vec![7u8; 1 << 20]);
        assert_eq!(whole.permissions().mode() & 0o7777, 0o640);
        assert_eq!(whole.modified().unwrap(), md.modified().unwrap());
        assert_eq!(progress.done_bytes.load(Ordering::Relaxed), 1 << 20);
    }
}
