//! Files that belong to an Agent Screen's history.

use rustix::fs::{self, AtFlags, Dir, FileType, FlockOperation, Mode, OFlags, RenameFlags};
use rustix::io::Errno;
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
        unix::{ffi::OsStrExt as _, fs::MetadataExt as _},
    },
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

const ACTIONS: &str = "actions.jsonl";
const STAGE_PREFIX: &str = ".clear-stage-";
pub const STOP_TO_CLEAR: &str = "Stop the screen first, then clear its history.";

pub type ActionStamp = (u64, u64, u64, i64, i64);

#[derive(Debug)]
pub enum ClearError {
    NewerActivity,
    Files(io::Error),
}

impl From<io::Error> for ClearError {
    fn from(error: io::Error) -> Self {
        Self::Files(error)
    }
}

impl From<Errno> for ClearError {
    fn from(error: Errno) -> Self {
        Self::Files(error.into())
    }
}

fn directory_at(parent: BorrowedFd<'_>, name: &OsStr) -> rustix::io::Result<OwnedFd> {
    fs::openat(parent, name, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())
}

/// Use the same lock as the recorder so Clear can tell if it has finished.
pub fn lock_recorder(screen: BorrowedFd<'_>) -> io::Result<OwnedFd> {
    let file = fs::openat(screen, "recorder.lock", OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::RUSR | Mode::WUSR)?;
    let metadata = fs::fstat(&file)?;
    if FileType::from_raw_mode(metadata.st_mode) != FileType::RegularFile {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "recorder.lock is not a regular file"));
    }
    fs::flock(&file, FlockOperation::NonBlockingLockExclusive)?;
    Ok(file)
}

pub fn action_stamp(screen: BorrowedFd<'_>) -> io::Result<Option<ActionStamp>> {
    let file = match fs::openat(screen, ACTIONS, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty()) {
        Ok(file) => File::from(file),
        Err(Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "actions.jsonl is not a regular file"));
    }
    Ok(Some((meta.dev(), meta.ino(), meta.len(), meta.mtime(), meta.mtime_nsec())))
}

fn digits(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.iter().all(u8::is_ascii_digit)
}

fn numbered_suffix(bytes: &[u8], numbers: usize) -> bool {
    let mut parts = bytes.split(|&b| b == b'-');
    (0..numbers).all(|_| parts.next().is_some_and(digits)) && parts.next().is_none()
}

fn stage_entry(file: &OsStr) -> Option<bool> {
    let name = file.as_bytes();
    if name == b"pictures" || name.strip_prefix(STAGE_PREFIX.as_bytes()).is_some_and(|s| numbered_suffix(s, 2)) {
        return Some(true);
    }
    let segment = name.starts_with(b"frames-") && name.ends_with(b".olof");
    let actions_temp = name.strip_prefix(b".actions.").or_else(|| name.strip_prefix(b".actions-prune.")).and_then(|n| n.strip_suffix(b".tmp")).is_some_and(digits);
    (segment || actions_temp).then_some(false)
}

/// Stage the retained files before erasing them. A stale activity stamp
/// restores the staged entries before the caller reports the refusal.
/// The caller holds the screen's lifecycle and recorder locks.
pub fn clear(screen: BorrowedFd<'_>, expected: Option<ActionStamp>, before_actions: impl FnOnce(), before_erasing: impl FnOnce() -> io::Result<()>) -> Result<(), ClearError> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut entries = Vec::new();
    for entry in Dir::read_from(screen)? {
        let entry = entry?;
        let name = OsStr::from_bytes(entry.file_name().to_bytes());
        let Some(directory_ok) = stage_entry(name) else { continue };
        let stat = fs::statat(screen, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(stat.st_mode) == FileType::Directory && !directory_ok {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{name:?} is a directory")).into());
        }
        entries.push(name.to_os_string());
    }
    let stage_name = loop {
        let name = format!("{STAGE_PREFIX}{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        match fs::mkdirat(screen, name.as_str(), Mode::RWXU) {
            Ok(()) => break name,
            Err(Errno::EXIST) => continue,
            Err(error) => return Err(error.into()),
        }
    };
    let stage = match directory_at(screen, OsStr::new(&stage_name)) {
        Ok(stage) => stage,
        Err(error) => {
            let _ = fs::unlinkat(screen, stage_name.as_str(), AtFlags::REMOVEDIR);
            return Err(error.into());
        }
    };
    let mut moved = Vec::<OsString>::new();
    let mut move_in = |name: &OsStr| -> rustix::io::Result<()> {
        match fs::renameat_with(screen, name, &stage, name, RenameFlags::NOREPLACE) {
            Ok(()) => moved.push(name.to_os_string()),
            Err(Errno::NOENT) => {}
            Err(error) => return Err(error),
        }
        Ok(())
    };
    let staged = (|| {
        for name in entries {
            move_in(&name)?;
        }
        before_actions();
        if action_stamp(screen)? != expected {
            return Err(ClearError::NewerActivity);
        }
        let actions = OsStr::new(ACTIONS);
        if fs::statat(screen, actions, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|m| FileType::from_raw_mode(m.st_mode) == FileType::Directory) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "actions.jsonl is a directory").into());
        }
        move_in(actions)?;
        let check_activity = || {
            if action_stamp(stage.as_fd())? != expected || action_stamp(screen)?.is_some() {
                return Err(ClearError::NewerActivity);
            }
            Ok(())
        };
        check_activity()?;
        before_erasing()?;
        check_activity()
    })();
    if let Err(error) = staged {
        let mut rollback_error = None;
        for name in moved.into_iter().rev() {
            if let Err(error) = fs::renameat_with(&stage, &name, screen, &name, RenameFlags::NOREPLACE) {
                rollback_error.get_or_insert(error);
            }
        }
        if let Some(rollback_error) = rollback_error {
            return Err(io::Error::other(format!("couldn't restore history from {stage_name}: {rollback_error}")).into());
        }
        fs::unlinkat(screen, stage_name.as_str(), AtFlags::REMOVEDIR)?;
        return Err(error);
    }

    // Linux's remove_dir_all ignores symlink targets. The directory descriptor
    // keeps the walk in the same screen folder even if its path changes.
    let path = PathBuf::from(format!("/proc/self/fd/{}", screen.as_raw_fd())).join(stage_name);
    std::fs::remove_dir_all(path)?;
    Ok(())
}

