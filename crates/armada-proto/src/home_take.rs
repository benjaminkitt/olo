//! A person's download from the host's home to the desktop, on FILES after `HomeTake`
//! is accepted (a copy or move out of a host's File Manager: a drop or a paste on the
//! desktop).
//!
//! The app sends one [`Ask::Item`] for each item chosen, then [`Ask::EndItems`]. The host
//! answers with the manifest: an [`Reply::Entry`] for each item and everything in it (a
//! root first, a folder before what is in it), a [`Reply::Skipped`] for what it passes
//! over (a device, a socket, a pipe, something it can't read), then
//! [`Reply::EndManifest`]. An item keeps the number it was asked in as its root, and each
//! one is listed or passed over: a list that leaves one out is damaged. The app says the
//! roots it won't take (a name taken on the desktop and skipped) in [`Ask::Skip`]s, then
//! [`Ask::Start`], or [`Ask::Stop`]. For each file of a root it takes, in manifest order,
//! the host sends [`Reply::File`], exactly that many raw bytes, then [`Reply::Digest`]; or
//! [`Reply::Changed`] where the file changed while it was read (what came is then thrown
//! away). [`Reply::Done`] ends the files. [`Reply::Refused`] can end it at any stage.
//!
//! **A Cut's originals are let go of here.** The stream that sent an item is the only one
//! that knows what it sent, so it is the one that puts the original in the host's Trash.
//! Once a Cut's copies are safe on the desktop's disk the app asks [`Ask::LetGo`], a few
//! roots at a time. The host reads each root again, compares everything in it with what it
//! sent, and answers [`Reply::Went`] or [`Reply::Stayed`]. An item that changed, that
//! something was added to, or that didn't come whole stays where it is.
//!
//! The host walks each item from its home's descriptor, a part at a time, never through
//! a link: a link in an item comes as a link ([`Kind::Link`], its words as they are),
//! never as what it leads to. The desktop checks the manifest as it comes
//! ([`Manifest::add`]) and refuses one that would put anything outside the folder it
//! goes to: a path through a link or a file it listed, a repeated path, a name that
//! isn't one. It also refuses an item it didn't ask for.

use serde::{Deserialize, Serialize};

use crate::folders::{Ident, TrashReceipt};

pub use super::home_upload::{MAX_BYTES, MAX_DEPTH, MAX_ENTRIES, MAX_NAME, MAX_PATH, MAX_PATH_BYTES};

/// The longest frame: an item asked by a 4,096-byte path, each byte escaped in JSON
/// (`\u0001`, six bytes), or an entry with a 4,096-byte path and a link of 4,096 bytes in
/// base64 ([`bytes`]); and the fields around them.
pub const MAX_FRAME: usize = 32 * 1024;
/// The most items one download names.
pub const MAX_ITEMS: usize = crate::folders::MAX_SOURCES;
/// The most roots one [`Ask::Skip`] names, so its frame is well under [`MAX_FRAME`].
pub const SKIPPED_AT_ONCE: usize = 1_000;
/// The most roots one [`Ask::LetGo`] names. If the connection ends, at most this many are
/// in doubt.
pub const LET_GO_AT_ONCE: usize = 64;
/// The code of a [`Reply::Stayed`] whose original is in the host's Trash all the same: it
/// changed as it went there, and couldn't go back where it was. What is in the Trash is newer
/// than what was sent.
pub const LEFT_IN_TRASH: &str = "left_in_trash";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Kind {
    Folder,
    File {
        size: u64,
        executable: u32,
    },
    /// A link, made again as a link with the same words, which nothing follows.
    Link {
        #[serde(with = "bytes")]
        target: Vec<u8>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// Which item it is of, by the order the items were asked in, from zero.
    pub root: usize,
    /// The item's name and the names below it joined with `/`, as raw Unix bytes.
    #[serde(with = "bytes")]
    pub path: Vec<u8>,
    #[serde(flatten)]
    pub kind: Kind,
    /// Which item it is on the host's disk, said of a root alone. It tells the app that an
    /// item in the destination is the very one it asked for, where the host is this
    /// computer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ident: Option<Ident>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "take", rename_all = "snake_case")]
pub enum Ask {
    /// An item to download, by its path from home. `ident`: which one the person saw there,
    /// where another by now is refused (a Cut's, which may have waited its turn a while).
    Item {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ident: Option<Ident>,
    },
    /// That was all of them. For a Cut the host keeps note of what it sends, so it can let
    /// go of the originals afterwards.
    EndItems {
        cut: bool,
    },
    /// Roots the app won't take, [`SKIPPED_AT_ONCE`] at most.
    Skip {
        roots: Vec<usize>,
    },
    /// Send the files, all but those of the roots skipped.
    Start,
    Stop,
    /// After [`Reply::Done`], of a Cut alone: put the originals of these roots
    /// ([`LET_GO_AT_ONCE`] at most) in the host's Trash, each one that is still what was sent.
    LetGo {
        roots: Vec<usize>,
    },
}

/// Why the host passes an item over.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Skip {
    /// A device, a socket or a pipe: there is no file to copy.
    NotAFile,
    /// It couldn't be read: not the person's to read, or gone or changed as it was.
    Unreadable,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "take", rename_all = "snake_case")]
