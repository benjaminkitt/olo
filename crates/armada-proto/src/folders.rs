//! A host's home, as a person's file manager in Olo Agent Armada sees it: its folders
//! listed, an item looked at, the folders shown followed as they change.
//!
//! One stream a connection of the app's to a host, opened as the other streams are: a
//! connection to the daemon's socket says `FOLDERS {"user":…}` first ([`FolderHeader`]);
//! over QUIC the stream says `AUTH TOKEN FOLDERS` and the header on the next line; over SSH,
//! `olo-armadad stdio-bridge --mode folders` reads the header first. Either way the bridge
//! puts the person it knows in the header, whatever the app said. Then JSON lines both ways:
//! the app's [`FolderAsk`]s, each with an id of its own, and the daemon's [`FolderSaid`]s,
//! the first a [`FolderSaid::Hello`].
//!
//! A person's alone: an agent's socket is refused the stream, in words (an agent reads and
//! writes the host's files as itself, with its own tools). Every path is relative to the
//! home of the host's account (`""` is home itself), and nothing outside it is listed,
//! looked at or read: a link leading out of home is shown as a link, its target said, and
//! never followed. A file's bytes come on a file's stream of their own
//! ([`crate::files::FileAsk::HomeGet`]), so a big one never holds up a listing.
//!
//! Every line the app sends is read within bounds ([`MAX_ASK`], [`MAX_NAME`], [`MAX_PATH`],
//! [`MAX_FOLLOWED`]); one past them is answered in words and the stream goes on. Nothing is
//! said while nothing changes.

use serde::{Deserialize, Serialize};

use crate::UserIdentity;

/// What a connection to the daemon's socket says first to open the stream.
pub const FOLDERS_HEADER: &str = "FOLDERS";
/// The longest header the app may send.
pub const MAX_HEADER: usize = 64 * 1024;
/// The longest ask the app may send: a change of [`MAX_SOURCES`] items, each by its path
/// and what Undo keeps of it. The app says so itself where one would be longer.
pub const MAX_ASK: usize = 16 * 1024 * 1024;
/// The longest name a path's part may have, in bytes (as Linux's file systems allow).
pub const MAX_NAME: usize = 255;
/// The longest path an ask may name, in bytes.
pub const MAX_PATH: usize = 4096;
/// The most items one [`FolderSaid::Items`] line carries; a folder with more comes in more
/// lines, and all of it comes.
pub const PAGE: usize = 2000;
/// How long a line of items grows before it is sent, whatever its count (a page of long
/// names and links' targets stays a line the app reads in one go).
pub const PAGE_BYTES: usize = 256 * 1024;
/// The longest line the daemon sends ([`PAGE_BYTES`], and one item more): what the app
/// reads at most. (A change's answer that is longer comes in parts: [`FolderSaid::Part`].)
pub const MAX_SAID: usize = PAGE_BYTES + 2 * (MAX_PATH + MAX_NAME) + 4096;
/// The most folders a stream follows at once ([`FolderAsk::Follow`]).
pub const MAX_FOLLOWED: usize = 256;
/// The most listings and lookings-at a stream runs at once; one more waits for one to end.
pub const MAX_AT_ONCE: usize = 4;
/// The most items one change names ([`FolderAsk::Transfer`], [`FolderAsk::Trash`] and the
/// rest); a selection with more is refused in words before anything changes.
pub const MAX_SOURCES: usize = 10_000;
/// The most hits one [`FolderAsk::Find`] says; the rest are counted, not sent
/// ([`FolderSaid::FindDone`]'s `more`).
pub const MAX_HITS: usize = 5_000;
/// The longest text a Find looks for, in bytes.
pub const MAX_FIND_TEXT: usize = 1024;
/// The most a transfer's [`FolderSaid::Working`] is said, a second.
pub const WORKING_PER_SECOND: u32 = 4;
/// Where the host's Trash is, from home (the freedesktop default for the account).
pub const TRASH: &str = ".local/share/Trash";
/// The Trash's items, from home: what a file manager shows as the host's Trash.
pub const TRASH_FILES: &str = ".local/share/Trash/files";

/// The first line of the stream, after [`FOLDERS_HEADER`].
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FolderHeader {
    /// Who asks, as the bridge it came through knows them (never the app's own word over
    /// QUIC or SSH: the bridge puts its own here).
    #[serde(default)]
    pub user: Option<UserIdentity>,
}

