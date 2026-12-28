//! Wait on the command thread for saves in a single directory. An
//! editor that renames a complete file into place can skip the delay
//! for gathering writes in progress.

use std::{
    ffi::OsStr,
    io,
    mem::MaybeUninit,
    os::{fd::OwnedFd, unix::ffi::OsStrExt},
    path::{Path, PathBuf},
    sync::mpsc,
    time::Instant,
};

use super::GATHER;
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::inotify::{self, CreateFlags, ReadFlags as R, WatchFlags as W},
    io::Errno,
};

fn subscribe(dir: &Path) -> rustix::io::Result<OwnedFd> {
    let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
    let entries = W::CREATE | W::MOVE | W::DELETE | W::MODIFY | W::CLOSE_WRITE | W::ATTRIB;
    inotify::add_watch(&fd, dir, entries | W::ONLYDIR | W::DONT_FOLLOW | W::EXCL_UNLINK | W::DELETE_SELF | W::MOVE_SELF)?;
    Ok(fd)
}

#[derive(Debug, PartialEq, Eq)]
enum Change {
    None,
    Renamed,
    Gather,
    Lost,
}

fn batch(fd: &OwnedFd, accept: &impl Fn(&OsStr) -> bool) -> rustix::io::Result<Change> {
    let mut buffer = [MaybeUninit::uninit(); 16384];
    let mut reader = inotify::Reader::new(fd, &mut buffer);
    let mut change = Change::None;
    // A single read can end before a second file's direct write.
    // Drain the queue, but bound a turn under continuous traffic.
    let mut buffers = 0;
    loop {
        let event = match reader.next() {
            Err(Errno::INTR) => continue,
            Err(Errno::AGAIN) => break,
            event => event?,
        };
        let flags = event.events();
        if flags.intersects(R::DELETE_SELF | R::MOVE_SELF | R::IGNORED | R::UNMOUNT | R::QUEUE_OVERFLOW) {
            return Ok(Change::Lost);
        }
        if event.file_name().is_none() && flags.contains(R::ATTRIB) {
            // The directory may be searchable again after a failed read.
            change = Change::Gather;
        } else if event.file_name().is_some_and(|name| accept(OsStr::from_bytes(name.to_bytes()))) {
            // A simultaneous direct write to another file still needs
            // the full interval, even if a rename comes last.
            change = if flags.contains(R::MOVED_TO) && change != Change::Gather { Change::Renamed } else { Change::Gather };
        }
        if reader.is_buffer_empty() {
            buffers += 1;
            if buffers == 16 {
                return Ok(if change == Change::None { Change::None } else { Change::Gather });
            }
        }
    }
    Ok(change)
}

fn wait(fd: &OwnedFd, accept: &impl Fn(&OsStr) -> bool) -> io::Result<Change> {
    let mut deadline: Option<Instant> = None;
    loop {
        let now = Instant::now();
        if deadline.is_some_and(|end| now >= end) {
            return Ok(Change::Gather);
        }
        let timeout = deadline.map(|end| Timespec::try_from(end - now)).transpose().map_err(io::Error::other)?;
        let mut watches = [PollFd::new(fd, PollFlags::IN)];
        match poll(&mut watches, timeout.as_ref()) {
            Err(Errno::INTR) => continue,
            Err(e) => return Err(e.into()),
            Ok(0) => return Ok(Change::Gather),
            Ok(_) if !watches[0].revents().contains(PollFlags::IN) => return Ok(Change::Lost),
            Ok(_) => (),
        }
        match batch(fd, accept)? {
            Change::Renamed if deadline.is_none() => return Ok(Change::Renamed),
            Change::Gather if deadline.is_none() => deadline = Some(Instant::now() + GATHER),
            Change::Lost => return Ok(Change::Lost),
            _ => (),
        }
    }
}

