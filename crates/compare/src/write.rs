//! A preview describes every destination. A worker rechecks it before
//! committing. Replacing a file exchanges it with a sibling so its old
//! bytes remain available by the backup name shown in the preview.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::File,
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
    time::{SystemTime, UNIX_EPOCH},
};

use olo_kit::tr;
use rustix::fs::{self, AtFlags, Mode, OFlags, RenameFlags};

use crate::{
    engine::{self, Entry, Status},
    files::{Version, check},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Goal {
    Save(usize),
    Patch,
    Session,
    Sync,
}

pub(crate) enum Input {
    Text(Arc<String>),
    File(PathBuf, Version),
    Directory(PathBuf, Version),
}

pub(crate) struct Operation {
    pub input: Input,
    pub to: PathBuf,
    pub previous: Option<Version>,
    pub backup: Option<PathBuf>,
    parent: Option<(u64, u64)>,
}

pub(crate) struct Plan {
    pub goal: Goal,
    pub ops: Vec<Operation>,
    pub description: String,
    pub destination: PathBuf,
}

pub(crate) struct Done {
    pub goal: Goal,
    pub count: usize,
    pub destination: PathBuf,
    pub version: Option<Version>,
    pub backup: Option<PathBuf>,
}

/// Keep control characters and non-UTF-8 bytes unambiguous in approvals.
pub(crate) fn display_path(path: &Path) -> String {
    if let Some(name) = path.to_str().filter(|s| !s.chars().any(char::is_control)) {
        return name.to_owned();
    }
    let uri = olo_kit::files::file_uri(path);
    if path.is_relative() { uri.strip_prefix("file://").unwrap_or(&uri).to_owned() } else { uri }
}

fn stale(path: &Path) -> String {
    tr!("“{}” changed after it was opened. Review the comparison again.", path.display())
}

fn inspect(path: &Path) -> Result<Option<Version>, String> {
    match engine::pin(path) {
        Ok(file) => {
            let m = file.metadata().map_err(|e| e.to_string())?;
            if !m.is_file() || m.nlink() != 1 || m.permissions().readonly() || m.mode() & 0o7000 != 0 {
                return Err(tr!("“{}” is protected, linked or not a regular file. Save a copy elsewhere.", path.display()));
            }
            Ok(Some(Version::of(&m)))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(tr!("Couldn’t open “{}”. {}", path.display(), e)),
    }
}

fn folder_id(path: &Path) -> Result<Option<(u64, u64)>, String> {
    Ok(folder_version(path)?.map(|v| v.id))
}

fn folder_version(path: &Path) -> Result<Option<Version>, String> {
    match engine::pin(path) {
        Ok(file) => {
            let meta = file.metadata().map_err(|e| e.to_string())?;
            if !meta.is_dir() {
                return Err(tr!("Choose a folder. “{}” is not a folder or is a link.", path.display()));
            }
            Ok(Some(Version::of(&meta)))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(tr!("Couldn’t open “{}”. {}", path.display(), e)),
    }
}

fn parent(path: &Path) -> Result<&Path, String> {
    if path.is_absolute()
        && !path.components().any(|p| p == Component::ParentDir)
        && path.file_name().is_some()
        && let Some(p) = path.parent()
    {
        return Ok(p);
    }
    Err(tr!("Choose a file with an absolute path.").into())
}

// The exchange preserves the old file's identity and mtime but changes
// ctime. Bind the name to that version so a fresh scan can distinguish
// an untouched backup from a user's .bak file without reading its data.
const TAG_LEN: usize = 32;

fn backup_tag(suffix: &[u8], version: Version) -> blake3::Hash {
    let mut tag = blake3::Hasher::new();
    tag.update(&version.id.0.to_le_bytes());
    tag.update(&version.id.1.to_le_bytes());
    tag.update(&version.size.to_le_bytes());
    tag.update(&version.modified.0.to_le_bytes());
    tag.update(&version.modified.1.to_le_bytes());
    tag.update(&version.mode.to_le_bytes());
    tag.update(suffix);
    tag.finalize()
}

pub(super) fn is_backup(name: &std::ffi::OsStr, info: &std::fs::Metadata) -> bool {
    let Some(rest) = name.as_encoded_bytes().strip_prefix(b".compare-") else { return false };
    let Some((tag, suffix)) = rest.split_at_checked(TAG_LEN) else { return false };
    info.is_file() && info.nlink() == 1 && suffix.starts_with(b"-") && suffix.ends_with(b".bak") && tag == &backup_tag(suffix, Version::of(info)).to_hex().as_bytes()[..TAG_LEN]
}

fn stage_for(path: &Path, previous: Option<Version>) -> PathBuf {
    let serial = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let mut suffix = OsString::from(format!("-{serial}-"));
    if let Some(file) = path.file_name().filter(|file| file.len() + suffix.len() + ".compare-.bak".len() + TAG_LEN <= 255) {
        suffix.push(file);
    }
    suffix.push(".bak");
    let mut name = OsString::from(".compare");
    if let Some(version) = previous {
        name.push("-");
        name.push(&backup_tag(suffix.as_encoded_bytes(), version).to_hex()[..TAG_LEN]);
    }
    name.push(suffix);
    path.with_file_name(name)
}

impl Operation {
    fn new(to: PathBuf, input: Input, previous: Option<Version>) -> Result<Self, String> {
        let parent = folder_id(parent(&to)?)?;
        let backup = previous.map(|old| stage_for(&to, Some(old)));
        Ok(Self { input, to, previous, backup, parent })
    }

    pub fn verb(&self) -> &'static str {
        if matches!(self.input, Input::Directory(..)) {
            tr!("Create folder")
        } else if self.previous.is_some() {
            tr!("Replace and keep backup")
        } else {
            tr!("Create file")
        }
    }

    pub fn size(&self) -> u64 {
        match &self.input {
            Input::Directory(..) => 0,
            Input::Text(data) => data.len() as u64,
            Input::File(_, version) => version.size,
        }
    }

    fn verify_source(&self) -> Result<(), String> {
        match &self.input {
            Input::Directory(path, version) if folder_version(path)? != Some(*version) => Err(stale(path)),
            Input::File(path, version) if Version::file(&engine::open(path)?)? != *version => Err(stale(path)),
            _ => Ok(()),
        }
    }

    fn verify(&self) -> Result<(), String> {
        if let Some(id) = self.parent
            && folder_id(parent(&self.to)?)? != Some(id)
        {
            return Err(stale(&self.to));
        }
        if inspect(&self.to)? != self.previous {
            return Err(stale(&self.to));
        }
        self.verify_source()?;
        if let Some(backup) = &self.backup
            && inspect(backup)?.is_some()
        {
            return Err(stale(backup));
        }
        Ok(())
    }

    fn write(&self, expected_parent: (u64, u64), stop: &AtomicBool, progress: &mut impl FnMut(u64)) -> Result<Option<Version>, String> {
        self.verify()?;
        check(stop)?;
        let dir = engine::pin(parent(&self.to)?).map_err(|e| e.to_string())?;
        if Version::file(&dir)?.id != expected_parent {
            return Err(stale(&self.to));
        }
        let sync = fs::openat(&dir, ".", OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty()).map(File::from).map_err(|e| e.to_string())?;
        let target = self.to.file_name().unwrap();
        if matches!(self.input, Input::Directory(..)) {
            fs::mkdirat(&dir, target, Mode::from_raw_mode(0o700)).map_err(|e| e.to_string())?;
            sync.sync_all().map_err(|e| e.to_string())?;
            return Ok(None);
        }
        let temp = self.backup.clone().unwrap_or_else(|| stage_for(&self.to, None));
        let scratch = temp.file_name().unwrap();
        let flags = OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
        let mut f = File::from(fs::openat(&dir, scratch, flags, Mode::from_raw_mode(0o600)).map_err(|e| e.to_string())?);
        let original = Version::file(&f)?.id;
        let at = |name: &std::ffi::OsStr| -> Result<Version, String> {
            let fd = fs::openat(&dir, name, OFlags::PATH | OFlags::CLOEXEC | OFlags::NOFOLLOW, Mode::empty()).map_err(|e| e.to_string())?;
            Version::file(&File::from(fd))
        };
        let result = (|| {
            let mut source = match &self.input {
                Input::File(path, _) => Some(engine::open(path)?),
                _ => None,
            };
            let mut bytes = [0; 64 << 10];
            let mut pos = 0;
            while pos < self.size() {
                check(stop)?;
                let n = (self.size() - pos).min(bytes.len() as u64) as usize;
                let part = match &self.input {
                    Input::Text(text) => &text.as_bytes()[pos as usize..pos as usize + n],
                    Input::File(_, _) => {
                        source.as_mut().unwrap().read_exact(&mut bytes[..n]).map_err(|e| e.to_string())?;
                        &bytes[..n]
                    }
                    Input::Directory(..) => unreachable!(),
                };
                f.write_all(part).map_err(|e| e.to_string())?;
                pos += n as u64;
                progress(pos);
            }
            if let (Input::File(path, expected), Some(source)) = (&self.input, &source)
                && Version::file(source)? != *expected
            {
                return Err(stale(path));
            }
            let mode = self.previous.map_or_else(
                || match &self.input {
                    Input::File(_, v) => v.mode & 0o700,
                    _ => 0o600,
                },
                |v| v.mode & 0o777,
            );
            f.set_permissions(std::fs::Permissions::from_mode(mode)).map_err(|e| e.to_string())?;
            f.sync_all().map_err(|e| e.to_string())?;
            let written = Version::file(&f)?;
            if at(scratch)? != written || folder_id(parent(&self.to)?)? != Some(expected_parent) {
                return Err(stale(&self.to));
            }
            if let Some(old) = self.previous
                && at(target)? != old
            {
                return Err(stale(&self.to));
            }
            // Moving a source folder leaves an open file's version
            // unchanged. The chosen path must still name that file.
            self.verify_source()?;
            check(stop)?;
            let how = if self.previous.is_some() { RenameFlags::EXCHANGE } else { RenameFlags::NOREPLACE };
            fs::renameat_with(&dir, scratch, &dir, target, how).map_err(|e| e.to_string())?;
            if let Some(old) = self.previous {
                let moved = at(scratch)?;
                // Renaming updates ctime. Compare all the other fields.
                if (Version { changed: old.changed, ..moved }) != old {
                    if at(target)?.id == original {
                        fs::renameat_with(&dir, scratch, &dir, target, RenameFlags::EXCHANGE).map_err(|e| tr!("Both copies were kept. Check “{}”. {}", temp.display(), e))?;
                    }
                    return Err(stale(&self.to));
                }
            }
            sync.sync_all().map_err(|e| e.to_string())?;
            let final_version = at(target)?;
            if final_version.id != original {
                return Err(stale(&self.to));
            }
            Ok(Some(final_version))
        })();
        // A rename during copying may have put another folder at the
        // selected path. Clean up only our file in the original folder.
        if result.is_err() && at(scratch).is_ok_and(|v| v.id == original) {
            let _ = fs::unlinkat(&dir, scratch, AtFlags::empty());
        }
        result
    }
}

impl Plan {
    pub fn save(goal: Goal, path: PathBuf, data: Arc<String>, expected: Option<Version>) -> Result<Self, String> {
        let actual = inspect(&path)?;
        if expected.is_some() && expected != actual {
            return Err(stale(&path));
        }
        let op = Operation::new(path.clone(), Input::Text(data), actual)?;
        if op.parent.is_none() {
            return Err(tr!("The destination folder is missing.").into());
        }
        let description = tr!("Write “{}”", display_path(&path));
        Ok(Self { goal, ops: vec![op], description, destination: path })
    }

    pub fn sync(roots: [PathBuf; 2], rows: &[Entry], source: usize, stop: &AtomicBool) -> Result<Self, String> {
        let target = 1 - source;
        if roots[0].starts_with(&roots[1]) || roots[1].starts_with(&roots[0]) || folder_id(&roots[0])? == folder_id(&roots[1])? {
            return Err(tr!("Choose two separate folders.").into());
        }
        let mut dirs = BTreeMap::new();
        let mut files = vec![];
        for row in rows {
            check(stop)?;
            let one = if source == 0 { Status::Left } else { Status::Right };
            if row.status != one && row.status != Status::Changed {
                continue;
            }
            if !row.path.components().all(|c| matches!(c, Component::Normal(_))) {
                return Err(stale(&row.path));
            }
            let from = roots[source].join(&row.path);
            let to = roots[target].join(&row.path);
            let Some(version) = row.versions[source] else {
                return Err(stale(&from));
            };
            let mut ancestor = parent(&to)?;
            while ancestor != roots[target] && folder_id(ancestor)?.is_none() {
                dirs.entry(ancestor.to_owned()).or_insert(None);
                ancestor = parent(ancestor)?;
            }
            if row.sizes[source].is_none() {
                dirs.insert(to, Some(version));
                continue;
            }
            let op = Operation::new(to, Input::File(from, version), row.versions[target])?;
            op.verify()?;
            files.push(op);
        }
        let mut ops = Vec::new();
        for (dir, expected) in dirs {
            check(stop)?;
            let from = roots[source].join(dir.strip_prefix(&roots[target]).map_err(|_| stale(&dir))?);
            // A filename filter can include a file but omit its parents.
            let version = match expected {
                Some(version) => version,
                None => folder_version(&from)?.ok_or_else(|| stale(&from))?,
            };
            let op = Operation::new(dir, Input::Directory(from, version), None)?;
            op.verify()?;
            ops.push(op);
        }
        ops.extend(files);
        if ops.is_empty() {
            return Err(tr!("There are no files to copy in this direction.").into());
        }
        let description = tr!("Copy from “{}” to “{}”", display_path(&roots[source]), display_path(&roots[target]));
        Ok(Self { goal: Goal::Sync, ops, description, destination: roots[target].clone() })
    }

    pub fn commit(&self, stop: &AtomicBool, mut progress: impl FnMut(usize, u64)) -> Result<Done, String> {
        for op in &self.ops {
            check(stop)?;
            op.verify()?;
        }
        let mut version = None;
        let mut created = std::collections::HashMap::new();
        for (i, op) in self.ops.iter().enumerate() {
            check(stop)?;
            let p = parent(&op.to)?;
            let expected = op.parent.or_else(|| created.get(p).copied()).ok_or_else(|| stale(p))?;
            version = op.write(expected, stop, &mut |bytes| progress(i, bytes)).map_err(|why| tr!("{} of {} operations completed. “{}” · {}", i, self.ops.len(), op.to.display(), why))?;
            if matches!(op.input, Input::Directory(..)) {
                created.insert(op.to.clone(), folder_id(&op.to)?.ok_or_else(|| stale(&op.to))?);
            }
        }
        Ok(Done { goal: self.goal, count: self.ops.len(), destination: self.destination.clone(), version, backup: self.ops.first().and_then(|op| op.backup.clone()) })
    }
}
