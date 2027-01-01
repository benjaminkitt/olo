//! The item placed by a file job. A name alone can belong to a later file.

use std::{
    fs::{self, Metadata},
    io,
    os::unix::fs::MetadataExt as _,
    path::Path,
    time::SystemTime,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Identity {
    Local(LocalIdentity),
    Remote(crate::rex::RemoteIdentity),
    /// We know the destination, but cannot safely act on its current occupant.
    Unverified,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalIdentity {
    dev: u64,
    ino: u64,
    kind: u32,
    since: Since,
}

// Allow edits to the same item. Without birth time the inode alone
// cannot distinguish a newly created file that inherited its number.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Since {
    Born(SystemTime),
    Changed(i64, i64),
}

/// Undo and Redo Rename can ask before acting on incomplete evidence.
/// A known replacement is never eligible for confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenameMatch {
    Same,
    Replaced,
    Ambiguous,
    /// No prior identity to compare with this entry. Refuse without asking.
    Unavailable,
}

impl LocalIdentity {
    fn capture(meta: &Metadata) -> Self {
        let since = match meta.created() {
            Ok(t) => Since::Born(t),
            Err(_) => Since::Changed(meta.ctime(), meta.ctime_nsec()),
        };
        Self { dev: meta.dev(), ino: meta.ino(), kind: meta.mode() & libc::S_IFMT, since }
    }

    fn check(&self, meta: &Metadata, renamed: bool) -> Option<bool> {
        if (self.dev, self.ino, self.kind) != (meta.dev(), meta.ino(), meta.mode() & libc::S_IFMT) {
            return Some(false);
        }
        Some(match self.since {
            Since::Born(t) => meta.created().ok()? == t,
            Since::Changed(s, ns) => renamed || (s, ns) == (meta.ctime(), meta.ctime_nsec()),
        })
    }
}

/// What was at the source when Tracker asked. Even an edit to the
/// same file while the question is open invalidates this answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalProof {
    entry: LocalIdentity,
    changed: (i64, i64),
    modified: (i64, i64),
    size: u64,
    pub(crate) unstable: bool,
}

impl LocalProof {
    /// FUSE can report the same number for two names, or a new number on
    /// the next lookup. Without birth time neither answer proves identity.
    pub fn observe(file: &fs::File) -> io::Result<Self> {
        Self::with_metadata(file, &file.metadata()?)
    }

    fn with_metadata(file: &fs::File, meta: &Metadata) -> io::Result<Self> {
        let entry = LocalIdentity::capture(meta);
        let unstable = if matches!(entry.since, Since::Changed(..)) {
            use std::os::fd::AsRawFd;
            let mut info = std::mem::MaybeUninit::<libc::statfs>::uninit();
            // SAFETY: the descriptor stays open and success initializes info.
            let info = unsafe {
                if libc::fstatfs(file.as_raw_fd(), info.as_mut_ptr()) != 0 {
                    return Err(io::Error::last_os_error());
                }
                info.assume_init()
            };
            info.f_type == 0x6573_5546 // FUSE_SUPER_MAGIC
        } else {
            false
        };
        Ok(Self { entry, changed: (meta.ctime(), meta.ctime_nsec()), modified: (meta.mtime(), meta.mtime_nsec()), size: meta.len(), unstable })
    }

    #[cfg(test)]
    pub(crate) fn fuse(file: &fs::File, number: u64) -> io::Result<Self> {
        let mut p = Self::observe(file)?;
        p.entry.ino = number;
        p.changed = p.modified;
        p.entry.since = Since::Changed(p.changed.0, p.changed.1);
        p.unstable = true;
        Ok(p)
    }

    pub fn identity(&self) -> Identity {
        Identity::Local(self.entry.clone())
    }

    /// Ignore a reported number change only when the worker also checks
    /// the original open descriptor against the current name.
    pub fn matches(&self, now: &Self) -> bool {
        if self.unstable && now.unstable {
            let mut original = self.clone();
            original.entry.ino = now.entry.ino;
            original == *now
        } else {
            self == now
        }
    }
}

impl Identity {
    pub fn local(meta: &Metadata) -> Self {
        Self::Local(LocalIdentity::capture(meta))
    }

