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

impl Identity {
    pub fn local(meta: &Metadata) -> Self {
        let since = match meta.created() {
            Ok(t) => Since::Born(t),
            Err(_) => Since::Changed(meta.ctime(), meta.ctime_nsec()),
        };
        Self::Local(LocalIdentity { dev: meta.dev(), ino: meta.ino(), kind: meta.mode() & libc::S_IFMT, since })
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
        if (key.dev, key.ino, key.kind) != (meta.dev(), meta.ino(), meta.mode() & libc::S_IFMT) {
            return Some(false);
        }
        Some(match key.since {
            Since::Born(t) => meta.created().ok()? == t,
            Since::Changed(s, ns) => renamed || (s, ns) == (meta.ctime(), meta.ctime_nsec()),
        })
    }
}

pub fn source_error(path: &Path, replaced: bool) -> io::Error {
    let name = crate::fs::leaf_name(path);
    io::Error::other(if replaced { olo_kit::tr!("A different item now has the name “{}”.", name) } else { olo_kit::tr!("Tracker couldn’t verify that “{}” is the same item.", name) })
}
