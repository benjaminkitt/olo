//! File operations — copy, move, duplicate, move to Trash, restore from
//! the Trash, empty Trash, compress, extract —
//! on worker threads, with live progress and cancellation, so Tracker never
//! blocks however big the job (see "The responsiveness rule").
//!
//! Each reports what it did (`Outcome`: what it made, what it moved from
//! where to where), which is what Edit ▸ Undo takes back (`undo.rs`);
//! `Kind::PutBack` takes items back to exactly where they were.
//!
//! Copies use `copy_file_range` in chunks: zero-copy in the kernel (and
//! reflinks on btrfs) while still reporting progress and checking for Stop
//! between chunks. Moves on one file system are no-replace renames; across
//! file systems they copy into a stage of their own on the destination's
//! volume, publish it whole, and only then let go of the source — leaf by
//! leaf, each verified, so nothing new or changed in it is ever removed. A
//! crash can leave an abandoned stage (before the publish) or the whole copy
//! at its name with some or all of the source (after it).

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    ffi::{OsStr, OsString},
    fs::{self as sfs, File},
    io::{self, Read, Seek, SeekFrom, Write},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use crate::{
    fs,
    undo::{Identity, LocalProof, RenameMatch, Tracked, Transfer},
};
use olo_files::kept::Locked;
use olo_files::trash::{Folders, GivesModes, MODES, OpenedUp, Receipt, ReceiptMove, Restored, Unshut, hold_folders};
use olo_kit::files::system_reason;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Copy,
    Move,
    Duplicate,
    Trash,
    RequestedTrash,
    /// Put items in the Trash back where they came from.
    Restore,
    EmptyTrash,
    /// Permanently delete remote items on a Rex host (confirmed first).
    Delete,
    /// Each source back to exactly its target (`start_to`): a move
    /// undone. Not over anything now there, nor of anything gone.
    PutBack,
    /// The sources into a new archive of this format, beside them
    /// (`olo_archive`).
    Compress(olo_archive::Format),
    /// Each archive's contents out beside it (or into `dest`).
    Extract,
}

pub use olo_files::progress::{CancelWake, Progress};

impl From<olo_folder_view::JobKind> for Kind {
    fn from(kind: olo_folder_view::JobKind) -> Kind {
        use olo_folder_view::JobKind as J;
        match kind {
            J::Copy => Kind::Copy,
            J::Move => Kind::Move,
            J::Duplicate => Kind::Duplicate,
            J::Trash => Kind::Trash,
            J::Restore => Kind::Restore,
            J::EmptyTrash => Kind::EmptyTrash,
            J::Delete => Kind::Delete,
        }
    }
}

pub struct Job {
    pub id: u64,
    pub kind: Kind,
    pub folder: Option<Destination>,
    /// The preview name of a file pasted onto a remote host.
    pub saving: Option<String>,
    /// Where the items went, if anywhere.
    pub dest: Option<PathBuf>,
    /// What it was started on (to run it again with a password).
    pub sources: Vec<PathBuf>,
    pub progress: Arc<Progress>,
    pub cancel: Arc<AtomicBool>,
    pub cancel_wake: Arc<CancelWake>,
    pub started: Instant,
}

impl Job {
    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::Release);
        self.cancel_wake.wake();
    }
}

/// A question about exactly one Undo or Redo Rename. The worker keeps
/// its observation only until the answer, never in the history.
#[derive(Debug)]
pub struct RenameQuestion {
    from: PathBuf,
    to: PathBuf,
    identity: Identity,
    observed: Observed,
}

#[derive(Debug)]
enum Observed {
    Local { proof: LocalProof, action: LocalConsent },
    Remote(crate::rex::RemoteIdentity),
}

#[derive(Debug)]
enum LocalConsent {
    // Another link to this file in a different folder is not this name.
    Identity { parent: File, held: File, fallback: bool },
    Destination { pending: fs::PendingRename, uncertain: bool },
}

impl RenameQuestion {
    pub(crate) fn from(&self) -> &Path {
        &self.from
    }

    pub(crate) fn to(&self) -> &Path {
        &self.to
    }

    pub(crate) fn destination_risk(&self) -> bool {
        match &self.observed {
            Observed::Local { action, .. } => matches!(action, LocalConsent::Destination { .. } | LocalConsent::Identity { fallback: true, .. }),
            Observed::Remote(entry) => entry.destination_risk(),
        }
    }

    pub(crate) fn identity_uncertain(&self) -> bool {
        !matches!(self.observed, Observed::Local { action: LocalConsent::Destination { uncertain: false, .. }, .. })
    }

    pub(crate) fn approved(self: Box<Self>) -> Targets {
        Targets::UndoRename { to: self.to.clone(), identity: self.identity.clone(), approval: Some(self) }
    }
}

/// An Undo of a Trash move needs the original pair, even when its
/// slot has the same name as the item there today.
#[derive(Debug)]
pub enum Targets {
    Paths(Vec<PathBuf>),
    /// Only the archive named in the saved password request. Never number it.
    SavedArchive(PathBuf),
    /// One source identity per item. Put Back also needs its original path.
    Undo {
        paths: Vec<PathBuf>,
        identities: Vec<Identity>,
    },
    /// A single rename can ask the user. Never extend that consent to a move.
    UndoRename {
        to: PathBuf,
        identity: Identity,
        approval: Option<Box<RenameQuestion>>,
    },
    Trashed(Vec<Receipt>),
    /// Only receipts present when this job was requested.
    Emptying(TrashReceipts),
}

pub type TrashReceipts = HashMap<PathBuf, Vec<Receipt>>;

impl From<Vec<PathBuf>> for Targets {
    fn from(paths: Vec<PathBuf>) -> Self {
        Self::Paths(paths)
    }
}

/// What a finished job did.
#[derive(Debug, Default)]
pub struct Outcome {
    /// New items (copies, moved items at their new paths).
    pub created: Vec<PathBuf>,
    /// What was moved (moved, put back, trashed, restored): from, to.
    pub moved: Vec<(PathBuf, PathBuf)>,
    /// In the order published, before the next item in the job.
    pub identities: Vec<Identity>,
    /// The source before a move or a trip to the Trash.
    pub previous: Vec<Identity>,
    /// Earlier Undo entries copied inside a folder that changed volumes.
    pub descendants: Vec<Transfer>,
    /// The next Undo item no longer names the original file.
    pub stale_source: bool,
    pub rename_question: Option<Box<RenameQuestion>>,
    /// A desktop icon can move to another number when its name changes.
    pub renamed_fuse: Option<Box<fs::FuseFile>>,
    /// This rename cannot prove a link to any older Undo entry.
    pub rename_uncertain: bool,
    pub trashed: Vec<Receipt>,
    /// Drop this entry from Undo even if something else occupies its slot.
    pub stale_trash: bool,
    /// Confirmed removals only, including those completed before Stop.
    pub emptied: TrashReceipts,
    /// Exact old and new receipts for pairs returned by this emptying.
    pub returned_trash: HashMap<PathBuf, (Receipt, Receipt)>,
    pub error: Option<String>,
    pub cancelled: bool,
    /// An archive wants a password: none was given (false), or the one
    /// given was wrong (true).
    pub needs_password: Option<bool>,
    /// What an emptying couldn't remove, and why, for a warning alert: the
    /// rest went, and this is no failure.
    pub stayed: Option<Leftovers>,
}

pub use olo_folder_view::Leftovers;

impl Outcome {
    /// A new item can take this slot before the hub sees our completion.
    /// Only retire an earlier receipt if it no longer claims the pair.
    pub(crate) fn removed_from_trash(&mut self, slot: &Path, before: &TrashReceipts) {
        if let Some(receipts) = before.get(slot) {
            for receipt in receipts {
                if matches!(receipt.claim(), Ok(None)) {
                    self.emptied.entry(slot.to_owned()).or_default().push(receipt.clone());
                }
            }
        }
    }
}

/// Only this job's receipts. A directory swap keeps the entry stamps.
/// Staging one pair at a time needs a verified handoff on both moves.
#[derive(Default)]
struct Survivors<'a> {
    before: Option<&'a TrashReceipts>,
    staged: HashMap<OsString, (Receipt, Receipt)>,
    partial: BTreeSet<OsString>,
    returned: HashMap<PathBuf, (Receipt, Receipt)>,
}

impl Survivors<'_> {
    fn hold(&self, original: &Path, at: &Path, staged: bool) -> Option<(Receipt, ReceiptMove)> {
        let before = self.before?;
        let name = original.file_name()?;
        if self.partial.contains(name) {
            return None;
        }
        if let Some((old, current)) = self.staged.get(name) {
            let held = current.hold_for_move(at)?;
            return Some((old.clone(), held));
        }
        if staged {
            return None;
        }
        before.get(original)?.iter().find_map(|receipt| {
            let held = receipt.hold_for_move(at)?;
            Some((receipt.clone(), held))
        })
    }

    fn in_stage(&mut self, name: &OsStr, at: &Path, proof: Option<(Receipt, ReceiptMove)>) {
        if let Some((old, pair)) = proof
            && let Some(current) = pair.arrived(at)
        {
            self.staged.insert(name.to_owned(), (old, current));
        }
    }

    fn back(&mut self, at: &Path, proof: Option<(Receipt, ReceiptMove)>) {
        if let Some((old, pair)) = proof
            && let Some(current) = pair.arrived(at)
        {
            self.returned.insert(old.at.clone(), (old, current));
        }
    }
}

/// A destination's name stays as supplied unless Tracker itself names the folder.
pub enum Destination {
    Home,
    Trash,
    Named(String),
}

impl Destination {
    pub fn new(dir: &Path) -> Self {
        if dir == fs::home() {
            Self::Home
        } else if dir == fs::trash_files() {
            Self::Trash
        } else {
            Self::Named(fs::display_name(dir))
        }
    }

    fn quoted(&self) -> String {
        let name = match self {
            Self::Home => olo_kit::words::tr("Home"),
            Self::Trash => olo_kit::words::tr("Trash"),
            Self::Named(name) => name.as_str(),
        };
        olo_kit::tr!("“{}”", name)
    }
}

impl Job {
    pub fn title(&self) -> String {
        self.description(false)
    }

    pub fn notification(&self) -> olo_kit::notify::Note {
        let note = olo_kit::notify::Note::new(self.description(true));
        if self.dest.is_some() { note.action("default", olo_kit::words::tr("Show")) } else { note }
    }

    fn description(&self, done: bool) -> String {
        use olo_kit::{tr, words};
        let to = self.folder.as_ref().map(Destination::quoted);
        if let (Some(name), Some(to)) = (&self.saving, &to) {
            let what = tr!("“{}”", name);
            return if done { tr!("Saved {} to {}", what, to) } else { tr!("Saving {} to {}", what, to) };
        }
        let what = match self.sources.as_slice() {
            [one] => tr!("“{}”", fs::leaf_name(one)),
            many => words::grouped_count(many.len() as u64, "1 item", "{n} items"),
        };
        match self.kind {
            Kind::Copy => match to {
                Some(to) if done => tr!("Copied {} to {}", what, to),
                Some(to) => tr!("Copying {} to {}", what, to),
                None if done => tr!("Copied {}", what),
                None => tr!("Copying {}", what),
            },
            Kind::Move => match to {
                Some(to) if done => tr!("Moved {} to {}", what, to),
                Some(to) => tr!("Moving {} to {}", what, to),
                None if done => tr!("Moved {}", what),
                None => tr!("Moving {}", what),
            },
            Kind::Duplicate => {
                if done {
                    tr!("Duplicated {}", what)
                } else {
                    tr!("Duplicating {}", what)
                }
            }
            Kind::Trash | Kind::RequestedTrash => {
                if done {
                    tr!("Moved {} to the Trash", what)
                } else {
                    tr!("Moving {} to the Trash", what)
                }
            }
            Kind::Restore => {
                if done {
                    tr!("Restored {}", what)
                } else {
                    tr!("Restoring {}", what)
                }
            }
            Kind::EmptyTrash => {
                if done {
                    words::tr("Emptied the Trash").into()
                } else {
                    words::tr("Emptying the Trash").into()
                }
            }
            Kind::Delete => {
                if done {
                    tr!("Deleted {}", what)
                } else {
                    tr!("Deleting {}", what)
                }
            }
            Kind::PutBack => {
                if done {
                    tr!("Put {} back", what)
                } else {
                    tr!("Putting {} back", what)
                }
            }
            Kind::Compress(f) => {
                if done {
                    tr!("Compressed {} ({})", what, f.label())
                } else {
                    tr!("Compressing {} ({})", what, f.label())
                }
            }
            Kind::Extract => {
                if done {
                    tr!("Extracted {}", what)
                } else {
                    tr!("Extracting {}", what)
                }
            }
        }
    }
}

/// Start a job on a worker thread. Targets hold paths for Put Back or
/// receipts for Undo. The worker calls `done` when the job ends.
#[cfg(test)]
pub fn start(id: u64, kind: Kind, sources: Vec<PathBuf>, dest: Option<PathBuf>, targets: impl Into<Targets>, done: impl FnOnce(Outcome) + Send + 'static) -> Job {
    start_recorded(id, kind, sources, dest, targets, JobOptions::default(), done)
}

#[derive(Default)]
pub struct JobOptions {
    pub password: Option<String>,
    pub tracked: Option<Tracked>,
}

/// Keep a snapshot of Undo's relevant names during a move.
pub fn start_recorded(id: u64, kind: Kind, sources: Vec<PathBuf>, dest: Option<PathBuf>, targets: impl Into<Targets>, options: JobOptions, done: impl FnOnce(Outcome) + Send + 'static) -> Job {
    let targets = targets.into();
    let JobOptions { password, tracked } = options;
    let job = Job {
        id,
        kind,
        folder: dest.as_deref().map(Destination::new),
        saving: None,
        dest: dest.clone(),
        sources: sources.clone(),
        progress: Arc::new(Progress { counting: AtomicBool::new(true), ..Default::default() }),
        cancel: Arc::new(AtomicBool::new(false)),
        cancel_wake: Arc::new(CancelWake::new()),
        started: Instant::now(),
    };
    let (progress, cancel, cancel_wake) = (job.progress.clone(), job.cancel.clone(), job.cancel_wake.clone());
    std::thread::Builder::new()
        .name("tracker-op".into())
        .spawn(move || {
            let w = Worker { p: &progress, cancel: &cancel, cancel_wake: &cancel_wake };
            let mut out = Outcome::default();
            let r = match (targets, kind) {
                (Targets::UndoRename { to, identity, approval }, Kind::PutBack) if dest.is_none() => w.undo_rename(&sources, to, identity, approval, LocalProof::observe, &mut out),
                (Targets::SavedArchive(path), Kind::Compress(format)) if format.takes_password() && password.as_deref().is_some_and(|p| !p.is_empty()) && path.parent() == dest.as_deref() => {
                    w.archive(kind, &sources, dest.as_deref(), Some(path), password.as_deref(), &mut out)
                }
                (Targets::Paths(_), Kind::Extract) => w.archive(kind, &sources, dest.as_deref(), None, password.as_deref(), &mut out),
                (Targets::Paths(paths), Kind::Compress(_)) => {
                    let named = paths.first().map(|p| olo_archive::unique(p));
                    w.archive(kind, &sources, dest.as_deref(), named, password.as_deref(), &mut out)
                }
                (targets, _) => w.run(kind, &sources, dest.as_deref(), &targets, tracked.as_ref(), &mut out),
            };
            match r {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => out.cancelled = true,
                Err(e) => out.error = Some(e.to_string()),
            }
            done(out);
        })
        .expect("thread");
    job
}

/// Keep the checked directory open until the last move finishes. The
/// Trash record needs the actual file name, never a temporary fd path.
struct CheckedSource {
    _parent: File,
    at: PathBuf,
    origin: PathBuf,
}

fn trash_sources(sources: &[PathBuf], trash: &Path, home: &Path) -> io::Result<Vec<CheckedSource>> {
    use std::os::unix::fs::OpenOptionsExt;

    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, olo_kit::words::tr("Choose separate items outside the Trash. Leave your home folder and folders that contain the Trash in place."));
    let disjoint = |a: &Path, b: &Path| !a.starts_with(b) && !b.starts_with(a);
    let check = |p: &Path, trash: &Path, home: &Path| {
        if p.to_str().is_none() || !p.is_absolute() || p.components().any(|c| c == std::path::Component::ParentDir) || !disjoint(p, trash) || home.starts_with(p) {
            return Err(invalid());
        }
        Ok(())
    };
    for p in sources {
        check(p, trash, home)?;
    }
    // Check both spellings. A parent can be an alias for the Trash.
    sfs::create_dir_all(trash)?;
    real_folders(&trash.join("files"), &trash.join("info")).map_err(|_| invalid())?;
    let real_trash = trash.canonicalize()?;
    let real_home = home.canonicalize()?;
    let mut checked = Vec::with_capacity(sources.len());
    for p in sources {
        let leaf = p.file_name().ok_or_else(invalid)?;
        let parent = sfs::OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_DIRECTORY).open(p.parent().ok_or_else(invalid)?)?;
        let handle = PathBuf::from(format!("/proc/self/fd/{}", parent.as_raw_fd()));
        let resolved = sfs::read_link(&handle)?;
        let actual = parent.metadata()?;
        let named = sfs::metadata(&resolved)?;
        if (actual.dev(), actual.ino()) != (named.dev(), named.ino()) {
            return Err(invalid());
        }
        let origin = resolved.join(leaf);
        check(&origin, &real_trash, &real_home)?;
        let at = handle.join(leaf);
        sfs::symlink_metadata(&at)?;
        checked.push(CheckedSource { _parent: parent, at, origin });
    }
    for mut names in [sources.iter().collect::<Vec<_>>(), checked.iter().map(|item| &item.origin).collect()] {
        names.sort_unstable();
        if names.windows(2).any(|pair| !disjoint(pair[0], pair[1])) {
            return Err(invalid());
        }
    }
    Ok(checked)
}

struct Worker<'a> {
    p: &'a Progress,
    cancel: &'a AtomicBool,
    cancel_wake: &'a CancelWake,
}

use olo_files::progress::cancelled;

/// Attach the item's name to an error, for the alert.
fn context(e: io::Error, p: &Path) -> io::Error {
    if e.kind() == io::ErrorKind::Interrupted {
        return e;
    }
    io::Error::new(e.kind(), format!("“{}”: {e}", fs::leaf_name(p)))
}

impl Worker<'_> {
    /// Compress or extract (`olo_archive`), its progress as bytes of the
    /// whole; what it made in `out.created`.
    fn archive(&self, kind: Kind, sources: &[PathBuf], dest: Option<&Path>, named: Option<PathBuf>, password: Option<&str>, out: &mut Outcome) -> io::Result<()> {
        let p = self.p;
        let mut progress = |pr: &olo_archive::Progress| {
            p.total_bytes.store(pr.total, Ordering::Relaxed);
            p.done_bytes.store(pr.done, Ordering::Relaxed);
            if pr.total > 0 {
                p.counting.store(false, Ordering::Relaxed);
            }
            if let Ok(mut c) = p.current.lock() {
                *c = pr.item.rsplit('/').next().unwrap_or(&pr.item).to_owned();
            }
        };
        let result = match kind {
            Kind::Compress(format) => {
                let dir = match dest {
                    Some(d) => d.to_owned(),
                    None => sources.first().and_then(|s| s.parent()).unwrap_or(Path::new("/")).to_owned(),
                };
                // (Named by Compress As…, or after what's in it.)
                let to = named.unwrap_or_else(|| olo_archive::unique(&dir.join(olo_archive::archive_name(sources, format))));
                let mut identity = Identity::Unverified;
                let mut record = |path: &Path, metadata: sfs::Metadata| {
                    if path == to {
                        identity = Identity::local(&metadata);
                    }
                };
                let ctl = olo_archive::Control::new(self.cancel, &mut progress).on_published(&mut record);
                let result = olo_archive::compress(sources, format, &to, password, &ctl);
                if result.is_ok() {
                    out.created.push(to);
                    out.identities.push(identity);
                }
                result
            }
            _ => sources.iter().try_for_each(|s| {
                let into = dest.map(Path::to_owned).unwrap_or_else(|| s.parent().unwrap_or(Path::new("/")).to_owned());
                // Keep each archive separate. A later one can land at a
                // name that the user has already moved out of the way.
                let mut published = HashMap::new();
                let mut record = |path: &Path, metadata: sfs::Metadata| {
                    published.insert(path.to_owned(), Identity::local(&metadata));
                };
                let ctl = olo_archive::Control::new(self.cancel, &mut progress).on_published(&mut record);
                let (made, result) = match olo_archive::extract(s, &into, password, &ctl) {
                    Ok(made) => (made, Ok(())),
                    Err(olo_archive::Error::Partial { made, error }) => (made, Err(*error)),
                    Err(error) => return Err(error),
                };
                out.identities.extend(made.iter().map(|p| published.remove(p).unwrap_or(Identity::Unverified)));
                out.created.extend(made);
                result
            }),
        };
        match result {
            Ok(()) => Ok(()),
            Err(olo_archive::Error::Cancelled) => Err(cancelled()),
            Err(olo_archive::Error::Password(wrong)) => {
                out.needs_password = Some(wrong);
                Ok(())
            }
            Err(e) => Err(io::Error::other(e.to_string())),
        }
    }

    fn check(&self) -> io::Result<()> {
        if self.cancel.load(Ordering::Relaxed) { Err(cancelled()) } else { Ok(()) }
    }

    /// A Rename stays in one folder. Only this job can ask about an
    /// uncertain entry or a drive without no-replace support. A fresh
    /// worker sees the same paths and checks both names after each answer.
    fn undo_rename(
        &self,
        sources: &[PathBuf],
        to: PathBuf,
        identity: Identity,
        approval: Option<Box<RenameQuestion>>,
        observe: impl Fn(&File) -> io::Result<LocalProof>,
        out: &mut Outcome,
    ) -> io::Result<()> {
        self.check()?;
        let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "Undo Rename needs one item and its original name in the same folder");
        let [from] = sources else { return Err(invalid()) };
        let parent = fs::parent_of(from).ok_or_else(invalid)?;
        let (Some(old_name), Some(new_name)) = (from.file_name(), to.file_name()) else { return Err(invalid()) };
        if from == &to || fs::parent_of(&to).as_ref() != Some(&parent) {
            return Err(invalid());
        }
        let approved = match approval {
            Some(q) if q.from.as_os_str() == from.as_os_str() && q.to.as_os_str() == to.as_os_str() && q.identity == identity => Some(q.observed),
            Some(_) => return Err(invalid()),
            None => None,
        };
        self.p.total_items.store(1, Ordering::Relaxed);
        self.p.counting.store(false, Ordering::Relaxed);
        self.p.set_current(fs::leaf_name(from));
        let question = |observed| Some(Box::new(RenameQuestion { from: from.clone(), to: to.clone(), identity: identity.clone(), observed }));
        let occupied = || io::Error::other(olo_kit::tr!("something else is called “{}” there now", fs::leaf_name(&to)));
        let missing = || io::Error::other(olo_kit::tr!("“{}” isn’t there any more", fs::leaf_name(from)));
        if matches!(identity, Identity::Unverified) {
            out.stale_source = true;
            return Err(crate::undo::source_error(from, false));
        }
        let (before, after, uncertain) = if fs::is_remote(from) || fs::is_remote(&to) {
            let Identity::Remote(original) = &identity else {
                return Err(crate::undo::source_error(from, false));
            };
            let (Some(src), Some(dst)) = (fs::rex_path(from), fs::rex_path(&to)) else { return Err(invalid()) };
            if !src.same_host(&dst) || original.location() != *from {
                return Err(crate::undo::source_error(from, false));
            }
            let observed = match approved {
                Some(Observed::Remote(entry)) => Some(entry),
                None => None,
                _ => return Err(invalid()),
            };
            let stat = |p| crate::rex::rename_source_cancellable(p, Some(original), self.cancel, self.cancel_wake);
            let taken = stat(&dst).map_err(|e| context(e, &to))?.is_some();
            self.check()?;
            let Some(current) = stat(&src).map_err(|e| context(e, from))? else {
                out.stale_source = true;
                return Err(missing());
            };
            let Identity::Remote(found) = &current else { return Err(crate::undo::source_error(from, false)) };
            let status = original.compare_rename(found);
            if status == RenameMatch::Replaced || observed.as_ref().is_some_and(|entry| entry.compare_rename(found) == RenameMatch::Replaced) {
                out.stale_source = true;
                return Err(crate::undo::source_error(from, true));
            }
            if taken {
                return Err(occupied());
            }
            self.check()?;
            if status == RenameMatch::Unavailable || observed.as_ref().is_some_and(|entry| entry != found) {
                return Err(crate::undo::source_error(from, false));
            }
            // A legacy host may check the name and rename in two steps.
            // The same question must cover both risks before sending.
            let uncertain = status == RenameMatch::Ambiguous || found.destination_risk();
            if uncertain && observed.is_none() {
                out.rename_question = question(Observed::Remote(found.clone()));
                return Ok(());
            }
            // A lost reply cannot authorize another attempt. A confirmed
            // move survives Stop even if the final stat was interrupted.
            let risk_accepted = observed.as_ref().is_some_and(|entry| entry.destination_risk());
            let (_, after) = crate::rex::put_back_cancellable(&src, &dst, found, risk_accepted, self.cancel, self.cancel_wake).map_err(|failure| {
                out.stale_source = failure.unconfirmed;
                context(failure.error, from)
            })?;
            (current, after, uncertain)
        } else {
            if !matches!(identity, Identity::Local(_)) {
                return Err(crate::undo::source_error(from, false));
            }
            let mut no_source = |e: io::Error| {
                if e.kind() == io::ErrorKind::NotFound {
                    out.stale_source = true;
                    missing()
                } else {
                    context(e, from)
                }
            };
            let dir = if parent.as_os_str().is_empty() { Path::new(".") } else { &parent };
            let folder = sfs::OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_DIRECTORY).open(dir).map_err(&mut no_source)?;
            let at = by_fd(&folder);
            let taken = match sfs::symlink_metadata(at.join(new_name)) {
                Ok(_) => true,
                Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                Err(e) => return Err(context(e, &to)),
            };
            let held = hold_item(&at.join(old_name)).map_err(no_source)?;
            let current = observe(&held).map_err(|e| context(e, from))?;
            let status = identity.rename_match(&current);
            if status == RenameMatch::Replaced {
                out.stale_source = true;
                return Err(crate::undo::source_error(from, true));
            }
            if status == RenameMatch::Unavailable {
                return Err(crate::undo::source_error(from, false));
            }
            if taken {
                return Err(occupied());
            }
            let changed = || io::Error::other(olo_kit::words::tr("The item or its folder changed. Try renaming it again."));
            // The original file must still have this name. Both open
            // descriptors must agree now, even if the number changed.
            let verify = |proof: &LocalProof, original: &File, now: &LocalProof, named: &File| {
                if !proof.matches(now)
                    || observe(original).ok().as_ref() != Some(now)
                    || sfs::read_link(by_fd(original)).map_err(|_| changed())? != sfs::read_link(by_fd(named)).map_err(|_| changed())?
                {
                    return Err(changed());
                }
                Ok(())
            };
            let consent = match approved {
                Some(Observed::Local { proof, action }) => {
                    if proof.unstable || current.unstable {
                        let LocalConsent::Identity { held: original, fallback: true, .. } = &action else { return Err(changed()) };
                        verify(&proof, original, &current, &held)?;
                    } else {
                        if proof.identity().rename_match(&current) == RenameMatch::Replaced {
                            out.stale_source = true;
                            return Err(crate::undo::source_error(from, true));
                        }
                        if !proof.matches(&current) {
                            return Err(crate::undo::source_error(from, false));
                        }
                    }
                    Some(action)
                }
                Some(_) => return Err(invalid()),
                None => None,
            };
            self.check()?;
            let uncertain = status == RenameMatch::Ambiguous;
            if uncertain && consent.is_none() {
                let action = LocalConsent::Identity { parent: folder, held, fallback: current.unstable };
                out.rename_question = question(Observed::Local { proof: current, action });
                return Ok(());
            }
            let failure = |e: io::Error| match e.kind() {
                io::ErrorKind::AlreadyExists => occupied(),
                io::ErrorKind::Interrupted => e,
                kind => context(io::Error::new(kind, olo_kit::words::of_said(&e.to_string())), from),
            };
            if let Some(LocalConsent::Destination { pending, .. }) = consent {
                pending.confirm().map_err(failure)?;
            } else {
                let (dir, original) = match &consent {
                    Some(LocalConsent::Identity { parent, held, fallback }) => (parent, fallback.then_some(held)),
                    _ => (&folder, None),
                };
                if let fs::RenameAttempt::NeedsConfirmation(pending) = fs::try_rename_open_item(from, &to, &held, Some(dir)).map_err(failure)? {
                    self.check()?;
                    if let Some(original) = original {
                        // The question covered both risks. A failed protected
                        // rename may have taken time. Check the source again
                        // before PendingRename checks the folder and both names.
                        let named = hold_item(&at.join(old_name)).map_err(|_| changed())?;
                        verify(&current, original, &observe(&named).map_err(|_| changed())?, &named)?;
                        self.check()?;
                        pending.confirm().map_err(failure)?;
                    } else {
                        let action = LocalConsent::Destination { pending, uncertain };
                        out.rename_question = question(Observed::Local { proof: current, action });
                        return Ok(());
                    }
                }
            }
            let after = observe(&held).map_or(Identity::Unverified, |item| item.identity());
            if current.unstable
                && parent == crate::desktop::desktop_dir()
                && let Ok(meta) = held.metadata()
                && meta.is_file()
                && after.matches_local(&meta) == Some(true)
            {
                out.renamed_fuse = Some(fs::FuseFile::after_rename(meta));
            }
            (current.identity(), after, uncertain)
        };
        out.previous.push(before);
        out.identities.push(after);
        out.rename_uncertain = uncertain;
        out.moved.push((from.clone(), to.clone()));
        out.created.push(to);
        self.p.done_items.store(1, Ordering::Relaxed);
        self.check()
    }

    fn run(&self, kind: Kind, sources: &[PathBuf], dest: Option<&Path>, targets: &Targets, tracked: Option<&Tracked>, out: &mut Outcome) -> io::Result<()> {
        let (targets, receipts, expected) = match targets {
            Targets::Emptying(before) if kind == Kind::EmptyTrash && sources.is_empty() && dest.is_none() => {
                let trash = fs::trash_dir();
                let files = trash.join("files");
                let mut stayed = None;
                let mut survivors = Survivors { before: Some(before), ..Default::default() };
                let result = self.empty_noting(&trash, &mut stayed, |name| out.removed_from_trash(&files.join(name), before), &mut survivors);
                out.returned_trash = survivors.returned;
                out.stayed = stayed;
                return result;
            }
            Targets::Undo { paths, identities } if identities.len() == sources.len() && ((kind == Kind::PutBack && paths.len() == sources.len()) || (kind == Kind::Trash && paths.is_empty())) => {
                (paths.as_slice(), None, Some(identities.as_slice()))
            }
            Targets::Trashed(items) if kind == Kind::Restore => (&[][..], Some(items.as_slice()), None),
            Targets::Paths(paths) if !matches!(kind, Kind::PutBack | Kind::Compress(_) | Kind::Extract) => (paths.as_slice(), None, None),
            _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, "Undo needs one identity per source and one original path per move")),
        };
        let created = &mut out.created;
        let moved = &mut out.moved;
        let any_remote = sources.iter().any(|s| fs::is_remote(s)) || dest.is_some_and(fs::is_remote) || targets.iter().any(|t| fs::is_remote(t));
        if any_remote || kind == Kind::Delete {
            return self.run_remote(kind, sources, dest, targets, expected, out);
        }
        match kind {
            Kind::Copy | Kind::Duplicate => {
                for s in sources {
                    self.measure(s)?;
                }
                self.p.counting.store(false, Ordering::Relaxed);
                for s in sources {
                    let dir = match dest {
                        Some(d) => d.to_owned(),
                        None => s.parent().unwrap_or(Path::new("/")).to_owned(),
                    };
                    let target = fs::copy_target(s, &dir);
                    let item = self.copy_as(s, &target, true, true, None)?;
                    out.identities.push(item);
                    created.push(target);
                }
            }
            Kind::Move => {
                let dir = dest.ok_or_else(|| io::Error::other("no destination"))?;
                self.measure_moves(sources.iter().map(|s| (s.as_path(), dir.to_path_buf())), expected)?;
                for s in sources {
                    self.check()?;
                    self.p.set_current(fs::leaf_name(s));
                    // (Into the folder it is in already — Cut, then Paste
                    // where it was: nothing to do, and no step for Undo. Its
                    // own name counted as taken, so it was renamed "shots 2"
                    // with no word: QA 025.)
                    if s.parent().is_some_and(|here| same_folder(here, dir)) {
                        self.p.done_items.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    let mut mover = Moving::new(self, s, dir).tracking(tracked, s);
                    let went = fs::move_into_free(dir, s.file_name().unwrap_or_default(), s, |_, to| mover.to(to)).map_err(|e| context(e, s));
                    let target = moved_or(went, &mut mover, s, &mut out.stayed)?;
                    mover.record_children(&target, &mut out.descendants);
                    out.identities.push(mover.published_identity());
                    out.previous.push(mover.previous);
                    moved.push((s.clone(), target.clone()));
                    created.push(target);
                    self.p.done_items.fetch_add(1, Ordering::Relaxed);
                }
            }
            Kind::PutBack => {
                self.measure_moves(sources.iter().zip(targets).map(|(s, target)| (s.as_path(), standing(target.parent().unwrap_or(Path::new("/"))))), expected)?;
                for ((s, target), prior) in sources.iter().zip(targets).zip(expected.expect("one identity per Undo source")) {
                    self.check()?;
                    self.p.set_current(fs::leaf_name(s));
                    let name = |p: &Path| p.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    let dir = target.parent().unwrap_or(Path::new("/"));
                    let mut mover = Moving::new(self, s, dir).tracking(tracked, s);
                    mover.guard(prior, &mut out.stale_source)?;
                    if sfs::symlink_metadata(target).is_ok() {
                        return Err(io::Error::other(olo_kit::tr!("something else is called “{}” there now", name(target))));
                    }
                    // Its folder may have gone meanwhile: made again.
                    sfs::create_dir_all(dir).map_err(|e| context(e, dir))?;
                    let went = mover.to(target).map(|()| target.clone()).map_err(|m| match m {
                        fs::Moved::Nowhere(e) if mover.stale => e,
                        fs::Moved::Nowhere(e) if e.raw_os_error() == Some(libc::EEXIST) => io::Error::other(olo_kit::tr!("something else is called “{}” there now", name(target))),
                        fs::Moved::Nowhere(e) | fs::Moved::There(e) => context(e, s),
                    });
                    out.stale_source = mover.stale;
                    moved_or(went, &mut mover, s, &mut out.stayed)?;
                    mover.record_children(target, &mut out.descendants);
                    out.identities.push(mover.published_identity());
                    out.previous.push(mover.previous);
                    moved.push((s.clone(), target.clone()));
                    created.push(target.clone());
                    self.p.done_items.fetch_add(1, Ordering::Relaxed);
                }
            }
            Kind::Trash | Kind::RequestedTrash => {
                let trash = fs::trash_dir();
                let checked = (kind == Kind::RequestedTrash).then(|| trash_sources(sources, &trash, &fs::home())).transpose()?;
                let items = sources.iter().enumerate().map(|(i, p)| checked.as_ref().map_or((p, p), |items| (&items[i].at, &items[i].origin)));
                let into = standing(&trash);
                self.measure_moves(items.clone().map(|(s, _)| (s.as_path(), into.clone())), expected)?;
                for (i, (s, origin)) in items.enumerate() {
                    self.check()?;
                    self.p.set_current(fs::leaf_name(origin));
                    // (A copy across volumes is staged in the Trash's own folder,
                    // out of `files` and `info`. An Empty Trash waits for both, as
                    // for any move there: BUG-22.)
                    let mut mover = Moving::new(self, s, &trash).tracking(tracked, origin);
                    if let Some(prior) = expected {
                        mover.guard(&prior[i], &mut out.stale_source)?;
                    }
                    let receipt = olo_files::trash::move_to_trash_recorded(&trash, s, origin, || self.check(), |_, to| mover.publish_to_trash(to)).map_err(|e| {
                        mover.report_cleanup(&mut out.stayed);
                        if mover.stale {
                            out.stale_source = true;
                            return e;
                        }
                        // If publication succeeded but the record changed,
                        // the error about Undo must not hide a partial move.
                        if let Some((at, why)) = mover.left.take() {
                            let partial = olo_kit::tr!(
                                "“{}” was copied to “{}”, but what it came from, “{}”, couldn’t all be removed: {}",
                                fs::leaf_name(origin),
                                at.display(),
                                origin.display(),
                                why.sentence()
                            );
                            io::Error::other(format!("{partial}\n\n{e}"))
                        } else {
                            context(e, origin)
                        }
                    })?;
                    let target = moved_or(Ok(receipt.at.clone()), &mut mover, origin, &mut out.stayed)?;
                    mover.record_children(&target, &mut out.descendants);
                    out.previous.push(mover.previous);
                    moved.push((origin.clone(), target));
                    out.trashed.push(receipt);
                    self.p.done_items.fetch_add(1, Ordering::Relaxed);
                }
            }
            Kind::Restore => {
                if let Some(items) = receipts {
                    if items.iter().map(|r| &r.at).ne(sources) {
                        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Undo needs one receipt per Trash item"));
                    }
                    self.measure_moves(items.iter().map(|r| (r.at.as_path(), r.origin.parent().map(standing).unwrap_or_else(|| r.at.clone()))), expected)?;
                } else {
                    self.measure_moves(
                        sources.iter().map(|s| (s.as_path(), fs::trash_origin(s).ok().and_then(|(origin, _)| origin.parent().map(standing)).unwrap_or_else(|| s.to_path_buf()))),
                        expected,
                    )?;
                }
                for (i, s) in sources.iter().enumerate() {
                    self.check()?;
                    self.p.set_current(fs::leaf_name(s));
                    // Hold the claim through publication and removal of the record.
                    // No destination folder is made for a stale Undo.
                    let claim = if let Some(items) = receipts {
                        let Some(claim) = items[i].claim()? else {
                            out.stale_trash = true;
                            return Err(io::Error::other(olo_kit::tr!("“{}” isn’t in the Trash any more", fs::leaf_name(&items[i].origin))));
                        };
                        claim
                    } else {
                        if sfs::symlink_metadata(s).is_err() {
                            return Err(io::Error::other(olo_kit::tr!("“{}” isn’t in the Trash any more", s.file_name().unwrap_or_default().to_string_lossy())));
                        }
                        fs::claim(s)?
                    };
                    let origin = claim.origin().to_owned();
                    let dir = origin.parent().ok_or_else(|| io::Error::other("no folder to restore into"))?;
                    // Its folder may have gone too; something new in its
                    // place keeps its name and this one gets a number.
                    sfs::create_dir_all(dir).map_err(|e| context(e, dir))?;
                    let mut mover = Moving::new(self, s, dir).tracking(tracked, s);
                    let went = fs::move_into_free(dir, origin.file_name().unwrap_or_default(), s, |_, to| mover.to(to)).map_err(|e| context(e, s));
                    let target = moved_or(went, &mut mover, s, &mut out.stayed)?;
                    mover.record_children(&target, &mut out.descendants);
                    out.identities.push(mover.published_identity());
                    claim.done();
                    moved.push((s.clone(), target.clone()));
                    created.push(target);
                    self.p.done_items.fetch_add(1, Ordering::Relaxed);
                }
            }
            // (Run by `archive` or `run_remote`.)
            Kind::Compress(_) | Kind::Extract | Kind::Delete => {}
            Kind::EmptyTrash => self.empty_trash_at(&fs::trash_dir(), &mut out.stayed)?,
        }
        Ok(())
    }

    /// Add `p`'s bytes and items to the totals.
    fn measure(&self, p: &Path) -> io::Result<()> {
        self.check()?;
        let md = sfs::symlink_metadata(p).map_err(|e| context(e, p))?;
        self.p.total_items.fetch_add(1, Ordering::Relaxed);
        if md.is_dir() {
            for e in sfs::read_dir(p).map_err(|e| context(e, p))?.flatten() {
                self.measure(&e.path())?;
            }
        } else if md.is_file() {
            self.p.total_bytes.fetch_add(md.len(), Ordering::Relaxed);
        }
        Ok(())
    }

    /// The bytes a move of `p` will copy, added to the job's total before
    /// anything moves (a Stop ends it; what can't be read is met by the
    /// copy itself). Its items aren't counted: a move counts what was
    /// chosen.
    fn measure_bytes(&self, p: &Path) -> io::Result<()> {
        self.check()?;
        let Ok(md) = sfs::symlink_metadata(p) else { return Ok(()) };
        if md.is_dir() {
            if let Ok(entries) = sfs::read_dir(p) {
                for e in entries.flatten() {
                    self.measure_bytes(&e.path())?;
                }
            }
        } else if md.is_file() {
            self.p.total_bytes.fetch_add(md.len(), Ordering::Relaxed);
        }
        Ok(())
    }

    /// A move's totals, known before it starts: the items as chosen, and
    /// the bytes of each one that goes to another file system (`moves`:
    /// each source and the folder it goes into), measured once here. (Each
    /// was measured as its own copy began, and counted every file in it as
    /// an item: "Moving 2 items" read "3 of 4 items", and the bar filled,
    /// then fell back as the next one's bytes arrived — QA 019.)
    fn measure_moves<'m>(&self, moves: impl Iterator<Item = (&'m Path, PathBuf)>, expected: Option<&[Identity]>) -> io::Result<()> {
        let mut items = 0;
        for (i, (from, into)) in moves.enumerate() {
            self.check()?;
            items += 1;
            // Leave any refusal for the worker's turn at this item. An
            // earlier item may still be moved or need another attempt.
            if let (Ok(item), Ok(dir)) = (sfs::symlink_metadata(from), sfs::metadata(&into))
                && item.dev() != dir.dev()
                && expected.is_none_or(|ids| ids[i].matches_local(&item) == Some(true))
            {
                self.measure_bytes(from)?;
            }
        }
        self.p.total_items.store(items, Ordering::Relaxed);
        self.p.counting.store(false, Ordering::Relaxed);
        Ok(())
    }

    fn count_items(&self, p: &Path) -> io::Result<()> {
        self.check()?;
        self.p.total_items.fetch_add(1, Ordering::Relaxed);
        if sfs::symlink_metadata(p)?.is_dir() {
            // Keep counting the directory we opened. If someone
            // substituted a link, don't count anything through it.
            let folder = open_dir(p)?;
            for e in sfs::read_dir(by_fd(&folder))? {
                self.count_items(&e?.path())?;
            }
        }
        Ok(())
    }

    /// Only the root of each copy goes into history. A move counts the
    /// chosen items itself, while a copy counts each entry it visits.
    fn copy_as(&self, from: &Path, to: &Path, items: bool, root: bool, mut children: Option<&mut CopiedChildren<'_>>) -> io::Result<Identity> {
        self.check()?;
        self.p.set_current(fs::leaf_name(from));
        let md = sfs::symlink_metadata(from).map_err(|e| context(e, from))?;
        let tracked = children.as_deref().and_then(|c| c.relative(from, &md));
        let record = root || tracked.is_some();
        let mut identity = Identity::Unverified;
        let r = if md.file_type().is_symlink() {
            std::os::unix::fs::symlink(sfs::read_link(from)?, to)
        } else if md.is_dir() {
            sfs::create_dir(to).map_err(|e| context(e, to))?;
            // Keep the new folder through the walk. Its name could have
            // changed by the time its last child is copied.
            let held = record.then(|| open_dir(to)).transpose().map_err(|e| context(e, to))?;
            let at = held.as_ref().map(by_fd);
            let folder = at.as_deref().unwrap_or(to);
            for entry in sfs::read_dir(from).map_err(|e| context(e, from))? {
                let e = entry.map_err(|err| context(err, from))?;
                self.copy_as(&e.path(), &folder.join(e.file_name()), items, false, children.as_deref_mut())?;
            }
            let set = sfs::set_permissions(folder, md.permissions());
            if let Some(file) = held {
                identity = file.metadata().map_or(Identity::Unverified, |m| Identity::local(&m));
            }
            set
        } else if md.is_file() {
            olo_files::copy::copy_file_recorded(from, to, &md, self.p, self.cancel).map(|published| {
                if record {
                    identity = Identity::local(&published);
                }
            })
        } else if std::os::unix::fs::FileTypeExt::is_fifo(&md.file_type()) {
            // (A named pipe is made again, never opened: opened for
            // reading it waits for a writer that may never come, and no
            // Stop could wake the copy — BUG-23.)
            use std::os::unix::{ffi::OsStrExt as _, fs::PermissionsExt as _};
            let name = std::ffi::CString::new(to.as_os_str().as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a name that can’t be given to the kernel"))?;
            // SAFETY: `name` is NUL-terminated and outlives the call.
            if unsafe { libc::mkfifo(name.as_ptr(), md.permissions().mode() & 0o7777) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
        } else {
            // (A socket or a device: nothing a copy can make again, and
            // nothing to open.)
            Err(io::Error::other(olo_kit::tr!("it is a socket or a device, which can’t be copied")))
        };
        if items {
            self.p.done_items.fetch_add(1, Ordering::Relaxed);
        }
        r.map_err(|e| context(e, from))?;
        // Creating a link or pipe returns no descriptor. Read the new
        // entry itself immediately, without opening a pipe or following a link.
        if record
            && !md.is_file()
            && !md.is_dir()
            && let Ok(published) = sfs::symlink_metadata(to)
            && published.file_type() == md.file_type()
        {
            identity = Identity::local(&published);
        }
        if let (Some(children), Some(relative)) = (children, tracked)
            && matches!(identity, Identity::Local(_))
        {
            children.copied.push((relative, Identity::local(&md), identity.clone()));
        }
        Ok(identity)
    }

    /// Delete `p` (recursively), counting items as it goes.
    /// `p` removed (a folder through the permission-aware walk, which makes
    /// the person's own folders writable as it goes, as Finder and Files do,
    /// and never follows a link). `gone` counts the entries removed, so an
    /// item that stopped part way is known to have lost some of what was in
    /// it.
    fn remove(&self, p: &Path, gone: &mut u64) -> io::Result<()> {
        self.check()?;
        self.p.set_current(fs::leaf_name(p));
        let md = sfs::symlink_metadata(p)?;
        if md.is_dir() {
            self.p.done_items.fetch_add(1, Ordering::Relaxed);
            // (What it removed, on the way out as on the way through: a
            // folder that fails part way still says what went. And each
            // folder's own mode, kept in its stage before the walk changes
            // it: a walk that never finishes — Tracker killed, the power
            // gone — leaves what puts it back, `restore_modes`.)
            let journal = mode_journal(p);
            remove_tree_noting(
                p,
                &mut |q| {
                    self.p.set_current(fs::leaf_name(q));
                    self.p.done_items.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                },
                &mut || self.check(),
                gone,
                &mut |folder, own| {
                    if let Some((journal, root)) = &journal {
                        note_mode(journal, root, folder, own)?;
                    }
                    Ok(())
                },
            )
        } else {
            sfs::remove_file(p)?;
            *gone += 1;
            self.p.done_items.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    /// Empty the Trash at `trash` (the person's own, or a test's): at once,
    /// as far as anyone looking can tell, its files and info are swapped for
    /// empty folders (one atomic rename each), so its icon and any Trash
    /// window change now; what was in them is deleted where it went, with
    /// progress. Cancelled or failed, what's left goes back. What can't be
    /// removed stays in the Trash with its record, and is said (returned
    /// here, for an alert); what can't even be put back stays in the stage
    /// it was moved to, named with where it is.
    fn empty_trash_at(&self, trash: &Path, warning: &mut Option<Leftovers>) -> io::Result<()> {
        self.empty_noting(trash, warning, |_| {}, &mut Survivors::default())
    }

    fn empty_noting(&self, trash: &Path, warning: &mut Option<Leftovers>, mut removed: impl FnMut(&OsStr), survivors: &mut Survivors<'_>) -> io::Result<()> {
        if !olo_kit::tracker::can_empty_trash() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.empty_with_history(
            trash,
            &mut |path, gone| {
                self.remove(path, gone)?;
                if let Some(name) = path.file_name() {
                    removed(name);
                }
                Ok(())
            },
            &mut exchange,
            warning,
            survivors,
        )
    }

    #[cfg(test)]
    /// `empty_trash_at`, its removal given (`remove` is the Worker's in
    /// life, and a test's to fail one item where it wants to): how many
    /// entries it removed, so an item that stopped part way is said so.
    fn empty_trash_at_with(&self, trash: &Path, remove: &mut dyn FnMut(&Path, &mut u64) -> io::Result<()>, warning: &mut Option<Leftovers>) -> io::Result<()> {
        self.empty_trash_swapping(trash, remove, &mut exchange, warning)
    }

    /// `empty_trash_at_with`, the swap of two folders given too (`exchange`
    /// in life; a test's, for a file system that can't, or with something
    /// happening between the two).
    #[cfg(test)]
    fn empty_trash_swapping(
        &self,
        trash: &Path,
        remove: &mut dyn FnMut(&Path, &mut u64) -> io::Result<()>,
        swap: &mut dyn FnMut(&Path, &Path) -> io::Result<()>,
        warning: &mut Option<Leftovers>,
    ) -> io::Result<()> {
        self.empty_with_history(trash, remove, swap, warning, &mut Survivors::default())
    }

    fn empty_with_history(
        &self,
        trash: &Path,
        remove: &mut dyn FnMut(&Path, &mut u64) -> io::Result<()>,
        swap: &mut dyn FnMut(&Path, &Path) -> io::Result<()>,
        warning: &mut Option<Leftovers>,
        survivors: &mut Survivors<'_>,
    ) -> io::Result<()> {
        let (files, info) = (trash.join("files"), trash.join("info"));
        real_folders(&files, &info)?;
        sfs::create_dir_all(&files)?;
        sfs::create_dir_all(&info)?;
        // (What it was asked for, before anything is waited for: what comes to
        // the Trash meanwhile isn't of that.)
        let began = self.there_now(&files)?;
        // (One emptying of a Trash at a time: a second waits its turn, and a
        // stage nobody holds the turn over is one cut short, `recover_trash`.)
        let turn = trash_turn(trash, &mut || self.check())?;
        // (And no program is putting an item in these two folders, or taking
        // one out, as they go: a host's daemon does that from the folders it
        // opened. Waited for before the stage is made: a Stop leaves none.)
        let held = hold_folders(&*turn, Folders::Change, &mut || self.check())?;
        let mut stages = trash_stages(trash)?;
        let mut unrecovered = Unrecovered::default();
        let protected = protected_records(&stages, &files, &info, &mut unrecovered);
        if !unrecovered.is_empty() {
            *warning = leftovers(&[], &unrecovered);
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        let sources = SwapSources { files: EntryIdentity::at(&files)?, info: EntryIdentity::at(&info)? };
        let mut stayed_in_trash = Vec::new();
        let mut stayed = Vec::new();
        let (goes, all_go) = self.as_they_were(&files, &began, &mut stayed_in_trash)?;
        let stage = fs::unique(trash, EMPTYING);
        // An empty stage retired above may have freed this name.
        stages.retain(|previous| previous != &stage);
        let (old_files, old_info) = (stage.join("files"), stage.join("info"));
        sfs::create_dir_all(&old_files)?;
        sfs::create_dir_all(&old_info)?;
        let since = std::time::SystemTime::now();
        let mut journal = init_stage_journal(&stage, std::iter::once(StageEntry::SwapSources(sources)).chain(protected.iter().map(|(name, identity)| StageEntry::Protected(name.clone(), *identity))))?;
        // Both swapped, or neither: with one of them alone the items and
        // their records would be of different emptyings. Only where all that
        // is there goes: what came or changed since, and its record, aren't
        // moved at all, for being moved out and back is a change to each, and
        // Undo of a Move to Trash finds the item by when it last changed.
        // (The folders that come in are held first: a program that opens them
        // waits as it does for the others.)
        let held_next = if all_go { File::open(&stage).and_then(|stage| hold_folders(&stage, Folders::Change, &mut || self.check())).ok() } else { None };
        let swapped = match held_next.is_some().then(|| swap(&files, &old_files)) {
            Some(Ok(())) => match swap(&info, &old_info) {
                Ok(()) => true,
                // (Swapped back; where even that fails nothing is emptied:
                // the stage is left as an emptying cut short, and what is
                // in it comes back to its records, `recover_trash`.)
                Err(e) => {
                    swap(&files, &old_files).map_err(|_| e)?;
                    false
                }
            },
            _ => false,
        };
        let mut contents = StageContents { protected, ..Default::default() };
        let mut restored = BTreeSet::new();
        let mut back = Vec::new();
        let mut blocked = BTreeSet::new();
        let mut claims = MissingClaims::default();
        let mut current_observed = Unrecovered::default();
        let (goes, staging) = if swapped {
            // The synced directory identities establish the completed
            // swap during recovery without another journal write.
            contents.swapped = true;
            // (What was put in the Trash between the two swaps has its item
            // in the Trash and its record in the stage: given back now. What a
            // program that doesn't wait put there since the look is in it.)
            return_records(&old_files, &old_info, &files, &info, since, &contents, &restored);
            let goes = self.as_they_were(&old_files, &began, &mut stayed).map(|(goes, _)| goes);
            // (Every other item in the stage goes back with its record, before one
            // is removed, and while no daemon can take its name; all of them on a
            // Stop. One that can't stays in the stage.)
            let (early_back, early_kept) =
                put_back_but(goes.as_ref().unwrap_or(&BTreeSet::new()), &stage, &files, &info, &mut contents, &blocked, &mut claims, RestorePass::All, &Ok(Vec::new()), survivors);
            restored.extend(early_back.iter().map(|(_, name)| name.clone()));
            back.extend(early_back);
            for (folder, error) in early_kept.unreadable {
                current_observed.unreadable.entry(folder).or_insert(error);
            }
            match goes {
                Ok(goes) => (goes, Ok(())),
                Err(err) => (BTreeSet::new(), Err(err)),
            }
        } else {
            // Something stays, or a file system that can't swap two folders:
            // each item it was asked for moved into the stage with its record,
            // one by one, and emptied there as any other. (Emptied where they
            // stood, an item restored meanwhile went on being emptied at home:
            // the walk holds its folder, wherever it is moved to.)
            if let Err(error) = journal_entry(&mut journal, &StageEntry::NoSwap) {
                drop((held, held_next));
                retire_empty_stage(&stage);
                return Err(error);
            }
            let (entries, moved, result) = move_each(trash, &stage, &goes, &began, &mut stayed_in_trash, &mut stayed, &mut journal, &contents.protected, &mut || self.check(), survivors);
            contents.staged = Some(entries);
            (moved, result)
        };
        drop((held, held_next));
        // (What an emptying cut short left — a Stop, a crash, an item that
        // couldn't go back — is only ever put back into the Trash, never
        // emptied: this emptying deletes what it swapped out itself, what
        // the person saw when they confirmed, and nothing else. What still
        // can't be put back stays in its stage, untouched.)
        // (What couldn't be put back, by name, and the folder it is in.)
        collect_missing_claims(&stage, &contents, &mut claims, &mut current_observed);
        if staging.is_ok() {
            unrecovered.extend(recover_stages(&stages, &files, &info, &mut blocked, &mut restored, &mut claims, Some((&stage, &contents))).1);
        } else {
            for previous in &stages {
                match read_stage_contents(previous) {
                    Ok(contents) => {
                        blocked.extend(blocked_protected_records(previous, &contents));
                        collect_missing_claims(previous, &contents, &mut claims, &mut unrecovered);
                    }
                    Err(error) => keep_unverified_stage(previous, error, &mut unrecovered, &mut blocked, &mut claims),
                }
            }
        }
        claims.note_unreadable_folders(&unrecovered);
        // (This emptying's own stage: emptied, and what stayed goes back
        // with its record, its folders' own modes looked to once more.)
        let mut checked_remove = |path: &Path, gone: &mut u64| {
            let result = remove(path, gone);
            // A deep deletion need not change its top folder's timestamps.
            if result.is_err()
                && *gone != 0
                && let Some(name) = path.file_name()
                && survivors.before.is_some_and(|before| before.contains_key(&files.join(name)))
            {
                survivors.partial.insert(name.to_owned());
            }
            result
        };
        let emptied = staging.and_then(|()| self.empty_in(&goes, &old_files, &old_info, &mut checked_remove, &mut stayed, &contents));
        let mut restored_modes = Restored::default();
        let unshut = restore_modes(&stage, &files, &contents, &mut restored_modes);
        let (left, mut kept) = put_back_but(&BTreeSet::new(), &stage, &files, &info, &mut contents, &blocked, &mut claims, RestorePass::All, &unshut, survivors);
        restored.extend(left.iter().map(|(_, name)| name.clone()));
        back.extend(left);
        if kept.unreadable.is_empty() {
            if swapped {
                return_records(&old_files, &old_info, &files, &info, since, &contents, &restored);
            }
            sweep_orphan_records(&stage, &files, &info, &contents, &restored, &mut kept);
            close_stage(&stage, &files, &contents, unshut, restored_modes);
        }
        current_observed.extend(kept);
        current_observed.drop_missing_folders();
        // (What stayed is said under the name it has in the Trash now; what
        // isn't in the Trash — it couldn't be put back — isn't counted as
        // there, and is named with where it is.)
        stayed.retain_mut(|s| match back.iter().find(|(was, _)| was == &s.name) {
            Some((_, now)) => {
                s.name = now.clone();
                true
            }
            None => false,
        });
        stayed.extend(stayed_in_trash);
        unrecovered.extend(current_observed);
        *warning = leftovers(&stayed, &unrecovered);
        emptied
    }

    /// What is in the Trash's `files` now, for [`Self::as_they_were`]. A Stop ends it.
    fn there_now(&self, files: &Path) -> io::Result<Began> {
        let mut there = Began::new();
        for e in sfs::read_dir(files)? {
            self.check()?;
            let e = e?;
            let is = as_it_is(&e.path());
            if !is.as_ref().is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
                there.insert(e.file_name(), is);
            }
        }
        Ok(there)
    }

    /// The items in `files` (the Trash's, or a stage's that has all that was in
    /// it) that are as they were when the emptying `began`: those it removes, and
    /// whether they are all there is. Any other came to the Trash since, or was
    /// changed in it. One that can't be looked at, now or then, can be either: it
    /// has `stayed`, and why is said. A Stop ends it.
    fn as_they_were(&self, files: &Path, began: &Began, stayed: &mut Vec<Stayed>) -> io::Result<(BTreeSet<OsString>, bool)> {
        let (mut goes, mut all_go) = (BTreeSet::new(), true);
        for e in sfs::read_dir(files)? {
            self.check()?;
            let name = e?.file_name();
            match (began.get(&name), as_it_is(&files.join(&name))) {
                (_, Err(e)) if e.kind() == io::ErrorKind::NotFound => continue,
                (Some(Ok(was)), Ok(is)) if *was == is => {
                    goes.insert(name);
                    continue;
                }
                (Some(Err(e)), _) => stayed.push(Stayed { name, why: Why::of(e), partial: false }),
                (Some(_), Err(e)) => stayed.push(Stayed { name, why: Why::of(&e), partial: false }),
                _ => {}
            }
            all_go = false;
        }
        Ok((goes, all_go))
    }

    /// Delete the items `goes` of a stage's `files`, and the `info` records of
    /// what went; what can't be removed is left, with why, and said (`remove`
    /// is the removal: the Worker's, which makes the person's own folders
    /// writable, or a test's; what it removed says whether some of an item
    /// went before it stopped).
    fn empty_in(&self, goes: &BTreeSet<OsString>, files: &Path, info: &Path, remove: &mut dyn FnMut(&Path, &mut u64) -> io::Result<()>, stayed: &mut Vec<Stayed>, contents: &StageContents) -> io::Result<()> {
        let mut items = Vec::new();
        for name in goes {
            let path = files.join(name);
            if contents.can_remove(&path, info) {
                items.push(path);
            }
        }
        for i in &items {
            // (Its count is the progress's, not a reason to stop — but a
            // Stop is, and so is a folder that can't be read.)
            match self.count_items(i) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(e),
                Err(_) => {
                    self.p.total_items.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        self.p.counting.store(false, Ordering::Relaxed);
        for i in &items {
            if !contents.can_remove(i, info) {
                continue;
            }
            let mut gone = 0;
            match remove(i, &mut gone) {
                Ok(()) => {
                    if let Some(name) = i.file_name() {
                        let record = info.join(record_name(name));
                        // (A record that can't go with its item is left: the
                        // stage is kept, and the next emptying takes it up.)
                        if contents.owns_record(name, &record) {
                            let _ = sfs::remove_file(record);
                        }
                    }
                }
                Err(e) => {
                    // (A Stop ends the emptying, and what's left goes back;
                    // an item that can't go is left in the Trash, and said
                    // once — with whether some of it went first.)
                    if self.cancel.load(Ordering::Relaxed) {
                        return Err(e);
                    }
                    stayed.push(Stayed { name: i.file_name().unwrap_or_default().to_os_string(), why: Why::of(&e), partial: gone > 0 });
                }
            }
        }
        Ok(())
    }

    /// Measuring and checking a transfer can wait on a disconnected host.
    /// Keep Stop distinct from a failure returned as text by the browser.
    fn transfer_stat(&self, path: &fs::RexPath) -> io::Result<crate::rex::StatResult> {
        let result = crate::rex::stat_cancellable(path, self.cancel, Some(self.cancel_wake));
        self.check()?;
        result.map_err(io::Error::other)
    }

    /// Operations where any source or destination is a `rex://HOST/PATH` URI
    /// (same-host rename/copy/delete via `olo-rex-link fs`, cross-host and
    /// desktop↔host transfers via `olo-rex-sync` with progress and Stop).
    fn run_remote(&self, kind: Kind, sources: &[PathBuf], dest: Option<&Path>, targets: &[PathBuf], expected: Option<&[Identity]>, out: &mut Outcome) -> io::Result<()> {
        // Refuse the whole drop before copying any earlier file or downloading a Rex source.
        self.check()?;
        let mut paths = sources.iter().chain(targets).map(PathBuf::as_path).chain(dest);
        if paths.any(|path| path.to_str().is_some_and(|s| s.starts_with(fs::ARMADA_SCHEME))) {
            return Err(io::Error::other(olo_folder_view::remote::armada_address_error()));
        }
        let created = &mut out.created;
        let moved = &mut out.moved;
        match kind {
            Kind::Delete => {
                self.p.total_items.store(sources.len() as u64, Ordering::Relaxed);
                self.p.counting.store(false, Ordering::Relaxed);
                for s in sources {
                    self.check()?;
                    self.p.set_current(fs::leaf_name(s));
                    let rp = fs::rex_path(s).ok_or_else(|| io::Error::other("not a remote path"))?;
                    crate::rex::remove(&rp).map_err(|e| context(io::Error::other(e), s))?;
                    self.p.done_items.fetch_add(1, Ordering::Relaxed);
                }
            }
            Kind::PutBack => {
                self.p.total_items.store(sources.len() as u64, Ordering::Relaxed);
                self.p.counting.store(false, Ordering::Relaxed);
                let expected = expected.expect("one identity per Undo source");
                for ((s, target), prior) in sources.iter().zip(targets).zip(expected) {
                    self.check()?;
                    self.p.set_current(fs::leaf_name(s));
                    let (Some(sr), Some(tr)) = (fs::rex_path(s), fs::rex_path(target)) else {
                        return Err(io::Error::other("can’t undo across local and remote paths"));
                    };
                    let Identity::Remote(original) = prior else {
                        out.stale_source = matches!(prior, Identity::Unverified);
                        return Err(crate::undo::source_error(s, false));
                    };
                    if !sr.same_host(&tr) {
                        return Err(crate::undo::source_error(s, false));
                    }
                    // Check the original name first. The last request before renaming
                    // must check the source, including the link itself for a symlink.
                    let occupied = crate::rex::rename_source_cancellable(&tr, Some(original), self.cancel, self.cancel_wake).map_err(|e| context(e, target))?.is_some();
                    self.check()?;
                    let Some(checked) = crate::rex::rename_source_cancellable(&sr, Some(original), self.cancel, self.cancel_wake).map_err(|e| context(e, s))? else {
                        out.stale_source = true;
                        return Err(io::Error::other(olo_kit::tr!("“{}” isn’t there any more", fs::leaf_name(s))));
                    };
                    let Identity::Remote(found) = &checked else {
                        return Err(crate::undo::source_error(s, false));
                    };
                    match original.matches_entry(found) {
                        Some(true) => {}
                        Some(false) => {
                            // A changed timestamp alone cannot prove which item is here.
                            out.stale_source = true;
                            return Err(crate::undo::source_error(s, !original.same_inode(found)));
                        }
                        None => return Err(crate::undo::source_error(s, false)),
                    }
                    if occupied {
                        return Err(io::Error::other(olo_kit::tr!("something else is called “{}” there now", fs::leaf_name(target))));
                    }
                    self.check()?;
                    let (back, identity) = crate::rex::move_recorded_cancellable(&sr, &tr, false, Some(found), self.cancel, self.cancel_wake).map_err(|e| context(e, s))?;
                    out.previous.push(checked);
                    out.identities.push(identity);
                    let back_pb = back.to_path_buf();
                    moved.push((s.clone(), back_pb.clone()));
                    created.push(back_pb);
                    self.p.done_items.fetch_add(1, Ordering::Relaxed);
                    // Stop may have interrupted only the final lookup.
                    // Keep the confirmed move and any Undo evidence.
                    self.check()?;
                }
            }
            Kind::Copy | Kind::Duplicate => {
                self.p.total_items.store(sources.len() as u64, Ordering::Relaxed);
                for s in sources {
                    self.check()?;
                    if !fs::is_remote(s) {
                        self.measure_bytes(s)?;
                    } else if let Some(rp) = fs::rex_path(s)
                        && let Ok(st) = self.transfer_stat(&rp)
                        && let Some(e) = st.entry
                    {
                        self.p.total_bytes.fetch_add(e.size, Ordering::Relaxed);
                    }
                }
                self.p.counting.store(false, Ordering::Relaxed);
                for s in sources {
                    self.check()?;
                    self.p.set_current(fs::leaf_name(s));
                    let dir = match dest {
                        Some(d) => d.to_owned(),
                        None => fs::parent_of(s).ok_or_else(|| io::Error::other("no destination folder"))?,
                    };
                    let copied = self.copy_any_checked(s, &dir, false, &mut out.stayed).map_err(|e| context(e, s))?;
                    out.identities.push(copied.identity);
                    created.push(copied.made);
                    self.p.done_items.fetch_add(1, Ordering::Relaxed);
                }
            }
            Kind::Move => {
                let dir = dest.ok_or_else(|| io::Error::other("no destination"))?;
                self.p.total_items.store(sources.len() as u64, Ordering::Relaxed);
                for s in sources {
                    self.check()?;
                    if !fs::is_remote(s) {
                        if fs::is_remote(dir) || crosses(s, dir) {
                            self.measure_bytes(s)?;
                        }
                    } else if let Some(rp) = fs::rex_path(s)
                        && !fs::rex_path(dir).is_some_and(|to| rp.same_host(&to))
                        && let Ok(st) = self.transfer_stat(&rp)
                        && let Some(e) = st.entry
                    {
                        self.p.total_bytes.fetch_add(e.size, Ordering::Relaxed);
                    }
                }
                self.p.counting.store(false, Ordering::Relaxed);
                for s in sources {
                    self.check()?;
                    self.p.set_current(fs::leaf_name(s));
                    match (fs::rex_path(s), fs::rex_path(dir)) {
                        (Some(sr), Some(dr)) if sr.same_host(&dr) => {
                            let target = dr.join(sr.file_name());
                            let Some(prior) = crate::rex::rename_source_cancellable(&sr, None, self.cancel, self.cancel_wake).map_err(|e| context(e, s))? else {
                                return Err(io::Error::other(olo_kit::tr!("“{}” isn’t there any more", fs::leaf_name(s))));
                            };
                            let source = match &prior {
                                Identity::Remote(id) => Some(id),
                                Identity::Unverified => None,
                                Identity::Local(_) => return Err(crate::undo::source_error(s, false)),
                            };
                            self.check()?;
                            let (moved_to, identity) = crate::rex::move_recorded_cancellable(&sr, &target, true, source, self.cancel, self.cancel_wake).map_err(|e| context(e, s))?;
                            // Keep the resolved name so a later change of the
                            // account's home cannot redirect Undo to another folder.
                            let before = source.map_or_else(|| s.clone(), |id| id.location());
                            out.previous.push(prior);
                            out.identities.push(identity);
                            let pb = moved_to.to_path_buf();
                            moved.push((before, pb.clone()));
                            created.push(pb);
                        }
                        (None, None) => {
                            // Local item inside a mixed local/remote selection: the
                            // same move as everywhere else — a no-replace rename, or
                            // a staged copy published whole, its source let go of
                            // only once that is done and verified.
                            if s.parent().is_some_and(|here| same_folder(here, dir)) {
                                self.p.done_items.fetch_add(1, Ordering::Relaxed);
                                continue;
                            }
                            let mut mover = Moving::new(self, s, dir);
                            let went = fs::move_into_free(dir, s.file_name().unwrap_or_default(), s, |_, to| mover.to(to)).map_err(|e| context(e, s));
                            let target = moved_or(went, &mut mover, s, &mut out.stayed)?;
                            out.identities.push(mover.published_identity());
                            out.previous.push(mover.previous);
                            moved.push((s.clone(), target.clone()));
                            created.push(target);
                        }
                        _ => {
                            let copied = self.copy_any_checked(s, dir, true, &mut out.stayed).map_err(|e| context(e, s))?;
                            // Only remove source when the transfer explicitly confirmed
                            // completeness AND source identity/endpoint matches what was copied.
                            if !copied.complete {
                                return Err(context(io::Error::other("Transfer did not confirm completeness (update Rex); leaving original in place."), s));
                            }
                            if let Some((sr, is_remote_dir, expect_res)) = copied.remote_source {
                                if is_remote_dir {
                                    // Never recursively `remove_dir_all` a remote source
                                    // folder from root-only metadata: keep the source intact
                                    // so modified or newly added descendants cannot be lost.
                                    created.push(copied.made);
                                    return Err(context(
                                        io::Error::other("Copied folder safely, but kept the original remote folder because per-entry verified remote removal is not yet available."),
                                        s,
                                    ));
                                }
                                let expect = expect_res.map_err(|e| context(io::Error::other(e), s))?;
                                crate::rex::remove_verified(&sr, &expect).map_err(|e| context(io::Error::other(e), s))?;
                            } else if let Some(local_manifest) = copied.local_source {
                                local_manifest.remove_verified().map_err(|e| context(e, s))?;
                            } else {
                                return Err(context(io::Error::other("Missing verified source identity; leaving original in place."), s));
                            }
                            created.push(copied.made);
                        }
                    }
                    self.p.done_items.fetch_add(1, Ordering::Relaxed);
                    self.check()?;
                }
            }
            _ => return Err(io::Error::other("This operation isn’t available for remote folders.")),
        }
        Ok(())
    }

    /// Copy one source (`s`, local or `rex://`) into folder `dir` (local or `rex://`).
    fn copy_any_checked(&self, s: &Path, dir: &Path, for_move: bool, stayed: &mut Option<Leftovers>) -> io::Result<CopiedItem> {
        let leaf = fs::leaf_name(s);
        let same_parent = fs::parent_of(s).as_deref() == Some(dir);
        let wanted_name = if same_parent { fs::copy_name(&leaf) } else { leaf };
        match (fs::rex_path(s), fs::rex_path(dir)) {
            // Same remote host: native copy on the host (cancellable via Stop).
            (Some(sr), Some(dr)) if sr.same_host(&dr) => {
                let target = dr.join(&wanted_name);
                let made = crate::rex::copy_remote(&sr, &target, self.cancel, Some(self.cancel_wake))?;
                Ok(CopiedItem { identity: Identity::Unverified, made: made.to_path_buf(), complete: true, remote_source: None, local_source: None })
            }
            // Remote -> Local: olo-rex-sync download with progress & Stop.
            (Some(sr), None) => {
                let st = self.transfer_stat(&sr)?;
                if !st.exists {
                    return Err(io::Error::new(io::ErrorKind::NotFound, format!("“{}” doesn’t exist on {}.", sr.file_name(), sr.host)));
                }
                // Treat symlinks-to-directories as symlinks, never as real directories!
                let is_dir = st.entry.as_ref().is_some_and(|e| e.is_dir && !e.is_link);
                let expect_res = crate::rex::RemoveExpect::from_stat(&st);
                let target = fs::unique(dir, &wanted_name);
                let local_name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(wanted_name);
                let res = crate::rex::download_checked(&sr, dir, &local_name, is_dir, self.p, self.cancel, Some(self.cancel_wake))?;
                let expect_res = expect_res.and_then(|exp| {
                    if let Some(dl_ep) = &res.endpoint_id
                        && exp.endpoint_id != *dl_ep
                    {
                        return Err("Remote host endpoint changed between stat and download.".into());
                    }
                    Ok(exp)
                });
                Ok(CopiedItem { identity: Identity::Unverified, made: res.path, complete: res.complete, remote_source: Some((sr, is_dir, expect_res)), local_source: None })
            }
            // Local -> Remote: olo-rex-sync upload with progress & Stop.
            (None, Some(dr)) => {
                let (is_dir, manifest) = if for_move {
                    let m = LocalSourceManifest::capture(s)?;
                    (m.is_dir, Some(m))
                } else {
                    (sfs::symlink_metadata(s)?.is_dir(), None)
                };
                let res = crate::rex::upload_checked(s, &dr, &wanted_name, is_dir, self.p, self.cancel, Some(self.cancel_wake))?;
                Ok(CopiedItem { identity: Identity::Unverified, made: res.path.to_path_buf(), complete: res.complete, remote_source: None, local_source: manifest })
            }
            // Remote host A -> Remote host B: exclusive 0700 stage on disk in /var/tmp per hop.
            (Some(sr), Some(dr)) => {
                let st = self.transfer_stat(&sr)?;
                if !st.exists {
                    return Err(io::Error::new(io::ErrorKind::NotFound, format!("“{}” doesn’t exist on {}.", sr.file_name(), sr.host)));
                }
                let is_dir = st.entry.as_ref().is_some_and(|e| e.is_dir && !e.is_link);
                let expect_res = crate::rex::RemoveExpect::from_stat(&st);
                let mut stage = StageDir::claim(Path::new("/var/tmp"))?;
                let result = (|| {
                    let dl = crate::rex::download_checked(&sr, &stage.path, &wanted_name, is_dir, self.p, self.cancel, Some(self.cancel_wake))?;
                    if !same_folder(&stage.path, &by_fd(&stage.fd)) {
                        return Err(io::Error::other(olo_kit::words::tr("The destination folder changed during the copy.")));
                    }
                    let expect_res = expect_res.and_then(|exp| {
                        if let Some(dl_ep) = &dl.endpoint_id
                            && exp.endpoint_id != *dl_ep
                        {
                            return Err("Source host endpoint changed between stat and download.".into());
                        }
                        Ok(exp)
                    });
                    let up = crate::rex::upload_checked(&dl.path, &dr, &wanted_name, is_dir, self.p, self.cancel, Some(self.cancel_wake))?;
                    Ok(CopiedItem {
                        identity: Identity::Unverified,
                        made: up.path.to_path_buf(),
                        complete: dl.complete && up.complete,
                        remote_source: Some((sr, is_dir, expect_res)),
                        local_source: None,
                    })
                })();
                report(stayed, stage.clean(false));
                result
            }
            (None, None) => {
                let target = fs::copy_target(s, dir);
                // A mixed job counts selected items, like a move.
                let identity = self.copy_as(s, &target, false, true, None)?;
                Ok(CopiedItem { identity, made: target, complete: true, remote_source: None, local_source: None })
            }
        }
    }
}

/// A temporary handle to the directory entry itself, including a
/// dangling link or a named pipe. History keeps only its identity.
fn hold_item(path: &Path) -> io::Result<File> {
    sfs::OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_NOFOLLOW).open(path)
}

/// Check the actual item before creating a destination folder or a Trash
/// record, and again at publication. Stop and temporary lookup failures
/// leave this item and the rest of the step available for another attempt.
fn move_source(path: &Path, expected: Option<&Identity>, stale: &mut bool) -> io::Result<(File, Identity)> {
    if matches!(expected, Some(Identity::Unverified)) {
        *stale = true;
        return Err(crate::undo::source_error(path, false));
    }
    let read = hold_item(path).and_then(|f| f.metadata().map(|m| (f, m)));
    let (file, current) = match read {
        Err(e) if expected.is_some() && e.kind() == io::ErrorKind::NotFound => {
            *stale = true;
            return Err(io::Error::other(olo_kit::tr!("“{}” isn’t there any more", fs::leaf_name(path))));
        }
        other => other?,
    };
    if let Some(expected) = expected {
        match expected.matches_local(&current) {
            Some(true) => {}
            Some(false) => {
                *stale = true;
                return Err(crate::undo::source_error(path, !expected.same_local_entry(&current)));
            }
            None => return Err(crate::undo::source_error(path, false)),
        }
    }
    Ok((file, Identity::local(&current)))
}

/// A staged folder may get a numbered name. Keep its matching children
/// relative until the folder has been published and its source removed.
struct CopiedChildren<'a> {
    tracked: &'a Tracked,
    source: &'a Path,
    origin: &'a Path,
    copied: Vec<(PathBuf, Identity, Identity)>,
}

impl CopiedChildren<'_> {
    fn relative(&self, from: &Path, meta: &sfs::Metadata) -> Option<PathBuf> {
        let relative = from.strip_prefix(self.source).ok()?;
        if relative.as_os_str().is_empty() {
            return None;
        }
        // Requested Trash can read through a held parent descriptor.
        let matched = if self.source == self.origin { self.tracked.matches(from, meta) } else { self.tracked.matches(&self.origin.join(relative), meta) };
        matched.then(|| relative.to_owned())
    }
}

/// One item's way to a name: a no-replace rename where the volumes allow it, or
/// (across volumes) a copy into a stage of its own claimed on the destination's
/// volume, published with a no-replace rename, the source let go of only once it
/// is published and verified.
///
/// One of these is kept for an item's whole numbering: a name taken costs one
/// more publish, never another copy, and once a stage exists only the stage goes
/// to a name — the source is never renamed again. Stop is asked before each name
/// and before each publish; letting go of the source after a publish runs to its
/// end whatever Stop says, since stopping half-way would leave both copies
/// partial (the item is there, and it is said that what it came from is not).
struct Moving<'a, 'w> {
    w: &'a Worker<'w>,
    from: &'a Path,
    /// Where a stage is claimed: the destination's folder, or the Trash's own
    /// folder for the Trash (never its `files`, which an emptying swaps).
    stage_in: &'a Path,
    expected: Option<&'a Identity>,
    stale: bool,
    previous: Identity,
    published: Option<File>,
    children: Option<CopiedChildren<'a>>,
    manifest: Option<LocalSourceManifest>,
    staged: Option<Staged>,
    cleanup: Option<Leftovers>,
    /// Published at this path, with part of its source not let go of, and
    /// why (`to` said `There`).
    left: Option<(PathBuf, Why)>,
}

/// The copy, in a directory of this move's own, and that directory's descriptor:
/// publishing by it, a rename of the directory's own name can't send another
/// file to the target.
struct Staged {
    dir: StageDir,
    child: OsString,
    identity: Identity,
}

fn sync_volume(dir: &File) -> io::Result<()> {
    let fd = dir.as_raw_fd();
    #[cfg(test)]
    let fd = if tests::FAIL_SYNC.replace(false) { -1 } else { fd };
    // SAFETY: the directory stays open for the call. A test can ask
    // the kernel for a failed flush with an invalid descriptor.
    if unsafe { libc::syncfs(fd) } != 0 {
        return Err(io::Error::last_os_error());
    }
    #[cfg(test)]
    tests::SYNCED_DEVICE.set(Some(dir.metadata()?.dev()));
    Ok(())
}

impl<'a, 'w> Moving<'a, 'w> {
    fn new(w: &'a Worker<'w>, from: &'a Path, stage_in: &'a Path) -> Self {
        Self { w, from, stage_in, expected: None, stale: false, previous: Identity::Unverified, published: None, children: None, manifest: None, staged: None, cleanup: None, left: None }
    }

    fn tracking(mut self, tracked: Option<&'a Tracked>, origin: &'a Path) -> Self {
        self.children = tracked.map(|tracked| CopiedChildren { tracked, source: self.from, origin, copied: Vec::new() });
        self
    }

    fn record_children(&mut self, to: &Path, records: &mut Vec<Transfer>) {
        if let Some(children) = self.children.take() {
            for (relative, before, after) in children.copied {
                records.push(Transfer::new(children.origin.join(&relative), before, to.join(relative), after));
            }
        }
    }

    fn guard(&mut self, prior: &'a Identity, stale: &mut bool) -> io::Result<()> {
        self.expected = Some(prior);
        move_source(self.from, self.expected, stale).map(drop).map_err(|e| if e.raw_os_error().is_some() { context(e, self.from) } else { e })
    }

    fn published_identity(&mut self) -> Identity {
        self.published.take().and_then(|file| file.metadata().ok()).map_or(Identity::Unverified, |m| Identity::local(&m))
    }

    /// `from` moved to `to`, never over anything there: `EEXIST` where the name
    /// is taken (the stage kept for the next name), the item where it was on any
    /// other failure, `There` where it is published and only part of the source
    /// could not be let go of.
    fn to(&mut self, to: &Path) -> Result<(), fs::Moved> {
        // (Stop between names, before anything is committed.)
        self.w.check().map_err(fs::Moved::Nowhere)?;
        if self.staged.is_none() {
            let (file, previous) = move_source(self.from, self.expected, &mut self.stale)?;
            self.previous = previous;
            match fs::rename_new(self.from, to) {
                Ok(()) => {
                    self.published = Some(file);
                    return Ok(());
                }
                Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {}
                Err(e) => return Err(fs::Moved::Nowhere(e)),
            }
            drop(file);
            // (Its own stage on the destination's volume, made once: a copy,
            // whole or not at all, that any number of taken names can be
            // published from.)
            // (Its bytes are in the job's total already where it was seen
            // to go to another file system, `measure_moves`; one that only
            // turns out to — a bind mount of the same one — is measured now.)
            if !crosses(self.from, self.stage_in) {
                self.w.measure_bytes(self.from).map_err(fs::Moved::Nowhere)?;
            }
            let manifest = LocalSourceManifest::capture(self.from).map_err(|e| fs::Moved::Nowhere(context(e, self.from)))?;
            let child = self.from.file_name().map(OsStr::to_os_string).ok_or_else(|| fs::Moved::Nowhere(io::Error::other("nothing to move: a path with no name")))?;
            let dir = StageDir::claim(self.stage_in).map_err(|e| fs::Moved::Nowhere(context(e, self.stage_in)))?;
            let child_path = by_fd(&dir.fd).join(&child);
            let staged = self.staged.insert(Staged { dir, child, identity: Identity::Unverified });
            staged.identity = self.w.copy_as(self.from, &child_path, false, true, self.children.as_mut()).map_err(|e| fs::Moved::Nowhere(context(e, self.from)))?;
            self.manifest = Some(manifest);
        }
        // (The copy is done: Stop is asked once more before anything is
        // published, and before every publish after a name taken.)
        self.w.check().map_err(fs::Moved::Nowhere)?;
        let staged = self.staged.as_ref().expect("a stage");
        let file = hold_item(&by_fd(&staged.dir.fd).join(&staged.child))?;
        if !staged.identity.same_local_entry(&file.metadata()?) {
            return Err(fs::Moved::Nowhere(crate::undo::source_error(to, false)));
        }
        if self.expected.is_some() {
            move_source(self.from, self.expected, &mut self.stale)?;
        }
        match fs::rename_new_from(&staged.dir.fd, &staged.child, to) {
            Ok(()) => self.published = Some(file),
            Err(e) if e.raw_os_error() == Some(libc::EEXIST) => return Err(fs::Moved::Nowhere(io::Error::from_raw_os_error(libc::EEXIST))),
            Err(e) => return Err(fs::Moved::Nowhere(context(e, to))),
        }
        // (Published: it is there, and the move has happened. Letting go of the
        // source is all that is left — only what was copied and still matches
        // goes — and a failure there is said as such, never taken for a move
        // that didn't happen.)
        let manifest = self.manifest.take().expect("a manifest");
        // (And on the disk, before any of the source goes: after a power cut
        // there is the copy or the source, never neither — BUG-25. One call
        // for the destination's file system, where the copy just went.)
        let flushed = sync_volume(&staged.dir.fd);
        // The child has left. Don't remove anything that arrived after it.
        self.cleanup = self.staged.take().and_then(|mut s| s.dir.clean(true));
        flushed
            .and_then(|()| {
                // The volume flush can take time. Do not touch a replacement
                // source. The published item still belongs to this job.
                if self.expected.is_some() {
                    let mut stale = false;
                    move_source(self.from, self.expected, &mut stale)?;
                }
                manifest.remove_verified()
            })
            .map_err(|e| {
                // (Where it is now, and why its source stayed: the move
                // happened, and is counted, undone and said as one that did.)
                // The original may still be present. Undo must not adopt a copy.
                self.children = None;
                self.left = Some((to.to_path_buf(), Why::of(&e)));
                fs::Moved::There(io::Error::other(olo_kit::tr!(
                    "“{}” was copied to “{}”, but what it came from, “{}”, couldn’t all be removed: {}",
                    fs::leaf_name(self.from),
                    to.display(),
                    self.from.display(),
                    e
                )))
            })
    }

    fn publish_to_trash(&mut self, to: &Path) -> Result<File, fs::Moved> {
        // A whole copy reached the Trash even if part of the source
        // stayed behind. Keep its receipt and report the leftovers.
        match self.to(to) {
            Ok(()) | Err(fs::Moved::There(_)) => Ok(self.published.take().expect("opened before publication")),
            Err(e) => Err(e),
        }
    }

    fn report_cleanup(&mut self, stayed: &mut Option<Leftovers>) {
        // A failure or Stop before publication can leave a partial copy.
        report(stayed, self.cleanup.take().or_else(|| self.staged.take().and_then(|mut s| s.dir.clean(false))));
    }
}

fn report(stayed: &mut Option<Leftovers>, note: Option<Leftovers>) {
    let Some(note) = note else { return };
    if let Some(previous) = stayed {
        previous.message.push_str("\n\n");
        previous.message.push_str(&note.message);
    } else {
        *stayed = Some(note);
    }
}

/// A move's result, where the item did move and only letting go of what
/// it came from failed (`Moving::left`): it is where it went — counted,
/// selected and undone like any other move — and what stayed behind is said
/// in a warning alert, in plain words, never as "An error occurred while
/// moving" (it moved: QA 021). Any other failure is the caller's.
fn moved_or(result: io::Result<PathBuf>, mover: &mut Moving, from: &Path, stayed: &mut Option<Leftovers>) -> io::Result<PathBuf> {
    let result = match (result, mover.left.take()) {
        (_, Some((at, why))) => {
            stayed.get_or_insert_with(|| Leftovers {
                title: "Tracker",
                message: format!(
                    "{}\n\n{} {}",
                    olo_kit::tr!("{} was moved, but part of the original stayed behind.", olo_kit::tr!("“{}”", fs::leaf_name(&at))),
                    why.sentence(),
                    olo_kit::tr!("The copy is whole. What stayed is in “{}”.", fs::display_path(from))
                ),
                show: Some(from.to_path_buf()),
            });
            Ok(at)
        }
        (result, _) => result,
    };
    mover.report_cleanup(stayed);
    result
}

/// Whether moving `from` into `into` is a copy: they are on different
/// file systems (a rename between them is refused).
fn crosses(from: &Path, into: &Path) -> bool {
    matches!((sfs::symlink_metadata(from), sfs::metadata(into)), (Ok(a), Ok(b)) if a.dev() != b.dev())
}

/// `dir`, or the nearest folder above it that is there (one a move makes
/// again as it goes isn't yet).
fn standing(dir: &Path) -> PathBuf {
    dir.ancestors().find(|a| sfs::metadata(a).is_ok()).unwrap_or(Path::new("/")).to_path_buf()
}

/// Whether `a` and `b` are one folder (the same inode: a link to it too).
fn same_folder(a: &Path, b: &Path) -> bool {
    matches!((sfs::metadata(a), sfs::metadata(b)), (Ok(a), Ok(b)) if a.dev() == b.dev() && a.ino() == b.ino())
}

/// A directory's descriptor, never following a link: what a staged copy is
/// published by.
fn open_dir(p: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let folder = sfs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC).open(p)?;
    #[cfg(test)]
    tests::after_lookup(p);
    Ok(folder)
}

fn by_fd(folder: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", folder.as_raw_fd()))
}

struct CopiedItem {
    made: PathBuf,
    identity: Identity,
    complete: bool,
    remote_source: Option<(olo_kit_base::tracker::RexPath, bool, Result<crate::rex::RemoveExpect, String>)>,
    local_source: Option<LocalSourceManifest>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LocalLeafSnap {
    path: PathBuf,
    dev: u64,
    ino: u64,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

impl LocalLeafSnap {
    fn from_meta(path: PathBuf, md: &sfs::Metadata) -> Self {
        Self { path, dev: md.dev(), ino: md.ino(), size: md.len(), mtime: md.mtime(), mtime_nsec: md.mtime_nsec(), ctime: md.ctime(), ctime_nsec: md.ctime_nsec() }
    }
}

/// Complete pre-transfer manifest of a local source (single file/symlink or
/// directory tree). On post-transfer deletion, every leaf is verified against
/// its pre-transfer `lstat` identity before unlinking, and directories are
/// removed bottom-up with non-recursive `rmdir` so modified or newly added
/// descendants are NEVER deleted.
struct LocalSourceManifest {
    is_dir: bool,
    leaves: Vec<LocalLeafSnap>,
    /// Directories in bottom-up (post-order) removal order.
    dirs_bottom_up: Vec<PathBuf>,
}

impl LocalSourceManifest {
    fn capture(root: &Path) -> io::Result<Self> {
        let md = sfs::symlink_metadata(root)?;
        if !md.is_dir() {
            return Ok(Self { is_dir: false, leaves: vec![LocalLeafSnap::from_meta(root.to_path_buf(), &md)], dirs_bottom_up: Vec::new() });
        }
        let mut leaves = Vec::new();
        let mut dirs_bottom_up = Vec::new();
        fn walk(dir: &Path, leaves: &mut Vec<LocalLeafSnap>, dirs_bottom_up: &mut Vec<PathBuf>) -> io::Result<()> {
            for entry in sfs::read_dir(dir)? {
                let entry = entry?;
                let p = entry.path();
                let emd = sfs::symlink_metadata(&p)?;
                if emd.is_dir() {
                    walk(&p, leaves, dirs_bottom_up)?;
                } else {
                    leaves.push(LocalLeafSnap::from_meta(p, &emd));
                }
            }
            dirs_bottom_up.push(dir.to_path_buf());
            Ok(())
        }
        walk(root, &mut leaves, &mut dirs_bottom_up)?;
        Ok(Self { is_dir: true, leaves, dirs_bottom_up })
    }

    /// The source let go of, leaf by leaf, each verified. Its folders that
    /// aren't writable to their owner (a `0555` tree: nothing in it could
    /// be unlinked, so the move ended with the copy made and all of the
    /// source left) are made so for this, the one safe way in
    /// (`fs::OwnFolder`), and have their own mode again where they stay.
    fn remove_verified(&self) -> io::Result<()> {
        // (From the top down: a folder is reached through the ones above it.)
        let own: Vec<fs::OwnFolder> = self.dirs_bottom_up.iter().rev().filter_map(|d| fs::OwnFolder::open(d).ok().filter(|own| own.allow(0o300).is_ok())).collect();
        let removed = self.remove_each();
        if removed.is_err() {
            for folder in &own {
                folder.restore();
            }
        }
        removed
    }

    fn remove_each(&self) -> io::Result<()> {
        // (The files this has unlinked a name of: unlinking one name of a
        // file with several — hard links — changes the change time its
        // other names show, which is this worker's doing, not a change by
        // someone else. For those the rest of what identifies it is still
        // checked. The move said the source "couldn't all be removed"
        // though every byte was safe: BUG-28.)
        let mut ours: std::collections::HashSet<(u64, u64)> = std::collections::HashSet::new();
        for leaf in &self.leaves {
            let md = sfs::symlink_metadata(&leaf.path).map_err(|_| io::Error::other("Source changed during transfer; leaving remaining original files in place."))?;
            let mut now = LocalLeafSnap::from_meta(leaf.path.clone(), &md);
            if ours.contains(&(leaf.dev, leaf.ino)) {
                (now.ctime, now.ctime_nsec) = (leaf.ctime, leaf.ctime_nsec);
            }
            if md.is_dir() || now != *leaf {
                return Err(io::Error::other("Source changed during transfer; leaving modified file in place."));
            }
            sfs::remove_file(&leaf.path)?;
            ours.insert((leaf.dev, leaf.ino));
        }
        for dir in &self.dirs_bottom_up {
            // Non-recursive `rmdir` fails with ENOTEMPTY if any new file appeared
            // inside the folder during transfer, preserving the new file safely!
            sfs::remove_dir(dir).map_err(|e| {
                if e.raw_os_error() == Some(libc::ENOTEMPTY) || e.kind() == io::ErrorKind::DirectoryNotEmpty {
                    io::Error::other("New files appeared in the source folder during transfer; leaving remaining folder in place.")
                } else {
                    e
                }
            })?;
        }
        Ok(())
    }
}

/// A directory of one move's own, claimed exclusively (mode `0700`) in the
/// folder the item is going to, holding the copy until it is published. What
/// it removes is what it claimed, and only that (including `0555` read-only
/// subdirectories); a name that is taken is passed over, never removed.
struct StageDir {
    path: PathBuf,
    fd: File,
    cleaned: bool,
}

impl StageDir {
    /// A new directory of its own in `parent`: a unique name, made
    /// exclusively, so a claim can never take another job's.
    fn claim(parent: &Path) -> io::Result<Self> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        for _ in 0..128 {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
            let dir = parent.join(format!(".olo-stage-{pid}-{seq}-{nanos}"));
            match sfs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => {
                    let made = sfs::symlink_metadata(&dir)?;
                    let fd = open_dir(&dir)?;
                    let here = fd.metadata()?;
                    if (made.dev(), made.ino()) != (here.dev(), here.ino()) {
                        return Err(io::Error::other(olo_kit::words::tr("The destination folder changed during the copy.")));
                    }
                    let mut stage = Self { path: dir, fd, cleaned: false };
                    // Some volumes report success for mode 0700 but
                    // apply a mount-wide mask that lets others in.
                    // SAFETY: geteuid takes no argument.
                    if here.uid() != unsafe { libc::geteuid() } || here.mode() & 0o777 != 0o700 {
                        if let Some(left) = stage.clean(true) {
                            return Err(io::Error::other(left.message));
                        }
                        return Err(io::ErrorKind::PermissionDenied.into());
                    }
                    return Ok(stage);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(io::ErrorKind::AlreadyExists, "could not claim a staging directory"))
    }

    /// Walk from the descriptor even if a different folder now has
    /// this name. Only remove the empty directory at its current name.
    fn remove(&self, empty: bool) -> io::Result<()> {
        let own = fs::OwnFolder::open_at(self.fd.as_raw_fd(), c".")?;
        if own.stat()?.st_nlink == 0 {
            return Ok(());
        }
        let own = if empty { own } else { emptied(own, &self.path, &mut |_| Ok(()), &mut || Ok(()), &mut 0, &mut |_, _| Ok(()))? };
        let path = sfs::read_link(by_fd(&self.fd))?;
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
        if !own.is_at(libc::AT_FDCWD, &name)? {
            return Err(io::Error::from_raw_os_error(libc::ESTALE));
        }
        sfs::remove_dir(path).inspect_err(|_| own.restore())
    }

    fn clean(&mut self, empty: bool) -> Option<Leftovers> {
        if std::mem::replace(&mut self.cleaned, true) {
            return None;
        }
        let e = self.remove(empty).err()?;
        let path = sfs::read_link(by_fd(&self.fd)).unwrap_or_else(|_| self.path.clone());
        Some(Leftovers { title: "Tracker", message: olo_kit::tr!("“{}” couldn’t be removed: {}.", fs::display_path(&path), e), show: Some(path) })
    }
}

struct StageDirGuard(*mut libc::DIR);
impl Drop for StageDirGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` came from `libc::fdopendir` and is closed once here.
            unsafe { libc::closedir(self.0) };
        }
    }
}

/// Remove `dir` and what is in it: the stages' and Empty Trash's removal,
/// one walk. Its entries are unlinked (a symlink goes as a link: nothing it
/// names is opened), and its folders are entered the one safe way
/// (`fs::OwnFolder`): by a descriptor that needs no permission on them and
/// never goes through a link, only where they are the person's own (another
/// user's is refused, and stays), the owner's bits added on that inode —
/// read too, so one with no permissions at all is emptied like any other —
/// so nothing outside the tree is ever reached. `at` is told each path as
/// it is reached (progress, and a Stop) and may fail the walk. A `dir`
/// already gone is not an error.
#[cfg(test)]
fn remove_tree(dir: &Path, at: &mut dyn FnMut(&Path) -> io::Result<()>, check: &mut dyn FnMut() -> io::Result<()>, gone: &mut u64) -> io::Result<()> {
    remove_tree_noting(dir, at, check, gone, &mut |_, _| Ok(()))
}

/// Remove the tree, telling `changing` about each folder whose mode the walk is
/// about to change, with the folder as it is (Empty Trash keeps its mode).
fn remove_tree_noting(
    dir: &Path,
    at: &mut dyn FnMut(&Path) -> io::Result<()>,
    check: &mut dyn FnMut() -> io::Result<()>,
    gone: &mut u64,
    changing: &mut dyn FnMut(&Path, &fs::OwnFolder) -> io::Result<()>,
) -> io::Result<()> {
    let own = match fs::OwnFolder::open(dir) {
        Ok(own) => own,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let survivor = emptied(own, dir, at, check, gone, changing)?;
    // (An empty folder can still be a Stop's: what is left of a whole chain
    // of them stays, rather than all of it going unasked — and with its own
    // mode.)
    let removed = check().and_then(|()| match sfs::remove_dir(dir) {
        Ok(()) => {
            *gone += 1;
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    });
    if removed.is_err() {
        survivor.restore();
    }
    removed
}

/// `own` emptied: the owner's bits added, what is in it walked, and the
/// folder itself handed back for its caller to remove — or, where that
/// fails or a Stop comes first, to give its own mode back
/// (`OwnFolder::restore`). One that survives a failure in here has its own
/// mode again already.
fn emptied(
    own: fs::OwnFolder,
    base: &Path,
    at: &mut dyn FnMut(&Path) -> io::Result<()>,
    check: &mut dyn FnMut() -> io::Result<()>,
    gone: &mut u64,
    changing: &mut dyn FnMut(&Path, &fs::OwnFolder) -> io::Result<()>,
) -> io::Result<fs::OwnFolder> {
    if own.mode() & 0o700 != 0o700 {
        changing(base, &own)?;
    }
    let walked = own.allow(0o700).and_then(|()| own.list()).and_then(|list| walk(list, base, at, check, gone, changing));
    match walked {
        Ok(()) => Ok(own),
        Err(e) => {
            own.restore();
            Err(e)
        }
    }
}

/// What is in `fd`, a folder made writable where it is the person's own: its
/// entries unlinked (a link as a link), its folders walked by descriptor.
fn walk(
    fd: OwnedFd,
    base: &Path,
    at: &mut dyn FnMut(&Path) -> io::Result<()>,
    check: &mut dyn FnMut() -> io::Result<()>,
    gone: &mut u64,
    changing: &mut dyn FnMut(&Path, &fs::OwnFolder) -> io::Result<()>,
) -> io::Result<()> {
    use std::os::fd::IntoRawFd as _;
    let raw = fd.into_raw_fd();
    let dirp = unsafe { libc::fdopendir(raw) };
    if dirp.is_null() {
        let err = io::Error::last_os_error();
        let _ = unsafe { OwnedFd::from_raw_fd(raw) };
        return Err(err);
    }
    let guard = StageDirGuard(dirp);
    let dir_fd = unsafe { libc::dirfd(guard.0) };
    let mut names: Vec<std::ffi::CString> = Vec::new();
    let mut listed = 0usize;
    loop {
        // (A Stop while a wide folder is listed: not after all of it.)
        if listed % 64 == 0 {
            check()?;
        }
        unsafe { *libc::__errno_location() = 0 };
        let ent = unsafe { libc::readdir(guard.0) };
        if ent.is_null() {
            let err_no = unsafe { *libc::__errno_location() };
            if err_no != 0 {
                return Err(io::Error::from_raw_os_error(err_no));
            }
            break;
        }
        let cname = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
        let bytes = cname.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        listed += 1;
        names.push(cname.to_owned());
    }
    check()?;
    for name in names {
        // (Its path, for the progress and the Stop; the bytes as they are,
        // so a name that isn't UTF-8 is still told right.)
        let leaf: &std::ffi::OsStr = std::os::unix::ffi::OsStrExt::from_bytes(name.to_bytes());
        let path = base.join(leaf);
        at(&path)?;
        check()?;
        if unsafe { libc::unlinkat(dir_fd, name.as_ptr(), 0) } == 0 {
            *gone += 1;
            continue;
        }
        let err = io::Error::last_os_error();
        if matches!(err.raw_os_error(), Some(libc::EISDIR | libc::EPERM)) {
            let child = match fs::OwnFolder::open_at(dir_fd, &name) {
                Ok(child) => child,
                // (An immutable file: `unlinkat` says EPERM and it is no
                // folder to enter, ENOTDIR — the error to say is the
                // unlink's own, "Operation not permitted".)
                Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => return Err(err),
                Err(e) => return Err(e),
            };
            // (Another volume mounted here is never removed by walking into
            // it: it is in use, as removing its folder would say.)
            if child.is_mount_root() {
                return Err(io::Error::from_raw_os_error(libc::EBUSY));
            }
            let survivor = emptied(child, &path, at, check, gone, changing)?;
            // (A Stop before what is left of it goes: the folder stays, with
            // its own mode, and so does the chain above it.)
            let removed = check().and_then(|()| {
                if unsafe { libc::unlinkat(dir_fd, name.as_ptr(), libc::AT_REMOVEDIR) } == 0 {
                    *gone += 1;
                    Ok(())
                } else {
                    Err(io::Error::last_os_error())
                }
            });
            if let Err(e) = removed {
                survivor.restore();
                return Err(e);
            }
        } else if err.kind() != io::ErrorKind::NotFound {
            return Err(err);
        }
    }
    Ok(())
}

/// One item an emptying couldn't remove: the name it has in the Trash now
/// (its own, or the number it was put back under), why, and whether some of
/// what was in it went before it stopped.
struct Stayed {
    name: OsString,
    why: Why,
    partial: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
struct EntryIdentity {
    dev: u64,
    ino: u64,
}

impl EntryIdentity {
    fn at(path: &Path) -> io::Result<Self> {
        #[cfg(test)]
        {
            tests::before_look(path)?;
            if tests::IDENTITY_LOOKUP_ERROR.with_borrow(|failure| failure.as_deref() == Some(path)) {
                return Err(io::Error::from_raw_os_error(libc::EACCES));
            }
        }
        let metadata = sfs::symlink_metadata(path)?;
        Ok(Self { dev: metadata.dev(), ino: metadata.ino() })
    }

    fn matches(self, path: &Path) -> bool {
        Self::at(path).is_ok_and(|identity| identity == self)
    }
}

/// An entry moved into a no-swap stage by this emptying.
#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
struct StagedItem {
    item: EntryIdentity,
    remove: bool,
    record: Option<EntryIdentity>,
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct RestoringItem {
    item: EntryIdentity,
    record: EntryIdentity,
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
struct SwapSources {
    files: EntryIdentity,
    info: EntryIdentity,
}

type StagedItems = BTreeMap<OsString, StagedItem>;
type ProtectedRecords = BTreeMap<OsString, EntryIdentity>;

/// A no-swap stage tracks each item and record by identity. A swap stage
/// may also hold records belonging to earlier stages.
#[derive(Default)]
struct StageContents {
    staged: Option<StagedItems>,
    protected: ProtectedRecords,
    restoring: BTreeMap<OsString, RestoringItem>,
    swapped: bool,
}

#[derive(Clone, Copy)]
enum ClaimKind {
    Exact(EntryIdentity),
    NameOnly,
}

#[derive(Default)]
struct ClaimCount {
    exact: BTreeMap<EntryIdentity, usize>,
    by_name: usize,
}

#[derive(Default)]
struct MissingClaims {
    names: BTreeMap<OsString, ClaimCount>,
    unreadable_info: bool,
    unreadable_files: bool,
}

impl MissingClaims {
    fn add(&mut self, name: OsString, kind: ClaimKind) {
        let count = self.names.entry(name).or_default();
        match kind {
            ClaimKind::Exact(record) => *count.exact.entry(record).or_default() += 1,
            ClaimKind::NameOnly => count.by_name += 1,
        }
    }

    fn allows(&self, name: &OsStr, kind: ClaimKind) -> bool {
        self.names.get(name).is_none_or(|count| match kind {
            ClaimKind::Exact(record) => count.exact.get(&record).is_none_or(|exact| *exact <= 1),
            ClaimKind::NameOnly => count.exact.is_empty() && count.by_name <= 1,
        })
    }

    fn release(&mut self, name: &OsStr, kind: ClaimKind) {
        if let Some(count) = self.names.get_mut(name) {
            match kind {
                ClaimKind::Exact(record) => {
                    if let Some(exact) = count.exact.get_mut(&record) {
                        *exact = exact.saturating_sub(1);
                        if *exact == 0 {
                            count.exact.remove(&record);
                        }
                    }
                }
                ClaimKind::NameOnly => count.by_name = count.by_name.saturating_sub(1),
            }
            if count.exact.is_empty() && count.by_name == 0 {
                self.names.remove(name);
            }
        }
    }

    fn note_unreadable_folders(&mut self, kept: &Unrecovered) {
        self.unreadable_info |= kept.unreadable.keys().any(|dir| dir.file_name().is_some_and(|name| name == "info"));
        self.unreadable_files |= kept.unreadable.keys().any(|dir| dir.file_name().is_some_and(|name| name == "files"));
    }
}

impl StageContents {
    fn claim_kind(&self, name: &OsStr) -> Option<ClaimKind> {
        if self.protected.contains_key(name) {
            return None;
        }
        if let Some(entries) = &self.staged {
            return entries.get(name).and_then(|item| item.record).map(ClaimKind::Exact);
        }
        if let Some(restoring) = self.restoring.get(name) {
            Some(ClaimKind::Exact(restoring.record))
        } else if !self.swapped {
            Some(ClaimKind::NameOnly)
        } else {
            None
        }
    }

    fn can_remove(&self, path: &Path, info: &Path) -> bool {
        let Some(name) = path.file_name() else { return false };
        self.staged
            .as_ref()
            .is_none_or(|entries| entries.get(name).is_some_and(|item| item.remove && item.item.matches(path) && item.record.is_none_or(|record| record.matches(&info.join(record_name(name))))))
    }

    fn owns_record(&self, name: &OsStr, path: &Path) -> bool {
        !self.protected.contains_key(name)
            && self.staged.as_ref().is_none_or(|entries| entries.get(name).and_then(|item| item.record).is_some_and(|record| record.matches(path)))
            && self
                .restoring
                .get(name)
                .is_none_or(|restoring| restoring.record.matches(path) && path.parent().and_then(Path::parent).is_some_and(|stage| restoring.item.matches(&stage.join("files").join(name))))
    }

    /// If moving the record or rolling the item back fails, the record
    /// stays in its stage for inspection, even across a later recovery.
    fn note_restore(&mut self, stage: &Path, name: &OsStr, restoring: RestoringItem) -> io::Result<()> {
        if self.restoring.get(name) == Some(&restoring) {
            return Ok(());
        }
        let path = stage.join(STAGE_JOURNAL);
        let mut options = sfs::OpenOptions::new();
        options.read(true).append(true).mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let (mut file, created) = match options.clone().create_new(true).open(&path) {
            Ok(file) => (file, true),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (options.open(&path)?, false),
            Err(error) => return Err(error),
        };
        let result = (|| {
            if !file.metadata()?.is_file() {
                return Err(io::Error::from_raw_os_error(libc::EINVAL));
            }
            if !created {
                file.seek(SeekFrom::End(-1))?;
                let mut last = [0];
                file.read_exact(&mut last)?;
                if last[0] != b'\n' {
                    return Err(io::Error::from_raw_os_error(libc::EIO));
                }
            }
            journal_entry(&mut file, &StageEntry::Restoring(name.to_owned(), restoring))
        })();
        if created && result.is_err() {
            drop(file);
            sfs::remove_file(&path)?;
        }
        result?;
        self.restoring.insert(name.to_owned(), restoring);
        Ok(())
    }
}

const STAGE_JOURNAL: &str = "entries";

// OsString's serde representation preserves the raw Unix bytes.
#[derive(serde::Serialize, serde::Deserialize)]
enum StageEntry {
    SwapSources(SwapSources),
    Protected(OsString, EntryIdentity),
    NoSwap,
    Item(OsString, StagedItem),
    Restoring(OsString, RestoringItem),
}

fn journal_entry(file: &mut File, entry: &StageEntry) -> io::Result<()> {
    let mut line = serde_json::to_vec(entry)?;
    line.push(b'\n');
    append_record(file, |file| {
        #[cfg(test)]
        if tests::journal_write_refused(entry) {
            file.write_all(&line[..line.len() / 2])?;
            return Err(io::Error::from_raw_os_error(libc::ENOSPC));
        }
        file.write_all(&line)?;
        file.sync_data()
    })
}

/// A failed append must leave the previous records readable.
fn append_record(file: &mut File, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    let previous = file.seek(SeekFrom::End(0))?;
    if let Err(error) = write(file) {
        file.set_len(previous)?;
        file.seek(SeekFrom::Start(previous))?;
        file.sync_data()?;
        return Err(error);
    }
    Ok(())
}

fn init_stage_journal(stage: &Path, entries: impl IntoIterator<Item = StageEntry>) -> io::Result<File> {
    let mut file = match sfs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(stage.join(STAGE_JOURNAL)) {
        Ok(file) => file,
        Err(error) => {
            if error.kind() != io::ErrorKind::AlreadyExists {
                retire_empty_stage(stage);
            }
            return Err(error);
        }
    };
    for entry in entries {
        if let Err(error) = journal_entry(&mut file, &entry) {
            drop(file);
            retire_empty_stage(stage);
            return Err(error);
        }
    }
    Ok(file)
}

fn read_stage_contents(stage: &Path) -> io::Result<StageContents> {
    #[cfg(test)]
    if tests::STAGE_JOURNAL_READ_ERROR.with_borrow(|failure| failure.as_deref() == Some(stage)) {
        return Err(io::Error::from_raw_os_error(libc::EIO));
    }
    let mut file = match sfs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(stage.join(STAGE_JOURNAL)) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(StageContents::default()),
        Err(error) => return Err(error),
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let mut contents = StageContents::default();
    let mut sources = None;
    let bytes = bytes.strip_suffix(b"\n").ok_or_else(|| io::Error::other("incomplete Trash stage journal"))?;
    for line in bytes.split(|byte| *byte == b'\n') {
        match serde_json::from_slice(line)? {
            StageEntry::SwapSources(observed) => sources = Some(observed),
            StageEntry::Protected(name, identity) => {
                olo_files::trash::check_name(&name)?;
                contents.protected.insert(name, identity);
            }
            StageEntry::NoSwap => {
                contents.staged = Some(StagedItems::new());
            }
            StageEntry::Item(name, item) => {
                olo_files::trash::check_name(&name)?;
                contents.staged.as_mut().ok_or_else(|| io::Error::other("stage item without a no-swap journal"))?.insert(name, item);
            }
            StageEntry::Restoring(name, restoring) => {
                olo_files::trash::check_name(&name)?;
                contents.restoring.insert(name, restoring);
            }
        }
    }
    if contents.staged.is_none()
        && let Some(sources) = sources
    {
        let matches = |path: &Path, identity| match EntryIdentity::at(path) {
            Ok(actual) => Ok(actual == identity),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        };
        let swapped_files = matches(&stage.join("files"), sources.files)?;
        let swapped_info = matches(&stage.join("info"), sources.info)?;
        if swapped_info && !swapped_files {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        contents.swapped = swapped_files && swapped_info;
    }
    Ok(contents)
}

fn record_missing(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ENAMETOOLONG)
}

fn record_identity(path: &Path) -> io::Result<Option<EntryIdentity>> {
    match EntryIdentity::at(path) {
        Ok(identity) => Ok(Some(identity)),
        Err(error) if record_missing(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Items left in a stage and folders whose contents could not be read.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Unrecovered {
    pub items: Vec<(OsString, PathBuf)>,
    pub unreadable: BTreeMap<PathBuf, String>,
}

impl Unrecovered {
    fn item(&mut self, name: OsString, folder: &Path) {
        self.items.push((name, folder.to_path_buf()));
    }

    fn unreadable(&mut self, folder: &Path, error: io::Error) {
        self.unreadable.entry(folder.to_path_buf()).or_insert_with(|| error.to_string());
    }

    fn extend(&mut self, other: Unrecovered) {
        self.items.extend(other.items);
        for (folder, error) in other.unreadable {
            self.unreadable.entry(folder).or_insert(error);
        }
    }

    fn is_empty(&self) -> bool {
        self.items.is_empty() && self.unreadable.is_empty()
    }

    fn drop_missing_folders(&mut self) {
        self.unreadable.retain(|folder, _| !sfs::symlink_metadata(folder).is_err_and(|error| error.kind() == io::ErrorKind::NotFound));
    }
}

/// Why something couldn't be removed, as a person would say it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Why {
    /// Another user's (`fs::NotYours`: the walk never changes or enters it).
    NotYours,
    /// Marked so nothing can change it (immutable, append-only: `EPERM`).
    Locked,
    /// Busy (a mount point, a program running from it: `EBUSY`, `ETXTBSY`).
    InUse,
    /// On a disk that takes no changes (`EROFS`).
    ReadOnlyDisk,
    /// Anything else, in the system's own words (without its number).
    Other(String),
}

impl Why {
    fn of(e: &io::Error) -> Why {
        if e.get_ref().is_some_and(|inner| inner.is::<fs::NotYours>()) {
            return Why::NotYours;
        }
        match e.raw_os_error() {
            Some(libc::EPERM) => Why::Locked,
            Some(libc::EBUSY | libc::ETXTBSY) => Why::InUse,
            Some(libc::EROFS) => Why::ReadOnlyDisk,
            _ => {
                let said = e.to_string();
                Why::Other(system_reason(&said).trim_end_matches('.').to_owned())
            }
        }
    }

    /// A whole sentence, true of one item or of several.
    fn sentence(&self) -> String {
        match self {
            Why::NotYours => olo_kit::tr!("What belongs to another user can’t be removed.").to_string(),
            Why::Locked => olo_kit::tr!("What is locked against changes can’t be removed.").to_string(),
            Why::InUse => olo_kit::tr!("What is in use can’t be removed yet.").to_string(),
            Why::ReadOnlyDisk => olo_kit::tr!("Nothing can be removed from a read-only disk.").to_string(),
            Why::Other(said) => olo_kit::tr!("The system’s reason: {}.", said).to_string(),
        }
    }
}

/// How many names an alert gives before "and N more".
const NAMED: usize = 3;

/// `names` as an alert lists them: each in quotes, the first few
/// (`NAMED`), and how many more there are (0: none).
fn named(names: &[String]) -> (String, usize) {
    // (In the language's own quotation marks.)
    let shown: Vec<String> = names.iter().take(NAMED).map(|n| olo_kit::tr!("“{}”", n).to_string()).collect();
    (shown.join(", "), names.len().saturating_sub(NAMED))
}

/// What an emptying left, for a warning alert, if it left anything: what
/// stayed in the Trash (by the names it has there, counted as what is
/// there), why in plain words (each reason once), whether some of what was
/// inside went, and what couldn't be put back, with the folder it is in.
fn leftovers(stayed: &[Stayed], unrecovered: &Unrecovered) -> Option<Leftovers> {
    if stayed.is_empty() && unrecovered.is_empty() {
        return None;
    }
    let lossy = |n: &OsString| n.to_string_lossy().into_owned();
    let title = match named(&stayed.iter().map(|s| lossy(&s.name)).collect::<Vec<_>>()) {
        (names, _) if names.is_empty() => olo_kit::tr!("Not everything could be put back in the Trash.").to_string(),
        (names, 0) => olo_kit::tr!("{} stayed in the Trash.", names).to_string(),
        (names, more) => olo_kit::tr!("{} and {} more stayed in the Trash.", names, more).to_string(),
    };
    let mut rest: Vec<String> = Vec::new();
    for s in stayed {
        let sentence = s.why.sentence();
        if !rest.contains(&sentence) {
            rest.push(sentence);
        }
    }
    if stayed.iter().any(|s| s.partial) {
        rest.push(olo_kit::tr!("Some of what was inside was removed.").to_string());
    }
    // (Why, as one paragraph; what couldn't be put back, as its own under
    // it: two things to know, not one run of sentences.)
    let mut paragraphs: Vec<String> = Vec::new();
    if !rest.is_empty() {
        paragraphs.push(rest.join(" "));
    }
    let mut by_folder: BTreeMap<&Path, Vec<String>> = BTreeMap::new();
    for (name, dir) in &unrecovered.items {
        by_folder.entry(dir.as_path()).or_default().push(lossy(name));
    }
    let show = by_folder.keys().next().map(|dir| dir.to_path_buf()).or_else(|| unrecovered.unreadable.keys().next().and_then(|dir| dir.parent()).map(Path::to_path_buf));
    for (dir, names) in by_folder {
        let place = fs::display_path(dir);
        paragraphs.push(match named(&names) {
            (names, 0) => olo_kit::tr!("{} couldn’t be put back in the Trash. Look in “{}”.", names, place).to_string(),
            (names, more) => olo_kit::tr!("{} and {} more couldn’t be put back in the Trash. Look in “{}”.", names, more, place).to_string(),
        });
    }
    for (dir, error) in &unrecovered.unreadable {
        let place = fs::display_path(dir);
        let folder = olo_kit::tr!("Some items may still be in “{}”, but Tracker couldn’t read that folder.", place);
        let reason = olo_kit::tr!("The system’s reason: {}.", system_reason(error).trim_end_matches('.'));
        paragraphs.push(format!("{folder} {reason}"));
    }
    Some(Leftovers { title: "Empty Trash", message: format!("{title}\n\n{}", paragraphs.join("\n\n")), show })
}

impl Drop for StageDir {
    fn drop(&mut self) {
        if let Some(left) = self.clean(false) {
            tracing::warn!("{}", left.message);
        }
    }
}

/// What an emptying's folder in the Trash is called (".emptying 2", …).
const EMPTYING: &str = ".emptying";

/// Whether `name` is an emptying's folder: ".emptying", or ".emptying N".
/// Nothing else that begins so is one (a folder of someone's called
/// ".emptying-notes" had what was in its `files` put into the Trash).
fn is_stage(name: &OsStr) -> bool {
    match name.to_str().and_then(|n| n.strip_prefix(EMPTYING)) {
        Some("") => true,
        Some(rest) => rest.strip_prefix(' ').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())),
        None => false,
    }
}

/// The Trash's `files` and `info` are folders of its own, where they are
/// there: a link in place of one is refused, and nothing it leads to is
/// touched (swapped into a stage and emptied there, a `files` that was a
/// link had the folder it led to emptied).
fn real_folders(files: &Path, info: &Path) -> io::Result<()> {
    for dir in [files, info] {
        if sfs::symlink_metadata(dir).is_ok_and(|m| !m.is_dir()) {
            return Err(io::Error::other(format!("“{}” isn’t a folder of the Trash’s own (a link, or a file): nothing was emptied", dir.display())));
        }
    }
    Ok(())
}

/// Which item one is, and when it last changed, which a move into the Trash or
/// out of it does too.
type AsItIs = (u64, u64, i64, i64);

/// The items in the Trash as an emptying was asked for, by name: how each was,
/// or why that can't be told.
type Began = HashMap<OsString, io::Result<AsItIs>>;

fn as_it_is(item: &Path) -> io::Result<AsItIs> {
    #[cfg(test)]
    if tests::IDENTITY_LOOKUP_ERROR.with_borrow(|failure| failure.as_deref() == Some(item)) {
        return Err(io::Error::from_raw_os_error(libc::EACCES));
    }
    sfs::symlink_metadata(item).map(|there| as_it_was(&there))
}

fn as_it_was(item: &sfs::Metadata) -> AsItIs {
    (item.dev(), item.ino(), item.ctime(), item.ctime_nsec())
}

/// Which item one is, and when a file was last written and how long it is: what
/// a move leaves as it is, and an edit doesn't. (A folder is only which it is:
/// some disks write in one that has another parent.)
fn as_written(item: &sfs::Metadata) -> (u64, u64, Option<(i64, i64, u64)>) {
    (item.dev(), item.ino(), (!item.is_dir()).then(|| (item.mtime(), item.mtime_nsec(), item.len())))
}

fn trash_rename(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    if let Some(error) = tests::rename_refusal(from) {
        return Err(io::Error::from_raw_os_error(error));
    }
    fs::rename_new(from, to)
}

fn stage_entries(dir: &Path) -> io::Result<sfs::ReadDir> {
    #[cfg(test)]
    if let Some(error) = tests::STAGE_READ_ERROR.get() {
        return Err(io::Error::from_raw_os_error(error));
    }
    sfs::read_dir(dir)
}

/// Each item in `goes`, and its record in `info`, moved into a stage's
/// (`old_files`, `old_info`): what an emptying does where the two folders
/// can't be swapped. Only items still as they were when it `began` go. An
/// item whose record can't go with it goes back: it stays in the Trash with
/// its record. If that move back also fails, the staged item is kept for
/// recovery. Report refusals in both locations.
#[allow(clippy::too_many_arguments)]
fn move_each(
    trash: &Path,
    stage: &Path,
    goes: &BTreeSet<OsString>,
    began: &Began,
    unstaged: &mut Vec<Stayed>,
    staged: &mut Vec<Stayed>,
    journal: &mut File,
    protected: &ProtectedRecords,
    check: &mut dyn FnMut() -> io::Result<()>,
    survivors: &mut Survivors<'_>,
) -> (StagedItems, BTreeSet<OsString>, io::Result<()>) {
    let (files, info) = (trash.join("files"), trash.join("info"));
    let mut entries = StagedItems::new();
    let mut moved = BTreeSet::new();
    // (Each file as its own move here left it, by which it is: that is a
    // change to its other names too, and they go all the same. An edit
    // since is another.)
    let mut ours: HashMap<(u64, u64), AsItIs> = HashMap::new();
    let (old_files, old_info) = (stage.join("files"), stage.join("info"));
    for name in goes {
        if let Err(error) = check() {
            return (entries, moved, Err(error));
        }
        let Some(Ok(was)) = began.get(name) else { continue };
        let (from, to) = (files.join(name), old_files.join(name));
        let (record_path, old_record) = (info.join(record_name(name)), old_info.join(record_name(name)));
        // (Its record first: one that is there only once the item has
        // moved is of what has its name by then.)
        let record = if protected.contains_key(name) {
            Ok(None)
        } else {
            Record::at(record_path.clone())
        };
        let record = match record {
            Ok(record) => record,
            Err(error) => {
                if sfs::symlink_metadata(&from).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
                    continue;
                }
                unstaged.push(Stayed { name: name.clone(), why: Why::of(&error), partial: false });
                continue;
            }
        };
        let looked_at = match EntryIdentity::at(&from).and_then(|_| sfs::symlink_metadata(&from)) {
            Ok(meta) => meta,
            Err(error) => {
                if error.kind() == io::ErrorKind::NotFound {
                    continue;
                }
                unstaged.push(Stayed { name: name.clone(), why: Why::of(&error), partial: false });
                continue;
            }
        };
        let is = as_it_was(&looked_at);
        if is != *was && ours.get(&(was.0, was.1)) != Some(&is) {
            continue;
        }
        let mut observed = StagedItem {
            item: EntryIdentity { dev: looked_at.dev(), ino: looked_at.ino() },
            remove: false,
            record: record.as_ref().map(|r| EntryIdentity { dev: r.id.0, ino: r.id.1 }),
        };
        // Record intent before renaming. Recovery checks the identities at
        // the destination, even when the process did not finish staging.
        if let Err(error) = journal_entry(journal, &StageEntry::Item(name.clone(), observed)) {
            unstaged.push(Stayed { name: name.clone(), why: Why::of(&error), partial: false });
            return (entries, moved, Err(error));
        }
        #[cfg(test)]
        tests::meanwhile(tests::Then::Journaled, &from);
        if let Err(error) = check() {
            return (entries, moved, Err(error));
        }
        // Recheck after journal sync: a directory can gain a child while the
        // journal flushes, changing its ctime without changing `(dev, ino)`.
        match EntryIdentity::at(&from).and_then(|_| sfs::symlink_metadata(&from)) {
            Ok(meta) if as_it_was(&meta) == is => {}
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                unstaged.push(Stayed { name: name.clone(), why: Why::of(&error), partial: false });
                continue;
            }
        }
        #[cfg(test)]
        tests::meanwhile(tests::Then::Goes, &from);
        let mut proof = record.as_ref().and_then(|_| survivors.hold(&from, &from, false));
        if let Err(error) = trash_rename(&from, &to) {
            if error.kind() == io::ErrorKind::NotFound && sfs::symlink_metadata(&from).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
                continue;
            }
            unstaged.push(Stayed { name: name.clone(), why: Why::of(&error), partial: false });
            continue;
        }
        #[cfg(test)]
        tests::meanwhile(tests::Then::Went, &from);
        // (What went is what was looked at, or it goes back.)
        let outcome = sfs::symlink_metadata(&to).and_then(|there| {
            #[cfg(test)]
            tests::meanwhile(tests::Then::RecordGoes, &from);
            if as_written(&there) != as_written(&looked_at) {
                return Ok(None);
            }
            proof = proof.take().filter(|(_, pair)| pair.record_unchanged());
            let record_moved = match &record {
                Some(rec) => rec.move_to(&old_record)?,
                None => true,
            };
            Ok(record_moved.then(|| as_it_was(&there)))
        });
        match outcome {
            Ok(Some(is)) => {
                survivors.in_stage(name, &to, proof);
                ours.insert((is.0, is.1), is);
                observed.remove = true;
                entries.insert(name.clone(), observed);
                moved.insert(name.clone());
            }
            Ok(None) => {
                // Item was replaced/edited meanwhile, or record changed: put back quietly.
                if trash_rename(&to, &from).is_err() {
                    entries.insert(name.clone(), observed);
                    staged.push(Stayed { name: name.clone(), why: Why::of(&io::Error::from_raw_os_error(libc::ESTALE)), partial: false });
                }
            }
            Err(error) => {
                let failure = Stayed { name: name.clone(), why: Why::of(&error), partial: false };
                if observed.item.matches(&to) && trash_rename(&to, &from).is_ok() {
                    // The item moved twice. Its record must never have moved.
                    survivors.back(&from, proof.filter(|(_, pair)| pair.record_unchanged()));
                    unstaged.push(failure);
                } else {
                    entries.insert(failure.name.clone(), observed);
                    staged.push(failure);
                }
            }
        }
    }
    (entries, moved, check())
}

/// Records in a stage's `old_info` given back to the Trash's `info`, where
/// they are of something put in the Trash as it was being swapped out: no
/// item of that name in the stage, one in the Trash with no record, and the
/// record written since just before the emptying began (`since`). A Delete
/// between an emptying's two swaps lands in the new `files` with its record
/// in the old `info`: the record was deleted with the stage, and the item
/// left in the Trash with nowhere to be put back to.
fn return_records(old_files: &Path, old_info: &Path, files: &Path, info: &Path, since: std::time::SystemTime, contents: &StageContents, restored: &BTreeSet<OsString>) {
    let Ok(entries) = sfs::read_dir(old_info) else { return };
    let since = since.checked_sub(std::time::Duration::from_secs(10)).unwrap_or(since);
    for e in entries.flatten() {
        let record = e.file_name();
        let Some(item) = Path::new(&record).file_stem().filter(|_| Path::new(&record).extension().is_some_and(|x| x == "trashinfo")) else { continue };
        if contents.protected.contains_key(item) || contents.restoring.contains_key(item) || restored.contains(item) {
            continue;
        }
        if sfs::symlink_metadata(old_files.join(item)).is_ok() || sfs::symlink_metadata(files.join(item)).is_err() {
            continue;
        }
        if !e.metadata().and_then(|m| m.modified()).is_ok_and(|at| at >= since) {
            continue;
        }
        // (Never over a record that is there: `rename_new`.)
        let _ = trash_rename(&e.path(), &info.join(&record));
    }
}

fn trash_stages(trash: &Path) -> io::Result<Vec<PathBuf>> {
    sfs::read_dir(trash)?
        .filter_map(|entry| match entry {
            Ok(entry) if is_stage(&entry.file_name()) => Some(Ok(entry.path())),
            Ok(_) => None,
            Err(error) => Some(Err(error)),
        })
        .collect()
}

/// A record still in the Trash may belong to an older stage's item.
fn protected_records(stages: &[PathBuf], live_files: &Path, info: &Path, kept: &mut Unrecovered) -> ProtectedRecords {
    let mut protected = ProtectedRecords::new();
    for stage in stages {
        let files = stage.join("files");
        let old_info = stage.join("info");
        let contents = match read_stage_contents(stage) {
            Ok(contents) => contents,
            Err(error) => {
                if retire_empty_stage(stage) {
                    continue;
                }
                tracing::warn!(folder = ?stage, %error, "tracker: could not read a Trash stage journal");
                kept.item(STAGE_JOURNAL.into(), stage);
                continue;
            }
        };
        match sfs::read_dir(&files) {
            Ok(entries) => {
                for entry in entries {
                    let entry = match entry {
                        Ok(entry) => entry,
                        Err(error) => {
                            kept.unreadable(&files, error);
                            continue;
                        }
                    };
                    let name = entry.file_name();
                    if contents.protected.contains_key(&name) {
                        continue;
                    }
                    let expected = match &contents.staged {
                        Some(items) => {
                            let Some(item) = items.get(&name) else { continue };
                            let Some(record) = item.record else { continue };
                            Some((item.item, record))
                        }
                        None => match contents.restoring.get(&name) {
                            Some(restoring) => Some((restoring.item, restoring.record)),
                            None if contents.swapped => continue,
                            None => None,
                        },
                    };
                    if let Some((item, _)) = expected {
                        match EntryIdentity::at(&entry.path()) {
                            Ok(actual) if actual == item => {}
                            Ok(_) => continue,
                            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                            Err(error) => {
                                kept.unreadable(&files, error);
                                continue;
                            }
                        }
                    } else {
                        // With no recorded identity, a live pair belongs
                        // to the live item.
                        match sfs::symlink_metadata(live_files.join(&name)) {
                            Ok(_) => continue,
                            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                            Err(error) => {
                                kept.unreadable(live_files, error);
                                continue;
                            }
                        }
                    }
                    let record = record_name(&name);
                    let staged_record = old_info.join(&record);
                    match record_identity(&staged_record) {
                        Ok(Some(_)) if contents.owns_record(&name, &staged_record) => {}
                        Ok(_) => match record_identity(&info.join(&record)) {
                            Ok(Some(identity)) if expected.is_none_or(|(_, record)| record == identity) => {
                                protected.insert(name, identity);
                            }
                            Ok(_) => {}
                            Err(error) => kept.unreadable(info, error),
                        },
                        Err(error) => kept.unreadable(&old_info, error),
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => kept.unreadable(&files, error),
        }
    }
    protected
}

/// After a swap, return records belonging to an older stage before
/// trying to restore its items. A refused return leaves the record here.
fn restore_protected_records(stage: &Path, files: &Path, info: &Path, contents: &StageContents, blocked: &BTreeSet<OsString>, claims: &MissingClaims, exact_only: bool) {
    if contents.staged.is_some() || claims.unreadable_files || (!exact_only && claims.unreadable_info) {
        return;
    }
    for (name, identity) in &contents.protected {
        let exact = claims.names.get(name).map(|count| &count.exact);
        let selected = if exact_only { exact.and_then(|exact| exact.get(identity)) == Some(&1) } else { exact.is_none_or(BTreeMap::is_empty) };
        if !selected || blocked.contains(name) {
            continue;
        }
        let record = record_name(name);
        let from = stage.join("info").join(&record);
        if identity.matches(&from) && sfs::symlink_metadata(files.join(name)).is_err_and(|error| error.kind() == io::ErrorKind::NotFound) {
            let _ = trash_rename(&from, &info.join(record));
        }
    }
}

fn blocked_protected_records(stage: &Path, contents: &StageContents) -> BTreeSet<OsString> {
    if contents.staged.is_some() {
        return BTreeSet::new();
    }
    contents.protected.keys().filter(|name| !record_identity(&stage.join("info").join(record_name(name))).is_ok_and(|identity| identity.is_none())).cloned().collect()
}

/// Reserve the names of items whose records have yet to be reunited with
/// them. A recorded identity has priority over a legacy name-only claim.
fn collect_missing_claims(stage: &Path, contents: &StageContents, claims: &mut MissingClaims, kept: &mut Unrecovered) {
    let (files, info) = (stage.join("files"), stage.join("info"));
    let mut names = BTreeSet::new();
    let mut incomplete = false;
    match unverified_stage_entries(&files) {
        Ok(entries) => {
            for entry in entries {
                match entry {
                    Ok(entry) => {
                        names.insert(entry.file_name());
                    }
                    Err(error) => {
                        incomplete = true;
                        kept.unreadable(&files, error);
                    }
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return,
        Err(error) => {
            incomplete = true;
            kept.unreadable(&files, error);
        }
    }
    if incomplete {
        claims.unreadable_files = true;
        if let Some(staged) = &contents.staged {
            names.extend(staged.keys().cloned());
        }
        names.extend(contents.restoring.keys().cloned());
    }
    for name in names {
        let Some(kind) = contents.claim_kind(&name) else { continue };
        let path = files.join(&name);
        let expected = contents.staged.as_ref().and_then(|items| items.get(&name)).map(|item| item.item).or_else(|| contents.restoring.get(&name).map(|item| item.item));
        if let Some(expected) = expected {
            match EntryIdentity::at(&path) {
                Ok(actual) if actual == expected => {}
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => kept.unreadable(&files, error),
            }
        }
        let record = info.join(record_name(&name));
        match record_identity(&record) {
            Ok(Some(_)) if contents.owns_record(&name, &record) => continue,
            Err(error) => kept.unreadable(&info, error),
            Ok(_) => {}
        }
        claims.add(name, kind);
    }
    claims.note_unreadable_folders(kept);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RestorePass {
    All,
    Exact,
    Remaining,
}

/// Swap two paths, atomically (both stay there throughout).
fn exchange(a: &Path, b: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let (ca, cb) = (std::ffi::CString::new(a.as_os_str().as_bytes())?, std::ffi::CString::new(b.as_os_str().as_bytes())?);
    // SAFETY: two NUL-terminated paths, relative to nothing.
    let r = unsafe { libc::renameat2(libc::AT_FDCWD, ca.as_ptr(), libc::AT_FDCWD, cb.as_ptr(), libc::RENAME_EXCHANGE) };
    if r == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// An emptying cut short: what is left in `old_files` (and its records in
/// `old_info`) back in the Trash, under names free there. An item with a
/// folder that hasn't its own mode again (`unshut`: `restore_modes`) stays,
/// for the next emptying to try.
#[allow(clippy::too_many_arguments)]
fn put_back(
    stage: &Path,
    files: &Path,
    info: &Path,
    contents: &mut StageContents,
    blocked: &BTreeSet<OsString>,
    claims: &mut MissingClaims,
    pass: RestorePass,
    unshut: &io::Result<Vec<Unshut>>,
) -> (Vec<(OsString, OsString)>, Unrecovered) {
    put_back_but(&BTreeSet::new(), stage, files, info, contents, blocked, claims, pass, unshut, &mut Survivors::default())
}

/// [`put_back`] of all but the items `goes`.
#[allow(clippy::too_many_arguments)]
fn put_back_but(
    goes: &BTreeSet<OsString>,
    stage: &Path,
    files: &Path,
    info: &Path,
    contents: &mut StageContents,
    blocked: &BTreeSet<OsString>,
    claims: &mut MissingClaims,
    pass: RestorePass,
    unshut: &io::Result<Vec<Unshut>>,
    survivors: &mut Survivors<'_>,
) -> (Vec<(OsString, OsString)>, Unrecovered) {
    let (old_files, old_info) = (stage.join("files"), stage.join("info"));
    let (old_files, old_info) = (old_files.as_path(), old_info.as_path());
    let mut back = Vec::new();
    let mut kept = Unrecovered::default();
    let mut names = Vec::new();
    match stage_entries(old_files) {
        Ok(left) => {
            for entry in left {
                match entry {
                    Ok(entry) => names.push(entry.file_name()),
                    Err(error) => kept.unreadable(old_files, error),
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return (back, kept),
        Err(error) => {
            kept.unreadable(old_files, error);
            return (back, kept);
        }
    }
    names.sort();
    for name in names.into_iter().filter(|name| !goes.contains(name)) {
        let from = old_files.join(&name);
        let from_record = old_info.join(record_name(&name));
        let staged_item = contents.staged.as_ref().and_then(|entries| entries.get(&name)).copied();
        let exact = staged_item.and_then(|item| item.record).is_some() || contents.restoring.contains_key(&name);
        if pass != RestorePass::All && (pass == RestorePass::Exact) != exact {
            continue;
        }
        if unshut.as_ref().map_or(true, |unshut| unshut.iter().any(|u| u.item == name)) {
            kept.item(name, old_files);
            continue;
        }
        if contents.staged.is_some() && !staged_item.is_some_and(|item| item.item.matches(&from)) {
            kept.item(name, old_files);
            continue;
        }
        let identity = match staged_item.map(|item| Ok(item.item)).unwrap_or_else(|| EntryIdentity::at(&from)) {
            Ok(identity) => identity,
            Err(_) => {
                kept.item(name, old_files);
                continue;
            }
        };
        let restoring = contents.restoring.get(&name).copied();
        if restoring.is_some_and(|expected| expected.item != identity) {
            kept.item(name, old_files);
            continue;
        }
        let protected = contents.protected.contains_key(&name);
        let known_recordless = staged_item.is_some_and(|item| item.record.is_none());
        let slots_of = |record: &Record| {
            let names = || sfs::read_dir(info)?.map(|e| Ok(e?.file_name())).collect::<io::Result<Vec<_>>>();
            if record.links > 1 { olo_files::trash::slots_of(names()?, |other| Ok(Record::at(info.join(other))?.is_some_and(|other| other.id == record.id))) } else { Ok(Vec::new()) }
        };
        let is_free = |slot: &OsStr| sfs::symlink_metadata(files.join(slot)).is_err_and(|e| e.kind() == io::ErrorKind::NotFound);
        let (own_record, mut slots) = if protected || known_recordless {
            (None, Vec::new())
        } else {
            match Record::at(from_record.clone()) {
                Ok(Some(rec))
                    if staged_item.is_none_or(|item| item.record == Some(EntryIdentity { dev: rec.id.0, ino: rec.id.1 }))
                        && restoring.is_none_or(|expected| expected.record == EntryIdentity { dev: rec.id.0, ino: rec.id.1 }) =>
                {
                    let Ok(slots) = slots_of(&rec) else {
                        kept.item(name, old_files);
                        continue;
                    };
                    (Some(rec), slots)
                }
                Ok(None) => (None, Vec::new()),
                _ => {
                    kept.item(name, old_files);
                    continue;
                }
            }
        };
        let record = own_record.as_ref().map(|r| EntryIdentity { dev: r.id.0, ino: r.id.1 });
        let claim = if record.is_none() { contents.claim_kind(&name) } else { None };

        // A record that is still in the Trash belongs to its original name
        // (or to a slot a daemon already hard-linked for it).
        if let Some(kind) = claim {
            if matches!(kind, ClaimKind::NameOnly) && (blocked.contains(&name) || claims.unreadable_files || claims.unreadable_info) {
                kept.item(name, old_files);
                continue;
            }
            let live_record = info.join(record_name(&name));
            let live_rec = match Record::at(live_record.clone()) {
                Ok(rec) => rec,
                Err(_) => {
                    kept.item(name, old_files);
                    continue;
                }
            };
            let live_slots = match live_rec.as_ref() {
                Some(rec) => match slots_of(rec) {
                    Ok(slots) => slots,
                    Err(_) => {
                        kept.item(name, old_files);
                        continue;
                    }
                },
                None => Vec::new(),
            };
            let may_claim = if staged_item.is_some() || restoring.is_some() || live_slots.iter().any(|slot| is_free(slot)) {
                true
            } else {
                // A live file with this name has its own record.
                match sfs::symlink_metadata(files.join(&name)) {
                    Ok(_) => false,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => true,
                    Err(_) => {
                        kept.item(name, old_files);
                        continue;
                    }
                }
            };
            if may_claim {
                if !claims.allows(&name, kind) {
                    kept.item(name, old_files);
                    continue;
                }
                match live_rec {
                    Some(rec)
                        if staged_item.and_then(|item| item.record).is_none_or(|expected| expected == EntryIdentity { dev: rec.id.0, ino: rec.id.1 })
                            && restoring.is_none_or(|expected| expected.record == EntryIdentity { dev: rec.id.0, ino: rec.id.1 }) =>
                    {
                        let actual = EntryIdentity { dev: rec.id.0, ino: rec.id.1 };
                        let mut restored_here = false;
                        for target in live_slots.iter().cloned().chain(std::iter::once(name.clone())) {
                            if !is_free(&target) || (target != name && blocked.contains(&target)) {
                                continue;
                            }
                            let target_rec = info.join(record_name(&target));
                            if identity.matches(&from) && actual.matches(&target_rec) && trash_rename(&from, &files.join(&target)).is_ok() {
                                let gone = |path: &Path| {
                                    if matches!(Record::at(path.to_owned()), Ok(Some(r)) if r.id == rec.id) {
                                        let _ = sfs::remove_file(path);
                                    }
                                };
                                live_slots.iter().filter(|slot| **slot != target && is_free(slot)).for_each(|slot| gone(&info.join(record_name(slot))));
                                if target != name && is_free(&name) {
                                    gone(&live_record);
                                }
                                claims.release(&name, kind);
                                back.push((name.clone(), target));
                                restored_here = true;
                                break;
                            }
                        }
                        if !restored_here {
                            kept.item(name, old_files);
                        }
                        continue;
                    }
                    None if staged_item.is_none_or(|item| item.record.is_none()) && restoring.is_none() => {}
                    _ => {
                        kept.item(name, old_files);
                        continue;
                    }
                }
            }
        }

        // Pre-linked daemon slots first, then its own name, then numbered names.
        // Move the item and its staged record together without replacing either destination.
        slots.retain(|slot| !blocked.contains(slot));
        let mut done = false;
        for target in slots.iter().cloned().chain((0..1000u32).map(|attempt| fs::trash_name(&name, attempt + 1))) {
            if claims.unreadable_info && (record.is_none() || target != name) {
                break;
            }
            if blocked.contains(&target) || protected && target == name {
                continue;
            }
            if claims.names.contains_key(&target) && !(target == name && claim.is_some_and(|kind| claims.allows(&name, kind))) {
                continue;
            }
            let (to, to_record) = (files.join(&target), info.join(record_name(&target)));
            match sfs::symlink_metadata(&to) {
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => break,
            }
            let already = match Record::at(to_record.clone()) {
                Ok(Some(rec)) => Some(EntryIdentity { dev: rec.id.0, ino: rec.id.1 }),
                Ok(None) => None,
                Err(_) => break,
            };
            if already.is_some() && already != record {
                continue;
            }
            if !identity.matches(&from) || record.is_some_and(|record| !record.matches(&from_record)) {
                break;
            }
            if let Some(record) = record {
                let restoring = RestoringItem { item: identity, record };
                if contents.note_restore(stage, &name, restoring).is_err() {
                    break;
                }
            }
            if !identity.matches(&from) || record.is_some_and(|record| !record.matches(&from_record)) {
                break;
            }
            // Reserve the record in live `info` BEFORE publishing the item so no crash between
            // the two can leave an item in live Trash without its record: hard-link where the
            // filesystem supports it, or rename for the item's own name on a one-name filesystem.
            let mut proof = None;
            let mut reserved: Option<bool> = None;
            if let Some(own) = own_record.as_ref().filter(|_| already.is_none()) {
                proof = survivors.hold(&files.join(&name), &from, contents.staged.is_some());
                let linked = match hard_link(&own.path, &to_record) {
                    Err(e) if target == name && olo_files::trash::links_nothing(&e) => trash_rename(&own.path, &to_record).map(|()| false),
                    linked => linked.map(|()| true),
                };
                match linked {
                    Ok(by_link) => reserved = Some(by_link),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(_) => break,
                }
            }
            let proof = proof.filter(|(_, pair)| pair.item_unchanged());
            let moved = trash_rename(&from, &to);
            match moved {
                Ok(()) => match EntryIdentity::at(&to) {
                    Ok(actual) if actual == identity => {
                        if let Some(own) = &own_record {
                            let gone = |path: &Path| {
                                if matches!(Record::at(path.to_owned()), Ok(Some(r)) if r.id == own.id) {
                                    let _ = sfs::remove_file(path);
                                }
                            };
                            slots.iter().filter(|slot| **slot != target && is_free(slot)).for_each(|slot| gone(&info.join(record_name(slot))));
                            if reserved != Some(false) && own.path != to_record {
                                gone(&own.path);
                            }
                        }
                        if let Some(kind) = claim {
                            claims.release(&name, kind);
                        }
                        survivors.back(&to, proof);
                        back.push((name.clone(), target));
                        done = true;
                        break;
                    }
                    Err(error) => {
                        // The rename succeeded but Tracker can't verify
                        // the destination. Report it and keep both record
                        // names for the next recovery.
                        kept.unreadable(files, error);
                        done = !identity.matches(&from);
                        break;
                    }
                    Ok(_) => {
                        // Proven different inode at `to`: roll back our reservation if `from` did
                        // not land there, and stop trying further slots for this item.
                        if let Some(own) = &own_record {
                            let gone = |path: &Path| {
                                if matches!(Record::at(path.to_owned()), Ok(Some(r)) if r.id == own.id) {
                                    let _ = sfs::remove_file(path);
                                }
                            };
                            match reserved {
                                Some(true) => gone(&to_record),
                                Some(false) => {
                                    if matches!(Record::at(to_record.clone()), Ok(Some(r)) if r.id == own.id) {
                                        let _ = trash_rename(&to_record, &own.path);
                                    }
                                }
                                None => {}
                            }
                        }
                        done = !identity.matches(&from);
                        break;
                    }
                },
                Err(e) => {
                    if let Some(own) = &own_record {
                        let gone = |path: &Path| {
                            if matches!(Record::at(path.to_owned()), Ok(Some(r)) if r.id == own.id) {
                                let _ = sfs::remove_file(path);
                            }
                        };
                        match reserved {
                            Some(true) => gone(&to_record),
                            Some(false) => {
                                if matches!(Record::at(to_record.clone()), Ok(Some(r)) if r.id == own.id) {
                                    let _ = trash_rename(&to_record, &own.path);
                                }
                            }
                            None => {}
                        }
                    }
                    if e.kind() == io::ErrorKind::AlreadyExists {
                        // Reserving and releasing the record changed its stamp.
                        // Verify the rollback before trying a numbered name.
                        survivors.in_stage(&name, &from, proof.filter(|(_, pair)| pair.item_unchanged()));
                        continue;
                    }
                    break;
                }
            }
        }
        if !done {
            kept.item(name, old_files);
        }
    }
    (back, kept)
}

/// A record there is at `path`: which file it is, and how many names it has.
struct Record {
    path: PathBuf,
    id: (u64, u64),
    links: u64,
}

impl Record {
    /// None where there is none, or can't be: an item's name can be so long
    /// that its record's would be too long.
    fn at(path: PathBuf) -> io::Result<Option<Record>> {
        use std::os::unix::fs::MetadataExt as _;
        #[cfg(test)]
        {
            tests::before_look(&path)?;
            if tests::IDENTITY_LOOKUP_ERROR.with_borrow(|failure| failure.as_deref() == Some(path.as_path())) {
                return Err(io::Error::from_raw_os_error(libc::EACCES));
            }
        }
        match sfs::symlink_metadata(&path) {
            Ok(there) => Ok(Some(Record { path, id: (there.dev(), there.ino()), links: there.nlink() })),
            Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ENAMETOOLONG) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// It given the name `to`: whether it was still the one there, and is the
    /// one that went. Another goes back.
    fn move_to(&self, to: &Path) -> io::Result<bool> {
        let is_at = |path: &Path| Ok::<_, io::Error>(Record::at(path.to_owned())?.is_some_and(|there| there.id == self.id));
        if !is_at(&self.path)? {
            return Ok(false);
        }
        trash_rename(&self.path, to)?;
        let went = is_at(to);
        if !matches!(went, Ok(true)) {
            let _ = trash_rename(to, &self.path);
        }
        went
    }
}

/// `path` given the name `to` too.
fn hard_link(path: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    tests::before_link()?;
    sfs::hard_link(path, to)
}

/// An item's record's name: its own and ".trashinfo".
fn record_name(name: &std::ffi::OsStr) -> std::ffi::OsString {
    let mut record = name.to_os_string();
    record.push(".trashinfo");
    record
}

fn sweep_stage_entries(dir: &Path) -> io::Result<sfs::ReadDir> {
    #[cfg(test)]
    if tests::SWEEP_READ_ERROR.with_borrow_mut(|failure| {
        if failure.as_deref() == Some(dir) {
            failure.take();
            true
        } else {
            false
        }
    }) {
        return Err(io::Error::from_raw_os_error(libc::EIO));
    }
    sfs::read_dir(dir)
}

/// Remove records left in the stage's `info` after their items left
/// `files`. Keep the record if the item is still there or the lookup
/// failed. A host daemon may have put a record in the Trash while we
/// were staging it. Try to return that record to the live `info` folder
/// without replacing a newer record of the same name.
fn sweep_orphan_records(stage: &Path, live_files: &Path, live_info: &Path, contents: &StageContents, restored: &BTreeSet<OsString>, kept: &mut Unrecovered) {
    use std::os::unix::ffi::OsStrExt as _;
    let (old_files, old_info) = (stage.join("files"), stage.join("info"));
    // A failed listing leaves records untouched. Cleanup can remove the
    // stage only after verifying that both of its folders are empty.
    let entries = match sweep_stage_entries(&old_info) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return,
        Err(error) => {
            kept.unreadable(&old_info, error);
            return;
        }
    };
    let held = File::open(stage).ok();
    for e in entries {
        let e = match e {
            Ok(e) => e,
            Err(error) => {
                kept.unreadable(&old_info, error);
                continue;
            }
        };
        let name = e.file_name();
        let Some(stem) = name.as_bytes().strip_suffix(b".trashinfo").map(OsStr::from_bytes) else {
            kept.item(name, &old_info);
            continue;
        };
        let duplicate_live_record = contents.restoring.get(stem).is_some_and(|restoring| {
            restoring.record.matches(&e.path())
                && sfs::symlink_metadata(e.path()).is_ok_and(|meta| meta.nlink() > 1)
                && (restoring.record.matches(&live_info.join(&name))
                    || sfs::read_dir(live_info).is_ok_and(|entries| {
                        entries
                            .flatten()
                            .any(|live| live.file_name().as_bytes().ends_with(b".trashinfo") && restoring.record.matches(&live.path()))
                    }))
        });
        if !duplicate_live_record && !contents.owns_record(stem, &e.path()) {
            kept.item(name, &old_info);
            continue;
        }
        match sfs::symlink_metadata(old_files.join(stem)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if duplicate_live_record {
                    if sfs::remove_file(e.path()).is_err() {
                        kept.item(name, &old_info);
                    }
                    continue;
                }
                if !contents.owns_record(stem, &e.path()) {
                    kept.item(name, &old_info);
                    continue;
                }
                // For an unjournaled/swapped stage, a recent record or one whose name exists in
                // live `files` (not just restored by this pass) may belong to a concurrent daemon
                // move: return it to `live_info`.
                let live_absent = sfs::symlink_metadata(live_files.join(stem)).is_err_and(|err| err.kind() == io::ErrorKind::NotFound);
                let has_gone = contents.staged.is_some()
                    || restored.contains(stem)
                    || (live_absent
                        && held
                            .as_ref()
                            .is_some_and(|held| e.metadata().is_ok_and(|record| olo_files::trash::has_gone_with_its_item((record.mtime(), record.mtime_nsec()), held))));
                if !has_gone {
                    match trash_rename(&e.path(), &live_info.join(&name)) {
                        Ok(()) => continue,
                        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(_) => {
                            kept.item(name, &old_info);
                            continue;
                        }
                    }
                }
                if sfs::remove_file(e.path()).is_err() {
                    kept.item(name, &old_info);
                }
            }
            Err(error) => kept.unreadable(&old_files, error),
            Ok(_) => {}
        }
    }
}

/// A stage's folders removed (`files`, `info`, then the stage), each only
/// when empty: what couldn't be put back stays there, for the next emptying.
/// So does the stage where the modes it keeps are wanted still: they couldn't
/// be read, or one is of a folder that hasn't its own again (`unshut`), or
/// that may not have it on the disk (`restored`, tried once more here: from the
/// next emptying on its owner can have given it another).
fn close_stage(stage: &Path, trash_files: &Path, contents: &StageContents, unshut: io::Result<Vec<Unshut>>, mut restored: Restored) {
    let mut all_shut = unshut.is_ok_and(|unshut| unshut.is_empty());
    if restored.left().is_some() {
        all_shut &= restore_modes(stage, trash_files, contents, &mut restored).is_ok_and(|unshut| unshut.is_empty());
    }
    if !all_shut || restored.are_wanted() {
        return;
    }
    let (files, info) = (stage.join("files"), stage.join("info"));
    let empty = |dir: &Path| match sfs::read_dir(dir) {
        Ok(mut entries) => entries.next().is_none(),
        Err(error) => error.kind() == io::ErrorKind::NotFound,
    };
    if !empty(&files) || !empty(&info) {
        return;
    }
    let _ = sfs::remove_dir(&info);
    let _ = sfs::remove_dir(&files);
    if [&files, &info].iter().all(|dir| sfs::symlink_metadata(dir).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)) {
        let _ = sfs::remove_file(stage.join(MODES));
        let _ = sfs::remove_file(stage.join(STAGE_JOURNAL));
        let _ = sfs::remove_dir(stage);
    }
}

/// A journal that was never finished need not block recovery if the stage
/// has no items or records. close_stage verifies both directories first.
fn retire_empty_stage(stage: &Path) -> bool {
    if !sfs::symlink_metadata(stage).is_ok_and(|metadata| metadata.is_dir()) {
        return false;
    }
    let trash_files = stage.parent().map_or_else(|| stage.join("files"), |t| t.join("files"));
    let mut restored = Restored::default();
    let contents = StageContents::default();
    let unshut = restore_modes(stage, &trash_files, &contents, &mut restored);
    close_stage(stage, &trash_files, &contents, unshut, restored);
    ["files", "info", STAGE_JOURNAL].iter().all(|name| sfs::symlink_metadata(stage.join(name)).is_err_and(|error| error.kind() == io::ErrorKind::NotFound))
}
/// Only one process may empty or recover this Trash at a time. `Locked`
/// unlocks the folder before closing it. Otherwise a child between fork
/// and exec can keep the lock and make startup recovery skip the Trash.
fn trash_turn(trash: &Path, wait: &mut dyn FnMut() -> io::Result<()>) -> io::Result<Locked> {
    loop {
        match Locked::new(File::open(trash)?) {
            Ok(turn) => return Ok(turn),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => wait()?,
            Err(e) => return Err(e),
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        wait()?;
    }
}

/// What an emptying that never finished left in the Trash's hidden stages
/// — Tracker killed, the power gone, a logout — put back where the person
/// sees it: each item with its record, each folder with its own mode. Done
/// as Tracker starts (and by every emptying, for the stages before its
/// own), never while an emptying runs. Return how many items came back
/// and the names and folders of those still in a stage.
pub fn recover_trash(trash: &Path) -> (usize, Unrecovered) {
    let Ok(_turn) = trash_turn(trash, &mut || Err(io::ErrorKind::WouldBlock.into())) else { return (0, Unrecovered::default()) };
    let Ok(entries) = sfs::read_dir(trash) else { return (0, Unrecovered::default()) };
    let stages: Vec<PathBuf> = entries.flatten().filter(|e| is_stage(&e.file_name())).map(|e| e.path()).collect();
    if stages.is_empty() {
        return (0, Unrecovered::default());
    }
    let (files, info) = (trash.join("files"), trash.join("info"));
    if real_folders(&files, &info).is_err() {
        return (0, Unrecovered::default());
    }
    let _ = sfs::create_dir_all(&files);
    let _ = sfs::create_dir_all(&info);
    recover_stages(&stages, &files, &info, &mut BTreeSet::new(), &mut BTreeSet::new(), &mut MissingClaims::default(), None)
}

pub fn recovery_leftovers(unrecovered: &Unrecovered) -> Option<Leftovers> {
    leftovers(&[], unrecovered)
}

/// A stage nobody is emptying, put back into the Trash: its folders' own
/// modes first (`restore_modes`), then each item and its record together,
/// without replacing anything; a record whose item went before it could
/// goes too, and the stage closes where it is empty and nothing it keeps is
/// wanted still (`close_stage`). How many came back, and what couldn't, by
/// name, with the folder it is in.
fn recover_stages(
    stages: &[PathBuf],
    files: &Path,
    info: &Path,
    blocked: &mut BTreeSet<OsString>,
    restored: &mut BTreeSet<OsString>,
    claims: &mut MissingClaims,
    current: Option<(&Path, &StageContents)>,
) -> (usize, Unrecovered) {
    let mut unrecovered = Unrecovered::default();
    let mut verified = Vec::new();
    for stage in stages {
        match read_stage_contents(stage) {
            Ok(contents) => {
                let mut observed = Unrecovered::default();
                collect_missing_claims(stage, &contents, claims, &mut observed);
                verified.push((stage, contents, observed, Unrecovered::default(), Restored::default(), Ok(Vec::new())));
            }
            Err(error) => keep_unverified_stage(stage, error, &mut unrecovered, blocked, claims),
        }
    }
    claims.note_unreadable_folders(&unrecovered);
    for exact_only in [true, false] {
        for (stage, contents) in current.into_iter().chain(verified.iter().map(|(stage, contents, ..)| (stage.as_path(), contents))) {
            restore_protected_records(stage, files, info, contents, blocked, claims, exact_only);
        }
    }
    for (stage, contents) in current.into_iter().chain(verified.iter().map(|(stage, contents, ..)| (stage.as_path(), contents))) {
        blocked.extend(blocked_protected_records(stage, contents));
    }
    for (stage, contents, _, _, restored_modes, unshut) in &mut verified {
        *unshut = restore_modes(stage, files, contents, restored_modes);
    }
    let mut recovered = 0;
    for pass in [RestorePass::Exact, RestorePass::Remaining] {
        for (stage, contents, _, kept, _, unshut) in &mut verified {
            if pass == RestorePass::Exact && contents.restoring.is_empty() && contents.staged.as_ref().is_none_or(|items| items.values().all(|item| item.record.is_none())) {
                continue;
            }
            let (back, report) = put_back(stage, files, info, contents, blocked, claims, pass, unshut);
            recovered += back.len();
            restored.extend(back.into_iter().map(|(_, name)| name));
            claims.note_unreadable_folders(&report);
            kept.extend(report);
        }
    }
    for (stage, contents, mut observed, mut kept, restored_modes, unshut) in verified {
        if kept.unreadable.is_empty() {
            sweep_orphan_records(stage, files, info, &contents, restored, &mut kept);
            close_stage(stage, files, &contents, unshut, restored_modes);
        }
        observed.extend(kept);
        observed.drop_missing_folders();
        unrecovered.extend(observed);
    }
    (recovered, unrecovered)
}

fn keep_unverified_stage(stage: &Path, error: io::Error, kept: &mut Unrecovered, blocked: &mut BTreeSet<OsString>, claims: &mut MissingClaims) {
    if retire_empty_stage(stage) {
        return;
    }
    tracing::warn!(folder = ?stage, %error, "tracker: could not read a Trash stage journal");
    kept.item(STAGE_JOURNAL.into(), stage);
    for folder in ["files", "info"] {
        let dir = stage.join(folder);
        match unverified_stage_entries(&dir) {
            Ok(entries) => {
                for entry in entries {
                    match entry {
                        Ok(entry) => {
                            let name = entry.file_name();
                            if folder == "files" {
                                blocked.insert(name.clone());
                            } else if folder == "info"
                                && let Some(stem) = Path::new(&name).file_stem().filter(|_| Path::new(&name).extension().is_some_and(|ext| ext == "trashinfo"))
                            {
                                blocked.insert(stem.to_owned());
                            }
                            kept.item(name, &dir);
                        }
                        Err(error) => kept.unreadable(&dir, error),
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => kept.unreadable(&dir, error),
        }
    }
    claims.note_unreadable_folders(kept);
}

fn unverified_stage_entries(dir: &Path) -> io::Result<sfs::ReadDir> {
    #[cfg(test)]
    if tests::STAGE_INFO_READ_ERROR.with_borrow(|failure| failure.as_deref() == Some(dir)) {
        return Err(io::Error::from_raw_os_error(libc::EACCES));
    }
    sfs::read_dir(dir)
}

/// Where the modes of what is under `item` are kept, and the folder its
/// paths are told from: its stage's, where it is in one (`STAGE/files/…`).
fn mode_journal(item: &Path) -> Option<(PathBuf, PathBuf)> {
    let root = item.parent()?;
    let stage = root.parent()?;
    (root.file_name()? == "files" && is_stage(stage.file_name()?)).then(|| (stage.join(MODES), root.to_path_buf()))
}

/// `folder`'s own mode (it is `own`) kept in `journal` before the walk
/// changes it, by its path under `root` (`olo_files::trash::mode_lines`),
/// written through before anything is changed. The first record also
/// needs the names of the journal and the stage on disk.
fn note_mode(journal: &Path, root: &Path, folder: &Path, own: &fs::OwnFolder) -> io::Result<()> {
    let rel = folder.strip_prefix(root).map_err(io::Error::other)?;
    let line = olo_files::trash::mode_lines(rel.as_os_str(), None, own, 0o700)?;
    let mut file = sfs::OpenOptions::new().append(true).create(true).mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(journal)?;
    let info = file.metadata()?;
    if !info.is_file() || info.nlink() != 1 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    append_record(&mut file, |file| {
        file.write_all(&line)?;
        file.sync_data()?;
        if info.len() == 0 {
            let stage = journal.parent().ok_or(io::ErrorKind::InvalidInput)?;
            File::open(stage)?.sync_all()?;
            File::open(stage.parent().ok_or(io::ErrorKind::InvalidInput)?)?.sync_all()?;
        }
        Ok(())
    })
}

/// The modes a stage keeps (`note_mode`) given back to its folders, and to
/// those a host's daemon was moving from the Trash's own `files` (`trash`) or
/// to there, wherever an emptying has taken them by now: in the Trash, or in
/// another stage beside this one. The items with one that couldn't have its
/// own, or why that isn't known of any. One that is gone, isn't the person's
/// own folder any more, or was given another mode since, is passed over; those
/// that have theirs, but are said to be without it still, are `restored`.
fn restore_modes(stage: &Path, trash: &Path, contents: &StageContents, restored: &mut Restored) -> io::Result<Vec<Unshut>> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let there = |opened: io::Result<File>| match opened {
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => Ok(None),
        opened => opened.map(Some),
    };
    let modes = there(sfs::OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(stage.join(MODES)))?;
    let (Some(modes), Some(files)) = (modes, there(File::open(stage.join("files")))?) else { return Ok(Vec::new()) };
    let mut elsewhere = vec![trash.to_owned()];
    for e in stage.parent().map(sfs::read_dir).transpose()?.into_iter().flatten() {
        let e = e?;
        if is_stage(&e.file_name()) && e.path() != stage {
            elsewhere.push(e.path().join("files"));
        }
    }
    let open = |dir: PathBuf| sfs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(dir);
    let elsewhere = elsewhere.into_iter().filter_map(|dir| Some(there(open(dir)).transpose()?.map(std::os::fd::OwnedFd::from))).collect::<io::Result<Vec<_>>>()?;
    olo_files::trash::give_modes_back(&modes, None, (&files.into(), &elsewhere), &mut Giving { root: stage.join("files"), contents }, restored)
}

/// How a stage's folders are given their own modes again (`restore_modes`).
struct Giving<'a> {
    root: PathBuf,
    contents: &'a StageContents,
}

impl GivesModes for Giving<'_> {
    fn shut(&mut self, folder: &OpenedUp, own: &fs::OwnFolder, _: (&std::os::fd::OwnedFd, &std::ffi::CStr)) -> io::Result<()> {
        if let Some(std::path::Component::Normal(name)) = folder.path.components().next() {
            let item = self.root.join(name);
            if self.contents.staged.as_ref().is_some_and(|entries| !entries.get(name).is_some_and(|entry| entry.item.matches(&item)))
                || self.contents.restoring.get(name).is_some_and(|restoring| !restoring.item.matches(&item))
            {
                return Ok(());
            }
        }
        #[cfg(test)]
        tests::before_shut(&folder.path)?;
        folder.shut(own)
    }
}

/// The status bar's trailing text: "12.3 of 45 MB" (or items).
pub fn amount(job: &Job) -> String {
    let p = &job.progress;
    let (tb, db) = (p.total_bytes.load(Ordering::Relaxed), p.done_bytes.load(Ordering::Relaxed));
    let (ti, di) = (p.total_items.load(Ordering::Relaxed), p.done_items.load(Ordering::Relaxed));
    if p.counting.load(Ordering::Relaxed) {
        olo_kit::words::tr("Preparing…").into()
    } else if tb > 0 {
        olo_kit::tr!("{} of {}", fs::format_size(db.min(tb)), fs::format_size(tb))
    } else {
        item_progress(di.min(ti), ti)
    }
}

/// The line under the bar: the current item (cut short to fit, as it
/// changes), and how many items and the time left (shown whole).
pub fn detail(job: &Job) -> (String, String) {
    let p = &job.progress;
    let current = p.current.lock().map(|c| c.clone()).unwrap_or_default();
    let (tb, ti, di) = (p.total_bytes.load(Ordering::Relaxed), p.total_items.load(Ordering::Relaxed), p.done_items.load(Ordering::Relaxed));
    let mut parts = Vec::new();
    if p.counting.load(Ordering::Relaxed) {
        parts.push(olo_kit::words::grouped_count(ti, "1 item found so far", "{n} items found so far"));
    } else {
        if tb > 0 && ti > 1 {
            parts.push(item_progress(di.min(ti), ti));
        }
        // Estimate once there is enough to go on.
        let f = p.fraction() as f64;
        let elapsed = job.started.elapsed().as_secs_f64();
        if f > 0.02 && elapsed > 2.0 {
            let left = elapsed * (1.0 - f) / f;
            parts.push(if left < 60.0 { olo_kit::tr!("about {} s left", left.ceil().max(1.0)) } else { olo_kit::tr!("about {} min left", (left / 60.0).ceil()) });
        }
    }
    (current, parts.join(" · "))
}

fn item_progress(done: u64, total: u64) -> String {
    let phrase = olo_kit::words::grouped_count(total, "{} of 1 item", "{} of {n} items");
    olo_kit::words::fill(&phrase, &[&olo_kit::style::integer(done)])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::mpsc;

    type DirectoryChange = Box<dyn FnOnce(&Path)>;
    thread_local! {
        static AFTER_LOOKUP: std::cell::RefCell<Option<DirectoryChange>> = const { std::cell::RefCell::new(None) };
    }

    pub(super) fn after_lookup(path: &Path) {
        if let Some(change) = AFTER_LOOKUP.take() {
            change(path);
        }
    }

    #[derive(Clone, Copy)]
    enum RenameRefusal {
        All(i32),
        Record { rollback: bool },
        RecordWithContender,
        OccupyReservedSlot(&'static str),
        RecordForItem,
        RestoreRecordAndRollbackRefused,
        CancelDuringStaging { refuse: bool },
        CurrentStageRollback,
    }

    #[derive(Clone, Copy)]
    enum JournalWriteRefusal {
        Item,
        Restoring,
    }

    thread_local! {
        static TRASH_RENAME_REFUSAL: std::cell::Cell<Option<RenameRefusal>> = const { std::cell::Cell::new(None) };
        pub(super) static STAGE_READ_ERROR: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
        pub(super) static IDENTITY_LOOKUP_ERROR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
        pub(super) static STAGE_JOURNAL_READ_ERROR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
        pub(super) static STAGE_INFO_READ_ERROR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
        pub(super) static SWEEP_READ_ERROR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
        static JOURNAL_WRITE_REFUSAL: std::cell::Cell<Option<JournalWriteRefusal>> = const { std::cell::Cell::new(None) };
        static STAGE_CANCEL: std::cell::RefCell<Option<(Arc<AtomicBool>, usize)>> = const { std::cell::RefCell::new(None) };
    }

    pub(super) fn rename_refusal(from: &Path) -> Option<i32> {
        match TRASH_RENAME_REFUSAL.get()? {
            RenameRefusal::All(error) => Some(error),
            RenameRefusal::Record { rollback } => {
                let record = from.extension().is_some_and(|e| e == "trashinfo");
                let staged = from.parent().and_then(Path::parent).and_then(Path::file_name).is_some_and(is_stage);
                (record || rollback && staged).then_some(libc::EOPNOTSUPP)
            }
            RenameRefusal::RecordWithContender => {
                if from.file_name().is_some_and(|n| n == "notes.trashinfo") {
                    let file = from.parent().unwrap().parent().unwrap().join("files/notes");
                    sfs::OpenOptions::new().create_new(true).write(true).open(file).unwrap().write_all(b"newer").unwrap();
                    Some(libc::EOPNOTSUPP)
                } else {
                    None
                }
            }
            RenameRefusal::OccupyReservedSlot(name) => {
                if from.file_name().is_some_and(|n| n == name)
                    && let Some(stage) = from.parent().and_then(Path::parent)
                    && stage.file_name().is_some_and(is_stage)
                {
                    TRASH_RENAME_REFUSAL.set(None);
                    let trash = stage.parent().unwrap();
                    assert!(trash.join("info").join(record_name(OsStr::new(name))).is_file());
                    sfs::OpenOptions::new().create_new(true).write(true).open(trash.join("files").join(name)).unwrap().write_all(b"later").unwrap();
                }
                None
            }
            RenameRefusal::RecordForItem => {
                let staged = from.parent().and_then(Path::parent).and_then(Path::file_name).is_some_and(is_stage);
                from.file_name().is_some_and(|n| n == "retain.trashinfo" || staged && n == "retain").then_some(libc::EOPNOTSUPP)
            }
            RenameRefusal::RestoreRecordAndRollbackRefused => {
                let staged = from.parent().and_then(Path::parent).and_then(Path::file_name).is_some_and(is_stage);
                (from.file_name().is_some_and(|name| name == "notes.trashinfo" || !staged && name == "notes")).then_some(libc::EACCES)
            }
            RenameRefusal::CancelDuringStaging { refuse } => {
                let staged = from.parent().and_then(Path::parent).and_then(Path::file_name).is_some_and(is_stage);
                if !staged && from.parent().and_then(Path::file_name).is_some_and(|name| name == "files") {
                    STAGE_CANCEL.with_borrow_mut(|control| {
                        let (cancel, count) = control.as_mut().unwrap();
                        *count += 1;
                        cancel.store(true, Ordering::Relaxed);
                    });
                    return refuse.then_some(libc::EACCES);
                }
                None
            }
            RenameRefusal::CurrentStageRollback => {
                let stage = from.parent().and_then(Path::parent).and_then(Path::file_name);
                (from.file_name().is_some_and(|name| name == "notes.trashinfo" || name == "notes" && stage.is_some_and(|stage| stage == ".emptying 2"))).then_some(libc::EACCES)
            }
        }
    }

    pub(super) fn journal_write_refused(entry: &StageEntry) -> bool {
        let refuse = matches!((JOURNAL_WRITE_REFUSAL.get(), entry), (Some(JournalWriteRefusal::Item), StageEntry::Item(..)) | (Some(JournalWriteRefusal::Restoring), StageEntry::Restoring(..)));
        if refuse {
            JOURNAL_WRITE_REFUSAL.set(None);
        }
        refuse
    }

    fn refusing_rename<T>(refusal: RenameRefusal, run: impl FnOnce() -> T) -> T {
        struct Reset(Option<RenameRefusal>);
        impl Drop for Reset {
            fn drop(&mut self) {
                TRASH_RENAME_REFUSAL.set(self.0);
            }
        }
        let _reset = Reset(TRASH_RENAME_REFUSAL.replace(Some(refusal)));
        run()
    }

    fn put_trash_fixture(trash: &Path, names: &[&str]) {
        sfs::create_dir_all(trash.join("files")).unwrap();
        sfs::create_dir_all(trash.join("info")).unwrap();
        for name in names {
            sfs::write(trash.join("files").join(name), name).unwrap();
            sfs::write(trash.join("info").join(format!("{name}.trashinfo")), "[Trash Info]\nPath=/home/me/x\n").unwrap();
        }
    }

    fn trash_warning(run: impl FnOnce(&mut Option<Leftovers>) -> io::Result<()>) -> io::Result<Option<Leftovers>> {
        let mut warning = None;
        run(&mut warning)?;
        Ok(warning)
    }

    fn put_journaled_stage_item(stage: &Path, name: &str, text: &str, record: Option<EntryIdentity>) {
        put_trash_fixture(stage, &[]);
        let path = stage.join("files").join(name);
        sfs::write(&path, text).unwrap();
        let item = StagedItem { item: EntryIdentity::at(&path).unwrap(), remove: false, record };
        let mut journal = sfs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(stage.join(STAGE_JOURNAL)).unwrap();
        journal_entry(&mut journal, &StageEntry::NoSwap).unwrap();
        journal_entry(&mut journal, &StageEntry::Item(name.into(), item)).unwrap();
    }

    fn put_protected_record_stage(stage: &Path, name: &str) -> EntryIdentity {
        put_trash_fixture(stage, &[]);
        let path = stage.join("info").join(record_name(OsStr::new(name)));
        sfs::write(&path, "older record").unwrap();
        let identity = EntryIdentity::at(&path).unwrap();
        let mut journal = sfs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(stage.join(STAGE_JOURNAL)).unwrap();
        journal_entry(&mut journal, &StageEntry::Protected(name.into(), identity)).unwrap();
        identity
    }

    fn put_first_exchange_stage(trash: &Path, stage: &Path, text: &str) {
        put_trash_fixture(trash, &[]);
        put_trash_fixture(stage, &[]);
        sfs::write(trash.join("files/notes"), text).unwrap();
        let sources = SwapSources { files: EntryIdentity::at(&trash.join("files")).unwrap(), info: EntryIdentity::at(&trash.join("info")).unwrap() };
        drop(init_stage_journal(stage, [StageEntry::SwapSources(sources)]).unwrap());
        exchange(&trash.join("files"), &stage.join("files")).unwrap();
    }

    #[test]
    fn no_replace_fix10_protected_returns_wait_for_the_claimant_inventory() {
        let scratch = crate::test_dir::new("no-replace-incomplete-protected-order-");
        let trash = scratch.path();
        let first = trash.join(EMPTYING);
        let held_first = trash.join(".emptying 2");
        let held_exact = trash.join(".emptying 3");
        let exact = trash.join(".emptying 4");
        put_first_exchange_stage(trash, &first, "older item");
        put_protected_record_stage(&held_first, "notes");
        let identity = put_protected_record_stage(&held_exact, "notes");
        sfs::write(held_exact.join("info/notes.trashinfo"), "exact record").unwrap();
        put_journaled_stage_item(&exact, "notes", "exact item", Some(identity));
        let stages = [first.clone(), held_first.clone(), held_exact.clone(), exact.clone()];
        STAGE_JOURNAL_READ_ERROR.replace(Some(exact.clone()));
        STAGE_INFO_READ_ERROR.replace(Some(exact.join("files")));
        let (back, kept) = recover_stages(&stages, &trash.join("files"), &trash.join("info"), &mut BTreeSet::new(), &mut BTreeSet::new(), &mut MissingClaims::default(), None);
        STAGE_JOURNAL_READ_ERROR.replace(None);
        STAGE_INFO_READ_ERROR.replace(None);
        assert_eq!(back, 0);
        assert!(kept.unreadable.contains_key(&exact.join("files")));
        assert!(!trash.join("info/notes.trashinfo").exists(), "do not publish a name-only protected record while the claimant inventory is incomplete");
        assert_eq!(sfs::read_to_string(held_first.join("info/notes.trashinfo")).unwrap(), "older record");
        assert_eq!(sfs::read_to_string(held_exact.join("info/notes.trashinfo")).unwrap(), "exact record");
        let (back, kept) = recover_stages(&stages, &trash.join("files"), &trash.join("info"), &mut BTreeSet::new(), &mut BTreeSet::new(), &mut MissingClaims::default(), None);
        assert_eq!(back, 1);
        assert!(kept.items.contains(&("notes".into(), first.join("files"))));
        assert!(kept.items.contains(&("notes.trashinfo".into(), held_first.join("info"))));
        assert_eq!(sfs::read_to_string(trash.join("files/notes")).unwrap(), "exact item");
        assert_eq!(sfs::read_to_string(trash.join("info/notes.trashinfo")).unwrap(), "exact record");
    }

    #[test]
    fn no_replace_fix10_transient_sweep_error_does_not_report_removed_stage() {
        let scratch = crate::test_dir::new("no-replace-sweep-closed-stage-");
        let mut failures = Vec::new();
        for startup in [false, true] {
            let trash = scratch.path().join(startup.to_string());
            let stage = trash.join(EMPTYING);
            put_trash_fixture(&trash, &[]);
            let warning = if startup {
                let record = trash.join("info/notes.trashinfo");
                sfs::write(&record, "exact record").unwrap();
                put_journaled_stage_item(&stage, "notes", "exact item", Some(EntryIdentity::at(&record).unwrap()));
                SWEEP_READ_ERROR.replace(Some(stage.join("info")));
                let (back, kept) = recover_trash(&trash);
                assert_eq!(back, 1);
                assert_eq!(sfs::read_to_string(trash.join("files/notes")).unwrap(), "exact item");
                assert_eq!(sfs::read_to_string(&record).unwrap(), "exact record");
                recovery_leftovers(&kept)
            } else {
                put_trash_fixture(&trash, &["notes"]);
                let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
                let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
                SWEEP_READ_ERROR.replace(Some(stage.join("info")));
                let warning = trash_warning(|warning| w.empty_trash_at(&trash, warning)).unwrap();
                assert!(!trash.join("files/notes").exists());
                warning
            };
            assert!(SWEEP_READ_ERROR.replace(None).is_none(), "the sweep consumed the injected error");
            assert!(!stage.exists());
            if warning.is_some() {
                failures.push(format!("startup {startup}: {warning:?}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn no_replace_fix9_hidden_info_defers_name_only_record_claims() {
        let scratch = crate::test_dir::new("no-replace-hidden-record-");
        let trash = scratch.path();
        let first = trash.join(EMPTYING);
        put_first_exchange_stage(trash, &first, "older recorded item");
        let held = trash.join(".emptying 2");
        put_protected_record_stage(&held, "notes");
        let live_record = trash.join("info/notes.trashinfo");
        sfs::write(&live_record, "unrelated live record").unwrap();
        STAGE_JOURNAL_READ_ERROR.replace(Some(held.clone()));
        STAGE_INFO_READ_ERROR.replace(Some(held.join("info")));
        let (back, kept) = recover_trash(trash);
        STAGE_JOURNAL_READ_ERROR.replace(None);
        STAGE_INFO_READ_ERROR.replace(None);
        assert_eq!(back, 0);
        assert!(kept.items.contains(&("notes".into(), first.join("files"))));
        assert!(kept.unreadable.contains_key(&held.join("info")));
        assert!(!trash.join("files/notes").exists());
        assert_eq!(sfs::read_to_string(&live_record).unwrap(), "unrelated live record");
        sfs::remove_file(&live_record).unwrap();
        let (back, kept) = recover_trash(trash);
        assert_eq!(back, 1);
        assert!(kept.is_empty(), "{kept:?}");
        assert_eq!(sfs::read_to_string(trash.join("files/notes")).unwrap(), "older recorded item");
        assert_eq!(sfs::read_to_string(&live_record).unwrap(), "older record");
    }

    #[test]
    fn no_replace_fix9_protected_return_prefers_the_exact_owner_in_both_orders() {
        let scratch = crate::test_dir::new("no-replace-exact-protected-order-");
        let mut failures = Vec::new();
        for reverse in [false, true] {
            let trash = scratch.path().join(reverse.to_string());
            let first = trash.join(EMPTYING);
            let held_first = trash.join(".emptying 2");
            let held_exact = trash.join(".emptying 3");
            let exact = trash.join(".emptying 4");
            put_first_exchange_stage(&trash, &first, "older item");
            put_protected_record_stage(&held_first, "notes");
            let identity = put_protected_record_stage(&held_exact, "notes");
            sfs::write(held_exact.join("info/notes.trashinfo"), "exact record").unwrap();
            put_journaled_stage_item(&exact, "notes", "exact item", Some(identity));
            let stages = if reverse { vec![first.clone(), held_exact.clone(), held_first.clone(), exact.clone()] } else { vec![first.clone(), held_first.clone(), held_exact.clone(), exact.clone()] };
            let (back, kept) = recover_stages(&stages, &trash.join("files"), &trash.join("info"), &mut BTreeSet::new(), &mut BTreeSet::new(), &mut MissingClaims::default(), None);
            if back != 1
                || sfs::read_to_string(trash.join("files/notes")).as_deref().ok() != Some("exact item")
                || sfs::read_to_string(trash.join("info/notes.trashinfo")).as_deref().ok() != Some("exact record")
                || !kept.items.contains(&("notes".into(), first.join("files")))
                || !kept.items.contains(&("notes.trashinfo".into(), held_first.join("info")))
            {
                failures.push(format!("reverse {reverse}: back {back}, kept {kept:?}"));
                continue;
            }
            assert!(!exact.exists() && !held_exact.exists());
            assert_eq!(sfs::read_to_string(held_first.join("info/notes.trashinfo")).unwrap(), "older record");
            sfs::remove_file(trash.join("files/notes")).unwrap();
            sfs::remove_file(trash.join("info/notes.trashinfo")).unwrap();
            let (back, kept) = recover_trash(&trash);
            assert_eq!(back, 1);
            assert!(kept.is_empty(), "{kept:?}");
            assert_eq!(sfs::read_to_string(trash.join("files/notes")).unwrap(), "older item");
            assert_eq!(sfs::read_to_string(trash.join("info/notes.trashinfo")).unwrap(), "older record");
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn no_replace_fix9_current_swapped_protected_record_yields_to_exact_owner() {
        let scratch = crate::test_dir::new("no-replace-current-protected-order-");
        let trash = scratch.path();
        let first = trash.join(EMPTYING);
        let held = trash.join(".emptying 2");
        let exact = trash.join(".emptying 3");
        put_first_exchange_stage(trash, &first, "older item");
        put_trash_fixture(trash, &["other"]);
        sfs::write(trash.join("info/notes.trashinfo"), "older record").unwrap();
        let identity = put_protected_record_stage(&held, "notes");
        sfs::write(held.join("info/notes.trashinfo"), "exact record").unwrap();
        put_journaled_stage_item(&exact, "notes", "exact item", Some(identity));
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        let warning = trash_warning(|warning| w.empty_trash_at(trash, warning)).unwrap();
        assert!(warning.is_some(), "older item and record remain staged");
        assert_eq!(sfs::read_to_string(trash.join("files/notes")).unwrap(), "exact item");
        assert_eq!(sfs::read_to_string(trash.join("info/notes.trashinfo")).unwrap(), "exact record");
        assert_eq!(sfs::read_to_string(first.join("files/notes")).unwrap(), "older item");
        assert_eq!(sfs::read_to_string(trash.join(".emptying 4/info/notes.trashinfo")).unwrap(), "older record");
        assert!(!trash.join("files/other").exists());
        sfs::remove_file(trash.join("files/notes")).unwrap();
        sfs::remove_file(trash.join("info/notes.trashinfo")).unwrap();
        let (back, kept) = recover_trash(trash);
        assert_eq!(back, 1);
        assert!(kept.is_empty(), "{kept:?}");
        assert_eq!(sfs::read_to_string(trash.join("files/notes")).unwrap(), "older item");
        assert_eq!(sfs::read_to_string(trash.join("info/notes.trashinfo")).unwrap(), "older record");
    }

    #[test]
    fn no_replace_fix9_transient_listing_error_does_not_report_closed_stage() {
        let scratch = crate::test_dir::new("no-replace-recovered-stage-");
        let trash = scratch.path();
        let stage = trash.join(EMPTYING);
        put_trash_fixture(trash, &[]);
        let record = trash.join("info/notes.trashinfo");
        sfs::write(&record, "exact record").unwrap();
        put_journaled_stage_item(&stage, "notes", "exact item", Some(EntryIdentity::at(&record).unwrap()));
        STAGE_INFO_READ_ERROR.replace(Some(stage.join("files")));
        let (back, kept) = recover_trash(trash);
        STAGE_INFO_READ_ERROR.replace(None);
        assert_eq!(back, 1);
        assert!(!stage.exists());
        assert_eq!(sfs::read_to_string(trash.join("files/notes")).unwrap(), "exact item");
        assert_eq!(sfs::read_to_string(&record).unwrap(), "exact record");
        assert!(kept.is_empty(), "{kept:?}");
        assert!(recovery_leftovers(&kept).is_none());
    }

    #[test]
    fn no_replace_fix7_exact_claim_wins_regardless_of_stage_order() {
        let scratch = crate::test_dir::new("no-replace-exact-priority-");
        let mut failures = Vec::new();
        for reverse in [false, true] {
            let trash = scratch.path().join(reverse.to_string());
            let legacy = trash.join(EMPTYING);
            let exact = trash.join(".emptying 2");
            put_first_exchange_stage(&trash, &legacy, "legacy");
            let record = trash.join("info/notes.trashinfo");
            sfs::write(&record, "exact record").unwrap();
            put_journaled_stage_item(&exact, "notes", "exact item", Some(EntryIdentity::at(&record).unwrap()));
            let mut stages = vec![legacy, exact];
            if reverse {
                stages.reverse();
            }
            let (back, kept) = recover_stages(&stages, &trash.join("files"), &trash.join("info"), &mut BTreeSet::new(), &mut BTreeSet::new(), &mut MissingClaims::default(), None);
            if back != 2
                || !kept.is_empty()
                || sfs::read_to_string(trash.join("files/notes")).as_deref().ok() != Some("exact item")
                || sfs::read_to_string(trash.join("files/notes 2")).as_deref().ok() != Some("legacy")
                || sfs::read_to_string(&record).as_deref().ok() != Some("exact record")
            {
                failures.push(format!("reverse {reverse}: back {back}, kept {kept:?}, files {:?}", entries(&trash.join("files"))));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn no_replace_fix7_exact_claims_with_different_record_identities() {
        let scratch = crate::test_dir::new("no-replace-exact-identities-");
        let trash = scratch.path();
        put_trash_fixture(trash, &[]);
        let held = trash.join(".emptying 3");
        let first_record = put_protected_record_stage(&held, "notes");
        let live_record = trash.join("info/notes.trashinfo");
        sfs::write(&live_record, "second record").unwrap();
        let first = trash.join(EMPTYING);
        let second = trash.join(".emptying 2");
        put_journaled_stage_item(&first, "notes", "first item", Some(first_record));
        put_journaled_stage_item(&second, "notes", "second item", Some(EntryIdentity::at(&live_record).unwrap()));
        let (back, kept) =
            recover_stages(&[first.clone(), second, held.clone()], &trash.join("files"), &trash.join("info"), &mut BTreeSet::new(), &mut BTreeSet::new(), &mut MissingClaims::default(), None);
        assert_eq!(back, 1);
        assert!(kept.items.contains(&("notes".into(), first.join("files"))));
        assert!(kept.items.contains(&("notes.trashinfo".into(), held.join("info"))));
        assert_eq!(sfs::read_to_string(trash.join("files/notes")).unwrap(), "second item");
        assert_eq!(sfs::read_to_string(&live_record).unwrap(), "second record");
        sfs::remove_file(trash.join("files/notes")).unwrap();
        sfs::remove_file(&live_record).unwrap();
        let (back, kept) = recover_trash(trash);
        assert_eq!(back, 1);
        assert!(kept.is_empty(), "{kept:?}");
        assert_eq!(sfs::read_to_string(trash.join("files/notes")).unwrap(), "first item");
        assert_eq!(sfs::read_to_string(&live_record).unwrap(), "older record");
    }

    #[test]
    fn no_replace_fix8_unreadable_exact_stage_reserves_its_claim() {
        let scratch = crate::test_dir::new("no-replace-unreadable-exact-");
        let mut failures = Vec::new();
        for reverse in [false, true] {
            for listable in [false, true] {
                let trash = scratch.path().join(format!("{reverse}-{listable}"));
                let legacy = trash.join(EMPTYING);
                let exact = trash.join(".emptying 2");
                put_first_exchange_stage(&trash, &legacy, "legacy");
                let record = trash.join("info/notes.trashinfo");
                sfs::write(&record, "exact record").unwrap();
                put_journaled_stage_item(&exact, "notes", "exact item", Some(EntryIdentity::at(&record).unwrap()));
                let mut stages = vec![legacy.clone(), exact.clone()];
                if reverse {
                    stages.reverse();
                }
                STAGE_JOURNAL_READ_ERROR.replace(Some(exact.clone()));
                if !listable {
                    STAGE_INFO_READ_ERROR.replace(Some(exact.join("files")));
                }
                let (back, kept) = recover_stages(&stages, &trash.join("files"), &trash.join("info"), &mut BTreeSet::new(), &mut BTreeSet::new(), &mut MissingClaims::default(), None);
                STAGE_JOURNAL_READ_ERROR.replace(None);
                STAGE_INFO_READ_ERROR.replace(None);
                if back != 0 || sfs::read_to_string(legacy.join("files/notes")).as_deref().ok() != Some("legacy") || !entries(&trash.join("files")).is_empty() {
                    failures.push(format!("reverse {reverse}, listable {listable}: back {back}, kept {kept:?}"));
                    continue;
                }
                let (back, kept) = recover_stages(&stages, &trash.join("files"), &trash.join("info"), &mut BTreeSet::new(), &mut BTreeSet::new(), &mut MissingClaims::default(), None);
                assert_eq!(back, 2);
                assert!(kept.is_empty(), "{kept:?}");
                assert_eq!(sfs::read_to_string(trash.join("files/notes")).unwrap(), "exact item");
                assert_eq!(sfs::read_to_string(trash.join("files/notes 2")).unwrap(), "legacy");
                assert_eq!(sfs::read_to_string(&record).unwrap(), "exact record");
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn no_replace_fix8_incomplete_first_exchange_listing_defers_name_only_claims() {
        let scratch = crate::test_dir::new("no-replace-incomplete-claims-");
        let trash = scratch.path();
        let first = trash.join(EMPTYING);
        let second = trash.join(".emptying 2");
        put_first_exchange_stage(trash, &first, "first");
        put_first_exchange_stage(trash, &second, "second");
        sfs::write(trash.join("info/notes.trashinfo"), "ambiguous record").unwrap();
        STAGE_INFO_READ_ERROR.replace(Some(second.join("files")));
        let (back, kept) = recover_stages(&[first.clone(), second.clone()], &trash.join("files"), &trash.join("info"), &mut BTreeSet::new(), &mut BTreeSet::new(), &mut MissingClaims::default(), None);
        STAGE_INFO_READ_ERROR.replace(None);
        assert_eq!(back, 0);
        assert!(kept.unreadable.contains_key(&second.join("files")));
        assert_eq!(sfs::read_to_string(first.join("files/notes")).unwrap(), "first");
        assert_eq!(sfs::read_to_string(second.join("files/notes")).unwrap(), "second");
        assert!(entries(&trash.join("files")).is_empty());
    }

    #[test]
    fn no_replace_fix8_mixed_stage_exact_items_do_not_prioritize_legacy_claims() {
        let scratch = crate::test_dir::new("no-replace-mixed-claims-");
        let mut failures = Vec::new();
        for reverse in [false, true] {
            let trash = scratch.path().join(reverse.to_string());
            let legacy = trash.join(EMPTYING);
            let exact = trash.join(".emptying 2");
            put_first_exchange_stage(&trash, &legacy, "legacy");
            let other = legacy.join("files/other");
            let other_record = legacy.join("info/other.trashinfo");
            sfs::write(&other, "unrelated item").unwrap();
            sfs::write(&other_record, "unrelated record").unwrap();
            let mut journal = sfs::OpenOptions::new().append(true).open(legacy.join(STAGE_JOURNAL)).unwrap();
            journal_entry(&mut journal, &StageEntry::Restoring("other".into(), RestoringItem { item: EntryIdentity::at(&other).unwrap(), record: EntryIdentity::at(&other_record).unwrap() })).unwrap();
            drop(journal);
            let record = trash.join("info/notes.trashinfo");
            sfs::write(&record, "exact record").unwrap();
            put_journaled_stage_item(&exact, "notes", "exact item", Some(EntryIdentity::at(&record).unwrap()));
            let mut stages = vec![legacy, exact];
            if reverse {
                stages.reverse();
            }
            let (back, kept) = recover_stages(&stages, &trash.join("files"), &trash.join("info"), &mut BTreeSet::new(), &mut BTreeSet::new(), &mut MissingClaims::default(), None);
            if back != 3 || !kept.is_empty() || sfs::read_to_string(trash.join("files/notes 2")).as_deref().ok() != Some("legacy") {
                failures.push(format!("reverse {reverse}: back {back}, kept {kept:?}"));
            }
            assert_eq!(sfs::read_to_string(trash.join("files/notes")).unwrap(), "exact item");
            assert_eq!(sfs::read_to_string(&record).unwrap(), "exact record");
            assert_eq!(sfs::read_to_string(trash.join("files/other")).unwrap(), "unrelated item");
            assert_eq!(sfs::read_to_string(trash.join("info/other.trashinfo")).unwrap(), "unrelated record");
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn no_replace_fix7_competing_name_only_claims_are_ambiguous() {
        let scratch = crate::test_dir::new("no-replace-ambiguous-claims-");
        let mut failures = Vec::new();
        for reverse in [false, true] {
            let trash = scratch.path().join(reverse.to_string());
            let first = trash.join(EMPTYING);
            let second = trash.join(".emptying 2");
            put_first_exchange_stage(&trash, &first, "first");
            put_first_exchange_stage(&trash, &second, "second");
            let record = trash.join("info/notes.trashinfo");
            sfs::write(&record, "ambiguous record").unwrap();
            let mut stages = vec![first.clone(), second.clone()];
            if reverse {
                stages.reverse();
            }
            let (back, kept) = recover_stages(&stages, &trash.join("files"), &trash.join("info"), &mut BTreeSet::new(), &mut BTreeSet::new(), &mut MissingClaims::default(), None);
            if back != 0
                || kept.items.len() != 2
                || !entries(&trash.join("files")).is_empty()
                || sfs::read_to_string(first.join("files/notes")).as_deref().ok() != Some("first")
                || sfs::read_to_string(second.join("files/notes")).as_deref().ok() != Some("second")
            {
                failures.push(format!("reverse {reverse}: back {back}, kept {kept:?}, files {:?}", entries(&trash.join("files"))));
            }
            assert_eq!(sfs::read_to_string(&record).unwrap(), "ambiguous record");
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn no_replace_fix7_current_exact_claim_is_reserved_during_recovery() {
        let scratch = crate::test_dir::new("no-replace-current-claim-");
        let trash = scratch.path();
        let legacy = trash.join(EMPTYING);
        put_first_exchange_stage(trash, &legacy, "legacy");
        sfs::write(trash.join("files/notes"), "exact item").unwrap();
        sfs::write(trash.join("info/notes.trashinfo"), "exact record").unwrap();
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        let warning = refusing_rename(RenameRefusal::CurrentStageRollback, || {
            trash_warning(|warning| w.empty_trash_swapping(trash, &mut |path, gone| w.remove(path, gone), &mut |_, _| Err(io::Error::from_raw_os_error(libc::EINVAL)), warning)).unwrap()
        });
        assert!(warning.is_some());
        assert_eq!(sfs::read_to_string(legacy.join("files/notes")).as_deref().ok(), Some("legacy"));
        assert_eq!(sfs::read_to_string(trash.join(".emptying 2/files/notes")).unwrap(), "exact item");
        assert!(!trash.join("files/notes").exists());
        let (back, kept) = recover_trash(trash);
        assert_eq!(back, 2);
        assert!(kept.is_empty(), "{kept:?}");
        assert_eq!(sfs::read_to_string(trash.join("files/notes")).unwrap(), "exact item");
        assert_eq!(sfs::read_to_string(trash.join("files/notes 2")).unwrap(), "legacy");
        assert_eq!(sfs::read_to_string(trash.join("info/notes.trashinfo")).unwrap(), "exact record");
    }

    #[test]
    fn no_replace_fix7_first_exchange_waits_for_blocked_record() {
        let scratch = crate::test_dir::new("no-replace-first-blocked-");
        let trash = scratch.path();
        let first = trash.join(EMPTYING);
        put_first_exchange_stage(trash, &first, "older recorded item");
        let held = trash.join(".emptying 2");
        put_protected_record_stage(&held, "notes");
        sfs::write(trash.join("files/notes"), "live occupant").unwrap();
        let (back, kept) = recover_trash(trash);
        assert_eq!(back, 0);
        assert!(kept.items.contains(&("notes".into(), first.join("files"))));
        assert!(kept.items.contains(&("notes.trashinfo".into(), held.join("info"))));
        assert!(!trash.join("files/notes 2").exists());
        sfs::remove_file(trash.join("files/notes")).unwrap();
        let (back, kept) = recover_trash(trash);
        assert_eq!(back, 1);
        assert!(kept.is_empty(), "{kept:?}");
        assert_eq!(sfs::read_to_string(trash.join("files/notes")).unwrap(), "older recorded item");
        assert_eq!(sfs::read_to_string(trash.join("info/notes.trashinfo")).unwrap(), "older record");
    }

    #[test]
    fn no_replace_fix7_restore_journal_failure_preserves_prior_file_or_absence() {
        let scratch = crate::test_dir::new("no-replace-restore-journal-failure-");
        let mut failures = Vec::new();
        for existing in [false, true] {
            let trash = scratch.path().join(existing.to_string());
            let stage = trash.join(EMPTYING);
            put_trash_fixture(&stage, &["notes"]);
            let journal = stage.join(STAGE_JOURNAL);
            if existing {
                let record = EntryIdentity::at(&stage.join("info/notes.trashinfo")).unwrap();
                put_journaled_stage_item(&stage, "notes", "notes", Some(record));
            }
            let prior = sfs::read(&journal).ok();
            JOURNAL_WRITE_REFUSAL.set(Some(JournalWriteRefusal::Restoring));
            let (back, kept) = recover_trash(&trash);
            assert_eq!(back, 0);
            assert!(kept.items.contains(&("notes".into(), stage.join("files"))));
            if sfs::read(&journal).ok() != prior {
                failures.push(format!("existing {existing}: journal changed"));
                continue;
            }
            let (back, kept) = recover_trash(&trash);
            assert_eq!(back, 1);
            assert!(kept.is_empty(), "{kept:?}");
            assert_eq!(sfs::read_to_string(trash.join("files/notes")).unwrap(), "notes");
            assert!(trash.join("info/notes.trashinfo").exists());
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn no_replace_fix7_staging_journal_write_failure_preserves_readable_prefix() {
        let scratch = crate::test_dir::new("no-replace-staging-journal-failure-");
        let trash = scratch.path();
        put_trash_fixture(trash, &["one", "two", "three"]);
        let stage = trash.join(EMPTYING);
        put_trash_fixture(&stage, &[]);
        let mut journal = init_stage_journal(&stage, [StageEntry::NoSwap]).unwrap();
        let prior = sfs::read(stage.join(STAGE_JOURNAL)).unwrap();
        JOURNAL_WRITE_REFUSAL.set(Some(JournalWriteRefusal::Item));
        let mut unstaged = Vec::new();
        let mut staged = Vec::new();
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        let began = w.there_now(&trash.join("files")).unwrap();
        let goes: BTreeSet<OsString> = began.keys().cloned().collect();
        let (items, _, result) = move_each(trash, &stage, &goes, &began, &mut unstaged, &mut staged, &mut journal, &ProtectedRecords::new(), &mut || Ok(()), &mut Survivors::default());
        assert!(result.is_err(), "stop staging after a failed journal write");
        assert!(items.is_empty());
        assert_eq!(sfs::read(stage.join(STAGE_JOURNAL)).unwrap(), prior);
        assert!(read_stage_contents(&stage).is_ok());
        assert_eq!(entries(&trash.join("files")).len(), 3);
        let (items, _, result) = move_each(trash, &stage, &goes, &began, &mut unstaged, &mut staged, &mut journal, &ProtectedRecords::new(), &mut || Ok(()), &mut Survivors::default());
        assert!(result.is_ok());
        assert_eq!(items.len(), 3);
        drop(journal);
        let (back, kept) = recover_trash(trash);
        assert_eq!(back, 3);
        assert!(kept.is_empty(), "{kept:?}");
    }

    #[test]
    fn no_replace_fix7_unreadable_stage_info_reserves_verified_missing_record_name() {
        let scratch = crate::test_dir::new("no-replace-unreadable-info-reservation-");
        let trash = scratch.path();
        put_trash_fixture(trash, &["notes"]);
        let held = trash.join(".emptying 2");
        let identity = put_protected_record_stage(&held, "notes 2");
        put_journaled_stage_item(&trash.join(EMPTYING), "notes 2", "older recorded item", Some(identity));
        put_journaled_stage_item(&trash.join(".emptying 3"), "notes", "recordless", None);
        STAGE_JOURNAL_READ_ERROR.replace(Some(held.clone()));
        STAGE_INFO_READ_ERROR.replace(Some(held.join("info")));
        let (back, kept) = recover_trash(trash);
        STAGE_JOURNAL_READ_ERROR.replace(None);
        STAGE_INFO_READ_ERROR.replace(None);
        assert!(!trash.join("files/notes 2").exists(), "unreadable info must not lose the verified reserved name");
        assert_eq!(back, 0);
        assert!(kept.unreadable.contains_key(&held.join("info")));
        let (back, kept) = recover_trash(trash);
        assert_eq!(back, 2);
        assert!(kept.is_empty(), "{kept:?}");
        assert_eq!(sfs::read_to_string(trash.join("files/notes 2")).unwrap(), "older recorded item");
        assert_eq!(sfs::read_to_string(trash.join("info/notes 2.trashinfo")).unwrap(), "older record");
        assert_eq!(sfs::read_to_string(trash.join("files/notes 3")).unwrap(), "recordless");
    }

    #[test]
    fn no_replace_fix6_no_journal_write_after_swap() {
        let scratch = crate::test_dir::new("no-replace-swap-journal-write-");
        let trash = scratch.path();
        put_trash_fixture(trash, &["notes"]);
        let stage = trash.join(EMPTYING);
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        let before = std::cell::RefCell::new(None);
        let mut swaps = 0;
        let warning = trash_warning(|warning| {
            w.empty_trash_swapping(
                trash,
                &mut |path, gone| {
                    assert_eq!(sfs::read(stage.join(STAGE_JOURNAL)).unwrap(), *before.borrow().as_ref().unwrap(), "no write after swapping");
                    w.remove(path, gone)
                },
                &mut |a, b| {
                    exchange(a, b)?;
                    swaps += 1;
                    if swaps == 2 {
                        before.replace(Some(sfs::read(stage.join(STAGE_JOURNAL)).unwrap()));
                    }
                    Ok(())
                },
                warning,
            )
        })
        .unwrap();
        assert!(warning.is_none(), "{warning:?}");
        assert!(!stage.exists());
    }

    #[test]
    fn no_replace_fix6_stopping_staging_respects_earlier_protected_name() {
        let scratch = crate::test_dir::new("no-replace-stop-blocked-");
        let trash = scratch.path();
        put_trash_fixture(trash, &[]);
        let long = "x".repeat(250);
        let first = fs::trash_name(OsStr::new(&long), 1);
        let second = fs::trash_name(OsStr::new(&long), 2);
        let held = trash.join(".emptying 2");
        let identity = put_protected_record_stage(&held, first.to_str().unwrap());
        put_journaled_stage_item(&trash.join(EMPTYING), first.to_str().unwrap(), "older recorded item", Some(identity));
        sfs::write(trash.join("files").join(&long), "recordless").unwrap();
        let (p, cancel, wake) = (Progress::default(), Arc::new(AtomicBool::new(false)), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        STAGE_CANCEL.replace(Some((cancel.clone(), 0)));
        let mut warning = None;
        let result = refusing_rename(RenameRefusal::CancelDuringStaging { refuse: false }, || {
            w.empty_trash_swapping(trash, &mut |_, _| panic!("Stop must precede removal"), &mut |_, _| Err(io::Error::from_raw_os_error(libc::EINVAL)), &mut warning)
        });
        let (_, count) = STAGE_CANCEL.replace(None).unwrap();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert_eq!(count, 1);
        assert!(!trash.join("files").join(&first).exists(), "the reserved name must be left free");
        assert_eq!(sfs::read_to_string(trash.join("files").join(&second)).unwrap(), "recordless");
        let (back, kept) = recover_trash(trash);
        assert_eq!(back, 1);
        assert!(kept.is_empty(), "{kept:?}");
        assert_eq!(sfs::read_to_string(trash.join("files").join(&first)).unwrap(), "older recorded item");
        assert_eq!(sfs::read_to_string(trash.join("info").join(record_name(&first))).unwrap(), "older record");
    }

    #[test]
    fn no_replace_fix6_unreadable_journal_still_reserves_visible_record_name() {
        let scratch = crate::test_dir::new("no-replace-unreadable-reservation-");
        let trash = scratch.path();
        put_trash_fixture(trash, &["notes"]);
        let held = trash.join(".emptying 2");
        let identity = put_protected_record_stage(&held, "notes 2");
        put_journaled_stage_item(&trash.join(EMPTYING), "notes 2", "older recorded item", Some(identity));
        put_journaled_stage_item(&trash.join(".emptying 3"), "notes", "recordless", None);
        STAGE_JOURNAL_READ_ERROR.replace(Some(held.clone()));
        let (back, kept) = recover_trash(trash);
        STAGE_JOURNAL_READ_ERROR.replace(None);
        assert_eq!(back, 1);
        assert!(kept.items.contains(&("notes 2.trashinfo".into(), held.join("info"))));
        assert!(!trash.join("files/notes 2").exists(), "the unreadable journal's visible record reserves this name");
        assert_eq!(sfs::read_to_string(trash.join("files/notes 3")).unwrap(), "recordless");
        let (back, kept) = recover_trash(trash);
        assert_eq!(back, 1);
        assert!(kept.is_empty(), "{kept:?}");
        assert_eq!(sfs::read_to_string(trash.join("files/notes 2")).unwrap(), "older recorded item");
        assert_eq!(sfs::read_to_string(trash.join("info/notes 2.trashinfo")).unwrap(), "older record");
    }

    #[test]
    fn no_replace_fix6_protected_record_waits_for_occupied_live_name() {
        let scratch = crate::test_dir::new("no-replace-protected-live-name-");
        let trash = scratch.path();
        put_trash_fixture(trash, &[]);
        sfs::write(trash.join("files/notes"), "unrelated live item").unwrap();
        let held = trash.join(".emptying 2");
        let identity = put_protected_record_stage(&held, "notes");
        put_journaled_stage_item(&trash.join(EMPTYING), "notes", "older recorded item", Some(identity));
        let (back, kept) = recover_trash(trash);
        assert_eq!(back, 0);
        assert!(!trash.join("info/notes.trashinfo").exists(), "do not attach a protected record to a live occupant");
        assert!(kept.items.contains(&("notes.trashinfo".into(), held.join("info"))));
        sfs::remove_file(trash.join("files/notes")).unwrap();
        let (back, kept) = recover_trash(trash);
        assert_eq!(back, 1);
        assert!(kept.is_empty(), "{kept:?}");
        assert_eq!(sfs::read_to_string(trash.join("files/notes")).unwrap(), "older recorded item");
        assert_eq!(sfs::read_to_string(trash.join("info/notes.trashinfo")).unwrap(), "older record");
    }

    #[test]
    fn no_replace_fix6_interrupted_first_swap_does_not_claim_new_live_pair() {
        let scratch = crate::test_dir::new("no-replace-one-swap-pair-");
        let mut failures = Vec::new();
        for startup in [false, true] {
            let trash = scratch.path().join(startup.to_string());
            put_trash_fixture(&trash, &[]);
            sfs::write(trash.join("files/notes"), "older recordless").unwrap();
            let stage = trash.join(EMPTYING);
            put_trash_fixture(&stage, &[]);
            let sources = SwapSources { files: EntryIdentity::at(&trash.join("files")).unwrap(), info: EntryIdentity::at(&trash.join("info")).unwrap() };
            drop(init_stage_journal(&stage, [StageEntry::SwapSources(sources)]).unwrap());
            exchange(&trash.join("files"), &stage.join("files")).unwrap();
            sfs::write(trash.join("files/notes"), "new recorded item").unwrap();
            sfs::write(trash.join("info/notes.trashinfo"), "new record").unwrap();
            if startup {
                let (back, kept) = recover_trash(&trash);
                if back != 1 || !kept.is_empty() || sfs::read_to_string(trash.join("files/notes 2")).as_deref().ok() != Some("older recordless") {
                    failures.push(format!("startup: back {back}, kept {kept:?}"));
                    continue;
                }
            }
            let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
            let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
            let warning = trash_warning(|warning| {
                w.empty_trash_at_with(
                    &trash,
                    &mut |path, gone| {
                        if path.file_name().is_some_and(|name| name == "notes") { Err(io::Error::from_raw_os_error(libc::EBUSY)) } else { w.remove(path, gone) }
                    },
                    warning,
                )
            })
            .unwrap();
            let (new, old) = if startup { ("notes", None) } else { ("notes 2", Some("notes")) };
            if warning.is_none()
                || sfs::read_to_string(trash.join("files").join(new)).as_deref().ok() != Some("new recorded item")
                || sfs::read_to_string(trash.join("info").join(record_name(OsStr::new(new)))).as_deref().ok() != Some("new record")
                || old
                    .is_some_and(|old| sfs::read_to_string(trash.join("files").join(old)).as_deref().ok() != Some("older recordless") || trash.join("info").join(record_name(OsStr::new(old))).exists())
            {
                failures.push(format!("emptying, startup {startup}: {warning:?}, files {:?}, info {:?}", entries(&trash.join("files")), entries(&trash.join("info"))));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn no_replace_fix5_recovered_item_does_not_receive_an_unrelated_orphan_record() {
        let scratch = crate::test_dir::new("no-replace-orphan-record-");
        let trash = scratch.path();
        put_trash_fixture(trash, &["other"]);
        put_journaled_stage_item(&trash.join(EMPTYING), "notes", "older recordless", None);
        sfs::write(trash.join("info/notes.trashinfo"), "unrelated fresh record").unwrap();
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        let warning = trash_warning(|warning| w.empty_trash_at(trash, warning)).unwrap();
        assert!(warning.is_none(), "{warning:?}");
        assert_eq!(sfs::read_to_string(trash.join("files/notes")).unwrap(), "older recordless");
        assert!(!trash.join("info/notes.trashinfo").exists(), "never attach an unrelated record to the recovered item");
        assert!(!trash.join("files/other").exists());
    }

    #[test]
    fn no_replace_fix5_recordless_restore_skips_blocked_numbered_name() {
        let scratch = crate::test_dir::new("no-replace-blocked-numbered-");
        let trash = scratch.path();
        put_trash_fixture(trash, &["notes"]);
        let held = trash.join(".emptying 2");
        put_trash_fixture(&held, &[]);
        let record = held.join("info/notes 2.trashinfo");
        sfs::write(&record, "older item's record").unwrap();
        let record_id = EntryIdentity::at(&record).unwrap();
        let mut journal = sfs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(held.join(STAGE_JOURNAL)).unwrap();
        journal_entry(&mut journal, &StageEntry::Protected("notes 2".into(), record_id)).unwrap();
        drop(journal);
        put_journaled_stage_item(&trash.join(EMPTYING), "notes 2", "older recorded item", Some(record_id));
        put_journaled_stage_item(&trash.join(".emptying 3"), "notes", "recordless", None);
        let (back, kept) = refusing_rename(RenameRefusal::Record { rollback: false }, || recover_trash(trash));
        assert_eq!(back, 1);
        assert_eq!(sfs::read_to_string(trash.join("files/notes 3")).as_deref().ok(), Some("recordless"));
        assert!(!trash.join("files/notes 2").exists());
        assert!(kept.items.contains(&("notes 2".into(), trash.join(".emptying/files"))));
        let (back, kept) = recover_trash(trash);
        assert_eq!(back, 1);
        assert!(kept.is_empty(), "{kept:?}");
        assert_eq!(sfs::read_to_string(trash.join("files/notes 2")).unwrap(), "older recorded item");
        assert_eq!(sfs::read_to_string(trash.join("info/notes 2.trashinfo")).unwrap(), "older item's record");
        assert_eq!(sfs::read_to_string(trash.join("files/notes 3")).unwrap(), "recordless");
        assert!(!trash.join("info/notes 3.trashinfo").exists());
    }

    #[test]
    fn no_replace_fix5_unreadable_identity_blocks_emptying() {
        let scratch = crate::test_dir::new("no-replace-unreadable-identity-");
        let trash = scratch.path();
        put_trash_fixture(trash, &["notes"]);
        let live_record = trash.join("info/notes.trashinfo");
        let original_record = sfs::read_to_string(&live_record).unwrap();
        let stage = trash.join(EMPTYING);
        put_journaled_stage_item(&stage, "notes", "older recorded item", Some(EntryIdentity::at(&live_record).unwrap()));
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        IDENTITY_LOOKUP_ERROR.replace(Some(stage.join("files/notes")));
        let mut warning = None;
        let result = w.empty_trash_at(trash, &mut warning);
        IDENTITY_LOOKUP_ERROR.replace(None);
        assert!(result.is_err(), "emptying must refuse when the stage item's identity cannot be read");
        assert_eq!(sfs::read_to_string(&live_record).as_deref().ok(), Some(original_record.as_str()));
        assert_eq!(sfs::read_to_string(trash.join("files/notes")).unwrap(), "notes");
        assert_eq!(sfs::read_to_string(stage.join("files/notes")).unwrap(), "older recorded item");
        let warning = warning.unwrap();
        assert!(warning.message.contains("Permission denied"));
        assert!(warning.message.contains(&fs::display_path(&stage.join("files"))));
    }

    #[test]
    fn no_replace_fix5_completed_swap_does_not_claim_a_new_live_record() {
        let scratch = crate::test_dir::new("no-replace-swapped-recordless-");
        let trash = scratch.path();
        put_trash_fixture(trash, &[]);
        sfs::write(trash.join("files/notes"), "old recordless").unwrap();
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        let mut swaps = 0;
        let mut warning = None;
        let result = w.empty_trash_swapping(
            trash,
            &mut |_, _| {
                cancel.store(true, Ordering::Relaxed);
                Err(cancelled())
            },
            &mut |a, b| {
                exchange(a, b)?;
                swaps += 1;
                if swaps == 2 {
                    put_trash_fixture(trash, &["notes"]);
                    sfs::write(trash.join("files/notes"), "new recorded item").unwrap();
                    sfs::write(trash.join("info/notes.trashinfo"), "new record").unwrap();
                }
                Ok(())
            },
            &mut warning,
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert_eq!(sfs::read_to_string(trash.join("files/notes 2")).as_deref().ok(), Some("old recordless"));
        assert_eq!(sfs::read_to_string(trash.join("files/notes")).unwrap(), "new recorded item");
        assert_eq!(sfs::read_to_string(trash.join("info/notes.trashinfo")).unwrap(), "new record");
        assert!(!trash.join("info/notes 2.trashinfo").exists());
        assert!(warning.is_none(), "{warning:?}");
        cancel.store(false, Ordering::Relaxed);
        let warning = trash_warning(|warning| {
            w.empty_trash_at_with(
                trash,
                &mut |path, gone| {
                    if path.file_name().is_some_and(|name| name == "notes") { Err(io::Error::from_raw_os_error(libc::EBUSY)) } else { w.remove(path, gone) }
                },
                warning,
            )
        })
        .unwrap();
        assert!(warning.is_some());
        assert_eq!(sfs::read_to_string(trash.join("files/notes")).unwrap(), "new recorded item");
        assert_eq!(sfs::read_to_string(trash.join("info/notes.trashinfo")).unwrap(), "new record");
        assert!(!trash.join("files/notes 2").exists());
    }

    #[test]
    fn no_replace_fix5_recovery_distinguishes_one_and_two_swaps_without_completed_marker() {
        let scratch = crate::test_dir::new("no-replace-swap-crash-");
        for complete in [false, true] {
            let trash = scratch.path().join(complete.to_string());
            put_trash_fixture(&trash, &[]);
            sfs::write(trash.join("files/notes"), "older").unwrap();
            if !complete {
                sfs::write(trash.join("info/notes.trashinfo"), "older record").unwrap();
            }
            let stage = trash.join(EMPTYING);
            put_trash_fixture(&stage, &[]);
            let sources = SwapSources { files: EntryIdentity::at(&trash.join("files")).unwrap(), info: EntryIdentity::at(&trash.join("info")).unwrap() };
            let journal = init_stage_journal(&stage, [StageEntry::SwapSources(sources)]).unwrap();
            exchange(&trash.join("files"), &stage.join("files")).unwrap();
            if complete {
                exchange(&trash.join("info"), &stage.join("info")).unwrap();
                sfs::write(trash.join("files/notes"), "newer").unwrap();
                sfs::write(trash.join("info/notes.trashinfo"), "newer record").unwrap();
            }
            drop(journal);
            let (back, kept) = recover_trash(&trash);
            assert_eq!(back, 1);
            assert!(kept.is_empty(), "{kept:?}");
            assert!(!stage.exists());
            if complete {
                assert_eq!(sfs::read_to_string(trash.join("files/notes")).unwrap(), "newer");
                assert_eq!(sfs::read_to_string(trash.join("files/notes 2")).unwrap(), "older");
                assert_eq!(sfs::read_to_string(trash.join("info/notes.trashinfo")).unwrap(), "newer record");
                assert!(!trash.join("info/notes 2.trashinfo").exists());
            } else {
                assert_eq!(sfs::read_to_string(trash.join("files/notes")).unwrap(), "older");
                assert_eq!(sfs::read_to_string(trash.join("info/notes.trashinfo")).unwrap(), "older record");
            }
        }
    }

    #[test]
    fn no_replace_fix2_does_not_delete_foreign_stage_entries() {
        let scratch = crate::test_dir::new("no-replace-foreign-");
        let trash = scratch.path();
        put_trash_fixture(trash, &["notes"]);
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        let left = trash_warning(|warning| {
            w.empty_trash_swapping(
                trash,
                &mut |p, gone| w.remove(p, gone),
                &mut |_, old_files| {
                    sfs::write(old_files.join("notes"), "foreign").unwrap();
                    sfs::write(old_files.parent().unwrap().join("info/notes.trashinfo"), "foreign record").unwrap();
                    Err(io::Error::from_raw_os_error(libc::EINVAL))
                },
                warning,
            )
        })
        .unwrap();
        let stage = trash.join(EMPTYING);
        assert_eq!(sfs::read_to_string(stage.join("files/notes")).unwrap(), "foreign");
        assert_eq!(sfs::read_to_string(stage.join("info/notes.trashinfo")).unwrap(), "foreign record");
        assert_eq!(sfs::read_to_string(trash.join("files/notes")).unwrap(), "notes");
        assert_eq!(sfs::read_to_string(trash.join("info/notes.trashinfo")).unwrap(), "[Trash Info]\nPath=/home/me/x\n");
        assert!(left.is_some_and(|left| left.show == Some(stage.join("files")) && left.message.contains("notes")));
    }

    #[test]
    fn no_replace_fix2_occupied_original_keeps_staged_item_with_live_record() {
        let scratch = crate::test_dir::new("no-replace-record-peer-");
        let trash = scratch.path();
        put_trash_fixture(trash, &["notes"]);
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        let left = refusing_rename(RenameRefusal::RecordWithContender, || {
            trash_warning(|warning| w.empty_trash_swapping(trash, &mut |p, gone| w.remove(p, gone), &mut |_, _| Err(io::Error::from_raw_os_error(libc::EINVAL)), warning)).unwrap()
        });
        let stage = trash.join(EMPTYING).join("files");
        assert_eq!(sfs::read_to_string(trash.join("files/notes")).unwrap(), "newer");
        assert!(!trash.join("files/notes 2").exists(), "the staged item must keep its record");
        assert_eq!(sfs::read_to_string(stage.join("notes")).unwrap(), "notes");
        assert_eq!(sfs::read_to_string(trash.join("info/notes.trashinfo")).unwrap(), "[Trash Info]\nPath=/home/me/x\n");
        assert!(left.is_some_and(|left| left.show == Some(stage.clone())));
        let (back, kept) = recover_trash(trash);
        assert_eq!(back, 0);
        assert_eq!(kept.items, [("notes".into(), stage)]);
        assert!(!trash.join("files/notes 2").exists());
    }

    #[test]
    fn no_replace_fix3_second_emptying_keeps_the_older_items_record() {
        let scratch = crate::test_dir::new("no-replace-second-emptying-");
        let mut failures = Vec::new();
        for swapped in [false, true] {
            let trash = scratch.path().join(swapped.to_string());
            put_trash_fixture(&trash, &["notes"]);
            let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
            let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
            refusing_rename(RenameRefusal::RecordWithContender, || {
                trash_warning(|warning| w.empty_trash_swapping(&trash, &mut |p, gone| w.remove(p, gone), &mut |_, _| Err(io::Error::from_raw_os_error(libc::EINVAL)), warning)).unwrap();
            });
            let stage = trash.join(EMPTYING);
            assert_eq!(sfs::read_to_string(stage.join("files/notes")).unwrap(), "notes");
            assert_eq!(sfs::read_to_string(trash.join("files/notes")).unwrap(), "newer");
            let record = sfs::read_to_string(trash.join("info/notes.trashinfo")).unwrap();
            let result = trash_warning(|warning| {
                w.empty_trash_swapping(&trash, &mut |p, gone| w.remove(p, gone), &mut |a, b| if swapped { exchange(a, b) } else { Err(io::Error::from_raw_os_error(libc::EINVAL)) }, warning)
            })
            .unwrap();
            if sfs::read_to_string(trash.join("files/notes")).as_deref().ok() != Some("notes")
                || sfs::read_to_string(trash.join("info/notes.trashinfo")).as_deref().ok() != Some(record.as_str())
                || trash.join("files/notes 2").exists()
                || stage.exists()
                || result.is_some()
            {
                failures.push(format!("swapped {swapped}: {result:?}, items {:?}, records {:?}", entries(&trash.join("files")), entries(&trash.join("info"))));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn no_replace_fix3_staged_replacements_survive_emptying() {
        let scratch = crate::test_dir::new("no-replace-stage-identity-");
        let trash = scratch.path();
        put_trash_fixture(trash, &["one", "two"]);
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        let stage = trash.join(EMPTYING);
        let mut replaced = None;
        let report = trash_warning(|warning| {
            w.empty_trash_swapping(
                trash,
                &mut |path, gone| {
                    if replaced.is_none() {
                        let first = path.file_name().unwrap();
                        let second = if first == "one" { "two" } else { "one" };
                        let second_file = stage.join("files").join(second);
                        sfs::rename(&second_file, trash.join("saved-file")).unwrap();
                        sfs::write(&second_file, "replacement item").unwrap();
                        for name in [first, OsStr::new(second)] {
                            let record = stage.join("info").join(record_name(name));
                            sfs::rename(&record, trash.join(format!("saved-{}.trashinfo", name.to_string_lossy()))).unwrap();
                            sfs::write(record, "replacement record").unwrap();
                        }
                        replaced = Some(second.to_owned());
                    }
                    w.remove(path, gone)
                },
                &mut |_, _| Err(io::Error::from_raw_os_error(libc::EINVAL)),
                warning,
            )
        })
        .unwrap();
        let replaced = replaced.unwrap();
        assert_eq!(sfs::read_to_string(stage.join("files").join(&replaced)).as_deref().ok(), Some("replacement item"));
        for name in ["one", "two"] {
            assert_eq!(sfs::read_to_string(stage.join("info").join(record_name(OsStr::new(name)))).as_deref().ok(), Some("replacement record"));
        }
        assert!(report.is_some(), "retained replacements must be reported");
        let (back, kept) = recover_trash(trash);
        assert_eq!(back, 0);
        assert_eq!(sfs::read_to_string(stage.join("files").join(&replaced)).unwrap(), "replacement item");
        assert!(kept.items.contains(&(replaced.into(), stage.join("files"))));
        for name in ["one", "two"] {
            assert_eq!(sfs::read_to_string(stage.join("info").join(record_name(OsStr::new(name)))).unwrap(), "replacement record");
        }
    }

    #[test]
    fn no_replace_fix3_journal_keeps_raw_names_and_sweeps_owned_orphans() {
        use std::os::unix::ffi::OsStringExt;
        let scratch = crate::test_dir::new("no-replace-raw-journal-");
        let trash = scratch.path();
        let stage = trash.join(EMPTYING);
        let (files, info) = (stage.join("files"), stage.join("info"));
        sfs::create_dir_all(&files).unwrap();
        sfs::create_dir_all(&info).unwrap();
        let name = OsString::from_vec(b"line\n\t\xff".to_vec());
        sfs::write(files.join(&name), "item").unwrap();
        sfs::write(info.join(record_name(&name)), "record").unwrap();
        sfs::write(files.join("gone"), "item").unwrap();
        sfs::write(info.join("gone.trashinfo"), "record").unwrap();
        let mut journal = sfs::OpenOptions::new().create_new(true).write(true).open(stage.join(STAGE_JOURNAL)).unwrap();
        journal_entry(&mut journal, &StageEntry::NoSwap).unwrap();
        for name in [&name, &OsString::from("gone")] {
            let item = StagedItem { item: EntryIdentity::at(&files.join(name)).unwrap(), remove: false, record: Some(EntryIdentity::at(&info.join(record_name(name))).unwrap()) };
            journal_entry(&mut journal, &StageEntry::Item(name.clone(), item)).unwrap();
        }
        drop(journal);
        sfs::remove_file(files.join("gone")).unwrap();
        let (back, kept) = recover_trash(trash);
        assert_eq!(back, 1);
        assert!(kept.is_empty(), "{kept:?}");
        assert_eq!(sfs::read_to_string(trash.join("files").join(&name)).unwrap(), "item");
        assert_eq!(sfs::read_to_string(trash.join("info").join(record_name(&name))).unwrap(), "record");
        assert!(!stage.exists());
    }

    #[test]
    fn no_replace_fix3_journal_rejects_names_outside_a_stage() {
        let scratch = crate::test_dir::new("no-replace-journal-name-");
        let stage = scratch.path();
        let mut journal = sfs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(stage.join(STAGE_JOURNAL)).unwrap();
        journal_entry(&mut journal, &StageEntry::Protected("../other".into(), EntryIdentity { dev: 0, ino: 0 })).unwrap();
        assert!(read_stage_contents(stage).is_err());
    }

    #[test]
    fn no_replace_fix3_failed_restore_rollback_keeps_the_record() {
        let scratch = crate::test_dir::new("no-replace-rollback-journal-");
        let trash = scratch.path();
        let stage = trash.join(EMPTYING);
        put_trash_fixture(trash, &[]);
        put_trash_fixture(&stage, &["notes"]);
        let item_id = EntryIdentity::at(&stage.join("files/notes")).unwrap();
        let record_id = EntryIdentity::at(&stage.join("info/notes.trashinfo")).unwrap();
        let record = sfs::read_to_string(stage.join("info/notes.trashinfo")).unwrap();
        // Record-first ordering prevents a one-name record refusal from splitting the pair.
        ONE_NAME.set(true);
        let (back, kept) = refusing_rename(RenameRefusal::RestoreRecordAndRollbackRefused, || recover_trash(trash));
        ONE_NAME.set(false);
        assert_eq!(back, 0);
        assert_eq!(kept.items, [("notes".into(), stage.join("files"))]);
        assert!(stage.join("files/notes").exists() && stage.join("info/notes.trashinfo").exists());
        // If a pre-existing split Restoring journal has a contender in stage/files, recovery
        // still preserves stage/info/notes.trashinfo and reports stage/info.
        sfs::rename(stage.join("files/notes"), trash.join("files/notes")).unwrap();
        sfs::write(stage.join("files/notes"), "contender").unwrap();
        let mut journal = sfs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(stage.join(STAGE_JOURNAL)).unwrap();
        journal_entry(&mut journal, &StageEntry::Restoring("notes".into(), RestoringItem { item: item_id, record: record_id })).unwrap();
        drop(journal);
        for _ in 0..2 {
            assert_eq!(sfs::read_to_string(stage.join("files/notes")).unwrap(), "contender");
            assert_eq!(sfs::read_to_string(stage.join("info/notes.trashinfo")).unwrap(), record);
            assert_eq!(sfs::read_to_string(trash.join("files/notes")).unwrap(), "notes");
            let (back, kept) = recover_trash(trash);
            assert_eq!(back, 0);
            assert!(kept.items.contains(&("notes.trashinfo".into(), stage.join("info"))));
        }
    }

    /// A transient destination stat failure after a successful restore rename
    /// preserves the reserved live record instead of rolling it back, and the
    /// next recovery cleans up the remaining stage link cleanly.
    #[test]
    fn a_failed_destination_stat_after_restore_preserves_the_live_record() {
        for one_name in [false, true] {
            let scratch = crate::test_dir::new("restore-stat-err-");
            let trash = scratch.path();
            let [files, info, stage] = with_a_stage(trash);
            sfs::write(stage.join("files/note"), "left").unwrap();
            sfs::write(stage.join("info/note.trashinfo"), "[Trash Info]").unwrap();
            ONE_NAME.set(one_name);
            UNSEEN.set(Some(files.join("note")));
            let (back, uncertain) = recover_trash(trash);
            UNSEEN.set(None);
            ONE_NAME.set(false);
            assert_eq!(back, 0);
            assert!(uncertain.unreadable.contains_key(&files), "the destination could not be verified: {uncertain:?}");
            assert_eq!(sfs::read_to_string(files.join("note")).unwrap(), "left", "one_name={one_name}: item is in live Trash");
            assert_eq!(sfs::read_to_string(info.join("note.trashinfo")).unwrap(), "[Trash Info]", "one_name={one_name}: live record preserved");
            let (back, kept) = recover_trash(trash);
            assert_eq!(back, 0, "one_name={one_name}");
            assert!(kept.is_empty(), "one_name={one_name}: {kept:?}");
            assert!(!stage.exists(), "one_name={one_name}: stage closed cleanly");
            assert_eq!(sfs::read_to_string(info.join("note.trashinfo")).unwrap(), "[Trash Info]", "one_name={one_name}: live record remains");
        }
    }

    #[test]
    fn no_replace_fix4_failed_restore_rollback_without_contender_reports_the_record() {
        let scratch = crate::test_dir::new("no-replace-rollback-location-");
        let trash = scratch.path();
        let stage = trash.join(EMPTYING);
        put_trash_fixture(trash, &[]);
        put_trash_fixture(&stage, &["notes"]);
        let item_id = EntryIdentity::at(&stage.join("files/notes")).unwrap();
        let record_id = EntryIdentity::at(&stage.join("info/notes.trashinfo")).unwrap();
        let record = sfs::read_to_string(stage.join("info/notes.trashinfo")).unwrap();
        // A pre-existing split Restoring journal without a contender preserves and reports stage/info.
        sfs::rename(stage.join("files/notes"), trash.join("files/notes")).unwrap();
        let mut journal = sfs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(stage.join(STAGE_JOURNAL)).unwrap();
        journal_entry(&mut journal, &StageEntry::Restoring("notes".into(), RestoringItem { item: item_id, record: record_id })).unwrap();
        drop(journal);
        let (back, kept) = recover_trash(trash);
        assert_eq!(sfs::read_to_string(trash.join("files/notes")).unwrap(), "notes");
        assert_eq!(sfs::read_to_string(stage.join("info/notes.trashinfo")).unwrap(), record);
        assert!(!stage.join("files/notes").exists());
        assert_eq!(back, 0);
        assert_eq!(kept.items, [("notes.trashinfo".into(), stage.join("info"))]);
        assert_eq!(recovery_leftovers(&kept).unwrap().show, Some(stage.join("info")));
        // Once live info also holds the same hard-linked record (post-move crash before unlink),
        // recovery sweeps the duplicate link cleanly and closes the stage.
        sfs::hard_link(stage.join("info/notes.trashinfo"), trash.join("info/notes.trashinfo")).unwrap();
        let (back, kept) = recover_trash(trash);
        assert_eq!(back, 0);
        assert!(kept.is_empty(), "{kept:?}");
        assert!(!stage.exists());
        assert_eq!(sfs::read_to_string(trash.join("info/notes.trashinfo")).unwrap(), record);
    }

    #[test]
    fn no_replace_fix4_recordless_journal_does_not_claim_a_newer_record() {
        let scratch = crate::test_dir::new("no-replace-recordless-peer-");
        let mut failures = Vec::new();
        for (case, swapped) in [("recovery", false), ("no-swap", false), ("swap", true)] {
            let trash = scratch.path().join(case);
            put_trash_fixture(&trash, &[]);
            sfs::write(trash.join("files/notes"), "older").unwrap();
            let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
            let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
            let mut warning = None;
            let stopped = refusing_rename(RenameRefusal::Record { rollback: true }, || {
                w.empty_trash_swapping(
                    &trash,
                    &mut |_, _| {
                        cancel.store(true, Ordering::Relaxed);
                        Err(cancelled())
                    },
                    &mut |_, _| Err(io::Error::from_raw_os_error(libc::EINVAL)),
                    &mut warning,
                )
            });
            assert_eq!(stopped.unwrap_err().kind(), io::ErrorKind::Interrupted);
            let stage = trash.join(EMPTYING);
            assert_eq!(sfs::read_to_string(stage.join("files/notes")).unwrap(), "older");
            assert!(warning.is_some());
            put_trash_fixture(&trash, &["notes"]);
            sfs::write(trash.join("files/notes"), "newer").unwrap();
            sfs::write(trash.join("info/notes.trashinfo"), "newer record").unwrap();
            cancel.store(false, Ordering::Relaxed);
            if case == "recovery" {
                let (back, kept) = recover_trash(&trash);
                if back != 1
                    || !kept.is_empty()
                    || sfs::read_to_string(trash.join("files/notes 2")).as_deref().ok() != Some("older")
                    || sfs::read_to_string(trash.join("info/notes.trashinfo")).as_deref().ok() != Some("newer record")
                    || trash.join("info/notes 2.trashinfo").exists()
                {
                    failures.push(format!("{case}: back {back}, kept {kept:?}, files {:?}, info {:?}", entries(&trash.join("files")), entries(&trash.join("info"))));
                }
            } else {
                let result = trash_warning(|warning| {
                    w.empty_trash_swapping(&trash, &mut |path, gone| w.remove(path, gone), &mut |a, b| if swapped { exchange(a, b) } else { Err(io::Error::from_raw_os_error(libc::EINVAL)) }, warning)
                })
                .unwrap();
                if result.is_some() || sfs::read_to_string(trash.join("files/notes")).as_deref().ok() != Some("older") || !entries(&trash.join("info")).is_empty() || stage.exists() {
                    failures.push(format!("{case}: {result:?}, files {:?}, info {:?}", entries(&trash.join("files")), entries(&trash.join("info"))));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn no_replace_fix4_empty_incomplete_journal_does_not_wedge_trash() {
        let scratch = crate::test_dir::new("no-replace-empty-journal-");
        let mut failures = Vec::new();
        for (case, bytes) in [("empty", b"".as_slice()), ("partial", b"{\"Protected\":".as_slice())] {
            for startup in [false, true] {
                let trash = scratch.path().join(format!("{case}-{startup}"));
                let stage = trash.join(EMPTYING);
                put_trash_fixture(&stage, &[]);
                put_trash_fixture(&trash, &["notes"]);
                sfs::write(stage.join(STAGE_JOURNAL), bytes).unwrap();
                let clean = if startup {
                    let (back, kept) = recover_trash(&trash);
                    back == 0 && kept.is_empty() && !stage.exists() && trash.join("files/notes").exists()
                } else {
                    let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
                    let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
                    let result = trash_warning(|warning| w.empty_trash_at(&trash, warning));
                    result.is_ok_and(|warning| warning.is_none()) && !stage.exists() && entries(&trash.join("files")).is_empty() && entries(&trash.join("info")).is_empty()
                };
                if !clean {
                    failures.push(format!("{case}, startup {startup}: {:?}", entries(&trash)));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn no_replace_fix4_incomplete_journal_with_contents_is_kept() {
        let scratch = crate::test_dir::new("no-replace-nonempty-journal-");
        let trash = scratch.path();
        let stage = trash.join(EMPTYING);
        put_trash_fixture(&stage, &["retained"]);
        put_trash_fixture(trash, &["notes"]);
        sfs::write(stage.join(STAGE_JOURNAL), b"").unwrap();
        let (back, kept) = recover_trash(trash);
        assert_eq!(back, 0);
        assert!(kept.items.contains(&("retained".into(), stage.join("files"))));
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        let mut warning = None;
        assert!(w.empty_trash_at(trash, &mut warning).is_err());
        assert!(warning.is_some());
        assert_eq!(sfs::read_to_string(trash.join("files/notes")).unwrap(), "notes");
        assert_eq!(sfs::read_to_string(stage.join("files/retained")).unwrap(), "retained");
        assert!(stage.join("info/retained.trashinfo").exists());
        assert!(stage.join(STAGE_JOURNAL).exists());
    }

    #[test]
    fn no_replace_fix4_older_journal_reserves_only_the_original_record() {
        let scratch = crate::test_dir::new("no-replace-replaced-live-record-");
        let trash = scratch.path();
        put_trash_fixture(trash, &["notes"]);
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        refusing_rename(RenameRefusal::RecordWithContender, || {
            trash_warning(|warning| w.empty_trash_swapping(trash, &mut |p, gone| w.remove(p, gone), &mut |_, _| Err(io::Error::from_raw_os_error(libc::EINVAL)), warning)).unwrap();
        });
        let record = trash.join("info/notes.trashinfo");
        sfs::rename(&record, trash.join("saved-record")).unwrap();
        sfs::write(&record, "replacement record").unwrap();
        let warning = trash_warning(|warning| w.empty_trash_at(trash, warning)).unwrap();
        assert!(warning.is_some(), "the older item still awaits its original record");
        assert_eq!(sfs::read_to_string(trash.join(".emptying/files/notes")).unwrap(), "notes");
        assert!(!trash.join("files/notes").exists());
        assert!(!record.exists());
    }

    #[test]
    fn no_replace_fix4_stop_during_staging_restores_the_staged_items() {
        let scratch = crate::test_dir::new("no-replace-staging-stop-");
        let mut failures = Vec::new();
        for refuse in [false, true] {
            let trash = scratch.path().join(refuse.to_string());
            put_trash_fixture(&trash, &["one", "two", "three"]);
            let (p, cancel, wake) = (Progress::default(), Arc::new(AtomicBool::new(false)), CancelWake::new());
            let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
            STAGE_CANCEL.replace(Some((cancel.clone(), 0)));
            let mut warning = None;
            let result = refusing_rename(RenameRefusal::CancelDuringStaging { refuse }, || {
                w.empty_trash_swapping(&trash, &mut |_, _| panic!("Stop must precede removal"), &mut |_, _| Err(io::Error::from_raw_os_error(libc::EINVAL)), &mut warning)
            });
            let (_, count) = STAGE_CANCEL.replace(None).unwrap();
            for name in ["one", "two", "three"] {
                assert_eq!(sfs::read_to_string(trash.join("files").join(name)).unwrap(), name);
                assert!(trash.join("info").join(record_name(OsStr::new(name))).exists());
            }
            if !result.is_err_and(|err| err.kind() == io::ErrorKind::Interrupted) || count != 1 || warning.is_some() != refuse || trash.join(EMPTYING).exists() {
                failures.push(format!("refuse {refuse}: {count} attempts, {warning:?}, entries {:?}", entries(&trash)));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn no_replace_fix3_protected_swap_record_retries_without_losing_the_older_item() {
        let scratch = crate::test_dir::new("no-replace-protected-retry-");
        let trash = scratch.path();
        put_trash_fixture(trash, &["notes"]);
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        refusing_rename(RenameRefusal::RecordWithContender, || {
            trash_warning(|warning| w.empty_trash_swapping(trash, &mut |p, gone| w.remove(p, gone), &mut |_, _| Err(io::Error::from_raw_os_error(libc::EINVAL)), warning)).unwrap();
        });
        let original_record = sfs::read_to_string(trash.join("info/notes.trashinfo")).unwrap();
        let report = refusing_rename(RenameRefusal::Record { rollback: false }, || trash_warning(|warning| w.empty_trash_at(trash, warning)).unwrap());
        assert!(report.is_some(), "retained stages must be reported");
        assert_eq!(sfs::read_to_string(trash.join(".emptying/files/notes")).unwrap(), "notes");
        assert_eq!(sfs::read_to_string(trash.join(".emptying 2/info/notes.trashinfo")).unwrap(), original_record);
        assert!(!trash.join("files/notes").exists());
        let (back, kept) = recover_trash(trash);
        assert_eq!(back, 1);
        assert!(kept.is_empty(), "{kept:?}");
        assert_eq!(sfs::read_to_string(trash.join("files/notes")).unwrap(), "notes");
        assert_eq!(sfs::read_to_string(trash.join("info/notes.trashinfo")).unwrap(), original_record);
        assert!(!trash.join(".emptying").exists() && !trash.join(".emptying 2").exists());
    }

    #[test]
    fn no_replace_fix3_long_recordless_stage_item_is_recovered() {
        let scratch = crate::test_dir::new("no-replace-long-name-");
        let trash = scratch.path();
        let stage = trash.join(EMPTYING);
        sfs::create_dir_all(stage.join("files")).unwrap();
        sfs::create_dir_all(stage.join("info")).unwrap();
        let name = "x".repeat(250);
        sfs::write(stage.join("files").join(&name), "recordless").unwrap();
        let (back, kept) = recover_trash(trash);
        assert_eq!(back, 1);
        assert!(kept.is_empty(), "{kept:?}");
        assert_eq!(sfs::read_to_string(trash.join("files").join(fs::trash_name(OsStr::new(&name), 1))).unwrap(), "recordless");
        assert!(!stage.exists());
    }

    #[test]
    fn no_replace_fix3_foreign_record_survives_later_recovery() {
        let scratch = crate::test_dir::new("no-replace-foreign-record-");
        let trash = scratch.path();
        put_trash_fixture(trash, &[]);
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        let stage = trash.join(EMPTYING);
        let record = stage.join("info/notes.trashinfo");
        let report = trash_warning(|warning| {
            w.empty_trash_swapping(
                trash,
                &mut |p, gone| w.remove(p, gone),
                &mut |_, _| {
                    sfs::write(&record, "foreign record").unwrap();
                    Err(io::Error::from_raw_os_error(libc::EINVAL))
                },
                warning,
            )
        })
        .unwrap();
        let (back, kept) = recover_trash(trash);
        assert_eq!(back, 0);
        assert_eq!(sfs::read_to_string(&record).as_deref().ok(), Some("foreign record"));
        assert!(stage.join("files").is_dir(), "keep both stage folders");
        assert!(report.is_some_and(|left| left.message.contains("notes.trashinfo")));
        assert!(kept.items.contains(&("notes.trashinfo".into(), stage.join("info"))));
    }

    #[test]
    fn no_replace_fix2_stop_reports_an_unrecovered_item() {
        let scratch = crate::test_dir::new("no-replace-stop-");
        let trash = scratch.path();
        put_trash_fixture(trash, &["retain", "stop"]);
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        let mut report = None;
        let result = refusing_rename(RenameRefusal::RecordForItem, || {
            w.empty_trash_swapping(
                trash,
                &mut |path, _| {
                    assert_eq!(path.file_name().unwrap(), "stop");
                    cancel.store(true, Ordering::Relaxed);
                    Err(cancelled())
                },
                &mut |_, _| Err(io::Error::from_raw_os_error(libc::EINVAL)),
                &mut report,
            )
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        let stage = trash.join(EMPTYING).join("files");
        assert_eq!(sfs::read_to_string(stage.join("retain")).unwrap(), "retain");
        assert_eq!(sfs::read_to_string(trash.join("files/stop")).unwrap(), "stop");
        assert!(report.is_some_and(|left| left.show == Some(stage) && left.message.contains("retain")));
    }

    #[test]
    fn no_replace_fix2_show_opens_the_first_reported_folder() {
        let scratch = crate::test_dir::new("no-replace-show-");
        let first = scratch.path().join(".emptying/files");
        let second = scratch.path().join(".emptying 2/files");
        // A later stage comes first in the report from the filesystem.
        let kept = Unrecovered { items: vec![("two".into(), second.clone()), ("one".into(), first.clone())], ..Default::default() };
        let left = recovery_leftovers(&kept).unwrap();
        let first_paragraph = left.message.find(&fs::display_path(&first)).unwrap();
        let second_paragraph = left.message.find(&fs::display_path(&second)).unwrap();
        let expected = if first_paragraph < second_paragraph { first } else { second };
        assert_eq!(left.show, Some(expected));
    }

    #[test]
    fn no_replace_fix2_unreadable_stage_is_reported_as_a_folder() {
        let scratch = crate::test_dir::new("no-replace-unreadable-");
        let trash = scratch.path();
        let stage = trash.join(EMPTYING);
        put_trash_fixture(&stage, &["kept"]);
        STAGE_READ_ERROR.set(Some(libc::EACCES));
        let (back, kept) = recover_trash(trash);
        STAGE_READ_ERROR.set(None);
        assert_eq!(back, 0);
        assert_eq!(sfs::read_to_string(stage.join("files/kept")).unwrap(), "kept");
        assert!(stage.join("info/kept.trashinfo").exists());
        assert!(kept.items.is_empty());
        assert_eq!(kept.unreadable, BTreeMap::from([(stage.join("files"), io::Error::from_raw_os_error(libc::EACCES).to_string())]));
        let left = recovery_leftovers(&kept).unwrap();
        assert!(!left.message.contains("“”"), "{}", left.message);
        assert!(left.message.contains(&fs::display_path(&stage.join("files"))));
        assert!(left.message.contains(&Why::of(&io::Error::from_raw_os_error(libc::EACCES)).sentence()));
        assert_eq!(left.show, Some(stage));
    }

    #[test]
    fn no_replace_refused_empty_trash_reports_what_stayed() {
        let scratch = crate::test_dir::new("no-replace-trash-");
        let mut failures = Vec::new();
        for errno in [libc::ENOSYS, libc::EOPNOTSUPP, libc::EINVAL] {
            let trash = scratch.path().join(errno.to_string());
            put_trash_fixture(&trash, &["one", "two"]);
            let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
            let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
            let left = refusing_rename(RenameRefusal::All(errno), || {
                trash_warning(|warning| w.empty_trash_swapping(&trash, &mut |_, _| panic!("a refused item was never staged"), &mut |_, _| Err(io::Error::from_raw_os_error(errno)), warning)).unwrap()
            });
            for name in ["one", "two"] {
                assert_eq!(sfs::read_to_string(trash.join("files").join(name)).unwrap(), name);
                assert_eq!(sfs::read_to_string(trash.join("info").join(format!("{name}.trashinfo"))).unwrap(), "[Trash Info]\nPath=/home/me/x\n");
            }
            let reason = Why::of(&io::Error::from_raw_os_error(errno)).sentence();
            if !left.as_ref().is_some_and(|left| left.message.contains("one") && left.message.contains("two") && left.message.contains(&reason) && left.show.is_none()) {
                failures.push(format!("errno {errno}: {left:?}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn no_replace_refused_trash_record_is_reported_and_item_kept() {
        let scratch = crate::test_dir::new("no-replace-record-");
        let mut failures = Vec::new();
        for rollback in [false, true] {
            let trash = scratch.path().join(rollback.to_string());
            put_trash_fixture(&trash, &["keep"]);
            let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
            let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
            let left = refusing_rename(RenameRefusal::Record { rollback }, || {
                trash_warning(|warning| w.empty_trash_swapping(&trash, &mut |p, gone| w.remove(p, gone), &mut |_, _| Err(io::Error::from_raw_os_error(libc::ENOSYS)), warning)).unwrap()
            });
            let expected = if rollback { trash.join(EMPTYING).join("files") } else { trash.join("files") };
            if sfs::read_to_string(expected.join("keep")).ok().as_deref() != Some("keep")
                || !left.as_ref().is_some_and(|left| left.message.contains("keep") && left.show.as_ref() == rollback.then_some(&expected))
            {
                failures.push(format!("rollback refused {rollback}: {left:?}, item present {}", expected.join("keep").exists()));
            }
            assert_eq!(sfs::read_to_string(trash.join("info/keep.trashinfo")).unwrap(), "[Trash Info]\nPath=/home/me/x\n");
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn no_replace_refused_startup_recovery_reports_each_retained_stage() {
        let scratch = crate::test_dir::new("no-replace-recover-");
        let trash = scratch.path();
        let first = trash.join(EMPTYING);
        let second = trash.join(format!("{EMPTYING} 2"));
        put_trash_fixture(&first, &["one"]);
        put_trash_fixture(&second, &["two"]);
        let (back, mut kept) = refusing_rename(RenameRefusal::All(libc::ENOSYS), || recover_trash(trash));
        assert_eq!(back, 0);
        for (dir, name) in [(&first, "one"), (&second, "two")] {
            assert_eq!(sfs::read_to_string(dir.join("files").join(name)).unwrap(), name);
            assert!(dir.join("info").join(format!("{name}.trashinfo")).is_file());
        }
        kept.items.sort();
        assert_eq!(kept.items, [("one".into(), first.join("files")), ("two".into(), second.join("files"))]);
        let left = recovery_leftovers(&kept).unwrap();
        assert!(left.message.contains(&fs::display_path(&first.join("files"))));
        assert!(left.message.contains(&fs::display_path(&second.join("files"))));
        assert_eq!(left.show, Some(first.join("files")));
    }

    #[test]
    fn transfer_titles_and_completion_notices_keep_the_filenames() {
        crate::test_language::in_language("de", || {
            let scratch = crate::test_dir::new("tracker-words-");
            let from = scratch.path().join("Open");
            let to = scratch.path().join("Home");
            std::fs::write(&from, b"message").unwrap();
            std::fs::create_dir(&to).unwrap();
            let (tx, rx) = mpsc::channel();
            let job = start(1, Kind::Copy, vec![from], Some(to.clone()), Vec::new(), move |out| tx.send(out).unwrap());
            let outcome = rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
            assert!(outcome.error.is_none(), "{:?}", outcome.error);
            assert_eq!(std::fs::read(to.join("Open")).unwrap(), b"message");
            assert_eq!(job.title(), "„Open“ nach „Home“ kopieren");
            let note = job.notification();
            assert_eq!(note.summary, "„Open“ nach „Home“ kopiert");
            assert_eq!(note.actions, [("default".to_owned(), "Zeigen".to_owned())]);
            olo_kit::words::set("en");
            assert_eq!(job.title(), "Copying “Open” to “Home”");
            assert_eq!(job.notification().summary, "Copied “Open” to “Home”");
        });
    }

    #[test]
    fn locale_figures_for_a_transfer() {
        crate::test_language::in_language("de", || {
            let job = Job {
                id: 1,
                kind: Kind::Copy,
                folder: None,
                saving: None,
                dest: None,
                sources: vec![],
                progress: Arc::default(),
                cancel: Arc::default(),
                cancel_wake: Arc::new(CancelWake::new()),
                started: Instant::now(),
            };
            let p = &job.progress;
            p.counting.store(true, Ordering::Relaxed);
            assert_eq!(amount(&job), "Wird vorbereitet…");
            p.counting.store(false, Ordering::Relaxed);
            p.total_items.store(2345, Ordering::Relaxed);
            p.done_items.store(1206, Ordering::Relaxed);
            assert_eq!(amount(&job), "1.206 von 2.345 Objekten");
            p.total_bytes.store(1 << 20, Ordering::Relaxed);
            p.done_bytes.store(1 << 19, Ordering::Relaxed);
            assert_eq!(amount(&job), "512 KB von 1,0 MB");
            assert_eq!(detail(&job).1, "1.206 von 2.345 Objekten");
        });
    }

    // Each job has its own worker. Its completion callback reads the
    // device that worker flushed, even when other moves run in parallel.
    thread_local! {
        pub(super) static SYNCED_DEVICE: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
        pub(super) static FAIL_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    fn wait_for_worker<T>(kind: Kind, rx: mpsc::Receiver<T>) -> T {
        const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(75);
        rx.recv_timeout(HANG_GUARD).unwrap_or_else(|e| panic!("{kind:?} worker: {e}"))
    }

    fn run(kind: Kind, sources: Vec<PathBuf>, dest: Option<PathBuf>) -> Outcome {
        let (tx, rx) = mpsc::channel();
        start(1, kind, sources, dest, Vec::new(), move |o| tx.send(o).unwrap());
        wait_for_worker(kind, rx)
    }

    #[test]
    fn a_parent_alias_cannot_redirect_a_checked_move() {
        use std::os::unix::fs::symlink;

        let scratch = crate::test_dir::new("alias");
        let home = scratch.path();
        let (folder, other, alias) = (home.join("first"), home.join("second"), home.join("current"));
        for dir in [&folder, &other] {
            sfs::create_dir(dir).unwrap();
            sfs::write(dir.join("notes"), dir.file_name().unwrap().as_encoded_bytes()).unwrap();
        }
        symlink(&folder, &alias).unwrap();
        let trash = home.join("Trash");
        let requested = alias.join("notes");
        sfs::create_dir(&trash).unwrap();
        symlink(&other, trash.join("files")).unwrap();
        assert!(trash_sources(std::slice::from_ref(&requested), &trash, home).is_err());
        sfs::remove_file(trash.join("files")).unwrap();
        assert!(trash_sources(&[folder.clone(), requested.clone()], &trash, home).is_err());
        let sources = trash_sources(&[requested], &trash, home).unwrap();
        sfs::remove_file(&alias).unwrap();
        symlink(&other, &alias).unwrap();
        let item = &sources[0];
        let moved = fs::move_to_trash_in(&trash, &item.at, "notes", &item.origin, || Ok(()), |from, to| fs::rename_new(from, to).map_err(fs::Moved::Nowhere)).unwrap();
        assert_eq!(sfs::read(moved).unwrap(), b"first");
        assert!(!folder.join("notes").exists());
        assert_eq!(sfs::read(other.join("notes")).unwrap(), b"second");
    }

    #[test]
    fn an_emptying_swaps_and_puts_back_what_is_left() {
        let scratch = crate::test_dir::new("empty-");
        let dir = scratch.path();
        let (files, info, old_files, old_info) = (dir.join("files"), dir.join("info"), dir.join("s/files"), dir.join("s/info"));
        for d in [&files, &info, &old_files, &old_info] {
            sfs::create_dir_all(d).unwrap();
        }
        // Swapped at once: the Trash's folder is empty, what was in it aside.
        sfs::write(files.join("a.txt"), "a").unwrap();
        exchange(&files, &old_files).unwrap();
        assert!(sfs::read_dir(&files).unwrap().next().is_none());
        assert!(old_files.join("a.txt").exists());
        // Cancelled: it goes back, beside one trashed meanwhile.
        sfs::write(old_info.join("a.txt.trashinfo"), "[Trash Info]").unwrap();
        sfs::write(files.join("a.txt"), "new").unwrap();
        put_back(old_files.parent().unwrap(), &files, &info, &mut StageContents::default(), &BTreeSet::new(), &mut MissingClaims::default(), RestorePass::All, &Ok(Vec::new()));
        assert_eq!(sfs::read_to_string(files.join("a 2.txt")).unwrap(), "a");
        assert!(info.join("a 2.txt.trashinfo").exists() && sfs::read_dir(&old_files).unwrap().next().is_none());
    }

    /// A Trash holding a folder with a read-only part, as a stick or share
    /// brings in (BUG-11 keeps a folder's permissions), and plain files
    /// beside it: Empty Trash empties it. (Before, the first folder that
    /// couldn't be emptied failed the whole emptying, and `put_back` put
    /// everything back: the person's Trash couldn't be emptied at all —
    /// QA 026, BUG-36.)
    #[test]
    fn emptying_removes_a_read_only_folder_and_the_files_beside_it() {
        let scratch = crate::test_dir::new("empty-");
        let trash = scratch.path();
        let (files, info) = (trash.join("files"), trash.join("info"));
        sfs::create_dir_all(files.join("Reports/locked")).unwrap();
        sfs::create_dir_all(&info).unwrap();
        sfs::write(files.join("Reports/locked/b.txt"), "b").unwrap();
        sfs::write(files.join("Reports/locked/c.txt"), "c").unwrap();
        sfs::write(files.join("Reports/top.txt"), "t").unwrap();
        sfs::write(files.join("screenshot1.png"), "1").unwrap();
        sfs::write(files.join("screenshot1 2.png"), "2").unwrap();
        sfs::set_permissions(files.join("Reports/locked"), sfs::Permissions::from_mode(0o555)).unwrap();
        for name in ["Reports", "screenshot1.png", "screenshot1 2.png"] {
            sfs::write(info.join(format!("{name}.trashinfo")), "[Trash Info]\nPath=/var/tmp/x\n").unwrap();
        }
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        let stayed = trash_warning(|warning| w.empty_trash_at(trash, warning)).expect("the Trash is emptied");
        assert_eq!(stayed, None, "nothing stayed");
        assert!(sfs::read_dir(&files).unwrap().next().is_none(), "the Trash's files are gone");
        assert!(sfs::read_dir(&info).unwrap().next().is_none(), "and their records");
        // (No stage of its own left behind: what is there is the Trash's own
        // two folders, in whatever order the folder lists them.)
        let mut left: Vec<_> = sfs::read_dir(trash).unwrap().flatten().map(|e| e.file_name()).collect();
        left.sort();
        assert_eq!(left, ["files", "info"], "no .emptying left");
    }

    /// One item that can't go doesn't stop the rest: it goes back into the
    /// Trash with its record, the others are removed, and what stayed and
    /// why is said for an alert. (The failure is the removal's own, given
    /// here, as a file another user owns or an immutable one would fail.)
    #[test]
    fn an_item_that_cant_go_stays_with_its_record_and_the_rest_go() {
        let scratch = crate::test_dir::new("stay-");
        let trash = scratch.path();
        let (files, info) = (trash.join("files"), trash.join("info"));
        sfs::create_dir_all(files.join("Reports")).unwrap();
        sfs::create_dir_all(&info).unwrap();
        sfs::write(files.join("Reports/top.txt"), "t").unwrap();
        sfs::write(files.join("screenshot1.png"), "1").unwrap();
        sfs::write(files.join("screenshot1 2.png"), "2").unwrap();
        for name in ["Reports", "screenshot1.png", "screenshot1 2.png"] {
            sfs::write(info.join(format!("{name}.trashinfo")), "[Trash Info]\nPath=/var/tmp/x\n").unwrap();
        }
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        let stayed = trash_warning(|warning| {
            w.empty_trash_at_with(
                trash,
                &mut |q, gone| {
                    if q.file_name().is_some_and(|n| n == "Reports") {
                        Err(io::Error::new(io::ErrorKind::PermissionDenied, "Permission denied for Notes (os error 7).txt (os error 13)"))
                    } else {
                        w.remove(q, gone)
                    }
                },
                warning,
            )
        })
        .expect("the emptying goes on");
        let said = Leftovers { title: "Empty Trash", message: "“Reports” stayed in the Trash.\n\nThe system’s reason: Permission denied for Notes (os error 7).txt.".into(), show: None };
        assert_eq!(stayed, Some(said), "what stayed, and why in plain words");
        assert_eq!(sfs::read_to_string(files.join("Reports/top.txt")).unwrap(), "t", "it is back in the Trash, whole");
        assert!(info.join("Reports.trashinfo").exists(), "with its record");
        assert!(!files.join("screenshot1.png").exists() && !files.join("screenshot1 2.png").exists(), "the rest went");
        assert!(!info.join("screenshot1.png.trashinfo").exists());
    }

    /// What can't be put back is not deleted with the stage: it stays there,
    /// with its record, and is named with where it is. An earlier stage is never
    /// emptied — the next emptying puts it back once it can — so nothing of
    /// it is ever deleted unseen. (A stage an emptying left behind, whose
    /// folder can't be written to: its item can neither be removed nor
    /// renamed out of it.)
    #[test]
    fn what_cant_be_put_back_stays_in_its_stage_and_is_said_there() {
        let scratch = crate::test_dir::new("kept-");
        let trash = scratch.path();
        let (files, info) = (trash.join("files"), trash.join("info"));
        sfs::create_dir_all(&files).unwrap();
        sfs::create_dir_all(&info).unwrap();
        let stage = trash.join(format!("{EMPTYING} 2"));
        sfs::create_dir_all(stage.join("files")).unwrap();
        sfs::create_dir_all(stage.join("info")).unwrap();
        sfs::write(stage.join("files/Reports.txt"), "r").unwrap();
        sfs::write(stage.join("info/Reports.txt.trashinfo"), "[Trash Info]\nPath=/var/tmp/x\n").unwrap();
        sfs::set_permissions(stage.join("files"), sfs::Permissions::from_mode(0o555)).unwrap();
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        let left = trash_warning(|warning| w.empty_trash_at(trash, warning)).expect("the emptying goes on").expect("it is said");
        // (Named, counted as what it is — not in the Trash — with where it
        // is, and that folder to show.)
        let place = fs::display_path(&stage.join("files"));
        assert_eq!(left.message, format!("Not everything could be put back in the Trash.\n\n“Reports.txt” couldn’t be put back in the Trash. Look in “{place}”."));
        assert_eq!(left.show, Some(stage.join("files")));
        assert_eq!(sfs::read_to_string(stage.join("files/Reports.txt")).unwrap(), "r", "the item is there, not deleted");
        assert!(stage.join("info/Reports.txt.trashinfo").exists(), "with its record");
        // (Its folder writable again: the next emptying puts it back.)
        sfs::set_permissions(stage.join("files"), sfs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(trash_warning(|warning| w.empty_trash_at(trash, warning)).expect("the next emptying"), None);
        assert_eq!(sfs::read_to_string(files.join("Reports.txt")).unwrap(), "r", "back in the Trash");
        assert!(info.join("Reports.txt.trashinfo").exists(), "with its record");
        assert!(sfs::read_dir(trash).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().starts_with(EMPTYING)), "and no stage is left");
    }

    /// A folder that survives a failure or a Stop has its own mode again, not
    /// the one the walk gave it to get in (a `0555` folder went back as
    /// `0755` before).
    #[test]
    fn a_folder_that_survives_a_stop_has_its_own_mode_again() {
        let scratch = crate::test_dir::new("mode-");
        let dir = scratch.path();
        sfs::create_dir_all(dir.join("box")).unwrap();
        sfs::write(dir.join("box/a.txt"), "a").unwrap();
        sfs::write(dir.join("box/b.txt"), "b").unwrap();
        sfs::set_permissions(dir.join("box"), sfs::Permissions::from_mode(0o555)).unwrap();
        // (A Stop after the first entry: the folder stays, part of it gone.)
        let told = std::cell::Cell::new(0u32);
        let e = remove_tree(
            &dir.join("box"),
            &mut |_| {
                told.set(told.get() + 1);
                Ok(())
            },
            // (The Stop comes once an entry has gone: the folder is then part
            // emptied, and must still be the folder it was.)
            &mut || if told.get() >= 2 { Err(cancelled()) } else { Ok(()) },
            &mut 0,
        )
        .expect_err("a Stop ends it");
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
        assert_eq!(sfs::read_dir(dir.join("box")).unwrap().count(), 1, "Stop must leave the next file untouched");
        assert_eq!(sfs::metadata(dir.join("box")).unwrap().permissions().mode() & 0o777, 0o555, "its own mode again");
        assert!(dir.join("box").exists(), "the folder survives");
        sfs::set_permissions(dir.join("box"), sfs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn empty_trash_keeps_a_locked_folder_when_its_mode_cannot_be_recorded() {
        let scratch = crate::test_dir::new("mode-journal-");
        let [_, _, stage] = with_a_stage(scratch.path());
        let folder = stage.join("files/Original");
        sfs::create_dir(&folder).unwrap();
        sfs::write(folder.join("notes"), b"keep").unwrap();
        sfs::set_permissions(&folder, sfs::Permissions::from_mode(0o555)).unwrap();
        let other = scratch.path().join("other");
        sfs::write(&other, b"unrelated").unwrap();
        std::os::unix::fs::symlink(&other, stage.join(MODES)).unwrap();
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let worker = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        let mut gone = 0;
        let result = worker.remove(&folder, &mut gone);
        assert_eq!(sfs::read(&other).unwrap(), b"unrelated");
        assert!(result.is_err());
        assert_eq!(gone, 0);
        assert_eq!(sfs::read(folder.join("notes")).unwrap(), b"keep");
        assert_eq!(sfs::metadata(&folder).unwrap().permissions().mode() & 0o777, 0o555);
        sfs::set_permissions(&folder, sfs::Permissions::from_mode(0o755)).unwrap();
    }

    /// An item that stopped part way — some of what was in it gone — is said
    /// so, not left looking whole.
    #[test]
    fn a_walk_that_stops_part_way_says_what_it_removed() {
        let scratch = crate::test_dir::new("walk-");
        let dir = scratch.path();
        sfs::create_dir_all(dir.join("box")).unwrap();
        sfs::write(dir.join("box/a.txt"), "a").unwrap();
        sfs::write(dir.join("box/b.txt"), "b").unwrap();
        sfs::set_permissions(dir.join("box"), sfs::Permissions::from_mode(0o555)).unwrap();
        // (A folder that fails part way — not a Stop: the second entry's
        // failure, after the first went — tells its caller exactly what it
        // removed, so the item is known to have lost some of its contents.)
        let mut gone = 0u64;
        let mut told = 0u32;
        let e = remove_tree(
            &dir.join("box"),
            &mut |_: &Path| {
                told += 1;
                if told >= 2 { Err(io::Error::new(io::ErrorKind::PermissionDenied, "Permission denied (os error 13)")) } else { Ok(()) }
            },
            &mut || Ok(()),
            &mut gone,
        )
        .expect_err("it fails part way");
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(gone, 1, "exactly what it removed");
        assert_eq!(sfs::metadata(dir.join("box")).unwrap().permissions().mode() & 0o777, 0o555, "its own mode again");
        assert!(dir.join("box").exists(), "the folder survives");
        sfs::set_permissions(dir.join("box"), sfs::Permissions::from_mode(0o755)).unwrap();
    }

    /// An emptying deletes what it swapped out itself and nothing else: an
    /// earlier emptying's stage (a Stop's, a crash's) is put back into the
    /// Trash, its item and record, never emptied — the person sees it again.
    #[test]
    fn an_earlier_stages_item_comes_back_instead_of_being_deleted() {
        let scratch = crate::test_dir::new("earlier-");
        let trash = scratch.path();
        let (files, info) = (trash.join("files"), trash.join("info"));
        sfs::create_dir_all(&files).unwrap();
        sfs::create_dir_all(&info).unwrap();
        // (What a Stop left: an item and its record in an earlier stage.)
        let earlier = trash.join(".emptying 3");
        sfs::create_dir_all(earlier.join("files")).unwrap();
        sfs::create_dir_all(earlier.join("info")).unwrap();
        sfs::write(earlier.join("files/kept.txt"), "k").unwrap();
        sfs::write(earlier.join("info/kept.txt.trashinfo"), "[Trash Info]\nPath=/var/tmp/x\n").unwrap();
        // (And what the person just emptied.)
        sfs::write(files.join("gone.txt"), "g").unwrap();
        sfs::write(info.join("gone.txt.trashinfo"), "[Trash Info]\nPath=/var/tmp/y\n").unwrap();
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        assert_eq!(trash_warning(|warning| w.empty_trash_at(trash, warning)).expect("the Trash is emptied"), None);
        assert!(!files.join("gone.txt").exists(), "what the person emptied went");
        assert_eq!(sfs::read_to_string(files.join("kept.txt")).unwrap(), "k", "the earlier stage's item is back");
        assert!(info.join("kept.txt.trashinfo").exists(), "with its record");
        assert!(!earlier.exists(), "and its stage is closed");
    }

    /// What an emptying that never finished left — Tracker killed as it
    /// ran — comes back into the Trash when Tracker next starts: the items
    /// with their records, and a folder the walk had made writable with
    /// its own mode again, unless its owner has given it another since;
    /// while an emptying has its turn, nothing is touched. (It all stayed
    /// hidden, the Trash saying "0 items" with Empty Trash greyed out,
    /// until something else was emptied; and the folder kept the mode the
    /// walk gave it. QA 032. And one its owner had opened was shut.)
    #[test]
    fn what_a_dead_emptying_left_comes_back_when_tracker_starts() {
        let scratch = crate::test_dir::new("dead-");
        let trash = scratch.path();
        let (files, info) = (trash.join("files"), trash.join("info"));
        let stage = trash.join(EMPTYING);
        for d in [&files, &info, &stage.join("files/Big/in%side"), &stage.join("files/Big/given"), &stage.join("info")] {
            sfs::create_dir_all(d).unwrap();
        }
        sfs::write(stage.join("files/Big/in%side/a.txt"), "a").unwrap();
        sfs::write(stage.join("files/plain.txt"), "p").unwrap();
        for name in ["Big", "plain.txt"] {
            sfs::write(stage.join("info").join(format!("{name}.trashinfo")), "[Trash Info]\nPath=/var/tmp/x\n").unwrap();
        }
        // (As the walk left them when it died: each folder `0555` of its
        // own, kept in the stage, and made writable to be emptied.)
        let (journal, root) = mode_journal(&stage.join("files/Big")).expect("an item in a stage has a journal");
        for folder in ["Big", "Big/in%side", "Big/given"].map(|name| root.join(name)) {
            sfs::set_permissions(&folder, sfs::Permissions::from_mode(0o555)).unwrap();
            let own = fs::OwnFolder::open(&folder).unwrap();
            note_mode(&journal, &root, &folder, &own).unwrap();
            own.allow(0o700).unwrap();
        }
        sfs::set_permissions(root.join("Big/given"), sfs::Permissions::from_mode(0o711)).unwrap();
        // (An emptying still running: its stage is its own.)
        let turn = trash_turn(trash, &mut || Ok(())).unwrap();
        assert_eq!(recover_trash(trash), (0, Unrecovered::default()), "nothing while an emptying has its turn");
        assert!(stage.join("files/plain.txt").exists());
        // A child starting between fork and exec still holds the same
        // open file description when the emptying finishes.
        let inherited = turn.try_clone().unwrap();
        drop(turn);
        assert_eq!(recover_trash(trash), (2, Unrecovered::default()), "both items came back");
        drop(inherited);
        let mode = |p: &Path| sfs::metadata(p).unwrap().permissions().mode() & 0o7777;
        let (modes, record) = (["Big", "Big/in%side", "Big/given"].map(|name| mode(&files.join(name))), info.join("Big.trashinfo").exists() && info.join("plain.txt.trashinfo").exists());
        let (whole, left) = (sfs::read_to_string(files.join("Big/in%side/a.txt")).ok(), entries(trash));
        let _ = std::process::Command::new("chmod").args(["-R", "u+rwx"]).arg(trash).status();
        assert_eq!(modes, [0o555, 0o555, 0o711], "each folder has its own mode again, or the one it was given");
        assert!(record, "with their records");
        assert_eq!(whole.as_deref(), Some("a"), "and what was in them");
        assert_eq!(left, ["files", "info"], "no stage is left");
    }

    thread_local! {
        /// The folder, by its path in a stage, whose disk refuses it its own mode for now.
        static REFUSED: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
        /// A record the disk fails to look at for now.
        static UNSEEN: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
        /// Whether the disk gives a file one name only.
        static ONE_NAME: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// What another program does as an emptying moves an item (by its path) on its own.
        static MEANWHILE: std::cell::RefCell<Option<Meanwhile>> = const { std::cell::RefCell::new(None) };
    }

    type Meanwhile = Box<dyn FnMut(Then, &Path)>;

    /// What comes next as [`Worker::move_each`] moves an item, or has just come.
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub(super) enum Then {
        Journaled,
        Goes,
        Went,
        /// What went was looked at.
        RecordGoes,
    }

    pub(super) fn meanwhile(then: Then, item: &Path) {
        MEANWHILE.with_borrow_mut(|meanwhile| meanwhile.iter_mut().for_each(|meanwhile| meanwhile(then, item)));
    }

    pub(super) fn before_look(record: &Path) -> io::Result<()> {
        if UNSEEN.with_borrow(|unseen| unseen.as_deref() == Some(record)) { Err(io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) }
    }

    pub(super) fn before_link() -> io::Result<()> {
        if ONE_NAME.get() { Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP)) } else { Ok(()) }
    }

    pub(super) fn before_shut(folder: &Path) -> io::Result<()> {
        if REFUSED.with_borrow(|refused| refused.as_deref() == Some(folder)) { Err(io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) }
    }

    /// An item with a folder that can't be given its own mode again stays in the stage, with its
    /// record and what says that mode, and comes back with it once that can be: the others do at
    /// once. A folder beside it that had its own again by then keeps what its owner gave it since.
    /// (Faults: it came back at once and nothing said its mode any more; and the other's mode was
    /// put back over its owner's.)
    #[test]
    fn what_a_dead_emptying_left_with_another_mode_waits_for_its_own() {
        let scratch = crate::test_dir::new("unshut-");
        let trash = scratch.path();
        let (files, info, stage) = (trash.join("files"), trash.join("info"), trash.join(EMPTYING));
        for d in [&files, &info, &stage.join("files/Big/stuck"), &stage.join("files/Big/shut"), &stage.join("info")] {
            sfs::create_dir_all(d).unwrap();
        }
        sfs::write(stage.join("files/plain.txt"), "p").unwrap();
        for name in ["Big", "plain.txt"] {
            sfs::write(stage.join("info").join(format!("{name}.trashinfo")), "[Trash Info]\nPath=/var/tmp/x\n").unwrap();
        }
        let (journal, root) = mode_journal(&stage.join("files/Big")).unwrap();
        for folder in ["Big/stuck", "Big/shut"].map(|name| root.join(name)) {
            sfs::set_permissions(&folder, sfs::Permissions::from_mode(0o555)).unwrap();
            let own = fs::OwnFolder::open(&folder).unwrap();
            note_mode(&journal, &root, &folder, &own).unwrap();
            own.allow(0o700).unwrap();
        }
        let mode = |p: PathBuf| sfs::metadata(p).map(|m| m.permissions().mode() & 0o7777).ok();
        // Include an Exact-pass journal entry for plain.txt so Exact runs before Remaining
        // and cannot consume Big's unshut marker before the Remaining pass checks it.
        let plain_item = EntryIdentity::at(&stage.join("files/plain.txt")).unwrap();
        let plain_rec = EntryIdentity::at(&stage.join("info/plain.txt.trashinfo")).unwrap();
        let mut journal = sfs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(stage.join(STAGE_JOURNAL)).unwrap();
        journal_entry(&mut journal, &StageEntry::Restoring("plain.txt".into(), RestoringItem { item: plain_item, record: plain_rec })).unwrap();
        drop(journal);
        REFUSED.set(Some("Big/stuck".into()));
        let first = (recover_trash(trash).0, entries(&files), stage.join("info/Big.trashinfo").exists(), mode(stage.join("files/Big/shut")));
        let _ = sfs::set_permissions(stage.join("files/Big/shut"), sfs::Permissions::from_mode(0o755));
        REFUSED.set(None);
        let then = (recover_trash(trash).0, mode(files.join("Big/stuck")), mode(files.join("Big/shut")), info.join("Big.trashinfo").exists(), entries(trash));
        let _ = std::process::Command::new("chmod").args(["-R", "u+rwx"]).arg(trash).status();
        assert_eq!(first, (1, vec!["plain.txt".into()], true, Some(0o555)));
        assert_eq!(then, (1, Some(0o555), Some(0o755), true, vec!["files".into(), "info".into()]));
    }

    /// An item a host's daemon was putting back in the Trash as it ended comes back under the name
    /// its record has there already, where another has its own by then: also where that record is
    /// with it no more. (Fault: that name was taken for one in use, so the item had the next with its
    /// record, or with none, and the first stayed for nothing.)
    #[test]
    fn what_a_daemon_was_putting_back_comes_back_to_the_name_kept_for_it() {
        for beside in [true, false] {
            let scratch = crate::test_dir::new("kept-");
            let trash = scratch.path();
            let (files, info, stage) = (trash.join("files"), trash.join("info"), trash.join(EMPTYING));
            for d in [&files, &info, &stage.join("files"), &stage.join("info")] {
                sfs::create_dir_all(d).unwrap();
            }
            sfs::write(stage.join("files/left"), "mine").unwrap();
            sfs::write(files.join("left"), "another").unwrap();
            let record = if beside { stage.join("info/left.trashinfo") } else { info.join("left.trashinfo") };
            sfs::write(&record, "mine").unwrap();
            sfs::hard_link(&record, info.join("left 2.trashinfo")).unwrap();
            assert_eq!(recover_trash(trash).0, 1);
            assert_eq!(sfs::read_to_string(files.join("left 2")).ok().as_deref(), Some("mine"));
            let records: &[&str] = if beside { &["left 2.trashinfo"] } else { &["left 2.trashinfo", "left.trashinfo"] };
            assert_eq!((entries(&info), entries(trash)), (records.iter().map(Into::into).collect(), vec!["files".into(), "info".into()]), "with its record: {beside}");
        }
    }

    /// A Trash at `trash` with a stage beside it: its `files` and `info`, and the stage.
    fn with_a_stage(trash: &Path) -> [PathBuf; 3] {
        let stage = trash.join(EMPTYING);
        for d in ["files", "info"].map(|name| [trash.join(name), stage.join(name)]).iter().flatten() {
            sfs::create_dir_all(d).unwrap();
        }
        [trash.join("files"), trash.join("info"), stage]
    }

    /// An item an emptying left comes back with its record at the next, where the disk fails to look
    /// at that, or at one that has its name in the Trash, for now: it waits in its stage with all it
    /// has. (Fault: a record that couldn't be looked at was taken for none, so the item came back alone
    /// and its record was thrown away; or it came to stand beside another's.)
    #[test]
    fn what_a_dead_emptying_left_waits_for_its_record() {
        for beside in [true, false] {
            let scratch = crate::test_dir::new("record-");
            let trash = scratch.path();
            let [files, info, stage] = with_a_stage(trash);
            sfs::write(stage.join("files/note"), "left").unwrap();
            let record = if beside { stage.join("info/note.trashinfo") } else { info.join("note.trashinfo") };
            sfs::write(&record, "[Trash Info]").unwrap();
            UNSEEN.set(Some(record.clone()));
            let first = (recover_trash(trash).0, entries(&files), stage.join("files/note").exists(), record.exists());
            UNSEEN.set(None);
            let then = (recover_trash(trash).0, entries(&files), entries(&info), entries(trash));
            assert_eq!(first, (0, Vec::new(), true, true), "beside it: {beside}");
            assert_eq!(then, (1, vec!["note".into()], vec!["note.trashinfo".into()], vec!["files".into(), "info".into()]));
        }
    }

    /// On a disk where a file has one name only an item whose name another has by now waits in its
    /// stage with its record till the name is free. (Fault: the record was given the next free name
    /// first, and a crash before the item had that too left nothing to say which item it was of.)
    #[test]
    fn what_a_dead_emptying_left_waits_for_its_name_where_a_record_can_have_no_other() {
        let scratch = crate::test_dir::new("onename-");
        let trash = scratch.path();
        let [files, info, stage] = with_a_stage(trash);
        for (item, text) in [(stage.join("files/note"), "left"), (stage.join("info/note.trashinfo"), "[Trash Info]"), (files.join("note"), "another")] {
            sfs::write(item, text).unwrap();
        }
        ONE_NAME.set(true);
        let first = (recover_trash(trash).0, entries(&files), entries(&info), ["files/note", "info/note.trashinfo"].map(|left| stage.join(left).exists()));
        sfs::remove_file(files.join("note")).unwrap();
        let back = recover_trash(trash).0;
        ONE_NAME.set(false);
        assert_eq!(first, (0, vec!["note".into()], Vec::new(), [true; 2]));
        assert_eq!((back, sfs::read_to_string(files.join("note")).ok().as_deref()), (1, Some("left")));
        assert_eq!((entries(&info), entries(trash)), (vec!["note.trashinfo".into()], vec!["files".into(), "info".into()]));
    }

    /// A record in a stage with no item there goes only where its item has gone: one written since the
    /// stage was made is another program's, taken with the item's name, and so can one be that says it
    /// is older, where the Trash has an item of its name: those go back. (Fault: all of them were thrown
    /// away, and the items they were of couldn't be put back where they came from.)
    #[test]
    fn a_record_an_emptying_took_with_a_name_goes_back() {
        let scratch = crate::test_dir::new("orphan-");
        let trash = scratch.path();
        let [files, info, stage] = with_a_stage(trash);
        sfs::write(files.join("old"), "another").unwrap();
        for (name, is_old) in [("gone", true), ("new", false), ("old", true)] {
            let mut record = File::create(stage.join("info").join(format!("{name}.trashinfo"))).unwrap();
            record.write_all(b"[Trash Info]").unwrap();
            if is_old {
                record.set_modified(std::time::SystemTime::UNIX_EPOCH).unwrap();
            }
        }
        recover_trash(trash);
        assert_eq!((entries(&info), entries(trash)), (vec!["new.trashinfo".into(), "old.trashinfo".into()], vec!["files".into(), "info".into()]));
    }

    /// A folder in the Trash that a host's daemon opened up to take it out, and ended, has its own mode
    /// again though the Trash is emptied before that was seen to, where it can't go. (Fault: the
    /// emptying took it out of the Trash first, where it was then looked for, and nothing said its mode
    /// from then on.)
    #[test]
    fn a_folder_a_daemon_opened_up_has_its_mode_though_the_trash_is_emptied() {
        let scratch = crate::test_dir::new("swapped-");
        let trash = scratch.path();
        let [files, _, stage] = with_a_stage(trash);
        let locked = files.join("locked");
        sfs::create_dir(&locked).unwrap();
        sfs::set_permissions(&locked, sfs::Permissions::from_mode(0o500)).unwrap();
        let own = fs::OwnFolder::open(&locked).unwrap();
        sfs::write(stage.join(MODES), olo_files::trash::mode_lines("locked".as_ref(), Some("locked".as_ref()), &own, 0o200).unwrap()).unwrap();
        own.allow(0o200).unwrap();
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        trash_warning(|warning| w.empty_trash_at_with(trash, &mut |_, _| Err(io::Error::from_raw_os_error(libc::EIO)), warning)).unwrap();
        let mode = sfs::metadata(&locked).unwrap().permissions().mode() & 0o7777;
        assert_eq!((mode, entries(trash)), (0o500, vec!["files".into(), "info".into()]));
    }

    /// What an emptying left waits while the file that says its folders' modes isn't one to read,
    /// and that stays too. (Fault: it was taken for one that says nothing, and went.)
    #[test]
    fn what_a_dead_emptying_left_waits_for_what_says_its_modes() {
        let scratch = crate::test_dir::new("pipe-");
        let trash = scratch.path();
        let (files, info, stage) = (trash.join("files"), trash.join("info"), trash.join(EMPTYING));
        for d in [&files, &info, &stage.join("files"), &stage.join("info")] {
            sfs::create_dir_all(d).unwrap();
        }
        sfs::write(stage.join("files/note"), "note").unwrap();
        let pipe = std::ffi::CString::new(stage.join(MODES).as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        assert_eq!((recover_trash(trash).0, entries(&files), stage.join(MODES).exists()), (0, Vec::new(), true));
        sfs::remove_file(stage.join(MODES)).unwrap();
        assert_eq!((recover_trash(trash).0, entries(&files), entries(trash)), (1, vec!["note".into()], vec!["files".into(), "info".into()]));
    }

    /// What an emptying must never touch, and what it must not lose
    /// (BUG-22, each one a way something of the person's went):
    /// a link in place of the Trash's `files` (the folder it led to was
    /// emptied); a folder of someone's whose name only begins like a
    /// stage's (what was in its `files` was put into the Trash); an
    /// emptying cut short between its two swaps (each item came back as
    /// "name 2" with no record); and a long name whose own place is taken
    /// (its record's name was too long, so it never came back).
    #[test]
    fn an_emptying_touches_only_the_trashs_own_and_puts_back_whole() {
        let names = |dir: &Path| entries(dir).into_iter().map(|n| n.to_string_lossy().into_owned()).collect::<Vec<String>>();
        let scratch = crate::test_dir::new("bug22-");
        let root = scratch.path();
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };

        // A link for `files`: refused, and where it leads is as it was.
        let (trash, elsewhere) = (root.join("linked"), root.join("documents"));
        sfs::create_dir_all(trash.join("info")).unwrap();
        sfs::create_dir_all(&elsewhere).unwrap();
        sfs::write(elsewhere.join("thesis.txt"), "years").unwrap();
        std::os::unix::fs::symlink(&elsewhere, trash.join("files")).unwrap();
        assert!(trash_warning(|warning| w.empty_trash_at(&trash, warning)).is_err(), "a link for `files` is refused");
        assert_eq!(sfs::read_to_string(elsewhere.join("thesis.txt")).unwrap(), "years");
        assert_eq!(recover_trash(&trash), (0, Unrecovered::default()));

        // A folder that only begins like a stage: left alone, by an emptying and at start.
        let trash = root.join("foreign");
        let notes = trash.join(".emptying-notes");
        sfs::create_dir_all(notes.join("files")).unwrap();
        sfs::create_dir_all(notes.join("info")).unwrap();
        sfs::write(notes.join("files/keep.txt"), "kept").unwrap();
        sfs::create_dir_all(trash.join("files")).unwrap();
        sfs::write(trash.join("files/old.txt"), "old").unwrap();
        assert_eq!(recover_trash(&trash), (0, Unrecovered::default()));
        assert_eq!(trash_warning(|warning| w.empty_trash_at(&trash, warning)).unwrap(), None);
        assert_eq!(sfs::read_to_string(notes.join("files/keep.txt")).unwrap(), "kept");
        assert_eq!(names(&trash.join("files")), Vec::<String>::new(), "and nothing of it is in the Trash");

        // Cut short between its swaps: the items in the stage, their records still in the Trash's `info`.
        let trash = root.join("between");
        let stage = trash.join(".emptying");
        sfs::create_dir_all(stage.join("files")).unwrap();
        sfs::create_dir_all(stage.join("info")).unwrap();
        sfs::create_dir_all(trash.join("files")).unwrap();
        sfs::create_dir_all(trash.join("info")).unwrap();
        sfs::write(stage.join("files/report.txt"), "mine").unwrap();
        sfs::write(trash.join("info/report.txt.trashinfo"), "[Trash Info]\nPath=/home/me/report.txt\n").unwrap();
        assert_eq!(recover_trash(&trash), (1, Unrecovered::default()));
        assert_eq!((names(&trash.join("files")), names(&trash.join("info"))), (vec!["report.txt".to_owned()], vec!["report.txt.trashinfo".to_owned()]), "under its own name, with its record");

        // A long name whose own place is taken: back under a numbered one, record and all.
        let trash = root.join("long");
        let stage = trash.join(".emptying 2");
        let long = format!("{}.txt", "n".repeat(241));
        for at in [&stage, &trash] {
            sfs::create_dir_all(at.join("files")).unwrap();
            sfs::create_dir_all(at.join("info")).unwrap();
            sfs::write(at.join("files").join(&long), if at == &stage { "staged" } else { "newer" }).unwrap();
            sfs::write(at.join("info").join(format!("{long}.trashinfo")), "[Trash Info]\nPath=/home/me/long\n").unwrap();
        }
        assert_eq!(recover_trash(&trash), (1, Unrecovered::default()));
        let back: Vec<String> = names(&trash.join("files")).into_iter().filter(|n| n != &long).collect();
        assert_eq!(back.len(), 1, "it came back beside the newer one");
        assert!(back[0].len() + ".trashinfo".len() <= 255 && back[0].ends_with(" 2.txt"), "{}", back[0]);
        assert_eq!(sfs::read_to_string(trash.join("files").join(&back[0])).unwrap(), "staged");
        assert!(trash.join("info").join(format!("{}.trashinfo", back[0])).exists(), "with its record");
        assert_eq!(names(&trash), ["files", "info"], "and its stage closed");
    }

    /// Where the file system can't swap two folders, an emptying still
    /// goes through a stage: what it removes goes, and what it can't
    /// remove is back in the Trash with its record. And something put in
    /// the Trash between an emptying's two swaps keeps its record: it
    /// landed in the new `files` with its record in the old `info`, which
    /// went with the stage. (BUG-22.)
    #[test]
    fn an_emptying_without_a_swap_and_a_delete_between_two() {
        let names = |dir: &Path| entries(dir).into_iter().map(|n| n.to_string_lossy().into_owned()).collect::<Vec<String>>();
        let scratch = crate::test_dir::new("bug22-swap-");
        let root = scratch.path();
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        let fill = |trash: &Path, names: &[&str]| {
            for at in ["files", "info"] {
                sfs::create_dir_all(trash.join(at)).unwrap();
            }
            for name in names {
                sfs::write(trash.join("files").join(name), "x").unwrap();
                sfs::write(trash.join("info").join(format!("{name}.trashinfo")), "[Trash Info]\nPath=/home/me/x\n").unwrap();
            }
        };

        // No swap: "busy.txt" can't be removed, the other goes.
        let trash = root.join("noswap");
        fill(&trash, &["busy.txt", "goes.txt"]);
        let left = trash_warning(|warning| {
            w.empty_trash_swapping(
                &trash,
                &mut |p, gone| if p.file_name().is_some_and(|n| n == "busy.txt") { Err(io::Error::from_raw_os_error(libc::EBUSY)) } else { w.remove(p, gone) },
                &mut |_, _| Err(io::Error::from_raw_os_error(libc::EINVAL)),
                warning,
            )
        })
        .unwrap();
        assert!(left.is_some_and(|l| l.message.starts_with("“busy.txt” stayed in the Trash.")));
        assert_eq!((names(&trash.join("files")), names(&trash.join("info"))), (vec!["busy.txt".to_owned()], vec!["busy.txt.trashinfo".to_owned()]));
        assert_eq!(names(&trash), ["files", "info"], "no stage is left");

        // A Delete between the two swaps: its record written where `info` was, its item put where `files` is now.
        let trash = root.join("between");
        fill(&trash, &["old.txt"]);
        let mut swaps = 0;
        let left = trash_warning(|warning| {
            w.empty_trash_swapping(
                &trash,
                &mut |p, gone| w.remove(p, gone),
                &mut |a, b| {
                    exchange(a, b)?;
                    swaps += 1;
                    if swaps == 1 {
                        sfs::write(trash.join("info/new.txt.trashinfo"), "[Trash Info]\nPath=/home/me/new.txt\n").unwrap();
                        sfs::write(trash.join("files/new.txt"), "just deleted").unwrap();
                    }
                    Ok(())
                },
                warning,
            )
        })
        .unwrap();
        assert_eq!(left, None);
        assert_eq!((names(&trash.join("files")), names(&trash.join("info"))), (vec!["new.txt".to_owned()], vec!["new.txt.trashinfo".to_owned()]), "what was just deleted is there with its record");
        assert_eq!(names(&trash), ["files", "info"]);
    }

    /// Empty Trash waits for a program that is moving an item into the Trash
    /// or out of it, as a host's daemon does from the folders it opened, and
    /// a Stop ends that wait with the Trash as it was. (Fault: it took the
    /// two folders all the same, so what came to them next was deleted with
    /// the rest.)
    #[test]
    fn an_emptying_waits_for_what_is_being_moved_to_the_trash() {
        let scratch = crate::test_dir::new("empty-waits-");
        let trash = scratch.path();
        for at in ["files", "info"] {
            sfs::create_dir_all(trash.join(at)).unwrap();
        }
        sfs::write(trash.join("files/a.txt"), "a").unwrap();
        // (Stop is asked for already: what has to wait ends at once.)
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(true), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        let swaps = std::cell::Cell::new(0);
        let empty = || {
            trash_warning(|warning| {
                w.empty_trash_swapping(
                    trash,
                    &mut |p, gone| w.remove(p, gone),
                    &mut |a, b| {
                        swaps.set(swaps.get() + 1);
                        exchange(a, b)
                    },
                    warning,
                )
            })
        };
        let moving = hold_folders(&File::open(trash).unwrap(), Folders::Stay, &mut || panic!("nobody has them")).unwrap();
        assert!(empty().is_err());
        assert_eq!((swaps.get(), entries(trash), entries(&trash.join("files"))), (0, vec!["files".into(), "info".into()], vec!["a.txt".into()]));
        drop(moving);
        cancel.store(false, Ordering::Relaxed);
        assert_eq!(empty().unwrap(), None);
        assert_eq!((swaps.get(), entries(trash), entries(&trash.join("files"))), (2, vec!["files".into(), "info".into()], vec![]));
    }

    /// Empty Trash that can't tell whether a daemon is moving an item, for
    /// `info` can't be opened to be locked, empties nothing and says so. (Fault:
    /// it went on as if nobody were, and deleted what came next.)
    #[test]
    fn an_emptying_that_cannot_lock_the_trash_leaves_it() {
        use std::os::unix::fs::PermissionsExt as _;
        // SAFETY: no arguments, no failure.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let scratch = crate::test_dir::new("empty-locked-");
        let trash = scratch.path();
        for at in ["files", "info"] {
            sfs::create_dir_all(trash.join(at)).unwrap();
        }
        sfs::write(trash.join("files/a.txt"), "a").unwrap();
        let _moving = hold_folders(&File::open(trash).unwrap(), Folders::Stay, &mut || panic!("nobody has them")).unwrap();
        // (It can be written to still, so an item's record goes there.)
        let mode = |mode| sfs::set_permissions(trash.join("info"), sfs::Permissions::from_mode(mode)).unwrap();
        mode(0o300);
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let said = trash_warning(|warning| Worker { p: &p, cancel: &cancel, cancel_wake: &wake }.empty_trash_at(trash, warning)).map_err(|e| e.kind());
        mode(0o700);
        assert_eq!((said, entries(trash), entries(&trash.join("files"))), (Err(io::ErrorKind::PermissionDenied), vec!["files".into(), "info".into()], vec!["a.txt".into()]));
    }

    /// What comes to the Trash once Empty Trash was asked for, or is changed in
    /// it, is there after with its record, though the emptying had to wait for a
    /// long move out of it first; so it is on a disk that can't swap two
    /// folders. What was there goes, each name of a file too. And Undo of the
    /// move that brought it there can still put it back. (Faults: all that was
    /// there once the wait ended went for good; then it was moved out with the
    /// rest and back, and Undo took it for another item.)
    #[test]
    fn what_comes_as_an_emptying_waits_stays() {
        for swaps in [true, false] {
            let scratch = crate::test_dir::new("empty-came-");
            let trash = scratch.path();
            for at in ["files", "info"] {
                sfs::create_dir_all(trash.join(at)).unwrap();
            }
            let put = |name: &str, text: &str| {
                sfs::write(trash.join("info").join(format!("{name}.trashinfo")), text).unwrap();
                sfs::write(trash.join("files").join(name), text).unwrap();
            };
            put("asked", "asked");
            sfs::hard_link(trash.join("files/asked"), trash.join("files/asked too")).unwrap();
            put("edited", "old");
            let moving = hold_folders(&File::open(trash).unwrap(), Folders::Stay, &mut || panic!("nobody has them")).unwrap();
            let home = crate::test_dir::new("empty-came-from-");
            sfs::write(home.path().join("note"), "note").unwrap();
            let (said, receipt) = std::thread::scope(|threads| {
                let emptying = threads.spawn(|| {
                    let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
                    let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
                    trash_warning(|warning| {
                        w.empty_trash_swapping(trash, &mut |p, gone| w.remove(p, gone), &mut |a, b| if swaps { exchange(a, b) } else { Err(io::ErrorKind::Unsupported.into()) }, warning)
                    })
                });
                // (Once it has its turn it waits for the move alone.)
                let began = Instant::now();
                while trash_turn(trash, &mut || Err(io::ErrorKind::WouldBlock.into())).is_ok() {
                    assert!(began.elapsed().as_secs() < 75, "the emptying never had its turn");
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                let note = home.path().join("note");
                let receipt = olo_files::trash::move_to_trash_recorded(
                    trash,
                    &note,
                    &note,
                    || Ok(()),
                    |from, to| {
                        let item = File::open(from)?;
                        fs::rename_new(from, to)?;
                        Ok(item)
                    },
                );
                sfs::write(trash.join("files/edited"), "NEW").unwrap();
                drop(moving);
                (emptying.join().unwrap().unwrap(), receipt.unwrap())
            });
            let texts = ["edited", "note"].map(|name| sfs::read_to_string(trash.join("files").join(name)).unwrap_or_default());
            assert_eq!((said, entries(trash), entries(&trash.join("files"))), (None, vec!["files".into(), "info".into()], vec!["edited".into(), "note".into()]), "swaps {swaps}");
            assert_eq!((texts, entries(&trash.join("info"))), (["NEW", "note"].map(str::to_owned), vec!["edited.trashinfo".into(), "note.trashinfo".into()]), "swaps {swaps}");
            assert!(receipt.claim().unwrap().is_some(), "swaps {swaps}: Undo finds it");
        }
    }

    #[test]
    fn a_stop_as_the_other_emptying_finishes_does_not_take_its_turn() {
        let scratch = crate::test_dir::new("empty-stopped-");
        let trash = scratch.path();
        let mut other = Some(olo_files::kept::Locked::new(File::open(trash).unwrap()).unwrap());
        // The other emptying ends and the person presses Stop while
        // Tracker is waiting to try the lock again.
        let turn = trash_turn(trash, &mut || if other.take().is_some() { Ok(()) } else { Err(cancelled()) });
        assert!(turn.is_err_and(|e| e.kind() == io::ErrorKind::Interrupted));
    }

    /// Till what came since Empty Trash looked is back in the Trash, no daemon
    /// has the folders that were swapped in, as it had to wait for those that
    /// went out. (Fault: they were anyone's at once, so a daemon could take the
    /// name of an item on its way back.)
    #[test]
    fn an_emptying_holds_the_folders_it_swaps_in() {
        let scratch = crate::test_dir::new("empty-holds-");
        let trash = scratch.path();
        for at in ["files", "info"] {
            sfs::create_dir_all(trash.join(at)).unwrap();
        }
        let put = |name: &str| {
            sfs::write(trash.join("info").join(format!("{name}.trashinfo")), name).unwrap();
            sfs::write(trash.join("files").join(name), name).unwrap();
        };
        put("asked");
        let stay = || hold_folders(&File::open(trash).unwrap(), Folders::Stay, &mut || Err(io::ErrorKind::WouldBlock.into())).map(drop).map_err(|e| e.kind());
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        let mut held = Vec::new();
        let left = trash_warning(|warning| {
            w.empty_trash_swapping(
                trash,
                &mut |p, gone| w.remove(p, gone),
                &mut |a, b| {
                    // (From a program that doesn't wait.)
                    if held.is_empty() {
                        put("late");
                    }
                    exchange(a, b)?;
                    held.push(stay());
                    Ok(())
                },
                warning,
            )
        });
        assert_eq!((left.unwrap(), held), (None, vec![Err(io::ErrorKind::WouldBlock); 2]));
        assert_eq!((entries(trash), entries(&trash.join("files")), entries(&trash.join("info"))), (vec!["files".into(), "info".into()], vec!["late".into()], vec!["late.trashinfo".into()]));
        assert_eq!(stay(), Ok(()));
    }

    /// An item edited in place, or that another took the place of, while an
    /// emptying that can't swap the folders moves those before it, stays in the
    /// Trash with its record; so does one that comes, or is edited, as the item
    /// itself is moved. (Faults: they were all looked at first and then moved by
    /// name, so what had the name by then went for good; and an edit right
    /// before the move wasn't looked for after it.)
    #[test]
    fn an_item_changed_as_others_are_moved_stays_in_the_trash() {
        let mut ends = Vec::new();
        for (moved, replaces) in [("a", false), ("a", true), ("z", true), ("z", false)] {
            let scratch = crate::test_dir::new("empty-each-");
            let trash = scratch.path();
            for at in ["files", "info"] {
                sfs::create_dir_all(trash.join(at)).unwrap();
            }
            for name in ["a", "z"] {
                sfs::write(trash.join("info").join(format!("{name}.trashinfo")), name).unwrap();
                sfs::write(trash.join("files").join(name), "old").unwrap();
            }
            let (item, saved) = (trash.join("files/z"), trash.join("saved"));
            MEANWHILE.set(Some(Box::new(move |then, moving| {
                if then != Then::Goes || !moving.ends_with(moved) {
                } else if replaces {
                    sfs::write(&saved, "NEW").unwrap();
                    sfs::rename(&saved, &item).unwrap();
                } else {
                    sfs::write(&item, "NEW").unwrap();
                }
            })));
            let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
            let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
            let left = trash_warning(|warning| w.empty_trash_swapping(trash, &mut |p, gone| w.remove(p, gone), &mut |_, _| Err(io::ErrorKind::Unsupported.into()), warning));
            MEANWHILE.set(None);
            let text = sfs::read_to_string(trash.join("files/z")).unwrap_or_default();
            ends.push((left.unwrap(), text, ["", "files", "info"].map(|at| entries(&trash.join(at)))));
        }
        let left = [vec!["files", "info"], vec!["z"], vec!["z.trashinfo"]].map(|names| names.into_iter().map(OsString::from).collect::<Vec<_>>());
        assert_eq!(ends, [(); 4].map(|()| (None, "NEW".to_owned(), left.clone())));
    }

    /// A trashed directory that gains a new child while `move_each` flushes its
    /// stage journal is rechecked after sync and stays in the Trash untouched.
    #[test]
    fn an_item_changed_during_stage_journal_sync_stays_in_the_trash() {
        let scratch = crate::test_dir::new("empty-journal-dir-");
        let trash = scratch.path();
        for at in ["files/dir", "info"] {
            sfs::create_dir_all(trash.join(at)).unwrap();
        }
        sfs::write(trash.join("files/dir/old"), "old").unwrap();
        sfs::write(trash.join("info/dir.trashinfo"), "dir").unwrap();
        let added = trash.join("files/dir/added");
        MEANWHILE.set(Some(Box::new(move |then, moving| {
            if then == Then::Journaled && moving.ends_with("dir") {
                sfs::write(&added, "NEW").unwrap();
            }
        })));
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        let left = trash_warning(|warning| w.empty_trash_swapping(trash, &mut |p, gone| w.remove(p, gone), &mut |_, _| Err(io::ErrorKind::Unsupported.into()), warning));
        MEANWHILE.set(None);
        assert_eq!(left.unwrap(), None);
        assert_eq!(sfs::read_to_string(trash.join("files/dir/added")).unwrap(), "NEW");
        assert_eq!(entries(&trash.join("info")), vec![OsString::from("dir.trashinfo")]);
    }

    /// What another program does right after an emptying moved an item on its
    /// own, before its record goes too, stays: an edit of a file in the Trash
    /// that the item was another name of (the item is that file, so it stays too
    /// where it was edited before it was looked at again), and a new item that
    /// has the item's name there, with its record. (Faults: the edit was taken
    /// for the change that the emptying's own move is; and the new record was
    /// deleted with an item that had none, so nothing said where the new one
    /// came from.)
    #[test]
    fn what_comes_as_an_item_has_moved_out_of_the_trash_stays() {
        let mut ends = Vec::new();
        for (is_edit, when) in [(true, Then::Went), (true, Then::RecordGoes), (false, Then::Went)] {
            let scratch = crate::test_dir::new("empty-moved-");
            let trash = scratch.path();
            for at in ["files", "info"] {
                sfs::create_dir_all(trash.join(at)).unwrap();
            }
            let (files, info) = (trash.join("files"), trash.join("info"));
            sfs::write(files.join("a"), "old").unwrap();
            if is_edit {
                sfs::hard_link(files.join("a"), files.join("z")).unwrap();
                ["a", "z"].iter().for_each(|name| sfs::write(info.join(format!("{name}.trashinfo")), name).unwrap());
            }
            MEANWHILE.set(Some(Box::new(move |then, moving| {
                if then != when || !moving.ends_with("a") {
                } else if is_edit {
                    sfs::write(files.join("z"), "NEW").unwrap();
                } else {
                    sfs::write(info.join("a.trashinfo"), "a").unwrap();
                    sfs::write(files.join("a"), "NEW").unwrap();
                }
            })));
            let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
            let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
            let left = trash_warning(|warning| w.empty_trash_swapping(trash, &mut |p, gone| w.remove(p, gone), &mut |_, _| Err(io::ErrorKind::Unsupported.into()), warning));
            MEANWHILE.set(None);
            let name = if is_edit { "z" } else { "a" };
            ends.push((left.unwrap(), sfs::read_to_string(trash.join("files").join(name)).unwrap_or_default(), ["files", "info"].map(|at| entries(&trash.join(at)))));
        }
        let left = |stay: &[&str]| (None, "NEW".to_owned(), ["", ".trashinfo"].map(|end| stay.iter().map(|name| OsString::from(format!("{name}{end}"))).collect::<Vec<_>>()));
        assert_eq!(ends, [left(&["a", "z"]), left(&["z"]), left(&["a"])]);
    }

    /// An item whose record can't be looked up stays in the Trash with it, and
    /// that is said. (Fault: the record was taken for one that isn't there, so
    /// the item was deleted and its record left for nothing.)
    #[test]
    fn an_item_whose_record_cannot_be_looked_up_stays_in_the_trash() {
        // SAFETY: no arguments, no failure.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let scratch = crate::test_dir::new("empty-unseen-");
        let trash = scratch.path();
        for at in ["files", "info"] {
            sfs::create_dir_all(trash.join(at)).unwrap();
        }
        sfs::write(trash.join("files/a"), "a").unwrap();
        sfs::write(trash.join("info/a.trashinfo"), "a").unwrap();
        // (It can be listed and locked, but not moved to another folder.)
        let mode = |mode| sfs::set_permissions(trash.join("info"), sfs::Permissions::from_mode(mode)).unwrap();
        mode(0o400);
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let left = trash_warning(|warning| Worker { p: &p, cancel: &cancel, cancel_wake: &wake }.empty_trash_at(trash, warning));
        mode(0o700);
        let said = left.unwrap().is_some_and(|left| left.message.starts_with("“a” stayed in the Trash."));
        let stays = [vec!["files", "info"], vec!["a"], vec!["a.trashinfo"]].map(|names| names.into_iter().map(OsString::from).collect::<Vec<_>>());
        assert_eq!((said, ["", "files", "info"].map(|at| entries(&trash.join(at)))), (true, stays));
    }

    fn trash_for_emptying(trash: &Path, path: PathBuf, moved: &mut Outcome) {
        moved.previous.push(Identity::at(&path));
        let receipt = olo_files::trash::move_to_trash_recorded(
            trash,
            &path,
            &path,
            || Ok(()),
            |from, to| {
                let item = hold_item(from)?;
                fs::rename_new(from, to)?;
                Ok(item)
            },
        )
        .unwrap();
        moved.moved.push((path, receipt.at.clone()));
        moved.trashed.push(receipt);
    }

    #[test]
    fn undo_after_a_refused_record_move_restores_the_rolled_back_item() {
        crate::undo::private_trash(|home| {
            let trash = home.join("private");
            let item = home.join("notes");
            sfs::create_dir_all(trash.join("files")).unwrap();
            sfs::write(&item, "first").unwrap();
            let mut moved = Outcome::default();
            trash_for_emptying(&trash, item.clone(), &mut moved);
            let mut history = crate::undo::History::default();
            history.done("Trash", crate::undo::Change::of(Kind::Trash, &moved).unwrap());
            let Targets::Emptying(before) = crate::undo::emptying(&mut history) else { panic!() };
            let mut survivors = Survivors { before: Some(&before), ..Default::default() };
            let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
            let worker = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
            let mut warning = None;
            refusing_rename(RenameRefusal::Record { rollback: false }, || {
                worker.empty_with_history(&trash, &mut |_, _| panic!("unverified item removed"), &mut |_, _| Err(io::ErrorKind::Unsupported.into()), &mut warning, &mut survivors)
            })
            .unwrap();
            assert!(warning.is_some());
            let outcome = Outcome { returned_trash: survivors.returned, ..Default::default() };
            assert_eq!(outcome.returned_trash.len(), 1);
            crate::undo::emptied(&mut history, &outcome);
            let (kind, sources, targets) = history.take_undo().unwrap().change.inverse().unwrap();
            worker.run(kind, &sources, None, &targets, None, &mut Outcome::default()).unwrap();
            assert_eq!(sfs::read(&item).unwrap(), b"first");
        });
    }

    #[test]
    fn undo_after_stop_restores_only_an_untouched_item_and_record() {
        crate::undo::private_trash(|home| {
            // Preserve the inode. A replacement would take a different
            // recovery path on filesystems without a folder swap.
            let edit = |path: &Path, text: &str| {
                let was = as_it_is(path).unwrap();
                let began = Instant::now();
                loop {
                    sfs::write(path, text).unwrap();
                    if as_it_is(path).unwrap() != was {
                        break;
                    }
                    assert!(began.elapsed().as_secs() < 3, "no change time after editing {}", path.display());
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            };
            for swap in [true, false] {
                let root = home.join(if swap { "swap" } else { "individual" });
                let trash = root.join("private");
                let files = trash.join("files");
                sfs::create_dir_all(&files).unwrap();
                let mut history = crate::undo::History::default();
                // The newest Undo step has nine items. The sorted deletion
                // reaches the older folder 08 before its last item, 09.
                for group in [&["08", "10", "11", "12"][..], &["00", "01", "02", "03", "04", "05", "06", "07", "09"]] {
                    let mut moved = Outcome::default();
                    for &name in group {
                        let path = root.join(name);
                        if name == "08" {
                            sfs::create_dir_all(path.join("sub")).unwrap();
                            sfs::write(path.join("sub/file"), "part").unwrap();
                        } else if name == "09" {
                            sfs::create_dir(&path).unwrap();
                            let (from, to) = (path.join("draft"), path.join("child"));
                            sfs::write(&from, "original").unwrap();
                            let before = Identity::at(&from);
                            sfs::rename(&from, &to).unwrap();
                            let after = Identity::at(&to);
                            crate::undo::done(&mut history, "Rename", crate::undo::Change::renamed(from, to, before, after));
                        } else {
                            sfs::write(&path, name).unwrap();
                        }
                        trash_for_emptying(&trash, path, &mut moved);
                    }
                    crate::undo::finish(&mut history, None, crate::undo::Purpose::Do, "Trash".into(), Kind::Trash, &moved);
                }
                let Targets::Emptying(before) = crate::undo::emptying(&mut history) else { panic!() };
                let mut stopped = Outcome::default();
                let mut survivors = Survivors { before: Some(&before), ..Default::default() };
                let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
                let worker = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
                let mut swapped = false;
                let error = refusing_rename(RenameRefusal::OccupyReservedSlot("09"), || {
                    worker.empty_with_history(
                        &trash,
                        &mut |at, gone| {
                            if !at.ends_with("08") {
                                worker.remove(at, gone)?;
                                stopped.removed_from_trash(&files.join(at.file_name().unwrap()), &before);
                                return Ok(());
                            }
                            sfs::remove_file(at.join("sub/file")).unwrap();
                            *gone += 1;
                            let staged = at.parent().unwrap();
                            edit(&staged.join("10"), "outside edit");
                            let record = staged.parent().unwrap().join("info/11.trashinfo");
                            let other = root.join("replacement");
                            sfs::copy(&record, &other).unwrap();
                            sfs::rename(&other, &record).unwrap();
                            cancel.store(true, Ordering::Release);
                            Err(cancelled())
                        },
                        &mut |a, b| {
                            if !swap {
                                return Err(io::ErrorKind::Unsupported.into());
                            }
                            exchange(a, b)?;
                            swapped = true;
                            Ok(())
                        },
                        &mut None,
                        &mut survivors,
                    )
                })
                .unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::Interrupted);
                assert_eq!(swapped, swap);
                stopped.cancelled = true;
                stopped.returned_trash = survivors.returned;
                assert_eq!(stopped.emptied.len(), 8);
                assert_eq!(stopped.returned_trash.len(), 2);
                let later = &stopped.returned_trash[&files.join("12")].1;
                assert!(later.claim().unwrap().is_some());
                edit(&later.at, "changed after return");
                assert!(later.claim().unwrap().is_none());
                crate::undo::emptied(&mut history, &stopped);
                let step = history.take_undo().unwrap();
                let (kind, sources, targets) = step.change.inverse().unwrap();
                let tracked = Tracked::for_move(&mut history, kind, &sources).unwrap();
                let child = sources[0].join("child");
                let before = sfs::symlink_metadata(&child).unwrap();
                let mut restored = Outcome::default();
                cancel.store(false, Ordering::Release);
                worker.run(kind, &sources, None, &targets, Some(&tracked), &mut restored).unwrap();
                assert_eq!(restored.moved.len(), 1);

                // Give the child a new inode as on a restore across volumes.
                // Only the child observed at the numbered slot may be followed.
                let next = root.join("09/child");
                let kept = root.join("kept");
                sfs::rename(&next, &kept).unwrap();
                sfs::copy(&kept, &next).unwrap();
                assert!(!tracked.matches(&child, &sfs::symlink_metadata(&next).unwrap()));
                if tracked.matches(&child, &before) {
                    restored.descendants.push(Transfer::new(child, Identity::local(&before), next.clone(), Identity::at(&next)));
                }
                restored.identities[0] = Identity::at(&root.join("09"));
                crate::undo::finish(&mut history, Some(step.change), crate::undo::Purpose::Undo, step.name, kind, &restored);
                let (kind, sources, targets) = history.take_undo().unwrap().change.inverse().unwrap();
                // The child rename follows the same dispatch as Undo in Tracker.
                let (tx, rx) = mpsc::channel();
                start(1, kind, sources, None, targets, move |o| tx.send(o).unwrap());
                let renamed = wait_for_worker(kind, rx);
                assert!(renamed.error.is_none() && renamed.rename_question.is_none(), "{renamed:?}");
                assert_eq!(sfs::read(root.join("09/draft")).unwrap(), b"original");
                assert_eq!(sfs::read(files.join("09")).unwrap(), b"later");
                assert!(files.join("08/sub").is_dir());
                assert_eq!(sfs::read(files.join("10")).unwrap(), b"outside edit");
            }
        });
    }

    /// A Move to Trash as the Trash is about to be emptied waits till the
    /// emptying has what it takes, so Undo can still put the item back.
    /// (Fault: it came between the emptying's look and its swap, was moved out
    /// with the rest and back, and Undo took it for another item.)
    #[test]
    fn a_move_to_the_trash_as_it_is_emptied_can_be_undone() {
        let (scratch, home) = (crate::test_dir::new("empty-move-"), crate::test_dir::new("empty-move-from-"));
        let (trash, note) = (scratch.path(), home.path().join("note"));
        for at in ["files", "info"] {
            sfs::create_dir_all(trash.join(at)).unwrap();
        }
        sfs::write(trash.join("files/asked"), "asked").unwrap();
        sfs::write(&note, "note").unwrap();
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        let (says, hears) = mpsc::channel();
        let (left, receipt) = std::thread::scope(|threads| {
            let mut moving = None;
            let left = trash_warning(|warning| {
                w.empty_trash_swapping(
                    trash,
                    &mut |p, gone| w.remove(p, gone),
                    &mut |a, b| {
                        if moving.is_none() {
                            let (says, note) = (says.clone(), &note);
                            moving = Some(threads.spawn(move || {
                                let check = || {
                                    let _ = says.send(false);
                                    Ok(())
                                };
                                let receipt = olo_files::trash::move_to_trash_recorded(trash, note, note, check, |from, to| {
                                    let item = File::open(from)?;
                                    fs::rename_new(from, to)?;
                                    Ok(item)
                                });
                                let _ = says.send(true);
                                receipt
                            }));
                            // (It asks twice before it moves anything: once more, and it waits. Or it is done.)
                            let _ = (0..3).any(|_| hears.recv_timeout(std::time::Duration::from_secs(75)).unwrap());
                        }
                        exchange(a, b)
                    },
                    warning,
                )
            });
            (left, moving.unwrap().join().unwrap())
        });
        assert_eq!((left.unwrap(), entries(&trash.join("files")), entries(&trash.join("info"))), (None, vec!["note".into()], vec!["note.trashinfo".into()]));
        assert!(receipt.unwrap().claim().unwrap().is_some(), "Undo finds it");
    }

    /// A read-only folder of the person's own that an emptying didn't
    /// remove comes back into the Trash, where they see it: the one an
    /// earlier emptying left in its stage (a Stop's), and the one this
    /// emptying couldn't remove — each with its record and its own mode,
    /// and no stage left. (Renamed to another parent it was refused, so it
    /// stayed hidden in `.emptying`: QA 029 and 030.)
    #[test]
    fn a_read_only_folder_that_stays_comes_back_into_the_trash() {
        let scratch = crate::test_dir::new("earlier-ro-");
        let trash = scratch.path();
        let (files, info) = (trash.join("files"), trash.join("info"));
        sfs::create_dir_all(&info).unwrap();
        let earlier = trash.join(".emptying 4");
        sfs::create_dir_all(earlier.join("info")).unwrap();
        for (at, name) in [(earlier.join("files"), "Reports"), (files.clone(), "Mine")] {
            sfs::create_dir_all(at.join(name)).unwrap();
            sfs::write(at.join(name).join("a.txt"), "a").unwrap();
            sfs::set_permissions(at.join(name), sfs::Permissions::from_mode(0o555)).unwrap();
            sfs::write(at.parent().unwrap().join("info").join(format!("{name}.trashinfo")), "[Trash Info]\nPath=/var/tmp/z\n").unwrap();
        }
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        // (This emptying's own item is one it can't remove.)
        let left = trash_warning(|warning| w.empty_trash_at_with(trash, &mut |_, _| Err(io::Error::from_raw_os_error(libc::EBUSY)), warning)).expect("the emptying goes on");
        assert_eq!(left, Some(Leftovers { title: "Empty Trash", message: "“Mine” stayed in the Trash.\n\nWhat is in use can’t be removed yet.".into(), show: None }));
        for name in ["Reports", "Mine"] {
            assert_eq!(sfs::read_to_string(files.join(name).join("a.txt")).unwrap(), "a", "{name} is back in the Trash, whole");
            assert_eq!(sfs::metadata(files.join(name)).unwrap().permissions().mode() & 0o7777, 0o555, "{name}: its own mode");
            assert!(info.join(format!("{name}.trashinfo")).exists(), "{name}: with its record");
            sfs::set_permissions(files.join(name), sfs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(entries(trash), ["files", "info"], "no stage is left");
    }

    /// Empty Trash empties folders of the person's own that their mode
    /// keeps even them out of: one with no permissions at all inside an
    /// item, one that can't be listed, and an item that is itself one —
    /// with the plain files beside them, and nothing left in a stage. (They
    /// were opened for reading before their mode was changed, so each
    /// stayed, with everything beside it: QA 029.)
    #[test]
    fn emptying_removes_folders_their_owner_cant_read() {
        let scratch = crate::test_dir::new("noread-");
        let trash = scratch.path();
        let (files, info) = (trash.join("files"), trash.join("info"));
        sfs::create_dir_all(&info).unwrap();
        for (item, shut, bits) in [("Deep", "Deep/none", 0o000), ("WriteOnly", "WriteOnly/wx", 0o300), ("Top0000", "Top0000", 0o000)] {
            sfs::create_dir_all(files.join(shut).join("in")).unwrap();
            sfs::write(files.join(shut).join("in/q.txt"), "q").unwrap();
            sfs::write(files.join(item).join("beside.txt"), "b").unwrap();
            sfs::write(info.join(format!("{item}.trashinfo")), "[Trash Info]\nPath=/var/tmp/x\n").unwrap();
            sfs::set_permissions(files.join(shut), sfs::Permissions::from_mode(bits)).unwrap();
        }
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        let left = trash_warning(|warning| w.empty_trash_at(trash, warning)).expect("the Trash is emptied");
        let there = |dir: &Path| sfs::read_dir(dir).map(|d| d.flatten().map(|e| e.file_name()).collect::<Vec<_>>()).unwrap_or_default();
        // (Whatever is left, its modes are opened up again before the test
        // folder goes: a failure here shouldn't leave a tree nobody can remove.)
        let (in_files, in_info, in_trash) = (there(&files), there(&info), entries(trash));
        let _ = std::process::Command::new("chmod").args(["-R", "u+rwx"]).arg(trash).status();
        assert_eq!(left, None, "nothing stayed");
        assert!(in_files.is_empty() && in_info.is_empty(), "all of it went, with its records: {in_files:?} {in_info:?}");
        assert_eq!(in_trash, ["files", "info"], "no stage is left");
    }

    /// A read-only folder of the person's own (holding another) goes to the
    /// Trash, comes back with Restore, and moves into a folder beside it —
    /// each time whole, with both modes as they were. ("Permission denied
    /// (os error 13)" was all Move to Trash and Move said: the kernel won't
    /// move a folder it can't write `..` in. QA 027.)
    #[test]
    fn a_read_only_folder_is_trashed_restored_and_moved_with_its_modes() {
        let scratch = crate::test_dir::new("own-ro-");
        let dir = scratch.path();
        let (work, trash) = (dir.join("Work"), dir.join("Trash"));
        let from = work.join("HomeRO");
        sfs::create_dir_all(from.join("sub")).unwrap();
        sfs::create_dir_all(work.join("A")).unwrap();
        sfs::create_dir_all(&trash).unwrap();
        sfs::write(from.join("sub/i.txt"), "i").unwrap();
        for d in [from.join("sub"), from.clone()] {
            sfs::set_permissions(d, sfs::Permissions::from_mode(0o555)).unwrap();
        }
        let whole = |at: &Path, said: &str| {
            assert_eq!(sfs::read_to_string(at.join("sub/i.txt")).unwrap(), "i", "{said}: whole");
            for d in [at.to_path_buf(), at.join("sub")] {
                assert_eq!(sfs::metadata(&d).unwrap().permissions().mode() & 0o7777, 0o555, "{said}: {} has its own mode", d.display());
            }
        };
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        let mut mover = Moving::new(&w, &from, &trash);
        let trashed = fs::move_to_trash_in(&trash, &from, "HomeRO", &from, || Ok(()), |_, to| mover.to(to)).expect("it goes to the Trash");
        assert!(!from.exists(), "gone from where it was");
        whole(&trashed, "in the Trash");
        let o = run(Kind::Restore, vec![trashed], None);
        assert!(o.error.is_none(), "{o:?}");
        whole(&from, "restored");
        let o = run(Kind::Move, vec![from.clone()], Some(work.join("A")));
        assert!(o.error.is_none(), "{o:?}");
        whole(&work.join("A/HomeRO"), "moved");
        let _ = std::process::Command::new("chmod").args(["-R", "u+rwx"]).arg(dir).status();
    }

    /// A read-only folder of the person's own moved to another disk leaves
    /// nothing where it was. (Its files couldn't be unlinked, so the move
    /// ended with the copy made and all of the source left behind.)
    #[test]
    fn a_read_only_folder_moved_to_another_disk_leaves_nothing_behind() {
        let Some((disk, shm)) = move_folders("ro-exdev-") else { return };
        let (other, dir) = (disk.path(), shm.path().to_owned());
        let from = other.join("box");
        sfs::create_dir_all(from.join("ro")).unwrap();
        sfs::write(from.join("ro/mine.txt"), b"mine").unwrap();
        for d in [from.join("ro"), from.clone()] {
            sfs::set_permissions(d, sfs::Permissions::from_mode(0o555)).unwrap();
        }
        let o = run(Kind::Move, vec![from.clone()], Some(dir.clone()));
        let (error, left, copied) = (o.error.clone(), from.exists(), sfs::read(dir.join("box/ro/mine.txt")).ok());
        let _ = std::process::Command::new("chmod").args(["-R", "u+rwx"]).arg(other).arg(&dir).status();
        assert!(error.is_none(), "{error:?}");
        assert_eq!(copied.as_deref(), Some(&b"mine"[..]), "the copy is whole");
        assert!(!left, "and nothing is left where it was");
    }

    /// A Stop leaves the Trash as it was: the earlier emptying's stage is put
    /// back (never emptied), and this emptying's own items — nothing removed
    /// yet — are all back with their records, and no stage is left.
    #[test]
    fn a_stop_leaves_the_trash_as_it_was() {
        let scratch = crate::test_dir::new("stop-");
        let trash = scratch.path();
        let (files, info) = (trash.join("files"), trash.join("info"));
        sfs::create_dir_all(&files).unwrap();
        sfs::create_dir_all(&info).unwrap();
        // (An emptying cut short before: a stage holding one item.)
        let earlier = trash.join(".emptying 7");
        sfs::create_dir_all(earlier.join("files")).unwrap();
        sfs::create_dir_all(earlier.join("info")).unwrap();
        sfs::write(earlier.join("files/earlier.txt"), "e").unwrap();
        sfs::write(earlier.join("info/earlier.txt.trashinfo"), "[Trash Info]\nPath=/var/tmp/x\n").unwrap();
        // (And what the person just emptied: two items with their records.)
        for n in ["a.txt", "b.txt"] {
            sfs::write(files.join(n), n).unwrap();
            sfs::write(info.join(format!("{n}.trashinfo")), "[Trash Info]\nPath=/var/tmp/x\n").unwrap();
        }
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        let e = trash_warning(|warning| {
            w.empty_trash_at_with(
                trash,
                &mut |_q, _gone| {
                    // (Before anything of this emptying's own has gone.)
                    cancel.store(true, Ordering::Relaxed);
                    Err(cancelled())
                },
                warning,
            )
        })
        .expect_err("a Stop ends the emptying");
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
        for n in ["a.txt", "b.txt", "earlier.txt"] {
            assert!(files.join(n).exists(), "{n} is in the Trash");
            assert!(info.join(format!("{n}.trashinfo")).exists(), "{n}'s record is too");
        }
        let stages: Vec<String> = sfs::read_dir(trash).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with(".emptying")).collect();
        assert!(stages.is_empty(), "no stage is left: {stages:?}");
    }

    /// A link in the Trash is removed as a link: what it names, a read-only
    /// folder outside it, is neither opened nor made writable nor touched.
    #[test]
    fn a_link_in_the_trash_goes_and_what_it_names_is_untouched() {
        let scratch = crate::test_dir::new("link-");
        let base = scratch.path();
        let (trash, outside) = (base.join("Trash"), base.join("outside"));
        let (files, info) = (trash.join("files"), trash.join("info"));
        sfs::create_dir_all(&files).unwrap();
        sfs::create_dir_all(&info).unwrap();
        sfs::create_dir_all(&outside).unwrap();
        sfs::write(outside.join("mine.txt"), "mine").unwrap();
        sfs::set_permissions(&outside, sfs::Permissions::from_mode(0o555)).unwrap();
        std::os::unix::fs::symlink(&outside, files.join("a link")).unwrap();
        sfs::write(info.join("a link.trashinfo"), "[Trash Info]\nPath=/var/tmp/x\n").unwrap();
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        assert_eq!(trash_warning(|warning| w.empty_trash_at(&trash, warning)).expect("the Trash is emptied"), None);
        assert!(!files.join("a link").exists(), "the link went");
        assert_eq!(sfs::read_to_string(outside.join("mine.txt")).unwrap(), "mine", "what it named is there");
        assert_eq!(sfs::metadata(&outside).unwrap().permissions().mode() & 0o777, 0o555, "and its mode is as it was");
        sfs::set_permissions(&outside, sfs::Permissions::from_mode(0o755)).unwrap();
    }

    fn run_pw(kind: Kind, sources: Vec<PathBuf>, dest: Option<PathBuf>, password: Option<&str>) -> Outcome {
        let (tx, rx) = mpsc::channel();
        let options = JobOptions { password: password.map(str::to_owned), tracked: None };
        start_recorded(1, kind, sources, dest, Vec::new(), options, move |o| tx.send(o).unwrap());
        wait_for_worker(kind, rx)
    }

    #[test]
    fn a_saved_archive_password_never_follows_a_numbered_name() {
        let scratch = crate::test_dir::new("archive-name-");
        let dir = scratch.path();
        let source = dir.join("Notes");
        let chosen = dir.join("Trip.zip");
        let numbered = dir.join("Trip 2.zip");
        sfs::write(&source, "sample").unwrap();
        sfs::write(&chosen, "other").unwrap();
        let create = |targets| {
            let (tx, rx) = mpsc::channel();
            let kind = Kind::Compress(olo_archive::Format::Zip);
            let options = JobOptions { password: Some("fixture".into()), ..Default::default() };
            start_recorded(1, kind, vec![source.clone()], Some(dir.to_owned()), targets, options, move |o| tx.send(o).unwrap());
            wait_for_worker(kind, rx)
        };
        let held = create(Targets::SavedArchive(chosen.clone()));
        assert!(held.error.is_some() && held.created.is_empty() && !numbered.exists());
        assert_eq!(sfs::read_to_string(&chosen).unwrap(), "other");
        let manual = create(Targets::Paths(vec![chosen.clone()]));
        assert_eq!(manual.created, [numbered]);
        sfs::remove_file(&chosen).unwrap();
        let saved = create(Targets::SavedArchive(chosen.clone()));
        assert_eq!(saved.created, [chosen.clone()]);
        assert_eq!(run(Kind::Extract, vec![chosen], None).needs_password, Some(false));
    }

    /// Compress beside, extract beside (into a folder named for it when
    /// it holds several things), a password asked for and checked.
    #[test]
    fn compress_and_extract() {
        let scratch = crate::test_dir::new("arch-ops-");
        let dir = scratch.path();
        sfs::create_dir_all(dir.join("photos/sub")).unwrap();
        sfs::write(dir.join("photos/sub/a.txt"), "a").unwrap();
        sfs::write(dir.join("notes.txt"), "n").unwrap();
        let o = run(Kind::Compress(olo_archive::Format::Zip), vec![dir.join("photos"), dir.join("notes.txt")], None);
        assert!(o.error.is_none(), "{o:?}");
        assert_eq!(o.created, [dir.join("Archive.zip")]);
        let o = run(Kind::Extract, vec![dir.join("Archive.zip")], None);
        assert_eq!(o.created, [dir.join("Archive")]);
        assert_eq!(sfs::read_to_string(dir.join("Archive/photos/sub/a.txt")).unwrap(), "a");
        // Hold the extraction result while the name changes hands. The
        // job handed to Undo still identifies the folder Tracker published.
        let extracted = dir.join("Archive");
        let published = Identity::at(&extracted);
        sfs::rename(&extracted, dir.join("Saved")).unwrap();
        sfs::create_dir(&extracted).unwrap();
        let change = crate::undo::Change::of(Kind::Extract, &o).unwrap();
        let Some((Kind::Trash, sources, Targets::Undo { identities, .. })) = change.inverse() else { panic!("missing archive Undo") };
        assert_eq!(sources, [extracted]);
        assert_eq!(identities, [published]);

        let o = run_pw(Kind::Compress(olo_archive::Format::SevenZip), vec![dir.join("notes.txt")], None, Some("pw"));
        assert_eq!(o.created, [dir.join("notes.txt.7z")]);
        let o = run(Kind::Extract, vec![dir.join("notes.txt.7z")], Some(dir.join("photos")));
        assert_eq!(o.needs_password, Some(false), "{o:?}");
        let o = run_pw(Kind::Extract, vec![dir.join("notes.txt.7z")], Some(dir.join("photos")), Some("no"));
        assert!(o.needs_password == Some(true) || o.error.is_some(), "{o:?}");
        let o = run_pw(Kind::Extract, vec![dir.join("notes.txt.7z")], Some(dir.join("photos")), Some("pw"));
        assert_eq!(o.created, [dir.join("photos/notes.txt")], "{o:?}");
    }

    #[test]
    fn copy_move_duplicate() {
        let scratch = crate::test_dir::new("tracker-");
        let dir = scratch.path();
        sfs::create_dir_all(dir.join("a/sub")).unwrap();
        sfs::create_dir_all(dir.join("b")).unwrap();
        sfs::write(dir.join("a/sub/big.bin"), vec![7u8; 3 << 20]).unwrap();
        sfs::write(dir.join("a/x.txt"), "x").unwrap();
        std::os::unix::fs::symlink("x.txt", dir.join("a/link")).unwrap();

        let o = run(Kind::Copy, vec![dir.join("a")], Some(dir.join("b")));
        assert!(o.error.is_none(), "{o:?}");
        assert_eq!(o.created, [dir.join("b/a")]);
        assert_eq!(sfs::read(dir.join("b/a/sub/big.bin")).unwrap().len(), 3 << 20);
        assert_eq!(sfs::read_link(dir.join("b/a/link")).unwrap(), Path::new("x.txt"));

        let o = run(Kind::Duplicate, vec![dir.join("a/x.txt")], None);
        assert_eq!(o.created, [dir.join("a/x copy.txt")]);

        let o = run(Kind::Move, vec![dir.join("a/x copy.txt")], Some(dir.join("b")));
        assert_eq!(o.created, [dir.join("b/x copy.txt")]);
        assert!(!dir.join("a/x copy.txt").exists());
    }

    #[test]
    fn copy_and_duplicate_keep_byte_names_distinct_from_replacement_characters() {
        use std::os::unix::ffi::OsStrExt as _;

        let scratch = crate::test_dir::new("tracker-copy-bytes-");
        let dir = scratch.path();
        let into = dir.join("Copies");
        sfs::create_dir(&into).unwrap();
        let bytes = OsStr::from_bytes(b"caf\xe9.txt");
        let literal = "caf\u{fffd}.txt";
        sfs::write(dir.join(bytes), "one").unwrap();
        sfs::write(dir.join(literal), "two").unwrap();
        let sources = vec![dir.join(bytes), dir.join(literal)];
        let copied = run(Kind::Copy, sources.clone(), Some(into.clone()));
        let duplicate = run(Kind::Duplicate, sources.clone(), None);
        let again = run(Kind::Duplicate, duplicate.created.clone(), None);
        for result in [&copied, &duplicate, &again] {
            assert!(result.error.is_none(), "{result:?}");
            assert_eq!(result.created.len(), 2);
            assert_eq!(sfs::read_to_string(&result.created[0]).unwrap(), "one");
            assert_eq!(sfs::read_to_string(&result.created[1]).unwrap(), "two");
        }
        assert_eq!(copied.created, [into.join(bytes), into.join(literal)]);
        assert_eq!(duplicate.created, [dir.join(OsStr::from_bytes(b"caf\xe9 copy.txt")), dir.join("caf\u{fffd} copy.txt")]);
        assert_eq!(again.created, [dir.join(OsStr::from_bytes(b"caf\xe9 copy 2.txt")), dir.join("caf\u{fffd} copy 2.txt")]);
    }

    /// A name that isn't UTF-8 keeps its bytes through the Trash and back:
    /// trashed, then restored, it is at the path it came from. (Told as
    /// text on the way, a byte that isn't UTF-8 came back as U+FFFD: another
    /// name, at another path.)
    #[test]
    fn a_name_that_isnt_utf8_comes_back_from_the_trash_as_it_was() {
        use std::os::unix::ffi::OsStrExt as _;
        let scratch = crate::test_dir::new("bytes-");
        let dir = scratch.path();
        let (work, trash) = (dir.join("work"), dir.join("Trash"));
        sfs::create_dir_all(&work).unwrap();
        sfs::create_dir_all(&trash).unwrap();
        let from = work.join(OsStr::from_bytes(b"caf\xe9 notes.txt"));
        sfs::write(&from, "n").unwrap();
        let (p, cancel, wake) = (Progress::default(), AtomicBool::new(false), CancelWake::new());
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        let mut mover = Moving::new(&w, &from, &trash);
        let trashed = fs::move_to_trash_in(&trash, &from, from.file_name().unwrap(), &from, || Ok(()), |_, to| mover.to(to)).expect("it goes to the Trash");
        assert_eq!(trashed.file_name(), from.file_name(), "its own name in the Trash, byte for byte");
        let o = run(Kind::Restore, vec![trashed], None);
        assert!(o.error.is_none(), "{o:?}");
        assert_eq!(entries(&work), [from.file_name().unwrap().to_os_string()], "back at the path it came from");
    }

    /// An item moved into the folder it is already in — Cut, then Paste
    /// where it was — stays as it is, name and all, and leaves nothing for
    /// Undo. (It was renamed "shots 2", its own name counted as taken.)
    #[test]
    fn a_move_into_its_own_folder_does_nothing() {
        let scratch = crate::test_dir::new("same-folder-");
        let dir = scratch.path().to_owned();
        sfs::write(dir.join("shots"), "s").unwrap();
        let o = run(Kind::Move, vec![dir.join("shots")], Some(dir.clone()));
        assert!(o.error.is_none(), "{o:?}");
        assert_eq!(entries(&dir), ["shots"], "as it was");
        assert!(o.moved.is_empty() && o.created.is_empty(), "and nothing to undo: {o:?}");
    }

    /// Items go back where their .trashinfo says, into folders made again
    /// if need be, never over something that has taken their place.
    #[test]
    fn restore_from_the_trash() {
        let scratch = crate::test_dir::new("restore-");
        let dir = scratch.path();
        let (files, info) = (dir.join("Trash/files"), dir.join("Trash/info"));
        sfs::create_dir_all(&files).unwrap();
        sfs::create_dir_all(&info).unwrap();
        sfs::create_dir_all(dir.join("docs")).unwrap();
        let trashed = |name: &str, from: &str| {
            sfs::write(files.join(name), name).unwrap();
            let path = dir.join(from).display().to_string().replace(' ', "%20");
            sfs::write(info.join(format!("{name}.trashinfo")), format!("[Trash Info]\nPath={path}\nDeletionDate=2026-10-26T22:00:00\n")).unwrap();
            files.join(name)
        };
        let a = trashed("a b.txt", "docs/a b.txt");
        let gone = trashed("deep.txt", "gone/away/deep.txt");
        let clash = trashed("taken.txt", "docs/taken.txt");
        sfs::write(dir.join("docs/taken.txt"), "new").unwrap();
        let o = run(Kind::Restore, vec![a, gone, clash], None);
        assert!(o.error.is_none(), "{o:?}");
        assert_eq!(o.created, [dir.join("docs/a b.txt"), dir.join("gone/away/deep.txt"), dir.join("docs/taken 2.txt")]);
        assert_eq!(sfs::read_to_string(dir.join("docs/taken.txt")).unwrap(), "new");
        assert_eq!(sfs::read_to_string(dir.join("docs/taken 2.txt")).unwrap(), "taken.txt");
        assert_eq!(sfs::read_dir(&files).unwrap().count() + sfs::read_dir(&info).unwrap().count(), 0, "nothing left in the Trash");
        // No record: an error, and it stays put.
        sfs::write(files.join("orphan"), "").unwrap();
        let o = run(Kind::Restore, vec![files.join("orphan")], None);
        assert!(o.error.is_some_and(|e| e.contains("no record")));
        assert!(files.join("orphan").exists());
    }

    /// What is in a folder, sorted (an entry that can't be read is a failure,
    /// never an empty folder).
    fn entries(dir: &Path) -> Vec<std::ffi::OsString> {
        let mut v: Vec<std::ffi::OsString> = sfs::read_dir(dir)
            .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
            .map(|e| e.map(|e| e.file_name()))
            .collect::<io::Result<Vec<_>>>()
            .unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
        v.sort();
        v
    }

    /// Move from disk to tmpfs. Tracker calls syncfs on the destination
    /// before removing the source. In the other direction even a four-byte
    /// move waits for unrelated writes on the build disk.
    fn move_folders(prefix: &str) -> Option<(tempfile::TempDir, tempfile::TempDir)> {
        let disk = crate::test_dir::new(prefix);
        let shm = Path::new("/dev/shm");
        match (sfs::metadata(shm), sfs::metadata(disk.path())) {
            (Ok(a), Ok(b)) if a.dev() != b.dev() => {}
            _ => {
                eprintln!("{prefix}: skipped, /dev/shm is not another file system here");
                return None;
            }
        }
        Some((disk, crate::test_dir::create(shm, prefix, 6)))
    }

    #[test]
    fn moving_a_folder_across_volumes_tracks_only_the_original_children_for_undo() {
        let Some((disk, shm)) = move_folders("tracker-child-") else { return };
        let from = disk.path().join("Reports");
        let child = from.join("notes/January");
        let other = from.join("February");
        sfs::create_dir_all(from.join("notes")).unwrap();
        sfs::write(&child, "first").unwrap();
        sfs::hard_link(&child, from.join("another name")).unwrap();
        sfs::write(&other, "second").unwrap();
        let before = Identity::at(&child);
        let mut history = crate::undo::History::default();
        history.done("Create", crate::undo::Change::made(vec![child.clone(), other.clone()], vec![before.clone(), Identity::at(&other)]));
        sfs::rename(&other, disk.path().join("saved")).unwrap();
        sfs::write(&other, "replacement").unwrap();
        sfs::create_dir(shm.path().join("Reports")).unwrap();
        let tracked = Tracked::for_move(&mut history, Kind::Move, std::slice::from_ref(&from));
        let (tx, rx) = std::sync::mpsc::channel();
        let options = JobOptions { password: None, tracked };
        start_recorded(1, Kind::Move, vec![from.clone()], Some(shm.path().into()), Vec::new(), options, move |o| tx.send(o).unwrap());
        let out = wait_for_worker(Kind::Move, rx);
        assert!(out.error.is_none() && out.stayed.is_none(), "{out:?}");
        let to = shm.path().join("Reports 2");
        let moved = to.join("notes/January");
        assert_eq!(out.moved, [(from, to.clone())]);
        assert_eq!(sfs::read(&moved).unwrap(), b"first");
        assert_eq!(sfs::read(to.join("February")).unwrap(), b"replacement");
        assert_eq!(out.descendants, [Transfer::new(child, before, moved.clone(), Identity::at(&moved))]);
    }

    fn put_name(from: &Path, target: Targets) -> Outcome {
        let (tx, rx) = mpsc::channel();
        start(1, Kind::PutBack, vec![from.to_owned()], None, target, move |o| tx.send(o).unwrap());
        wait_for_worker(Kind::PutBack, rx)
    }

    // Stand in only for the metadata from the rclone mount. Both names,
    // open descriptors, the worker, and the actual rename are real.
    fn fuse_rename(from: &Path, target: Targets, number: u64) -> Outcome {
        let Targets::UndoRename { to, identity, approval } = target else { panic!("expected a rename") };
        let w = Worker { p: &Progress::default(), cancel: &AtomicBool::new(false), cancel_wake: &CancelWake::new() };
        let mut out = Outcome::default();
        if let Err(e) = w.undo_rename(&[from.to_owned()], to, identity, approval, |file| LocalProof::fuse(file, number), &mut out) {
            out.error = Some(e.to_string());
        }
        out
    }

    #[test]
    fn a_fuse_rename_asks_again_on_undo_and_redo_despite_changing_file_numbers() {
        use crate::undo::{Change, History, Purpose, finish};
        let scratch = crate::test_dir::new("rename-fuse-");
        let (a, b) = (scratch.path().join("draft"), scratch.path().join("finished"));
        sfs::write(&a, "notes").unwrap();
        let before = LocalProof::fuse(&hold_item(&a).unwrap(), 81).unwrap().identity();
        sfs::rename(&a, &b).unwrap();
        let after = before.after_renumbering(&LocalProof::fuse(&hold_item(&b).unwrap(), 31).unwrap());
        let mut history = History::default();
        history.done("Rename", Change::renamed(a.clone(), b.clone(), before, after));
        for (redo, from, to) in [(false, &b, &a), (true, &a, &b)] {
            let step = if redo { history.take_redo() } else { history.take_undo() }.unwrap();
            let ask = || {
                let (kind, sources, targets) = step.change.inverse().unwrap();
                assert_eq!(kind, Kind::PutBack);
                assert_eq!(sources, [from.clone()]);
                let first = fuse_rename(from, targets, 31);
                assert!(first.error.is_none() && first.moved.is_empty() && !first.stale_source && !to.exists(), "{first:?}");
                let question = first.rename_question.unwrap();
                assert!(question.identity_uncertain() && question.destination_risk());
                question
            };
            drop(ask());
            assert_eq!(sfs::read(from).unwrap(), b"notes");
            let occupied = ask();
            sfs::write(to, "another").unwrap();
            let refused = fuse_rename(from, occupied.approved(), 81);
            assert!(refused.error.is_some() && !refused.stale_source && refused.moved.is_empty());
            assert_eq!(sfs::read(to).unwrap(), b"another");
            sfs::remove_file(to).unwrap();
            let out = fuse_rename(from, ask().approved(), 81);
            assert!(out.rename_question.is_none() && out.error.is_none() && out.rename_uncertain, "{out:?}");
            assert_eq!(out.moved, [(from.clone(), to.clone())]);
            assert!(!from.exists());
            assert_eq!(sfs::read(to).unwrap(), b"notes");
            finish(&mut history, Some(step.change), if redo { Purpose::Redo } else { Purpose::Undo }, step.name, Kind::PutBack, &out);
        }
    }

    #[test]
    fn a_fuse_answer_never_accepts_a_change_or_a_replacement_with_the_same_number() {
        let scratch = crate::test_dir::new("rename-fuse-changed-");
        let (from, to, saved) = (scratch.path().join("new"), scratch.path().join("old"), scratch.path().join("saved"));
        sfs::write(&from, "notes").unwrap();
        let identity = LocalProof::fuse(&hold_item(&from).unwrap(), 31).unwrap().identity();
        let request = || Targets::UndoRename { to: to.clone(), identity: identity.clone(), approval: None };
        let ask = || fuse_rename(&from, request(), 31).rename_question.unwrap();
        let refuse = |q: Box<RenameQuestion>| {
            let out = fuse_rename(&from, q.approved(), 31);
            assert!(out.error.is_some() && !out.stale_source && out.rename_question.is_none() && out.moved.is_empty() && !to.exists(), "{out:?}");
        };
        let question = ask();
        let modified = from.metadata().unwrap().modified().unwrap() + std::time::Duration::from_secs(8);
        File::options().write(true).open(&from).unwrap().set_modified(modified).unwrap();
        refuse(question);
        let question = ask();
        sfs::rename(&from, &saved).unwrap();
        sfs::write(&from, "other").unwrap();
        // Even the reported times, number and size are identical here.
        File::options().write(true).open(&from).unwrap().set_modified(modified).unwrap();
        refuse(question);
        assert_eq!(sfs::read(&from).unwrap(), b"other");
        assert_eq!(sfs::read(&saved).unwrap(), b"notes");
        let question = ask();
        sfs::remove_file(&from).unwrap();
        std::os::unix::fs::symlink(&saved, &from).unwrap();
        let changed = fuse_rename(&from, question.approved(), 31);
        assert!(changed.error.is_some() && changed.stale_source && changed.moved.is_empty() && !to.exists());
        assert_eq!(sfs::read_link(&from).unwrap(), saved);
    }

    #[test]
    fn undo_rename_needs_a_fresh_answer_after_another_edit() {
        let scratch = crate::test_dir::new("undo-rename-edit-");
        let (a, b) = (scratch.path().join("First"), scratch.path().join("Second"));
        let identity = crate::undo::edited_rename(&b);
        // Undo Move never offers Rename's exception, even for one name.
        let ordinary = put_name(&b, Targets::Undo { paths: vec![a.clone()], identities: vec![identity.clone()] });
        assert!(ordinary.error.is_some() && ordinary.rename_question.is_none() && ordinary.stale_source);
        let ask = || {
            let out = put_name(&b, Targets::UndoRename { to: a.clone(), identity: identity.clone(), approval: None });
            assert!(out.moved.is_empty() && out.error.is_none() && !out.stale_source && !a.exists(), "{out:?}");
            let question = out.rename_question.unwrap();
            assert!(question.identity_uncertain() && !question.destination_risk());
            assert_eq!((question.from(), question.to()), (b.as_path(), a.as_path()));
            question
        };
        drop(ask());
        assert_eq!(sfs::read(&b).unwrap(), b"edited");
        let first = ask();
        sfs::write(&b, "a second edit").unwrap();
        let changed = put_name(&b, first.approved());
        assert!(changed.error.is_some() && !changed.stale_source && changed.moved.is_empty() && changed.rename_question.is_none());
        let moved = put_name(&b, ask().approved());
        assert!(moved.error.is_none() && moved.rename_uncertain, "{moved:?}");
        assert_eq!(moved.moved, [(b.clone(), a.clone())]);
        assert_eq!(moved.identities, [Identity::at(&a)]);
        assert_eq!(sfs::read(&a).unwrap(), b"a second edit");
        assert!(!b.exists());
    }

    #[test]
    fn undo_rename_cannot_approve_another_name_or_a_replacement() {
        let scratch = crate::test_dir::new("undo-rename-new-");
        let (a, b, other) = (scratch.path().join("First"), scratch.path().join("Second"), scratch.path().join("Other"));
        let identity = crate::undo::edited_rename(&b);
        let ask = || put_name(&b, Targets::UndoRename { to: a.clone(), identity: identity.clone(), approval: None }).rename_question.unwrap();

        let mut approval = ask().approved();
        let Targets::UndoRename { to, .. } = &mut approval else { unreachable!() };
        *to = other.clone();
        let wrong_name = put_name(&b, approval);
        assert!(wrong_name.error.is_some() && !other.exists() && !a.exists());

        let question = ask();
        std::os::unix::fs::symlink("missing", &a).unwrap();
        let occupied = put_name(&b, question.approved());
        assert!(occupied.error.is_some() && !occupied.stale_source && occupied.rename_question.is_none());
        assert_eq!(sfs::read_link(&a).unwrap(), Path::new("missing"));
        sfs::remove_file(&a).unwrap();

        let question = ask();
        sfs::rename(&b, &other).unwrap();
        sfs::write(&b, "different file").unwrap();
        let refused = put_name(&b, question.approved());
        assert!(refused.error.is_some() && refused.stale_source && refused.rename_question.is_none() && !a.exists());
        assert_eq!(sfs::read(&b).unwrap(), b"different file");
        assert_eq!(sfs::read(&other).unwrap(), b"edited");
    }

    #[test]
    fn confirming_undo_rename_keeps_the_folder_even_between_hard_links() {
        crate::test_language::in_language("de", || {
            use std::os::unix::fs::symlink;
            let scratch = crate::test_dir::new("undo-folder-alias-");
            let (first, second, alias) = (scratch.path().join("First"), scratch.path().join("Second"), scratch.path().join("View"));
            sfs::create_dir(&first).unwrap();
            sfs::create_dir(&second).unwrap();
            symlink(&first, &alias).unwrap();
            let from = alias.join("Open");
            let to = alias.join("Original");
            let identity = crate::undo::edited_rename(&from);
            sfs::hard_link(&from, second.join("Open")).unwrap();
            let ask = || put_name(&from, Targets::UndoRename { to: to.clone(), identity: identity.clone(), approval: None }).rename_question.unwrap();
            let question = ask();
            sfs::remove_file(&alias).unwrap();
            symlink(&second, &alias).unwrap();
            let refused = put_name(&from, question.approved());
            assert!(refused.error.is_some() && refused.moved.is_empty() && !refused.stale_source && !to.exists());
            let reason = olo_kit::words::tr("The item or its folder changed. Try renaming it again.");
            assert!(reason.starts_with("Das Objekt"), "{reason}");
            assert_eq!(refused.error.unwrap(), format!("“Open”: {reason}"));
            assert!(first.join("Open").exists() && second.join("Open").exists());
            sfs::remove_file(&alias).unwrap();
            symlink(&first, &alias).unwrap();
            let done = put_name(&from, ask().approved());
            assert!(done.error.is_none() && first.join("Original").exists() && !first.join("Open").exists());
            assert!(second.join("Open").exists() && !second.join("Original").exists());
        });
    }

    #[test]
    fn cross_volume_undo_rechecks_the_source_after_staging() {
        let Some((disk, shm)) = move_folders("tracker-undo-stage-") else { return };
        let here = disk.path().join("Notes");
        let saved = disk.path().join("Saved");
        let back = shm.path().join("Notes");
        sfs::write(&here, "original").unwrap();
        let prior = Identity::at(&here);
        let targets = Targets::Undo { paths: vec![back], identities: vec![prior] };

        // The source changes after the first check, as the worker
        // claims its stage on the destination volume.
        let (name, keep) = (here.clone(), saved.clone());
        AFTER_LOOKUP.set(Some(Box::new(move |_| {
            sfs::rename(&name, keep).unwrap();
            sfs::write(name, "replacement").unwrap();
        })));
        let w = Worker { p: &Progress::default(), cancel: &AtomicBool::new(false), cancel_wake: &CancelWake::new() };
        let mut out = Outcome::default();
        let result = w.run(Kind::PutBack, std::slice::from_ref(&here), None, &targets, None, &mut out);
        assert!(result.is_err() && out.stale_source && out.moved.is_empty(), "{result:?} {out:?}");
        assert!(entries(shm.path()).is_empty(), "an unverified copy was published or its stage was left behind");
        assert_eq!(sfs::read(saved).unwrap(), b"original");
        assert_eq!(sfs::read(here).unwrap(), b"replacement");
    }

    #[test]
    fn undo_checks_the_copy_that_arrived_on_the_other_volume() {
        let Some((disk, shm)) = move_folders("tracker-undo-copy-") else { return };
        let original = disk.path().join("Folder").join("Notes");
        sfs::create_dir(original.parent().unwrap()).unwrap();
        sfs::write(&original, "first").unwrap();
        let moved = run(Kind::Move, vec![original.clone()], Some(shm.path().to_owned()));
        let step = crate::undo::Change::of(Kind::Move, &moved).unwrap();
        let sources = &moved.created;
        let undo = || {
            let (kind, paths, targets) = step.inverse().unwrap();
            let (tx, rx) = mpsc::channel();
            start(1, kind, paths, None, targets, move |o| tx.send(o).unwrap());
            wait_for_worker(kind, rx)
        };
        // The name is occupied, but the moved copy is the right item.
        // Undo should offer another try, including after an in-place edit.
        if sfs::metadata(&sources[0]).unwrap().created().is_ok() {
            sfs::write(&sources[0], "edited").unwrap();
        }
        sfs::write(&original, "occupied").unwrap();
        let first = undo();
        assert!(first.error.is_some() && !first.stale_source, "{first:?}");
        assert_eq!(sfs::read(&original).unwrap(), b"occupied");
        sfs::remove_file(&original).unwrap();
        sfs::remove_dir(original.parent().unwrap()).unwrap();
        let kept = shm.path().join("Saved");
        sfs::rename(&sources[0], &kept).unwrap();
        std::os::unix::fs::symlink(&kept, &sources[0]).unwrap();
        let refused = undo();
        assert!(refused.error.is_some() && refused.stale_source && refused.moved.is_empty(), "{refused:?}");
        assert_eq!(sfs::read_link(&sources[0]).unwrap(), kept);
        assert!(!original.parent().unwrap().exists(), "Undo made a folder for a replacement");
    }

    #[test]
    fn a_move_keeps_the_source_if_the_destination_cannot_be_flushed() {
        let Some((disk, shm)) = move_folders("tracker-flush-") else { return };
        let from = disk.path().join("Notes");
        sfs::create_dir(&from).unwrap();
        let child = from.join("draft");
        sfs::write(&child, "the only copy").unwrap();
        let mut history = crate::undo::History::default();
        history.done("Create", crate::undo::Change::made(vec![child.clone()], vec![Identity::at(&child)]));
        let tracked = Tracked::for_move(&mut history, Kind::Move, std::slice::from_ref(&from));
        let w = Worker { p: &Progress::default(), cancel: &AtomicBool::new(false), cancel_wake: &CancelWake::new() };
        let mut out = Outcome::default();
        FAIL_SYNC.set(true);
        w.run(Kind::Move, std::slice::from_ref(&from), Some(shm.path()), &Targets::Paths(Vec::new()), tracked.as_ref(), &mut out).unwrap();
        assert!(out.descendants.is_empty());
        assert_eq!(sfs::read(shm.path().join("Notes/draft")).unwrap(), b"the only copy");
        assert_eq!(sfs::read(&child).unwrap(), b"the only copy");
        assert_eq!(out.stayed.unwrap().show.as_deref(), Some(from.as_path()));
    }

    #[test]
    fn a_move_keeps_its_copy_and_leaves_a_replacement_stage_alone() {
        let Some((disk, shm)) = move_folders("tracker-claimed-") else { return };
        let from = disk.path().join("Reports");
        let dir = shm.path();
        sfs::create_dir(&from).unwrap();
        sfs::write(from.join("May"), "ours").unwrap();
        let displaced = dir.join("displaced");
        AFTER_LOOKUP.set(Some(Box::new(move |stage| {
            sfs::rename(stage, displaced).unwrap();
            sfs::create_dir(stage).unwrap();
            sfs::write(stage.join("Leave me"), "theirs").unwrap();
        })));
        let w = Worker { p: &Progress::default(), cancel: &AtomicBool::new(false), cancel_wake: &CancelWake::new() };
        let mut result = Outcome::default();
        let moved = w.run(Kind::Move, std::slice::from_ref(&from), Some(dir), &Targets::Paths(Vec::new()), None, &mut result);
        let original_name = sfs::read_dir(dir).unwrap().flatten().find(|e| e.file_name().as_encoded_bytes().starts_with(b".olo-stage-"));
        assert!(original_name.is_some(), "cleanup took the replacement folder: {moved:?}");
        let claimed = original_name.unwrap().path();
        assert_eq!(sfs::read(claimed.join("Leave me")).unwrap(), b"theirs");
        assert_eq!(entries(&claimed), ["Leave me"]);
        moved.unwrap();
        assert_eq!(sfs::read(dir.join("Reports/May")).unwrap(), b"ours");
        assert!(!from.exists() && !dir.join("displaced").exists());
    }

    #[test]
    fn a_published_move_reports_a_stage_that_is_no_longer_empty() {
        let Some((disk, shm)) = move_folders("tracker-cleanup-") else { return };
        let from = disk.path().join("Notes");
        sfs::write(&from, "ours").unwrap();
        AFTER_LOOKUP.set(Some(Box::new(|stage| sfs::write(stage.join("arrived"), "theirs").unwrap())));
        let w = Worker { p: &Progress::default(), cancel: &AtomicBool::new(false), cancel_wake: &CancelWake::new() };
        let mut out = Outcome::default();
        w.run(Kind::Move, &[from], Some(shm.path()), &Targets::Paths(Vec::new()), None, &mut out).unwrap();
        assert_eq!(sfs::read(shm.path().join("Notes")).unwrap(), b"ours");
        let stage = out.stayed.expect("the leftover folder should be reported").show.unwrap();
        assert_eq!(sfs::read(stage.join("arrived")).unwrap(), b"theirs");
    }

    #[test]
    fn a_move_refuses_a_stage_whose_volume_left_it_public() {
        let Some((disk, shm)) = move_folders("tracker-stage-mode-") else { return };
        let from = disk.path().join("Notes");
        sfs::write(&from, "private").unwrap();
        AFTER_LOOKUP.set(Some(Box::new(|stage| sfs::set_permissions(stage, sfs::Permissions::from_mode(0o755)).unwrap())));
        let w = Worker { p: &Progress::default(), cancel: &AtomicBool::new(false), cancel_wake: &CancelWake::new() };
        let moved = w.run(Kind::Move, std::slice::from_ref(&from), Some(shm.path()), &Targets::Paths(Vec::new()), None, &mut Outcome::default());
        assert!(moved.is_err());
        assert_eq!(sfs::read(&from).unwrap(), b"private");
        assert!(entries(shm.path()).is_empty());
    }

    #[test]
    fn empty_trash_does_not_count_the_target_of_a_link_swapped_in() {
        let scratch = crate::test_dir::new("tracker-count-");
        let root = scratch.path();
        let trash = root.join("Trash");
        let from = root.join("Reports");
        let decoy = root.join("Elsewhere");
        sfs::create_dir(&from).unwrap();
        sfs::write(from.join("May"), "ours").unwrap();
        sfs::create_dir(&decoy).unwrap();
        for i in 0..12 {
            sfs::write(decoy.join(i.to_string()), "leave me").unwrap();
        }
        fs::move_to_trash_in(&trash, &from, "Reports", &from, || Ok(()), |f, t| fs::rename_new(f, t).map_err(fs::Moved::Nowhere)).unwrap();
        let displaced = root.join("displaced");
        AFTER_LOOKUP.set(Some(Box::new(move |folder| {
            sfs::rename(folder, displaced).unwrap();
            std::os::unix::fs::symlink(decoy, folder).unwrap();
        })));
        let p = Progress::default();
        let w = Worker { p: &p, cancel: &AtomicBool::new(false), cancel_wake: &CancelWake::new() };
        let _ = w.empty_trash_at(&trash, &mut None);
        assert_eq!(sfs::read(root.join("displaced/May")).unwrap(), b"ours");
        assert_eq!(entries(&root.join("Elsewhere")).len(), 12);
        assert_eq!(p.total_items.load(Ordering::Relaxed), 2, "only Reports and May belong to this job");
    }

    #[test]
    fn a_mixed_transfer_counts_the_selected_items_and_the_bytes_it_copies() {
        let root = crate::test_dir::new("tracker-mixed-");
        if olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            let home = root.path();
            child.env_clear().env("HOME", home).env("XDG_RUNTIME_DIR", home).env("OLO_REX_FILES_SOCKET", home.join("no-connection")).current_dir(home);
        })
        .is_some()
        {
            return;
        }
        let dir = std::env::current_dir().unwrap();
        let local = dir.join("reports");
        let remote = fs::RexPath::new("off", "/unavailable").to_path_buf();
        sfs::create_dir(&local).unwrap();
        sfs::write(local.join("may"), "file").unwrap();
        for (kind, name, bytes) in [(Kind::Copy, "copies", 4), (Kind::Move, "moved", 0)] {
            let dest = dir.join(name);
            sfs::create_dir(&dest).unwrap();
            let (tx, rx) = mpsc::channel();
            let job = start(1, kind, vec![local.clone(), remote.clone()], Some(dest.clone()), vec![], move |o| tx.send(o).unwrap());
            let outcome = wait_for_worker(kind, rx);
            assert!(outcome.error.is_some());
            assert_eq!(sfs::read(dest.join("reports/may")).unwrap(), b"file");
            let read = |n: &AtomicU64| n.load(Ordering::Relaxed);
            let p = job.progress;
            assert_eq!((read(&p.done_items), read(&p.total_items), read(&p.done_bytes), read(&p.total_bytes)), (1, 2, bytes, bytes), "{kind:?}");
        }
    }

    /// A move across file systems counts what was chosen, and knows its
    /// bytes before it starts: two folders moved are 2 of 2 items, and all
    /// of their bytes of all of them. (Every file in them was counted as
    /// one more item, each folder's as its own copy began: "Moving 2 items"
    /// read "3 of 4 items" and the bar went backwards. QA 019.)
    #[test]
    fn a_move_across_file_systems_counts_what_was_chosen() {
        let Some((disk, shm)) = move_folders("counts-") else { return };
        let (other, dir) = (disk.path(), shm.path().to_owned());
        for (name, bytes) in [("clip", 3000), ("shots", 5000)] {
            sfs::create_dir_all(other.join(name).join("in")).unwrap();
            sfs::write(other.join(name).join("in/a.bin"), vec![1u8; bytes]).unwrap();
            sfs::write(other.join(name).join("b.bin"), vec![2u8; bytes]).unwrap();
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let job = start(1, Kind::Move, vec![other.join("clip"), other.join("shots")], Some(dir.clone()), Vec::new(), move |o| tx.send(o).unwrap());
        let o = wait_for_worker(Kind::Move, rx);
        let p = &job.progress;
        let read = |n: &AtomicU64| n.load(Ordering::Relaxed);
        let counts = ((read(&p.done_items), read(&p.total_items)), (read(&p.done_bytes), read(&p.total_bytes)));
        assert!(o.error.is_none(), "{o:?}");
        assert_eq!(counts, ((2, 2), (16_000, 16_000)), "(items done, of), (bytes done, of)");
    }

    /// A folder holding two names of one file (hard links), moved to
    /// another disk, is moved like any other: nothing is left where it was
    /// and nothing is said. (Removing the first name changed the change
    /// time the second shows, which read as someone else's change: the
    /// person was told the source "couldn't all be removed".)
    #[test]
    fn hard_links_moved_to_another_disk_leave_nothing_and_say_nothing() {
        let Some((disk, shm)) = move_folders("links-") else { return };
        let (other, dir) = (disk.path(), shm.path().to_owned());
        let from = other.join("pair");
        sfs::create_dir_all(&from).unwrap();
        sfs::write(from.join("a.bin"), b"same").unwrap();
        sfs::hard_link(from.join("a.bin"), from.join("b.bin")).unwrap();
        let o = run(Kind::Move, vec![from.clone()], Some(dir.clone()));
        let (left, a, b) = (from.exists(), sfs::read(dir.join("pair/a.bin")).ok(), sfs::read(dir.join("pair/b.bin")).ok());
        assert!(o.error.is_none() && o.stayed.is_none(), "{o:?}");
        assert!(!left, "nothing is left where it was");
        assert_eq!((a.as_deref(), b.as_deref()), (Some(&b"same"[..]), Some(&b"same"[..])), "both names came");
    }

    /// A folder holding a named pipe is copied, the pipe made again in
    /// the copy. (The copy opened it to read, and waited for ever for a
    /// writer: Stop couldn't end it.)
    #[test]
    fn a_named_pipe_in_a_folder_is_copied_without_waiting_on_it() {
        use std::os::unix::{ffi::OsStrExt as _, fs::FileTypeExt as _};
        let scratch = crate::test_dir::new("fifo-");
        let dir = scratch.path();
        sfs::create_dir_all(dir.join("box")).unwrap();
        sfs::create_dir_all(dir.join("into")).unwrap();
        sfs::write(dir.join("box/a.txt"), "a").unwrap();
        let pipe = std::ffi::CString::new(dir.join("box/pipe").as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        let _job = start(1, Kind::Copy, vec![dir.join("box")], Some(dir.join("into")), Vec::new(), move |o| tx.send(o).unwrap());
        let o = wait_for_worker(Kind::Copy, rx);
        assert!(o.error.is_none(), "{o:?}");
        assert!(sfs::symlink_metadata(dir.join("into/box/pipe")).unwrap().file_type().is_fifo(), "the pipe is in the copy");
        assert_eq!(sfs::read_to_string(dir.join("into/box/a.txt")).unwrap(), "a");
    }

    /// A Move across file systems into a name that is taken keeps both — what
    /// was there and what came, the moved one numbered — and lets go of the
    /// source; and a Restore across file systems into a taken name likewise.
    /// (The fault: the copy's cleanup removing the file that was there, folder
    /// and all, while the move was said to have failed.)
    #[test]
    fn across_file_systems_into_a_taken_name_keeps_both() {
        let Some((disk, shm)) = move_folders("exdev-") else { return };
        let (other, dir) = (disk.path(), shm.path());
        let dest = dir.join("dest");
        sfs::create_dir_all(&dest).unwrap();
        sfs::create_dir_all(other.join("photos")).unwrap();
        sfs::write(other.join("photos/ours.txt"), "ours").unwrap();
        sfs::create_dir_all(dest.join("photos")).unwrap();
        sfs::write(dest.join("photos/theirs.txt"), "theirs").unwrap();
        let o = run(Kind::Move, vec![other.join("photos")], Some(dest.clone()));
        // (What was there first: the fault this is for removes it.)
        let there = entries(&dest.join("photos"));
        assert_eq!(there, ["theirs.txt"], "what was there is untouched");
        assert!(o.error.is_none(), "{o:?}");
        assert_eq!(o.moved, [(other.join("photos"), dest.join("photos 2"))]);
        assert_eq!(sfs::read_to_string(dest.join("photos/theirs.txt")).unwrap(), "theirs");
        assert_eq!(sfs::read_to_string(dest.join("photos 2/ours.txt")).unwrap(), "ours");
        assert!(!other.join("photos").exists(), "the source went with its copy");
        assert_eq!(entries(&dest).len(), 2, "and nothing of the copy is left beside it");
        // Restore from the disk into a taken name on tmpfs too.
        let (files, info) = (other.join("Trash/files"), other.join("Trash/info"));
        sfs::create_dir_all(&files).unwrap();
        sfs::create_dir_all(&info).unwrap();
        sfs::write(files.join("kept.txt"), "kept").unwrap();
        let origin = dir.join("kept.txt");
        sfs::write(&origin, "new").unwrap();
        sfs::write(info.join("kept.txt.trashinfo"), format!("[Trash Info]\nPath={}\nDeletionDate=2026-11-30T10:00:00\n", origin.display())).unwrap();
        let o = run(Kind::Restore, vec![files.join("kept.txt")], None);
        assert!(o.error.is_none(), "{o:?}");
        assert_eq!(o.created, [dir.join("kept 2.txt")]);
        assert_eq!(sfs::read_to_string(&origin).unwrap(), "new", "what came since is untouched");
        assert_eq!(sfs::read_to_string(dir.join("kept 2.txt")).unwrap(), "kept");
        assert!(!files.join("kept.txt").exists(), "the Trash's copy is gone");
        assert_eq!(entries(&info).len(), 0, "and its record");
    }

    /// A copy that can't be finished leaves no stage of its own behind, leaves a
    /// lookalike stage that isn't its own alone, and leaves the destination
    /// untouched. (The faults: a cleanup removing a directory it never claimed,
    /// and a retry loop leaving a partial tree for every collision inside the
    /// copy.)
    #[test]
    fn a_copy_that_fails_leaves_no_stage_of_its_own() {
        let Some((disk, shm)) = move_folders("stage-") else { return };
        // The copy fails before publication. Keep the socket path short.
        let (other, dir) = (shm.path(), disk.path());
        let dest = dir.join("dest");
        sfs::create_dir_all(&dest).unwrap();
        // (A lookalike stage, which isn't this move's: it and its file stay.)
        let decoy = dest.join(format!(".olo-stage-{}-0", std::process::id()));
        sfs::create_dir(&decoy).unwrap();
        sfs::write(decoy.join("theirs"), b"theirs").unwrap();
        // (A folder whose child is a socket: a copy makes the folder and the
        // file before it, then can't copy the socket — root or not.)
        let folder = other.join("box");
        sfs::create_dir(&folder).unwrap();
        sfs::write(folder.join("a.txt"), b"a").unwrap();
        let _listener = std::os::unix::net::UnixListener::bind(folder.join("a socket")).unwrap();
        let o = run(Kind::Move, vec![folder.clone()], Some(dest.clone()));
        assert!(o.error.is_some(), "{o:?}");
        assert_eq!(sfs::read(decoy.join("theirs")).unwrap(), b"theirs", "a lookalike stage isn't ours to remove");
        assert_eq!(entries(&dest), [decoy.file_name().unwrap()], "no stage of its own, nothing published");
        assert_eq!(sfs::read(folder.join("a.txt")).unwrap(), b"a", "the source is untouched");
    }

    /// Once a copy is staged, a name taken costs another publish and nothing
    /// else: the source is never renamed again. (The fault: a retry renamed the
    /// source path again, so a folder swapped for a link to one on the
    /// destination's volume moved a different file there, dropped the copy and
    /// reported it as a source that had changed.)
    #[test]
    fn a_retry_publishes_the_stage_never_the_source_again() {
        let Some((disk, shm)) = move_folders("retry-") else { return };
        let (other, dir) = (disk.path(), shm.path());
        let dest = dir.join("dest");
        sfs::create_dir_all(&dest).unwrap();
        // (Two names taken where it is going.)
        for name in ["box", "box 2"] {
            sfs::write(dest.join(name), b"taken").unwrap();
        }
        // (Its own folder, and a decoy of the same name on this volume.)
        sfs::create_dir_all(other.join("x/box")).unwrap();
        sfs::write(other.join("x/box/ours.txt"), b"ours").unwrap();
        let decoy = dir.join("decoy");
        sfs::create_dir_all(decoy.join("box")).unwrap();
        sfs::write(decoy.join("box/theirs.txt"), b"theirs").unwrap();
        let from = other.join("x/box");
        let p = Progress::default();
        let cancel = AtomicBool::new(false);
        let wake = CancelWake::new();
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        let mut mover = Moving::new(&w, &from, &dest);
        for name in ["box", "box 2"] {
            match mover.to(&dest.join(name)) {
                Err(fs::Moved::Nowhere(e)) => assert_eq!(e.raw_os_error(), Some(libc::EEXIST), "{name}: {e}"),
                _ => panic!("{name}: not a name taken"),
            }
        }
        // (A synchroniser swaps the source's folder for a link to one here,
        // holding a folder of the same name.)
        sfs::rename(other.join("x"), other.join("x-moved")).unwrap();
        std::os::unix::fs::symlink(&decoy, other.join("x")).unwrap();
        let out = mover.to(&dest.join("box 3"));
        // (What is published is the copy that was staged, never the file the
        // link points at.)
        assert_eq!(sfs::read(dest.join("box 3/ours.txt")).unwrap(), b"ours");
        assert_eq!(sfs::read(decoy.join("box/theirs.txt")).unwrap(), b"theirs", "the file the link pointed at is untouched");
        assert_eq!(sfs::read(other.join("x-moved/box/ours.txt")).unwrap(), b"ours", "the source is still there");
        match out {
            Err(fs::Moved::There(e)) => assert!(e.to_string().contains("couldn’t all be removed"), "{e}"),
            _ => panic!("not a copy published with its source left"),
        }
        assert_eq!(entries(&dest).len(), 3, "two taken names and the published copy, nothing else");
    }

    /// A name taken costs one more publish, never another copy: three taken
    /// names, one copy — what the status bar counts. (The fault: a 4 GiB move
    /// beside ten taken names copying the whole thing eleven times.)
    #[test]
    fn one_copy_for_three_taken_names() {
        let Some((disk, shm)) = move_folders("copy-once-") else { return };
        let (other, dir) = (disk.path(), shm.path());
        let dest = dir.join("dest");
        sfs::create_dir_all(&dest).unwrap();
        for name in ["big", "big 2", "big 3"] {
            sfs::write(dest.join(name), b"taken").unwrap();
        }
        let size = 1 << 20;
        sfs::write(other.join("big"), vec![7u8; size]).unwrap();
        let (tx, rx) = mpsc::channel();
        let job = start(1, Kind::Move, vec![other.join("big")], Some(dest.clone()), Vec::new(), move |o| tx.send((o, SYNCED_DEVICE.take())).unwrap());
        let (o, synced) = wait_for_worker(Kind::Move, rx);
        assert!(o.error.is_none(), "{o:?}");
        assert_eq!(synced, Some(sfs::metadata(&dest).unwrap().dev()), "the move must flush the destination");
        assert_eq!(o.moved, [(other.join("big"), dest.join("big 4"))]);
        let (done, total) = (job.progress.done_bytes.load(Ordering::Relaxed), job.progress.total_bytes.load(Ordering::Relaxed));
        assert_eq!((done, total), (size as u64, size as u64), "one copy of it, counted once");
        assert_eq!(sfs::read(dest.join("big 4")).unwrap().len(), size);
    }

    /// A Trash move across volumes whose source can't all be let go of keeps its
    /// record, leaves the copy whole at its published path, and says both paths.
    /// (The faults: a record released once the item is in the Trash, so nothing
    /// can put it back — and an error that said "notes is notes".)
    #[test]
    fn a_trash_whose_source_cannot_all_be_removed_keeps_its_record() {
        // (As root a read-only child is removable too, so there is no failure
        // to be had here: said, and passed over.)
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("olo-tracker: root removes from a read-only folder too; this case needs a plain user");
            return;
        }
        let Some((disk, shm)) = move_folders("there-") else { return };
        let (other, dir) = (disk.path(), shm.path());
        let trash = dir.join("Trash");
        sfs::create_dir_all(&trash).unwrap();
        // (A folder in one that can't be written to: it copies, and what is
        // in it can be let go of, but its own name can't be taken out of the
        // folder it is in — which is no part of what is moved, so nothing is
        // changed on it — and the source can't all be let go of.)
        let from = other.join("held/box");
        sfs::create_dir_all(from.join("ro")).unwrap();
        sfs::write(from.join("ro/mine.txt"), b"mine").unwrap();
        sfs::set_permissions(other.join("held"), sfs::Permissions::from_mode(0o555)).unwrap();
        let p = Progress::default();
        let cancel = AtomicBool::new(false);
        let wake = CancelWake::new();
        let w = Worker { p: &p, cancel: &cancel, cancel_wake: &wake };
        let mut mover = Moving::new(&w, &from, &trash);
        let e = fs::move_to_trash_in(&trash, &from, "box", &from, || Ok(()), |_, to| mover.to(to)).unwrap_err();
        let at = trash.join("files/box");
        assert_eq!(sfs::read(at.join("ro/mine.txt")).unwrap(), b"mine", "the copy is whole at its published path");
        let (origin, record) = fs::trash_origin(&at).unwrap();
        assert_eq!(origin, from, "its record says where it came from");
        assert!(record.exists(), "the record stays");
        let said = e.to_string();
        assert!(said.contains(&at.display().to_string()), "the published path: {said}");
        assert!(said.contains(&from.display().to_string()), "the source's path: {said}");
        assert!(from.exists(), "what couldn't be let go of is still there");
        assert_eq!(entries(&trash), ["files", "info"], "no stage of its own is left");
        // (Write access back, and the fixtures go.)
        sfs::set_permissions(other.join("held"), sfs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn hop_stage_dirs_are_exclusive_0700_and_clean_up_readonly_subdirs() {
        let scratch = crate::test_dir::new("hop-");
        let h1 = StageDir::claim(scratch.path()).unwrap();
        let h2 = StageDir::claim(scratch.path()).unwrap();
        assert_ne!(h1.path, h2.path, "concurrent host-to-host hops must never share an outer stage");
        assert_eq!(sfs::metadata(&h1.path).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(sfs::metadata(&h2.path).unwrap().permissions().mode() & 0o777, 0o700);
        let ro = h1.path.join("sub");
        sfs::create_dir(&ro).unwrap();
        sfs::write(ro.join("f.txt"), b"x").unwrap();
        sfs::set_permissions(&ro, sfs::Permissions::from_mode(0o555)).unwrap();
        let p1 = h1.path.clone();
        let p2 = h2.path.clone();
        drop(h1);
        drop(h2);
        assert!(!p1.exists(), "hop stage with 0555 subdir must clean up on drop");
        assert!(!p2.exists());
    }

    #[test]
    fn verify_local_source_manifest_protects_replaced_modified_and_new_descendants() {
        let scratch = crate::test_dir::new("snap-");
        let dir = scratch.path();

        // 1. Single file replaced atomically with same length: manifest refuses deletion.
        let src = dir.join("doc.txt");
        sfs::write(&src, b"v1").unwrap();
        let manifest_file = LocalSourceManifest::capture(&src).unwrap();
        let tmp = dir.join("doc.tmp");
        sfs::write(&tmp, b"v2").unwrap();
        sfs::rename(&tmp, &src).unwrap();
        assert!(manifest_file.remove_verified().is_err(), "replaced single file must not be deleted");
        assert_eq!(sfs::read(&src).unwrap(), b"v2");

        // 2. Directory with a modified descendant: refuses deleting the modified file and keeps dir.
        let folder = dir.join("folder");
        sfs::create_dir_all(folder.join("sub")).unwrap();
        sfs::write(folder.join("sub/a.txt"), b"orig").unwrap();
        let m_mod = LocalSourceManifest::capture(&folder).unwrap();
        sfs::write(folder.join("sub/a.txt"), b"edited-during-transfer").unwrap();
        assert!(m_mod.remove_verified().is_err(), "modified descendant must not be deleted");
        assert_eq!(sfs::read(folder.join("sub/a.txt")).unwrap(), b"edited-during-transfer");

        // 3. Directory with a newly added descendant after manifest capture: non-recursive
        //    rmdir refuses ENOTEMPTY and leaves the new file completely intact!
        let folder2 = dir.join("folder2");
        sfs::create_dir_all(folder2.join("sub")).unwrap();
        sfs::write(folder2.join("sub/old.txt"), b"old").unwrap();
        let m_new = LocalSourceManifest::capture(&folder2).unwrap();
        sfs::write(folder2.join("sub/brand-new.txt"), b"precious-new").unwrap();
        let err = m_new.remove_verified().unwrap_err();
        assert!(err.to_string().contains("New files appeared"), "{err}");
        assert_eq!(sfs::read(folder2.join("sub/brand-new.txt")).unwrap(), b"precious-new");

        // 4. Unchanged directory removes cleanly leaf-by-leaf + bottom-up rmdir.
        let folder3 = dir.join("folder3");
        sfs::create_dir_all(folder3.join("sub")).unwrap();
        sfs::write(folder3.join("sub/ok.txt"), b"ok").unwrap();
        let m_ok = LocalSourceManifest::capture(&folder3).unwrap();
        m_ok.remove_verified().unwrap();
        assert!(!folder3.exists());

        // 5. Same-fs no-replace rename refuses clobbering an existing file or broken symlink.
        let s1 = dir.join("m1.txt");
        let d1 = dir.join("m2.txt");
        sfs::write(&s1, b"src").unwrap();
        std::os::unix::fs::symlink(dir.join("nowhere"), &d1).unwrap();
        assert_eq!(fs::rename_new(&s1, &d1).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert!(s1.exists());
    }
}