pub enum Reply {
    Entry(Entry),
    /// Passed over, and why: a whole root, or something in the one being listed.
    Skipped {
        root: usize,
        #[serde(with = "bytes")]
        path: Vec<u8>,
        why: Skip,
    },
    EndManifest,
    /// Manifest entry `entry`'s bytes follow: `size` of them (its size as it was opened).
    File {
        entry: usize,
        size: u64,
    },
    Digest {
        sha256: String,
    },
    /// The file changed while it was read: what came is to be thrown away.
    Changed {
        entry: usize,
    },
    Done,
    /// Root `root`'s original is in the host's Trash.
    Went {
        root: usize,
        receipt: TrashReceipt,
    },
    /// Root `root`'s original is where it was, and why; or in the host's Trash, not as it was
    /// sent ([`LEFT_IN_TRASH`]).
    Stayed {
        root: usize,
        code: String,
        error: String,
    },
    /// Said now and then while a large folder is compared: the host is still at it.
    StillAtIt,
    Refused {
        code: String,
        error: String,
    },
}

/// Raw Unix bytes said in base64, as an upload's compact paths are
/// (`home_upload::Ask::to_json_line`): a download is new, so only that form is spoken.
mod bytes {
    use base64::Engine as _;
    use serde::{Deserialize as _, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&base64::engine::general_purpose::STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(d)?;
        base64::engine::general_purpose::STANDARD.decode(text).map_err(serde::de::Error::custom)
    }
}

/// Why a manifest that breaks its own rules is refused whole.
pub const BAD_LIST: &str = /* words */ "The host’s list of the items to download is damaged, so nothing was downloaded.";

/// A manifest as it comes, checked an entry at a time, on the host before it is sent and
/// on the desktop before anything is made from it.
#[derive(Default)]
pub struct Manifest {
    entries: usize,
    path_bytes: usize,
    /// The bytes of its files, in all.
    pub bytes: u64,
    /// How many of the items asked it has listed or passed over: the next one's number.
    roots: usize,
    /// The folders of the root being listed, by path: only these may hold an entry.
    folders: std::collections::HashSet<Vec<u8>>,
    /// Every path of the root being listed: none comes twice.
    seen: std::collections::HashSet<Vec<u8>>,
}