/// What the app asks on the stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "ask", rename_all = "snake_case")]
pub enum FolderAsk {
    /// The items of folder `dir`: [`FolderSaid::Items`] as they are read, then
    /// [`FolderSaid::Listed`]; or [`FolderSaid::Refused`]. `hidden`: names beginning with a
    /// dot too.
    List {
        id: u64,
        dir: String,
        #[serde(default)]
        hidden: bool,
    },
    /// What is at `path`: [`FolderSaid::Info`] (with no item where nothing is there), or
    /// [`FolderSaid::Refused`].
    Stat {
        id: u64,
        path: String,
        /// What Get Info shows besides the item ([`Details`]). (An older daemon reads the
        /// ask without it, and says only the item.)
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        details: bool,
    },
    /// Follow these folders from now on, instead of those before (none: follow nothing).
    /// What changes in them comes as [`FolderSaid::Changed`].
    Follow { dirs: Vec<String> },
    /// Stop ask `id` (a listing of a folder the person left): nothing more is said of it.
    /// A change stopped partway ends with what it did ([`FolderSaid::Done`] and the
    /// rest, `stopped` said), so Undo can take it back.
    Cancel { id: u64 },
    /// A new folder `name` in folder `dir` (`unique`: the next free "name 2", "name 3", …
    /// where that one is taken): [`FolderSaid::Made`].
    MakeFolder {
        id: u64,
        dir: String,
        name: String,
        #[serde(default)]
        unique: bool,
    },
    /// The item at `path` (a link itself, never what it leads to) named `name` in its
    /// folder, never over another: [`FolderSaid::Renamed`]. With `ident`, only while the
    /// item there is still that one.
    Rename {
        id: u64,
        path: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ident: Option<Ident>,
    },
    /// Items copied, moved or duplicated into folder `dest`: [`FolderSaid::Working`] while
    /// it goes, [`FolderSaid::Conflicts`] where names there are taken (answered by
    /// [`FolderAsk::Choose`]), then [`FolderSaid::Done`].
    Transfer { id: u64, op: TransferOp, sources: Vec<Source>, dest: String },
    /// Items placed by a move or a rename taken back (Undo; and Redo, each `from` and `to`
    /// swapped): each moved from its `to` to its `from`, only while it is still the item
    /// placed (`ident`), never over anything. [`FolderSaid::Done`], each placed said
    /// from where it was to where it is now.
    Return { id: u64, items: Vec<Placed> },
    /// The answer to transfer `id`'s [`FolderSaid::Conflicts`].
    Choose { id: u64, choice: crate::files::home_upload::Choice },
    /// Items moved to the host's Trash: [`FolderSaid::Trashed`].
    Trash { id: u64, items: Vec<Source> },
    /// Items trashed put back where they were (Undo of a Trash): each only while it and
    /// its record are still those the receipt names, and each though another can't be.
    /// [`FolderSaid::Done`], whose `stopped` is why the first of those wasn't (or Stop, where
    /// each before that was) and whose `gone` are those that never can be.
    PutBack { id: u64, receipts: Vec<TrashReceipt> },
    /// Items in the host's Trash ([`TRASH_FILES`]) put back where their records say they
    /// came from (Put Back): [`FolderSaid::Done`].
    Restore { id: u64, items: Vec<Source> },
    /// Items in the host's Trash removed for good (nothing outside it is):
    /// [`FolderSaid::Done`], with nothing placed.
    Delete { id: u64, items: Vec<Source> },
    /// Everything in the host's Trash removed for good, or of it `only` the items the person
    /// was asked about: [`FolderSaid::Done`]. One that can't be looked at stays, and that is why it
    /// stopped.
    EmptyTrash {
        id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        only: Option<Vec<Trashed>>,
    },
    /// Items whose names (or contents) hold `text`, under folder `under`:
    /// [`FolderSaid::Found`] as they are found, then [`FolderSaid::FindDone`].
    /// `everything`: hidden files and those `.gitignore` leaves out too.
    Find {
        id: u64,
        text: String,
        #[serde(default)]
        mode: FindMode,
        #[serde(default)]
        under: String,
        #[serde(default)]
        everything: bool,
    },
}

/// An item's identity on the host: the device and inode of its entry (a link's own, not
/// what it leads to), as `lstat` says them. A change that names one acts only while the
/// entry at its path is still that one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Ident {
    pub dev: u64,
    pub ino: u64,
}

