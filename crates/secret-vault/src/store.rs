//! Open each path component through its parent. A transaction locks one
//! owner's directory, reads the latest version and atomically replaces it.

use std::{
    fs::File,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use rustix::{
    fs::{Mode, OFlags, mkdirat, open, openat},
    io::Errno,
};

use super::*;
use journal::{Journal, Version};
use policy::{Data, check_cancel};
use sealed::Purpose;

fn folder(root: &Path, owner: &str, create: bool) -> Result<Option<File>> {
    text(owner)?;
    if !root.is_absolute() {
        return Err(Error::Invalid);
    }
    let path = root.join(format!("{:x}", Sha256::digest(owner)));
    let flags = OFlags::NOFOLLOW | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let mut parent: File = open("/", flags | OFlags::PATH, Mode::empty())?.into();
    let mut parts = path.components().skip(1).peekable();
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else { return Err(Error::Invalid) };
        let flags = flags | if parts.peek().is_some() { OFlags::PATH } else { OFlags::RDONLY };
        parent = match openat(&parent, name, flags, Mode::empty()) {
            Ok(fd) => fd.into(),
            Err(Errno::NOENT) if create => {
                match mkdirat(&parent, name, Mode::RWXU) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(e) => return Err(e.into()),
                }
                openat(&parent, name, flags, Mode::empty())?.into()
            }
            Err(Errno::NOENT) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
    }
    journal::directory(&parent)?;
    Ok(Some(parent))
}

struct Transaction {
    dir: File,
    version: Version,
    data: Data,
}

pub struct Vault {
    root: PathBuf,
    owner: String,
    key: Key,
    directory: File,
    generation: AtomicU64,
}

impl Vault {
    /// A startup check can skip a profile with no vault without asking the
    /// key store for anything. An inaccessible vault returns an error.
    pub fn exists(dir: &Path, owner: &str) -> Result<bool> {
        let Some(folder) = folder(dir, owner, false)? else { return Ok(false) };
        journal::exists(&folder)
    }

    /// Call with the trusted app and profile identity. Refuse to replace
    /// a vault if its key is missing or the file cannot be authenticated.
    pub fn new(dir: &Path, owner: &str, key: Key) -> Result<Self> {
        key.check()?;
        let directory = folder(dir, owner, true)?.ok_or(Error::Unavailable)?;
        let vault = Self { root: dir.into(), owner: owner.into(), key, directory, generation: AtomicU64::new(0) };
        let initial = vault.begin(true)?;
        if initial.version.generation() == 0 {
            vault.save(&initial, None)?;
        }
        Ok(vault)
    }

    fn current_folder(&self) -> Result<File> {
        let dir = folder(&self.root, &self.owner, false)?.ok_or(Error::Unavailable)?;
        let now = dir.metadata()?;
        let pinned = self.directory.metadata()?;
        if now.dev() != pinned.dev() || now.ino() != pinned.ino() {
            return Err(Error::Conflict);
        }
        Ok(dir)
    }

    fn journal<'a>(&'a self, dir: &'a File) -> Journal<'a> {
        Journal { dir, floor_dir: dir, key: &self.key, owner: &self.owner, data_kind: Purpose::Desktop, floor_kind: Purpose::DesktopFloor }
    }

    fn begin(&self, initialize: bool) -> Result<Transaction> {
        let dir = self.current_folder()?;
        journal::lock(&dir)?;
        let (version, data) = self.journal(&dir).load::<Data>(self.generation.load(Ordering::Acquire))?;
        let data = match data {
            Some(data) if data.revision == version.revision() => data,
            Some(_) => return Err(Error::Corrupt),
            None if initialize => Data::default(),
            None => return Err(Error::Unavailable),
        };
        self.generation.store(version.generation(), Ordering::Release);
        Ok(Transaction { dir, version, data })
    }

    fn save(&self, transaction: &Transaction, cancel: Option<&AtomicBool>) -> Result<()> {
        self.current_folder()?;
        let version = self.journal(&transaction.dir).save(&transaction.version, &transaction.data, transaction.data.revision, 0, cancel)?;
        self.generation.store(version.generation(), Ordering::Release);
        Ok(())
    }

    pub fn snapshot(&self) -> Result<Snapshot> {
        Ok(self.begin(false)?.data.snapshot())
    }