    pub(crate) fn local_id(&self) -> Option<(u64, u64)> {
        match self {
            Self::Local(item) if item.ino != 0 => Some((item.dev, item.ino)),
            _ => None,
        }
    }

    /// Record only the evidence a drive without birth times returns.
    #[cfg(test)]
    pub(crate) fn changed_only(meta: &Metadata) -> Self {
        let mut entry = LocalIdentity::capture(meta);
        entry.since = Since::Changed(meta.ctime(), meta.ctime_nsec());
        Self::Local(entry)
    }

    /// Only Undo and Redo Rename can ask about incomplete evidence.
    pub fn rename_match(&self, now: &LocalProof) -> RenameMatch {
        let Self::Local(entry) = self else { return RenameMatch::Unavailable };
        if entry.dev != now.entry.dev || entry.kind != now.entry.kind {
            return RenameMatch::Replaced;
        }
        if now.unstable {
            return RenameMatch::Ambiguous;
        }
        if entry.ino != now.entry.ino {
            return RenameMatch::Replaced;
        }
        match (&entry.since, &now.entry.since) {
            (Since::Born(before), Since::Born(after)) if before != after => RenameMatch::Replaced,
            (Since::Born(_), Since::Changed(..)) => RenameMatch::Ambiguous,
            (Since::Changed(s, ns), _) if (*s, *ns) != now.changed => RenameMatch::Ambiguous,
            _ => RenameMatch::Same,
        }
    }

    /// A FUSE rename can give the same file another number. Keep this
    /// evidence for the next question, never as authority to move it.
    pub fn after_local_rename(&self, new: &Path) -> (Self, Option<Metadata>) {
        use std::os::unix::fs::OpenOptionsExt;
        if matches!(self, Self::Local(LocalIdentity { since: Since::Changed(..), .. })) {
            let Ok(held) = fs::File::options().read(true).custom_flags(libc::O_PATH | libc::O_NOFOLLOW).open(new) else {
                return (Self::Unverified, None);
            };
            let Ok(meta) = held.metadata() else { return (Self::Unverified, None) };
            let Ok(proof) = LocalProof::with_metadata(&held, &meta) else { return (Self::Unverified, None) };
            if proof.unstable {
                let item = self.after_renumbering(&proof);
                let select = meta.is_file() && !matches!(item, Self::Unverified);
                return (item, select.then_some(meta));
            }
            return (if self.same_local_entry(&meta) { proof.identity() } else { Self::Unverified }, None);
        }
        let item = fs::symlink_metadata(new).ok().filter(|meta| self.same_local_entry(meta)).map_or(Self::Unverified, |meta| Self::local(&meta));
        (item, None)
    }

    pub(crate) fn after_renumbering(&self, now: &LocalProof) -> Self {
        if let Self::Local(LocalIdentity { dev, kind, since: Since::Changed(s, ns), .. }) = self
            && now.unstable
            && (*dev, *kind, *s, *ns) == (now.entry.dev, now.entry.kind, now.changed.0, now.changed.1)
        {
            now.identity()
        } else {
            Self::Unverified
        }
    }

    pub(super) fn local_folder(&self) -> bool {
        matches!(self, Self::Local(key) if key.kind == libc::S_IFDIR)
    }

    pub fn at(path: &Path) -> Self {
        if crate::fs::is_remote(path) {
            return Self::Unverified;
        }
        fs::symlink_metadata(path).map_or(Self::Unverified, |meta| Self::local(&meta))
    }

    /// None when the evidence the worker needs is unavailable.
    pub fn matches_local(&self, meta: &Metadata) -> Option<bool> {
        self.check(meta, false)
    }

    /// A rename changes ctime. Compare the entry across our own rename
    /// before recording the result with its new change time.
    pub fn same_local_entry(&self, meta: &Metadata) -> bool {
        self.check(meta, true) == Some(true)
    }

    fn check(&self, meta: &Metadata, renamed: bool) -> Option<bool> {
        let Self::Local(key) = self else { return None };
        key.check(meta, renamed)
    }
}

pub fn source_error(path: &Path, replaced: bool) -> io::Error {
    let name = crate::fs::leaf_name(path);
    io::Error::other(if replaced { olo_kit::tr!("A different item now has the name “{}”.", name) } else { olo_kit::tr!("Tracker couldn’t verify that “{}” is the same item.", name) })
}