/// An item a change acts on: its path from home, and, where known, the identity it must
/// still have.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ident: Option<Ident>,
}

impl Source {
    pub fn at(path: impl Into<String>) -> Self {
        Self { path: path.into(), ident: None }
    }
}

/// Which of the times an item was put in the Trash this is. The item put back and trashed
/// again is the same one, and so is another hard link to it, but each time has a record of
/// its own there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Visit {
    /// Its record's identity (none: it has no record).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<Ident>,
    /// When that was written, or, with none, when the item last changed: in nanoseconds
    /// since 1970. (An inode's number is used again.)
    pub at_ns: i64,
}

/// An item in the host's Trash as a person was shown it: its name there, which item it is,
/// and which time it was put there.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Trashed {
    /// As text, as [`FolderItem::name`] is.
    pub name: String,
    /// The name's own bytes, where they aren't UTF-8 and the item has no record, by which it
    /// would be known whatever its name is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<Vec<u8>>,
    pub ident: Ident,
    /// None where the host couldn't tell: it is asked for all the same, and stays there. Why is said
    /// then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visit: Option<Visit>,
}

/// A file in the host's Trash with no record, another name of which an Empty Trash removed: that
/// alone changed when it last changed ([`Visit::at_ns`]), from `was_ns` to `at_ns`. Whoever asks
/// for it next says the new one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Relinked {
    pub ident: Ident,
    pub was_ns: i64,
    pub at_ns: i64,
}

/// What a [`FolderAsk::Transfer`] does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferOp {
    Copy,
    Move,
    /// A copy beside each item, named as Tracker names a duplicate ("name copy").
    Duplicate,
}

/// What a Find matches.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindMode {
    #[default]
    Names,
    Contents,
    Either,
}

/// Where an item trashed went, for Undo: `origin` (from home) where it was, `slot` its
/// name in the Trash's `files`, the identity of the item, and that of its record in `info`
/// with when it was written (`at_ns`, as [`Visit`]'s), which Put Back checks before it
/// moves anything.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashReceipt {
    pub origin: String,
    pub slot: String,
    pub item: Ident,
    pub record: Ident,
    #[serde(default)]
    pub at_ns: i64,
}

impl TrashReceipt {
    /// The item as Empty Trash names it.
    pub fn trashed(&self) -> Trashed {
        Trashed { name: self.slot.clone(), raw: None, ident: self.item, visit: Some(Visit { record: Some(self.record), at_ns: self.at_ns }) }
    }
}

/// An item a change placed: where it came from and where it is now (both from home), its
/// identity there, and the receipt of what it replaced, which went to the Trash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placed {
    #[serde(default)]
    pub from: String,
    pub to: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ident: Option<Ident>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced: Option<TrashReceipt>,
}

/// A name a transfer found taken in its destination: `replaceable` where both are files, as
/// an upload replaces, and the one there isn't itself one of the items asked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conflict {
    pub name: String,
    pub replaceable: bool,
}

/// Why a change stopped partway, after doing what its answer lists.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stopped {
    pub code: String,
    pub words: String,
    /// A failed Trash removal. Older hosts send only the complete English message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removal: Option<RemovalError>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovalError {
    /// The same display name as in the message. It is never used as a path.
    pub name: String,
    pub errno: i32,
}

/// One item a Find found: its path from home, the item as a listing has it, and for a
/// search of contents the first line that matched (its number and text).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hit {
    pub path: String,
    pub item: FolderItem,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<(u64, String)>,
}