    /// Only the desktop adapter needs these approvals. Refresh against the
    /// returned revision so an old reply cannot restore a removed entry.
    pub fn links(&self) -> Result<(u64, Vec<Link>)> {
        Ok(self.begin(false)?.data.links())
    }

    pub fn apply(&self, expected_revision: u64, change: Change, now: u64, cancel: &AtomicBool) -> Result<Snapshot> {
        check_cancel(cancel)?;
        let mut transaction = self.begin(false)?;
        if transaction.data.revision != expected_revision {
            return Err(Error::Conflict);
        }
        let changed = transaction.data.apply(change, now, cancel)?;
        check_cancel(cancel)?;
        if changed {
            // Leave space for the bounded audit and host lists. Even a full
            // vault must still be able to record and deliver a revocation.
            if sealed::size(&transaction.data.rows)? > MAX_SEALED_BYTES - 1024 * 1024 {
                return Err(Error::Limit);
            }
            self.save(&transaction, Some(cancel))?;
        }
        Ok(transaction.data.snapshot())
    }

    /// Remember an additional verified address without changing any
    /// grants, policy revisions or acknowledgements.
    pub fn add_alias(&self, expected_revision: u64, host: &str, alias: &str) -> Result<Snapshot> {
        text(host)?;
        let mut transaction = self.begin(false)?;
        if transaction.data.revision != expected_revision {
            return Err(Error::Conflict);
        }
        if transaction.data.add_alias(host, alias)? {
            self.save(&transaction, None)?;
        }
        Ok(transaction.data.snapshot())
    }

    /// Preserve this host's existing policy when preparing another copy.
    pub fn replica(&self, host: &str, now: u64) -> Result<Replica> {
        self.prepare(host, now, None, None)
    }

    /// If Passwords is locked, set include_passwords to false. A denied
    /// host receives an empty replacement to remove even its custom entries.
    /// Passing true cannot undo an earlier pause. Use Change::SetHosts on
    /// the selection the person approved to resume sharing.
    pub fn replica_filtered(&self, host: &str, now: u64, include_passwords: bool, permitted: bool) -> Result<Replica> {
        self.prepare(host, now, Some((include_passwords, permitted)), None)
    }

    pub fn replica_filtered_at(&self, expected_revision: u64, host: &str, now: u64, include_passwords: bool, permitted: bool) -> Result<Replica> {
        self.prepare(host, now, Some((include_passwords, permitted)), Some(expected_revision))
    }

    fn prepare(&self, host: &str, now: u64, filter: Option<(bool, bool)>, revision: Option<u64>) -> Result<Replica> {
        text(host)?;
        let mut transaction = self.begin(false)?;
        let data = &mut transaction.data;
        if revision.is_some_and(|r| data.revision != r) {
            return Err(Error::Conflict);
        }
        let (include_passwords, permitted) = filter.unwrap_or_else(|| data.hosts.iter().find(|h| h.host == host).map_or((true, true), |h| (h.include_passwords, h.permitted)));
        let changed = data.prepare(host, now, include_passwords, permitted)?;
        if data.sending(host)? || changed {
            self.save(&transaction, None)?;
        }
        Replica::for_host(&self.owner, host, now, transaction.data)
    }

    /// Only call after the broker authenticated a divergent copy in
    /// response to the current upload. Never advance an older UI decision.
    pub fn pause_after_restore(&self, expected_revision: u64, host: &str, revision: u64, head: [u8; 16], now: u64) -> Result<Snapshot> {
        text(host)?;
        let mut transaction = self.begin(false)?;
        if transaction.data.revision != expected_revision {
            return Err(Error::Conflict);
        }
        transaction.data.pause_after_restore(host, revision, head, now)?;
        self.save(&transaction, None)?;
        Ok(transaction.data.snapshot())
    }

    /// Only acknowledge a revision after the authenticated host confirms
    /// it accepted the copy. A late reply cannot move an ack backward.
    pub fn acknowledge(&self, host: &str, revision: u64) -> Result<()> {
        self.acknowledge_with_label(host, revision, None)
    }

    pub fn acknowledge_with_label(&self, host: &str, revision: u64, label: Option<&str>) -> Result<()> {
        text(host)?;
        let mut transaction = self.begin(false)?;
        if transaction.data.acknowledge(host, revision, label)? {
            self.save(&transaction, None)?;
        }
        Ok(())
    }
}
