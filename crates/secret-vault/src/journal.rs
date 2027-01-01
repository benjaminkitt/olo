//! A save publishes the encrypted data first, then the authenticated record
//! of its digest. A crash between the renames leaves one verifiable successor.
//! Never fall back to an older copy when either file is damaged.

use std::{
    fs::{File, Metadata},
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    sync::atomic::AtomicBool,
};

use rustix::{
    fs::{AtFlags, Mode, OFlags, openat, renameat, unlinkat},
    io::Errno,
    process::geteuid,
};
use serde::de::DeserializeOwned;

use super::*;
use sealed::Purpose;

const FILE: &str = "secrets.vault";
const FLOOR: &str = "latest.vault";

impl From<io::Error> for Error {
    fn from(_: io::Error) -> Self {
        Self::Unavailable
    }
}

impl From<Errno> for Error {
    fn from(_: Errno) -> Self {
        Self::Unavailable
    }
}

pub(super) fn directory(file: &File) -> Result<Metadata> {
    let meta = file.metadata()?;
    if !meta.is_dir() || meta.uid() != geteuid().as_raw() || !matches!(meta.mode() & 0o7777, 0o700 | 0o2700) {
        return Err(Error::Denied);
    }
    Ok(meta)
}

pub(super) fn lock(dir: &File) -> Result<()> {
    dir.try_lock().map_err(|e| match e {
        std::fs::TryLockError::WouldBlock => Error::Conflict,
        _ => Error::Unavailable,
    })
}

fn private(meta: &Metadata) -> Result<()> {
    if !meta.is_file() || meta.nlink() != 1 || meta.uid() != geteuid().as_raw() || meta.mode() & 0o7777 != 0o600 {
        return Err(Error::Denied);
    }
    Ok(())
}

fn source(dir: &File, name: &str) -> Result<Option<File>> {
    // O_PATH lets us refuse devices, links and pipes before opening for I/O.
    let file: File = match openat(dir, name, OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty()) {
        Err(Errno::NOENT) => return Ok(None),
        result => result?.into(),
    };
    let meta = file.metadata()?;
    private(&meta)?;
    if meta.len() > sealed::MAX_FILE_BYTES as u64 {
        return Err(Error::Limit);
    }
    Ok(Some(file))
}

pub(super) fn exists(dir: &File) -> Result<bool> {
    Ok(source(dir, FILE)?.is_some() || source(dir, FLOOR)?.is_some())
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    seconds: i64,
    nanos: i64,
}

fn stamp(file: &File) -> Result<Stamp> {
    let meta = file.metadata()?;
    Ok(Stamp { device: meta.dev(), inode: meta.ino(), seconds: meta.ctime(), nanos: meta.ctime_nsec() })
}

fn read(file: &File, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(format!("/proc/self/fd/{}", file.as_raw_fd()))?.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(Error::Limit);
    }
    Ok(bytes)
}

struct Staged<'a> {
    dir: &'a File,
    path: String,
    file: File,
}

impl<'a> Staged<'a> {
    fn new(dir: &'a File, bytes: &[u8]) -> Result<Self> {
        let path = format!(".vault-{:016x}.tmp", getrandom::u64().map_err(|_| Error::Unavailable)?);
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let file = openat(dir, path.as_str(), flags, Mode::RUSR | Mode::WUSR)?.into();
        let mut staged = Self { dir, path, file };
        private(&staged.file.metadata()?)?;
        staged.file.write_all(bytes)?;
        staged.file.sync_all()?;
        Ok(staged)
    }

    fn publish(mut self, name: &str) -> Result<Stamp> {
        let staged = source(self.dir, &self.path)?.ok_or(Error::Conflict)?;
        if stamp(&staged)? != stamp(&self.file)? {
            return Err(Error::Conflict);
        }
        renameat(self.dir, self.path.as_str(), self.dir, name)?;
        self.path.clear();
        self.dir.sync_all()?;
        stamp(&self.file)
    }
}

impl Drop for Staged<'_> {
    fn drop(&mut self) {
        if !self.path.is_empty() {
            let _ = unlinkat(self.dir, self.path.as_str(), AtFlags::empty());
        }
    }
}

#[derive(Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Floor {
    generation: u64,
    revision: u64,
    time: u64,
    digest: [u8; 32],
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope<T> {
    generation: u64,
    revision: u64,
    time: u64,
    previous: [u8; 32],
    content: T,
}

#[derive(Default, Clone, Copy)]
pub(super) struct Version {
    floor: Floor,
    data_stamp: Option<Stamp>,
    floor_stamp: Option<Stamp>,
}

impl Version {
    pub fn generation(&self) -> u64 {
        self.floor.generation
    }

    pub fn revision(&self) -> u64 {
        self.floor.revision
    }

    pub fn time(&self) -> u64 {
        self.floor.time
    }
}

