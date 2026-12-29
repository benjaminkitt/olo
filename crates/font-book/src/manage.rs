//! Installs keep the bytes the user reviewed. Removal moves the whole
//! file out of the font search path so the same file can be restored.

use std::{
    fs::File,
    io::{self, Write},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use rustix::{
    fs::{Mode, OFlags, RenameFlags, mkdirat, openat, renameat_with},
    io::Errno,
    process::geteuid,
};
use tempfile::NamedTempFile;

use crate::library::{self, ACTIVE, Font, REMOVED, Source, Stamp, TEMPORARY};

pub enum Change {
    Install(Font, Vec<u8>),
    Remove(Font),
    Restore(Font),
    Activate(Font, Vec<u8>),
    Deactivate(Font),
}

impl Change {
    pub fn open(path: &Path) -> io::Result<Self> {
        let (stamp, bytes) = library::read(path, None)?;
        let mut entries = library::inspect(path, stamp, &bytes, Source::Managed)?;
        if entries.iter().any(|f| !f.issues.is_empty()) {
            return Err(io::Error::other(olo_kit::tr!("This font has damaged tables. Open it in Font Info to review them.")));
        }
        Ok(Self::Install(entries.remove(0), bytes))
    }

    pub fn for_font(font: &Font) -> Option<Self> {
        match font.source {
            Source::Managed => Some(Self::Remove(font.clone())),
            Source::Removed => Some(Self::Restore(font.clone())),
            _ => None,
        }
    }

    pub fn font(&self) -> &Font {
        match self {
            Self::Install(font, _) | Self::Remove(font) | Self::Restore(font) | Self::Activate(font, _) | Self::Deactivate(font) => font,
        }
    }

    pub fn action(&self) -> &'static str {
        match self {
            Self::Install(..) => "Install Font",
            Self::Remove(_) => "Remove Font",
            Self::Restore(_) => "Restore Font",
            Self::Activate(..) => "Activate",
            Self::Deactivate(..) => "Deactivate",
        }
    }

    pub fn apply(&self, data: &Path, cancel: &AtomicBool) -> io::Result<PathBuf> {
        let font = self.font();
        let basename = font.path.file_name().ok_or_else(unsafe_path)?;
        if basename.as_encoded_bytes().starts_with(b".") || !library::accepts(&font.path) {
            return Err(unsafe_path());
        }
        let target = match self {
            Self::Remove(_) => REMOVED,
            Self::Activate(..) | Self::Deactivate(_) => TEMPORARY,
            _ => ACTIVE,
        };
        let check_cancel = || {
            if cancel.load(Ordering::Relaxed) { Err(io::Error::from(io::ErrorKind::Interrupted)) } else { Ok(()) }
        };
        check_cancel()?;
        match self {
            Self::Install(_, bytes) | Self::Activate(_, bytes) => {
                let dir = directory(data, target, true)?;
                let held = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
                let mut file = NamedTempFile::new_in(&held)?;
                for block in bytes.chunks(1 << 20) {
                    check_cancel()?;
                    file.write_all(block)?;
                }
                file.as_file().sync_all()?;
                check_cancel()?;
                file.persist_noclobber(held.join(basename)).map_err(|e| e.error)?;
            }
            Self::Deactivate(_) => {
                if font.source != Source::Session || font.path.parent() != Some(data.join(TEMPORARY).as_path()) {
                    return Err(unsafe_path());
                }
                let dir = directory(data, TEMPORARY, false)?;
                let held = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
                let file = File::from(openat(&dir, basename, OFlags::PATH | OFlags::CLOEXEC | OFlags::NOFOLLOW, Mode::empty())?);
                let meta = file.metadata()?;
                if !meta.is_file() || meta.uid() != geteuid().as_raw() || Stamp::from(&meta) != font.stamp {
                    return Err(unsafe_path());
                }
                let scratch = tempfile::tempdir_in(&held)?;
                let staging = File::open(scratch.path())?;
                check_cancel()?;
                renameat_with(&dir, basename, &staging, basename, RenameFlags::NOREPLACE)?;
                // Keep an unexpected file if a rename raced the deactivation.
                let path = scratch.keep();
                let moved = path.join(basename);
                let now = moved.symlink_metadata()?;
                if now.dev() != meta.dev() || now.ino() != meta.ino() {
                    let _ = renameat_with(&staging, basename, &dir, basename, RenameFlags::NOREPLACE);
                    return Err(unsafe_path());
                }
                std::fs::remove_file(moved)?;
                std::fs::remove_dir(path)?;
            }
            Self::Remove(_) | Self::Restore(_) => {
                let from = if matches!(self, Self::Remove(_)) { ACTIVE } else { REMOVED };
                if font.path.parent() != Some(data.join(from).as_path()) {
                    return Err(unsafe_path());
                }
                let src = directory(data, from, false)?;
                let dst = directory(data, target, true)?;
                let file = File::from(openat(&src, basename, OFlags::PATH | OFlags::CLOEXEC | OFlags::NOFOLLOW, Mode::empty())?);
                let meta = file.metadata()?;
                if !meta.is_file() || meta.uid() != geteuid().as_raw() || Stamp::from(&meta) != font.stamp {
                    return Err(io::Error::other(olo_kit::tr!("The font file changed. Refresh the list and try again.")));
                }
                check_cancel()?;
                renameat_with(&src, basename, &dst, basename, RenameFlags::NOREPLACE)?;
            }
        }
        Ok(data.join(target).join(basename))
    }
}