impl Manifest {
    /// An item said by its path, whether listed or passed over: counted, or why there is
    /// no room for it, in words for the person.
    fn count(&mut self, path: &[u8]) -> Result<(), &'static str> {
        self.entries += 1;
        if self.entries > MAX_ENTRIES {
            return Err(/* words */ "This download has more than 100,000 items. Download fewer at a time.");
        }
        if path.len() > MAX_PATH {
            return Err(/* words */ "A path in this download is longer than 4,096 bytes.");
        }
        self.path_bytes += path.len();
        if self.path_bytes > MAX_PATH_BYTES {
            return Err(/* words */ "This download has more than 32 MiB of names. Download fewer at a time.");
        }
        Ok(())
    }

    /// What is at `path` of root `root`, listed or passed over: it has its place in the
    /// list, or why the manifest can't be taken.
    fn placed(&mut self, root: usize, path: &[u8]) -> Result<(), &'static str> {
        self.count(path)?;
        let mut depth = 0;
        for name in path.split(|&b| b == b'/') {
            depth += 1;
            if name.is_empty() || name == b"." || name == b".." || name.contains(&0) || name.len() > MAX_NAME {
                return Err(BAD_LIST);
            }
        }
        if depth > MAX_DEPTH {
            return Err(/* words */ "This download has more than 128 folder levels. Download a folder farther down.");
        }
        match path.iter().rposition(|&b| b == b'/') {
            // (A root: the next one asked, its name alone.)
            None => {
                if root != self.roots {
                    return Err(BAD_LIST);
                }
                self.roots += 1;
                self.folders.clear();
                self.seen.clear();
            }
            // (Inside a root: the root being listed, in a folder listed before it, never
            // through a link or a file. A link listed is made last and nothing goes
            // through it, so no entry can lead out of the folder downloaded to.)
            Some(split) => {
                if self.roots.checked_sub(1) != Some(root) || !self.folders.contains(&path[..split]) {
                    return Err(BAD_LIST);
                }
            }
        }
        if self.seen.insert(path.to_vec()) { Ok(()) } else { Err(BAD_LIST) }
    }

    /// An item passed over ([`Reply::Skipped`]), or why the manifest can't be taken: in
    /// words for the person.
    pub fn skip(&mut self, root: usize, path: &[u8]) -> Result<(), &'static str> {
        self.placed(root, path)
    }

    /// `entry` taken, or why the manifest can't be: in words for the person.
    pub fn add(&mut self, entry: &Entry) -> Result<(), &'static str> {
        self.placed(entry.root, &entry.path)?;
        match &entry.kind {
            Kind::Folder => {
                self.folders.insert(entry.path.clone());
            }
            Kind::File { size, executable } => {
                if executable & !0o111 != 0 {
                    return Err(BAD_LIST);
                }
                self.bytes = self.bytes.saturating_add(*size);
                if self.bytes > MAX_BYTES {
                    return Err(/* words */ "This download is more than 16 TiB. Download fewer at a time.");
                }
            }
            Kind::Link { target } => {
                if target.is_empty() || target.len() > MAX_PATH || target.contains(&0) {
                    return Err(BAD_LIST);
                }
            }
        }
        Ok(())
    }

    /// How many of the items asked it has accounted for, each listed or passed over.
    pub fn roots(&self) -> usize {
        self.roots
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(root: usize, path: &str, kind: Kind) -> Entry {
        Entry { root, path: path.as_bytes().to_vec(), kind, ident: None }
    }

    /// A host that lists a link and then something "in" it, or a file and then something
    /// in that, would have the desktop write through the link (anywhere) or fail midway:
    /// the manifest is refused before anything is made from it.
    #[test]
    fn nothing_is_listed_through_a_link_or_a_file() {
        let link = Kind::Link { target: b"/home/sam/.ssh".to_vec() };
        let file = Kind::File { size: 1, executable: 0 };
        for (second, why) in [(entry(0, "a/b/evil", file.clone()), "through a link"), (entry(0, "a/c/evil", file.clone()), "through a file")] {
            let mut m = Manifest::default();
            m.add(&entry(0, "a", Kind::Folder)).unwrap();
            m.add(&entry(0, "a/b", link.clone())).unwrap();
            m.add(&entry(0, "a/c", file.clone())).unwrap();
            assert!(m.add(&second).is_err(), "an entry {why} was taken");
        }
        let mut m = Manifest::default();
        m.add(&entry(0, "a", Kind::Folder)).unwrap();
        m.add(&entry(0, "a/b", link)).unwrap();
        assert!(m.add(&entry(0, "a/b", Kind::Folder)).is_err(), "a link's path listed again as a folder was taken");
        let mut m = Manifest::default();
        m.add(&entry(0, "a", Kind::Folder)).unwrap();
        assert!(m.add(&entry(1, "a/x", Kind::Folder)).is_err(), "an entry of another root inside this one was taken");
        assert!(m.add(&entry(0, "a/../x", Kind::Folder)).is_err(), "a `..` was taken");
        // (An item asked for that the list says nothing of: the one after it is refused, so
        // a download can't end well without it.)
        let mut m = Manifest::default();
        m.skip(0, b"a").unwrap();
        assert!(m.add(&entry(2, "c", Kind::Folder)).is_err(), "an item left out went unnoticed");
        assert!(m.skip(0, b"a").is_err(), "an item was accounted for twice");
    }
}