pub(super) struct Journal<'a> {
    pub dir: &'a File,
    pub floor_dir: &'a File,
    pub key: &'a Key,
    pub owner: &'a str,
    pub data_kind: Purpose<'static>,
    pub floor_kind: Purpose<'static>,
}

impl Journal<'_> {
    fn stage_floor(&self, floor: Floor) -> Result<Staged<'_>> {
        let bytes = sealed::seal(&floor, self.owner, self.floor_kind, self.key)?;
        Staged::new(self.floor_dir, &bytes)
    }

    fn check(&self, version: &Version) -> Result<()> {
        directory(self.dir)?;
        directory(self.floor_dir)?;
        if source(self.dir, FILE)?.as_ref().map(stamp).transpose()? != version.data_stamp || source(self.floor_dir, FLOOR)?.as_ref().map(stamp).transpose()? != version.floor_stamp {
            return Err(Error::Conflict);
        }
        Ok(())
    }

    pub fn load<T: DeserializeOwned>(&self, minimum: u64) -> Result<(Version, Option<T>)> {
        let mut version = Version::default();
        if let Some(marker) = source(self.floor_dir, FLOOR)? {
            version.floor_stamp = Some(stamp(&marker)?);
            version.floor = sealed::open(&read(&marker, 512)?, self.owner, self.floor_kind, self.key)?;
        }
        let Some(file) = source(self.dir, FILE)? else {
            if version.floor != Floor::default() || minimum != 0 {
                return Err(Error::Corrupt);
            }
            return Ok((version, None));
        };
        if version.floor_stamp.is_none() {
            return Err(Error::Corrupt);
        }
        version.data_stamp = Some(stamp(&file)?);
        let bytes = read(&file, sealed::MAX_FILE_BYTES)?;
        let saved: Envelope<T> = sealed::open(&bytes, self.owner, self.data_kind, self.key)?;
        let digest: [u8; 32] = Sha256::digest(&bytes).into();
        let floor = version.floor;
        if saved.generation < minimum || saved.generation < floor.generation || saved.revision < floor.revision {
            return Err(Error::Conflict);
        }
        if saved.generation == floor.generation {
            // A host can advance its clock without rewriting the copy.
            if digest != floor.digest || saved.revision != floor.revision || saved.time > floor.time {
                return Err(Error::Corrupt);
            }
        } else {
            if floor.generation.checked_add(1) != Some(saved.generation) || saved.previous != floor.digest || saved.time < floor.time {
                return Err(Error::Corrupt);
            }
            // The new file reached disk before the process stopped. Repair
            // the marker before returning any entries to the caller.
            let recovered = Floor { generation: saved.generation, revision: saved.revision, time: saved.time, digest };
            let next = self.stage_floor(recovered)?;
            self.check(&version)?;
            version.floor_stamp = Some(next.publish(FLOOR)?);
            version.floor = recovered;
        }
        self.check(&version)?;
        Ok((version, Some(saved.content)))
    }

    pub fn save(&self, old: &Version, content: &impl Serialize, revision: u64, time: u64, cancel: Option<&AtomicBool>) -> Result<Version> {
        if revision < old.revision() || time < old.time() {
            return Err(Error::Conflict);
        }
        self.check(old)?;
        let generation = old.generation().checked_add(1).ok_or(Error::Limit)?;
        let envelope = Envelope { generation, revision, time, previous: old.floor.digest, content };
        let bytes = sealed::seal(&envelope, self.owner, self.data_kind, self.key)?;
        let floor = Floor { generation, revision, time, digest: Sha256::digest(&bytes).into() };
        let mut version = *old;
        if let Some(cancel) = cancel {
            policy::check_cancel(cancel)?;
        }
        if version.floor_stamp.is_none() {
            // A missing marker can never authorize an old first-generation
            // copy. Initialize it before creating any data.
            let initial = self.stage_floor(Floor::default())?;
            self.check(&version)?;
            version.floor_stamp = Some(initial.publish(FLOOR)?);
        }
        let body = Staged::new(self.dir, &bytes)?;
        let marker = self.stage_floor(floor)?;
        self.check(&version)?;
        if let Some(cancel) = cancel {
            policy::check_cancel(cancel)?;
        }
        version.data_stamp = Some(body.publish(FILE)?);
        version.floor_stamp = Some(marker.publish(FLOOR)?);
        version.floor = floor;
        Ok(version)
    }

    pub fn advance(&self, old: &Version, time: u64) -> Result<Version> {
        self.check(old)?;
        if time < old.time() || old.generation() == 0 {
            return Err(Error::Conflict);
        }
        let mut version = *old;
        if time > old.time() {
            version.floor.time = time;
            let next = self.stage_floor(version.floor)?;
            self.check(old)?;
            version.floor_stamp = Some(next.publish(FLOOR)?);
        }
        Ok(version)
    }
}