fn unsafe_path() -> io::Error {
    io::Error::other(olo_kit::tr!("Choose a font for your account. Font Book can only change files in its own folders."))
}

// Walk from the root with directory handles. A link in the path must
// never redirect an install, removal or restore into another folder.
fn directory(data: &Path, relative: &str, create: bool) -> io::Result<File> {
    if !data.is_absolute() || data.parent().is_none() {
        return Err(unsafe_path());
    }
    let mut dir = File::open("/")?;
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let uid = geteuid().as_raw();
    let owned = |dir: &File| -> io::Result<()> {
        let meta = dir.metadata()?;
        if meta.uid() != uid || meta.mode() & 0o022 != 0 {
            return Err(unsafe_path());
        }
        Ok(())
    };
    let base_len = data.components().count() - 1;
    for (i, component) in data.components().skip(1).chain(Path::new(relative).components()).enumerate() {
        let Component::Normal(part) = component else { return Err(unsafe_path()) };
        dir = match openat(&dir, part, flags, Mode::empty()) {
            Err(Errno::NOENT) if create => {
                owned(&dir)?;
                match mkdirat(&dir, part, Mode::RWXU) {
                    Ok(()) | Err(Errno::EXIST) => (),
                    Err(e) => return Err(e.into()),
                }
                File::from(openat(&dir, part, flags, Mode::empty())?)
            }
            other => File::from(other?),
        };
        if i + 1 >= base_len {
            owned(&dir)?;
        }
    }
    Ok(dir)
}

pub const MAX_FILES: usize = 24;

pub fn prepare(paths: Vec<PathBuf>, temporary: Option<Stamp>, cancel: &AtomicBool, mut progress: impl FnMut(usize, usize)) -> io::Result<Vec<Change>> {
    if paths.is_empty() || paths.len() > MAX_FILES {
        return Err(io::Error::other(olo_kit::tr!("Choose up to {} font files at a time.", MAX_FILES)));
    }
    let mut changes = Vec::new();
    let mut identities = std::collections::HashSet::new();
    let mut names = std::collections::HashSet::new();
    let mut bytes = 0;
    for path in &paths {
        if cancel.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let Change::Install(font, data) = Change::open(path)? else { return Err(unsafe_path()) };
        if temporary.is_some_and(|expected| expected != font.stamp) {
            return Err(io::Error::other(olo_kit::tr!("The font file changed. Refresh the list and try again.")));
        }
        bytes += data.len();
        if bytes > 128 << 20 {
            return Err(io::Error::other(olo_kit::tr!("Choose fewer files. Together they exceed 128 MiB.")));
        }
        if !identities.insert(font.key.clone()) || !names.insert(font.path.file_name().unwrap_or_default().to_owned()) {
            return Err(io::Error::other(olo_kit::tr!("Two files have the same name or font data. Choose one copy.")));
        }
        changes.push(if temporary.is_some() { Change::Activate(font, data) } else { Change::Install(font, data) });
        progress(changes.len(), paths.len());
    }
    Ok(changes)
}

pub fn apply(changes: Vec<Change>, root: &Path, cancel: &AtomicBool, mut progress: impl FnMut(usize, usize)) -> io::Result<PathBuf> {
    let mut destination = None;
    for (i, change) in changes.iter().enumerate() {
        match change.apply(root, cancel) {
            Ok(path) => destination = Some(path),
            Err(e) if i == 0 => return Err(e),
            Err(e) => {
                let name = library::safe_name(&change.font().path.file_name().unwrap_or_default().to_string_lossy());
                return Err(io::Error::other(olo_kit::tr!("Updated {} of {} files. Stopped at “{}”.\n{}", i, changes.len(), name, e)));
            }
        }
        progress(i + 1, changes.len());
    }
    destination.ok_or_else(unsafe_path)
}