fn unlink_if_present(dir: BorrowedFd<'_>, name: &OsStr) -> io::Result<()> {
    match fs::unlinkat(dir, name, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Screen name in a recorder's temporary directory or older flat capture.
pub fn recorder_capture_screen(file: &OsStr) -> Option<&str> {
    let suffix = file.to_str()?.strip_prefix("record-")?;
    let name = if let Some(name) = suffix.strip_suffix(".rgba").or_else(|| suffix.strip_suffix(".rgba.part")) {
        name
    } else {
        let (name, random) = suffix.rsplit_once('.')?;
        if random.len() != 6 || !random.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            return None;
        }
        name
    };
    (!name.is_empty() && name.len() <= 40 && name.as_bytes()[0].is_ascii_alphanumeric() && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))).then_some(name)
}

/// Remove one recorder capture while its lifecycle and recorder locks are held.
pub fn remove_recorder_capture(views: BorrowedFd<'_>, file: &OsStr) -> io::Result<()> {
    if recorder_capture_screen(file).is_none() {
        return Ok(());
    }
    if file.as_bytes().ends_with(b".rgba") || file.as_bytes().ends_with(b".rgba.part") {
        return unlink_if_present(views, file);
    }
    let capture = match directory_at(views, file) {
        Ok(capture) => capture,
        Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for name in ["picture.rgba", "picture.rgba.part"] {
        unlink_if_present(capture.as_fd(), OsStr::new(name))?;
    }
    match fs::unlinkat(views, file, AtFlags::REMOVEDIR) {
        Ok(()) | Err(Errno::NOENT | Errno::NOTEMPTY) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Remove the recorder's last capture and the CLI's default history previews.
pub fn clear_runtime(runtime: BorrowedFd<'_>, screen: &str) -> io::Result<()> {
    match directory_at(runtime, OsStr::new("views")) {
        Ok(views) => {
            let mut captures = Vec::new();
            for entry in Dir::read_from(&views)? {
                let entry = entry?;
                let name = OsStr::from_bytes(entry.file_name().to_bytes());
                if recorder_capture_screen(name) == Some(screen) {
                    captures.push(name.to_owned());
                }
            }
            for name in captures {
                remove_recorder_capture(views.as_fd(), &name)?;
            }
        }
        Err(Errno::NOENT) => {}
        Err(error) => return Err(error.into()),
    }
    let stem = format!("{screen}-history-");
    let part_stem = format!(".{stem}");
    let mut previews = Vec::new();
    for entry in Dir::read_from(runtime)? {
        let entry = entry?;
        let file = entry.file_name().to_bytes();
        let preview = file.strip_prefix(stem.as_bytes()).and_then(|f| f.strip_suffix(b".png").or_else(|| f.strip_suffix(b".png.part"))).is_some_and(digits);
        let part = file.strip_prefix(part_stem.as_bytes()).and_then(|f| f.strip_suffix(b".part")).is_some_and(|f| {
            let mut fields = f.split(|&b| b == b'.');
            fields.next().is_some_and(digits) && fields.next() == Some(b"png".as_slice()) && fields.next().is_some_and(|s| numbered_suffix(s, 2)) && fields.next().is_none()
        });
        if preview || part {
            previews.push(OsStr::from_bytes(file).to_os_string());
        }
    }
    for preview in previews {
        unlink_if_present(runtime, &preview)?;
    }
    Ok(())
}