/// Watch an absolute directory and call `read` after subscribing and
/// again after each burst of changes to the selected names. A batch
/// of renames into place wakes the reader immediately. The caller
/// must check the files again before acting on the new contents.
///
/// This blocks the calling thread until a read or watch fails. It uses
/// a single inotify descriptor while the folder stays in place. The
/// shared watcher takes over for the whole folder if individual
/// events or the original directory watch are lost.
/// Run it on a worker or in a command-line program.
pub fn follow_saves<E: From<io::Error>>(dir: PathBuf, accept: impl Fn(&OsStr) -> bool, mut read: impl FnMut() -> Result<(), E>) -> Result<(), E> {
    if let Ok(fd) = subscribe(&dir) {
        loop {
            read()?;
            if wait(&fd, &accept)? == Change::Lost {
                break;
            }
        }
    }
    // A directory change can arrive with unrelated file names. Once
    // the original watch is lost, rescan on every change to the folder.
    let (tx, rx) = mpsc::sync_channel(1);
    let watch = crate::watch([dir.clone()], move |_| {
        let _ = tx.try_send(());
    })
    .ok_or_else(|| io::Error::other("Cannot watch the save directory."))?;
    loop {
        if !watch.covers(&dir) {
            return Err(io::Error::other("Cannot watch the save directory. Check folder access and the file watch limit, then restart the watcher.").into());
        }
        read()?;
        rx.recv().map_err(io::Error::other)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn visible(name: &OsStr) -> bool {
        !name.as_bytes().starts_with(b".") && Path::new(name).extension().is_some_and(|ext| ext == "txt")
    }

    #[test]
    fn only_complete_file_renames_skip_the_gather_interval() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fd = subscribe(dir.path())?;
        let temp = dir.path().join(".incoming.txt");
        let layer = dir.path().join("days.txt");
        fs::write(dir.path().join("notes.md"), b"x")?;
        fs::write(&temp, b"complete")?;
        assert_eq!(batch(&fd, &visible)?, Change::None);
        fs::rename(&temp, &layer)?;
        assert_eq!(batch(&fd, &visible)?, Change::Renamed);
        fs::write(&layer, b"new")?;
        assert_eq!(batch(&fd, &visible)?, Change::Gather);
        fs::write(&temp, b"whole")?;
        fs::write(dir.path().join("weeks.txt"), b"partial")?;
        fs::rename(&temp, &layer)?;
        assert_eq!(batch(&fd, &visible)?, Change::Gather);
        fs::rename(&layer, &temp)?;
        assert_eq!(batch(&fd, &visible)?, Change::Gather);
        Ok(())
    }

    #[test]
    fn an_in_place_save_in_the_next_buffer_still_needs_the_gather_interval() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fd = subscribe(dir.path())?;
        let temp = dir.path().join(".incoming");
        fs::write(&temp, b"ready")?;
        fs::rename(&temp, dir.path().join("days.txt"))?;
        for i in 0..200 {
            fs::write(dir.path().join(format!(".scratch-{i}")), b"ignore")?;
        }
        fs::write(dir.path().join("weeks.txt"), b"still writing")?;
        assert_eq!(batch(&fd, &visible)?, Change::Gather);
        Ok(())
    }

    #[test]
    fn a_replacement_folder_that_cannot_be_watched_fails_visibly() -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("files");
        let blocked = dir.path().join("blocked");
        fs::create_dir(&path)?;
        fs::create_dir(&blocked)?;
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o300))?;
        // A privileged test process can still create the watch.
        if subscribe(&blocked).is_ok() {
            fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700))?;
            return Ok(());
        }
        let mut first = true;
        let result = follow_saves(path.clone(), visible, || {
            if !first {
                return Err(io::Error::other("The watcher missed the lost subscription."));
            }
            first = false;
            fs::rename(&path, dir.path().join("old"))?;
            fs::rename(&blocked, &path)
        });
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        assert!(!first);
        assert!(result.unwrap_err().to_string().contains("Cannot watch the save directory"));
        Ok(())
    }

    #[test]
    fn restoring_folder_access_retries_the_last_save() -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let fd = subscribe(dir.path())?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o600))?;
        let _ = batch(&fd, &visible)?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
        assert_eq!(batch(&fd, &visible)?, Change::Gather);
        Ok(())
    }
}