/// What the daemon says on the stream.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "said", rename_all = "snake_case")]
pub enum FolderSaid {
    /// The stream's first line: the home's path as the host has it (what a link's full
    /// target is read against, and a full path typed is), and the host's own name.
    Hello { home: String, host: String },
    /// Some of a folder's items, read so far.
    Items { id: u64, items: Vec<FolderItem> },
    /// All of the folder's items have come: `dir` as it was found (relative to home, its
    /// links inside home followed), its file system's room left, and how many there were.
    Listed {
        id: u64,
        dir: String,
        #[serde(default)]
        free_bytes: Option<u64>,
        count: u64,
    },
    /// What is at the path asked (`path` as it was found); `item`: none where nothing is.
    Info {
        id: u64,
        path: String,
        #[serde(default)]
        item: Option<FolderItem>,
        /// What Get Info shows besides the item, where the ask wanted it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<Details>,
    },
    /// What changed in a folder followed: items that came or changed, the names of those
    /// gone; `relist`: too much to say, or the folder itself changed: list it again.
    Changed {
        dir: String,
        #[serde(default)]
        items: Vec<FolderItem>,
        #[serde(default)]
        gone: Vec<String>,
        #[serde(default)]
        relist: bool,
    },
    /// Ask `id` refused (none: a line that wasn't an ask), in words, with a code.
    Refused {
        #[serde(default)]
        id: Option<u64>,
        code: String,
        words: String,
    },
    /// A folder made ([`FolderAsk::MakeFolder`]): its path from home, and its item.
    Made {
        id: u64,
        path: String,
        #[serde(default)]
        item: Option<FolderItem>,
    },
    /// An item renamed: its path from home now, and its identity.
    Renamed {
        id: u64,
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ident: Option<Ident>,
    },
    /// How far a change has gone: items and bytes done, of how many (none: not yet
    /// counted), and the item it is on.
    Working {
        id: u64,
        files: u64,
        bytes: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        total_files: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        total_bytes: Option<u64>,
        #[serde(default)]
        current: String,
    },
    /// Part of what a [`FolderSaid::Conflicts`], [`FolderSaid::Done`] or
    /// [`FolderSaid::Trashed`] of many items says, more than a line holds: each comes
    /// before the line it is of, in order, and that line has the rest.
    Part {
        id: u64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        names: Vec<Conflict>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        placed: Vec<Placed>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        skipped: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        receipts: Vec<TrashReceipt>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        relinked: Vec<Relinked>,
    },
    /// Names a transfer found taken in its destination: it waits for
    /// [`FolderAsk::Choose`], however long the person takes.
    Conflicts { id: u64, names: Vec<Conflict> },
    /// A change ended: what it placed (none for a removal), how many items it removed for
    /// good, what it passed over (a device, a socket, a pipe: never copied), the first
    /// item moved to another disk whose original partly stayed, by its path from home, why it
    /// stopped partway, where it did, which of the receipts a [`FolderAsk::PutBack`] gave
    /// (each by its place among them) are of nothing in the Trash any more, and what a
    /// [`FolderAsk::EmptyTrash`] did to items there still.
    Done {
        id: u64,
        #[serde(default)]
        placed: Vec<Placed>,
        #[serde(default)]
        removed: u64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        skipped: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        left: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stopped: Option<Stopped>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        gone: Vec<u32>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        relinked: Vec<Relinked>,
    },
    /// Items moved to the Trash: a receipt each, for Undo; and why it stopped partway,
    /// where it did.
    Trashed {
        id: u64,
        receipts: Vec<TrashReceipt>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stopped: Option<Stopped>,
    },
    /// Some of what a Find found, so far.
    Found { id: u64, hits: Vec<Hit> },
    /// How far a Find has looked: items looked at, and the folder it is in.
    FindProgress {
        id: u64,
        scanned: u64,
        #[serde(default)]
        folder: String,
        /// The host's index of names is still being made: this Find reads each folder.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        indexing: bool,
    },
    /// A Find ended: how many items it looked at, whether its names came from the host's
    /// index (false: the folders were walked, as the index was still being made or the
    /// Find asked for what the index leaves out), and whether there were more hits than
    /// [`MAX_HITS`].
    FindDone {
        id: u64,
        scanned: u64,
        #[serde(default)]
        from_index: bool,
        #[serde(default)]
        more: bool,
    },
}

/// What an item is, as the file manager shows it. A link inside home is what it leads to
/// (with [`FolderItem::link`] said); one leading out of home, or to nothing, is said so.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    Folder,
    #[default]
    File,
    /// A device (a disk, a terminal): listed, never read.
    Device,
    Socket,
    /// A named pipe: listed, never read (a read could wait for ever).
    Pipe,
    /// A link to something that isn't there.
    Broken,
    /// A link leading out of home (by a full path elsewhere, or by `..`): shown, never
    /// followed.
    Out,
    /// Something this build doesn't know.
    #[serde(other)]
    Other,
}

/// One item of a folder.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderItem {
    /// Its name, as text (a name that isn't UTF-8 has its odd bytes replaced: [`Self::raw`]
    /// keeps them).
    pub name: String,
    /// The name's own bytes, where they aren't UTF-8.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<Vec<u8>>,
    pub kind: ItemKind,
    /// Its size in bytes (a folder's: 0).
    #[serde(default)]
    pub size: u64,
    /// When it was last changed, in milliseconds since 1970.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_ms: Option<i64>,
    /// Its permission bits and type, as `st_mode`.
    #[serde(default)]
    pub mode: u32,
    /// Where it leads, as the link says, when it is a link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// Its entry's identity (a link's own), which a change and its Undo name it by.
    /// (None from a daemon older than changes.)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ident: Option<Ident>,
    /// In a listing of the host's Trash ([`TRASH_FILES`]): which time it was put there. None there
    /// where the host couldn't tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visit: Option<Visit>,
}

/// What Get Info shows of an item besides what a listing says ([`FolderAsk::Stat`]'s
/// `details`): each where the host could say it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Details {
    /// When it was made, in milliseconds since 1970 (where its file system keeps it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_ms: Option<i64>,
    /// Its owner and group, by name (or number, where the host has no name for one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// A folder's items, counted to [`MAX_COUNTED`] (`more`: there were more).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub more: bool,
    /// In the Trash: where it came from (from home, or a full path outside it), and when
    /// it went there, in milliseconds since 1970.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trashed_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_ms: Option<i64>,
}

/// The most items of a folder Get Info counts.
pub const MAX_COUNTED: u64 = 100_000;

impl FolderItem {
    /// Whether it is a folder (or a link inside home to one).
    pub fn is_folder(&self) -> bool {
        self.kind == ItemKind::Folder
    }

    /// The item, of a listing of the host's Trash, as Empty Trash names it: none where the host is
    /// older than that, and says no identity.
    pub fn trashed(&self) -> Option<Trashed> {
        let is_known = self.visit.is_some_and(|visit| visit.record.is_some());
        Some(Trashed { name: self.name.clone(), raw: self.raw.clone().filter(|_| !is_known), ident: self.ident?, visit: self.visit })
    }
}

/// Whether `name` can be one item's name in a folder: not empty, `.` or `..`, with no
/// `/` or NUL in it, and 255 bytes at most.
pub fn is_name(name: &[u8]) -> bool {
    !name.is_empty() && name != b"." && name != b".." && !name.contains(&b'/') && !name.contains(&0) && name.len() <= MAX_NAME
}

/// `path` (a path asked, as the app has it: `~`, `~/a/b`, `a/b` or a full path) as the
/// stream names it, relative to `home` (`""` for home itself); none where it is plainly
/// elsewhere (a full path outside `home`). `..` parts are kept: what they lead to is the
/// daemon's to find, and refuse where it leaves home.
pub fn relative_to_home(path: &str, home: &str) -> Option<String> {
    if let Some(full) = path.strip_prefix('/') {
        // (`/` itself is home only for an account whose home it is.)
        let (full, home) = (full.trim_matches('/'), home.trim_matches('/'));
        return match full.strip_prefix(home) {
            _ if home.is_empty() => Some(full.to_owned()),
            Some("") => Some(String::new()),
            Some(rest) => rest.strip_prefix('/').map(|rest| rest.trim_start_matches('/').to_owned()),
            None => None,
        };
    }
    let path = path.trim_end_matches('/');
    if path.is_empty() || path == "~" {
        return Some(String::new());
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return Some(rest.trim_start_matches('/').to_owned());
    }
    Some(path.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_older_build_reads_a_kind_it_doesnt_know_as_other() {
        let item: FolderItem = serde_json::from_str(r#"{"name":"x","kind":"portal"}"#).unwrap();
        assert_eq!(item.kind, ItemKind::Other);
    }

    #[test]
    fn a_path_asked_is_named_from_home() {
        let home = "/home/sam";
        assert_eq!(relative_to_home("~", home).as_deref(), Some(""));
        assert_eq!(relative_to_home("~/src/olo/", home).as_deref(), Some("src/olo"));
        assert_eq!(relative_to_home("/home/sam", home).as_deref(), Some(""));
        assert_eq!(relative_to_home("/home/sam/notes", home).as_deref(), Some("notes"));
        assert_eq!(relative_to_home("/home/samuel", home), None);
        assert_eq!(relative_to_home("/etc", home), None);
        assert_eq!(relative_to_home("/", home), None, "the root was taken as home");
        assert_eq!(relative_to_home("//home/sam//notes", home).as_deref(), Some("notes"));
        assert_eq!(relative_to_home("/etc", "/").as_deref(), Some("etc"));
        assert_eq!(relative_to_home("~/../x", home).as_deref(), Some("../x"));
    }
}
