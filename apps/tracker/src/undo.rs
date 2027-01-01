//! Edit ▸ Undo and Redo for Tracker’s file operations.
//!
//! The history belongs to all Tracker windows. Each step records the
//! objects actually placed. Undo runs the inverse as a file job, and its
//! completed work becomes the next Redo. A conflict or Stop leaves an
//! unfinished step. A missing or replaced object leaves the history.

mod descendants;
mod identity;

pub use descendants::{Tracked, Transfer, done};

pub use identity::{Identity, LocalProof, RenameMatch, source_error};

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use crate::ops::{Kind, Outcome, Targets};

#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    path: PathBuf,
    identity: Identity,
    // The parent folder may have moved. Undo still uses the original path.
    location: Option<PathBuf>,
}

impl Item {
    fn new(path: PathBuf, identity: Identity) -> Self {
        Self { path, identity, location: None }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    /// The source as it was before the move and the actual published item.
    Moved {
        items: Vec<(Item, Item)>,
        /// Only a single Rename can ask for permission. Two renames can
        /// have identical paths and identities but are separate steps.
        rename: Option<u64>,
    },
    /// The Trash receipt still checks the item and its record together.
    Trashed(Vec<(olo_files::trash::Receipt, Identity)>),
    Restored(Vec<Item>),
    Made(Vec<Item>),
    Placed(crate::desktop::Placed),
}

fn rename_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl Change {
    pub fn renamed(old: PathBuf, new: PathBuf, previous: Identity, current: Identity) -> Self {
        Self::Moved { items: vec![(Item::new(old, previous), Item::new(new, current))], rename: Some(rename_id()) }
    }

    pub(super) fn rename_id(&self) -> Option<u64> {
        match self {
            Self::Moved { rename, .. } => *rename,
            _ => None,
        }
    }

    pub(super) fn asks_about(&self, from: &Path, to: &Path) -> bool {
        matches!(self, Self::Moved { items, rename: Some(_) }
            if matches!(items.as_slice(), [(old, new)] if new.path.as_os_str() == from.as_os_str() && old.path.as_os_str() == to.as_os_str()))
    }

    pub fn made(paths: Vec<PathBuf>, identities: Vec<Identity>) -> Self {
        let identified = identities.len() == paths.len();
        let mut keys = identities.into_iter();
        Self::Made(paths.into_iter().map(|path| Item::new(path, if identified { keys.next().unwrap() } else { Identity::Unverified })).collect())
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Self::Moved { items, .. } => items.is_empty(),
            Self::Trashed(v) => v.is_empty(),
            Self::Restored(v) | Self::Made(v) => v.is_empty(),
            Self::Placed(v) => v.is_empty(),
        }
    }

    /// The job that takes this step back. Placing icons needs no job.
    pub fn inverse(&self) -> Option<(Kind, Vec<PathBuf>, Targets)> {
        Some(match self {
            Self::Moved { items: pairs, rename } => {
                if rename.is_some()
                    && let [(old, new)] = pairs.as_slice()
                {
                    let targets = Targets::UndoRename { to: old.path.clone(), identity: new.identity.clone(), approval: None };
                    return Some((Kind::PutBack, vec![new.path.clone()], targets));
                }
                let paths = pairs.iter().map(|(before, _)| before.path.clone()).collect();
                let (sources, identities) = pairs.iter().map(|(_, to)| (to.path.clone(), to.identity.clone())).unzip();
                (Kind::PutBack, sources, Targets::Undo { paths, identities })
            }
            Self::Trashed(items) => (Kind::Restore, items.iter().map(|(r, _)| r.at.clone()).collect(), Targets::Trashed(items.iter().map(|(r, _)| r.clone()).collect())),
            Self::Restored(items) | Self::Made(items) => {
                let (sources, identities) = items.iter().map(|item| (item.path.clone(), item.identity.clone())).unzip();
                (Kind::Trash, sources, Targets::Undo { paths: Vec::new(), identities })
            }
            Self::Placed(_) => return None,
        })
    }

    /// The worker stops at the first failure. Keep that item for a
    /// retry unless the worker established it can no longer be undone.
    /// Unattempted items always stay, even after cancellation.
    fn left_after(self, outcome: &Outcome) -> Self {
        let n = outcome.moved.len();
        let skip = n + usize::from(outcome.stale_source);
        match self {
            Self::Moved { items, rename } => Self::Moved { items: items.into_iter().skip(skip).collect(), rename },
            Self::Trashed(v) => Self::Trashed(v.into_iter().skip(n + usize::from(outcome.stale_trash)).collect()),
            Self::Restored(v) => Self::Restored(v.into_iter().skip(skip).collect()),
            Self::Made(v) => Self::Made(v.into_iter().skip(skip).collect()),
            Self::Placed(_) => unreachable!("placing icons has no file job"),
        }
    }

    /// What Edit ▸ Undo says after the action name.
    pub fn what(&self) -> String {
        let leaf = |p: &Path| olo_kit::tr!("“{}”", crate::fs::leaf_name(p));
        let many = |n: usize| format!("({})", olo_kit::words::count(n as u64, "1 item", "{n} items"));
        match self {
            Self::Moved { items, .. } => match items.as_slice() {
                [(_, to)] => leaf(&to.path),
                more => many(more.len()),
            },
            Self::Trashed(items) => match items.as_slice() {
                [(one, _)] => leaf(&one.origin),
                more => many(more.len()),
            },
            Self::Restored(items) | Self::Made(items) => match items.as_slice() {
                [one] => leaf(&one.path),
                more => many(more.len()),
            },
            Self::Placed(_) => String::new(),
        }
    }

    /// Icons' places the other way round.
    pub fn swapped(moved: &crate::desktop::Placed) -> Change {
        Self::Placed(moved.iter().map(|(k, before, after)| (k.clone(), *after, *before)).collect())
    }

    /// Keep the worker’s observations. Reopening a pathname here could
    /// identify a replacement that arrived before the job was reported.
    pub fn of(kind: Kind, outcome: &Outcome) -> Option<Change> {
        let count = outcome.moved.len();
        let after = |i, to: &PathBuf| Item::new(to.clone(), recorded(&outcome.identities, count, i));
        let before = |i| recorded(&outcome.previous, count, i);
        let change = match kind {
            Kind::Move | Kind::PutBack => Self::Moved { items: outcome.moved.iter().enumerate().map(|(i, (from, to))| (Item::new(from.clone(), before(i)), after(i, to))).collect(), rename: None },
            Kind::Trash | Kind::RequestedTrash => Self::Trashed(outcome.trashed.iter().enumerate().map(|(i, r)| (r.clone(), before(i))).collect()),
            Kind::Restore => Self::Restored(outcome.moved.iter().enumerate().map(|(i, (_, to))| after(i, to)).collect()),
            Kind::Copy | Kind::Duplicate | Kind::Compress(_) | Kind::Extract => Self::made(outcome.created.clone(), outcome.identities.clone()),
            Kind::EmptyTrash | Kind::Delete => return None,
        };
        (!change.is_empty()).then_some(change)
    }
}

/// Record which Trash moves this emptying can retire. Both stacks can
/// contain receipts, and another move can reuse a slot while this job runs.
pub fn emptying(history: &mut History<Change>) -> Targets {
    let mut before = crate::ops::TrashReceipts::new();
    history.retain(|change| {
        if let Change::Trashed(items) = change {
            for (receipt, _) in items {
                before.entry(receipt.at.clone()).or_default().push(receipt.clone());
            }
        }
        true
    });
    Targets::Emptying(before)
}

/// Keep every untried receipt. The worker reports a completed removal
/// even if the next item failed or the user pressed Stop.
pub fn emptied(history: &mut History<Change>, outcome: &Outcome) {
    if outcome.emptied.is_empty() && outcome.returned_trash.is_empty() {
        return;
    }
    let mut folders = Vec::new();
    history.retain_mut(|change| {
        let Change::Trashed(items) = change else { return true };
        items.retain_mut(|(receipt, previous)| {
            if outcome.emptied.get(&receipt.at).is_some_and(|gone| gone.contains(receipt)) {
                return false;
            }
            if let Some((original, returned)) = outcome.returned_trash.get(&receipt.at)
                && *original == *receipt
            {
                if previous.local_folder() && original.at != returned.at {
                    folders.push((original.at.as_path(), returned.at.as_path()));
                }
                *receipt = returned.clone();
            }
            true
        });
        !items.is_empty()
    });
    // A later restore across filesystems looks up a known child at
    // the returned folder's slot. Its identity stays unchanged here.
    descendants::follow(history, folders.into_iter(), &[]);
}

// A missing observation must never shift the next item's identity onto this one.
fn recorded(identities: &[Identity], total: usize, i: usize) -> Identity {
    if identities.len() == total { identities.get(i).cloned().unwrap_or(Identity::Unverified) } else { Identity::Unverified }
}

/// A round trip across filesystems produces a new inode. A rename on
/// a drive without birth times produces a new change time. Update only
/// references to the proven predecessor at its exact original path.
fn returned(history: &mut History<Change>, step: &Change, outcome: &Outcome) {
    if outcome.identities.len() != outcome.moved.len() {
        return;
    }
    let mut changed = HashMap::new();
    for (i, ((source, destination), after)) in outcome.moved.iter().zip(&outcome.identities).enumerate() {
        let old = match step {
            Change::Moved { items, .. } => {
                let Some((old, new)) = items.get(i) else { break };
                if new.path != *source || old.path != *destination {
                    continue;
                }
                &old.identity
            }
            Change::Trashed(items) => {
                let Some((receipt, old)) = items.get(i) else { break };
                if receipt.at != *source || receipt.origin != *destination {
                    continue;
                }
                old
            }
            _ => return,
        };
        if old != after && *old != Identity::Unverified && *after != Identity::Unverified {
            changed.insert(destination.as_path(), (old, after));
        }
    }
    if changed.is_empty() {
        return;
    }
    let update = |path: &Path, key: &mut Identity| {
        if let Some(&(before, after)) = changed.get(path)
            && *key == *before
        {
            *key = after.clone();
        }
    };
    // A child can return while its parent is still away. Match its
    // current location and key, keeping its original Undo target.
    let live = |item: &mut Item| update(item.location.as_deref().unwrap_or(&item.path), &mut item.identity);
    history.retain_mut(|change| {
        match change {
            Change::Moved { items: pairs, .. } => {
                for (before, after) in pairs {
                    update(&before.path, &mut before.identity);
                    live(after);
                }
            }
            Change::Trashed(items) => {
                for (receipt, prior) in items {
                    update(&receipt.origin, prior);
                }
            }
            Change::Made(items) | Change::Restored(items) => {
                for item in items {
                    live(item);
                }
            }
            Change::Placed(_) => {}
        }
        true
    });
}

/// Keep the untouched tail on the original stack and put only what the
/// worker completed on the other one.
pub fn finish(history: &mut History<Change>, undoing: Option<Change>, purpose: Purpose, name: String, kind: Kind, outcome: &Outcome) {
    let rename = undoing.as_ref().and_then(Change::rename_id).is_some();
    // Consent to rename this item cannot identify anything in an older
    // step, including an item that another Undo would move to the Trash.
    if !outcome.rename_uncertain {
        descendants::moved(history, outcome);
    }
    if let Some(step) = undoing {
        if !outcome.rename_uncertain {
            returned(history, &step, outcome);
        }
        let left = step.left_after(outcome);
        if !left.is_empty() {
            history.put_back(purpose, name.clone(), left);
        }
    }
    if let Some(mut change) = Change::of(kind, outcome) {
        if rename && let Change::Moved { rename, .. } = &mut change {
            *rename = Some(rename_id());
        }
        history.record(purpose, name, change);
    }
}

pub use olo_kit::undo::{History, Purpose};

/// What a job of `kind` is called as a step.
pub fn name_of(kind: Kind) -> &'static str {
    match kind {
        Kind::Copy => "Copy",
        Kind::Move => "Move",
        Kind::Duplicate => "Duplicate",
        Kind::Trash | Kind::RequestedTrash => "Move to Trash",
        Kind::Restore => "Restore",
        Kind::EmptyTrash => "Empty Trash",
        Kind::Delete => "Delete",
        Kind::PutBack => "Move",
        Kind::Compress(_) => "Compress",
        Kind::Extract => "Extract",
    }
}

#[cfg(test)]
pub(crate) use tests::{edited_rename, private_trash};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops;
    use std::{fs as sfs, path::Path, sync::mpsc};

    fn run(kind: Kind, sources: Vec<PathBuf>, dest: Option<PathBuf>, targets: impl Into<Targets>) -> Outcome {
        let (tx, rx) = mpsc::channel();
        ops::start(1, kind, sources, dest, targets, move |o| tx.send(o).unwrap());
        rx.recv_timeout(std::time::Duration::from_secs(75)).expect("Tracker's file job did not finish")
    }

    /// Undo or redo the top step as the app does: its inverse run, what
    /// that did recorded for the other list.
    fn turn(h: &mut History<Change>, redo: bool) -> Outcome {
        let step = if redo { h.take_redo() } else { h.take_undo() }.expect("a step");
        let (kind, sources, targets) = step.change.inverse().expect("a job");
        let o = run(kind, sources, None, targets);
        let purpose = if redo { Purpose::Redo } else { Purpose::Undo };
        finish(h, Some(step.change), purpose, step.name, kind, &o);
        o
    }

    /// An Undo that is refused — something else has the item's old name
    /// now — keeps its step: once the name is free the same Undo puts the
    /// item back, and an older step is never taken back in its place. (The
    /// refused step went without a word, and the next ⌘Z moved twenty files
    /// of an older move instead: QA 020.)
    #[test]
    fn a_refused_undo_keeps_its_step() {
        let scratch = crate::test_dir::new("refused-");
        let d = scratch.path();
        for sub in ["a", "b"] {
            sfs::create_dir_all(d.join(sub)).unwrap();
        }
        sfs::write(d.join("a/old.txt"), "old").unwrap();
        sfs::write(d.join("a/notes.txt"), "notes").unwrap();
        let mut h = History::default();
        for name in ["old.txt", "notes.txt"] {
            let o = run(Kind::Move, vec![d.join("a").join(name)], Some(d.join("b")), Vec::new());
            h.done(name_of(Kind::Move), Change::of(Kind::Move, &o).unwrap());
        }
        // (Something new where notes.txt was: its Undo is refused.)
        sfs::write(d.join("a/notes.txt"), "newer").unwrap();

        assert!(turn(&mut h, false).error.is_some(), "refused: nothing is replaced");
        assert_eq!(h.next_undo().map(|s| s.change.what()).as_deref(), Some("“notes.txt”"), "the same step is still the next, and named");
        assert!(d.join("b/old.txt").exists(), "the older move is untouched");
        // (The name freed: the same Undo puts it back.)
        sfs::remove_file(d.join("a/notes.txt")).unwrap();
        assert!(turn(&mut h, false).error.is_none());
        assert_eq!(sfs::read_to_string(d.join("a/notes.txt")).unwrap(), "notes");
        assert_eq!(h.next_undo().map(|s| s.change.what()).as_deref(), Some("“old.txt”"), "then the older one");
    }

    /// A move of many files undone puts each back where it was, and redone
    /// moves them again, as often as wanted; the menu names it.
    #[test]
    fn a_move_goes_back_and_forth() {
        let scratch = crate::test_dir::new("move-");
        let d = scratch.path();
        sfs::create_dir_all(d.join("a")).unwrap();
        sfs::create_dir_all(d.join("b")).unwrap();
        for n in ["x.txt", "y.txt"] {
            sfs::write(d.join("a").join(n), n).unwrap();
        }
        let mut h = History::default();
        assert_eq!((h.undo_label(), h.can_undo()), ("Undo".into(), false));
        let o = run(Kind::Move, vec![d.join("a/x.txt"), d.join("a/y.txt")], Some(d.join("b")), Vec::new());
        h.done(name_of(Kind::Move), Change::of(Kind::Move, &o).unwrap());
        assert_eq!(h.undo_label(), "Undo Move");
        for _ in 0..2 {
            let o = turn(&mut h, false);
            assert!(o.error.is_none(), "{o:?}");
            assert!(d.join("a/x.txt").exists() && d.join("a/y.txt").exists() && !d.join("b/x.txt").exists());
            assert_eq!(h.redo_label(), "Redo Move");
            assert!(!h.can_undo());
            let o = turn(&mut h, true);
            assert!(o.error.is_none(), "{o:?}");
            assert!(d.join("b/x.txt").exists() && d.join("b/y.txt").exists() && !d.join("a/x.txt").exists());
        }
    }

    /// Start from the evidence a drive without birth times supplies.
    /// Wait only if the file system put both writes on the same tick.
    pub(crate) fn edited_rename(path: &Path) -> Identity {
        use std::{os::unix::fs::MetadataExt, time::Instant};

        sfs::write(path, "first").unwrap();
        let old = sfs::symlink_metadata(path).unwrap();
        let until = Instant::now() + std::time::Duration::from_secs(5);
        loop {
            sfs::write(path, "edited").unwrap();
            let now = sfs::symlink_metadata(path).unwrap();
            if (old.ctime(), old.ctime_nsec()) != (now.ctime(), now.ctime_nsec()) {
                return Identity::changed_only(&old);
            }
            assert!(Instant::now() < until, "waiting for the edit to change ctime");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// A rename undone is the old name back; not over something that has
    /// taken it meanwhile, and not of something gone: said, and nothing
    /// touched.
    #[test]
    fn a_rename_undone_or_said_why_not() {
        let scratch = crate::test_dir::new("rename-");
        let d = scratch.path();
        sfs::write(d.join("new.txt"), "it").unwrap();
        let mut h = History::default();
        let here = Identity::at(&d.join("new.txt"));
        h.done("Rename", Change::renamed(d.join("old.txt"), d.join("new.txt"), here.clone(), here));
        let o = turn(&mut h, false);
        assert!(o.error.is_none(), "{o:?}");
        assert_eq!(sfs::read_to_string(d.join("old.txt")).unwrap(), "it");
        // Redone, then something else takes the old name: Undo says so.
        turn(&mut h, true);
        sfs::write(d.join("old.txt"), "another").unwrap();
        let o = turn(&mut h, false);
        assert!(o.error.as_deref().is_some_and(|e| e.contains("something else is called “old.txt”")), "{o:?}");
        assert_eq!(sfs::read_to_string(d.join("old.txt")).unwrap(), "another");
        assert_eq!(sfs::read_to_string(d.join("new.txt")).unwrap(), "it");
        // Gone: said too.
        let here = Identity::at(&d.join("new.txt"));
        h.done("Rename", Change::renamed(d.join("a"), d.join("gone"), here.clone(), here));
        let o = turn(&mut h, false);
        assert!(o.error.as_deref().is_some_and(|e| e.contains("isn’t there any more")), "{o:?}");
    }

    // Run each case in its own process so no other worker shares its Trash.
    pub(crate) fn private_trash(test: impl FnOnce(&Path)) {
        let mut folder = None;
        if olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            let root = folder.insert(crate::test_dir::new("undo-trash-")).path();
            child.env_clear().current_dir(root).env("HOME", root).env("TMPDIR", root).env("XDG_RUNTIME_DIR", root).env("XDG_DATA_HOME", root.join("data")).env("OLO_LANGUAGE", "en");
        })
        .is_some()
        {
            return;
        }
        let root = std::env::current_dir().unwrap();
        assert_eq!(crate::fs::trash_dir(), root.join("data/Trash"));
        sfs::create_dir(root.join("data")).unwrap();
        test(&root);
    }

    #[test]
    fn undo_and_redo_ask_again_after_cancel_and_leave_newer_actions_alone() {
        use crate::{HostedFolders, Hub, Notifier, ToHub};
        use olo_kit::lint;

        private_trash(|root| {
            olo_folder_view::set_holder(crate::holder::Tracker { hosted: false });
            let (tx, rx) = mpsc::channel();
            let end = lint::program_that_ends(move |app| {
                olo_kit::message_handler(app, move |message, _| {
                    if matches!(message.downcast_ref::<ToHub>(), Some(ToHub::JobDone(..) | ToHub::RenameWarningClosed(_) | ToHub::Asked(crate::FolderAsk::Closed(_)))) {
                        tx.send(message).unwrap();
                    }
                });
            });
            let hold = olo_kit::expect_window();
            let mut hub = Hub::new(Default::default(), None, Notifier::unconnected());
            let origin = hub.new_folder_window(root.to_owned(), hub.default_view, (560, 380), None, None, |_| {});
            let folder = hub.folder(origin).unwrap().clone();
            lint::settle(&folder);
            let deliver = |hub: &mut Hub| hub.message(rx.recv_timeout(lint::DRAWN_GUARD).expect("the rename worker or its answer"));
            let enabled = || olo_folder_view::undo_names().map(|(_, enabled)| enabled);

            for (i, (redo, intervening)) in [(false, false), (true, false), (false, true), (true, true)].into_iter().enumerate() {
                hub.history = History::default();
                let old = root.join(format!("draft {i}"));
                let new = root.join(format!("notes {i}"));
                let id = edited_rename(&new);
                if !redo {
                    hub.done("New", Change::made(vec![old.clone()], vec![id.clone()]));
                }
                let purpose = if redo { Purpose::Undo } else { Purpose::Do };
                hub.history.record(purpose, "Rename", Change::renamed(old.clone(), new.clone(), id.clone(), id));

                // Return cancels the first question. The next request
                // must check the item and ask all over again.
                for approve in [false, true] {
                    hub.undo_redo(redo, Some(origin));
                    deliver(&mut hub);
                    let alert = hub.rename_alert.clone().expect("a fresh rename question");
                    assert_eq!(enabled(), [false, false]);
                    hub.undo_redo(!redo, Some(origin));
                    assert!(!HostedFolders::busy(), "a worker stayed busy while waiting for a button");
                    if approve && intervening {
                        let other = root.join(format!("later {i}"));
                        sfs::write(&other, "another action").unwrap();
                        hub.done("New", Change::made(vec![other.clone()], vec![Identity::at(&other)]));
                    }
                    if approve {
                        let at = lint::drawn(&alert, |cx| {
                            cx.agent_nodes().into_iter().find(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_str() == "Rename Anyway")).unwrap().bounds.center()
                        });
                        for down in [true, false] {
                            lint::drawn(&alert, move |cx| cx.headless_button(at, olo_kit::MouseButton::Left, down)).recv_timeout(lint::DRAWN_GUARD).unwrap();
                        }
                    } else {
                        lint::drawn(&alert, |cx| cx.headless_key("enter")).recv_timeout(lint::DRAWN_GUARD).unwrap();
                    }
                    deliver(&mut hub);
                    if !approve {
                        assert_eq!(enabled(), [!redo, redo]);
                        assert_eq!(sfs::read(&new).unwrap(), b"edited");
                        assert!(!old.exists());
                    }
                }
                if intervening {
                    assert_eq!(enabled(), [true, false]);
                    assert!(!HostedFolders::busy());
                    assert_eq!(hub.history.take_undo().unwrap().name, "New");
                    assert_eq!(hub.history.next_undo().map(|s| s.name.as_str()), (!redo).then_some("Rename"));
                    assert_eq!(sfs::read(new).unwrap(), b"edited");
                    assert!(!old.exists());
                } else {
                    deliver(&mut hub);
                    assert_eq!(sfs::read(&old).unwrap(), b"edited");
                    assert!(!new.exists());
                    assert_eq!(enabled(), [true, !redo]);
                    if !redo {
                        // The earlier New cannot adopt the approved
                        // file as its own or take it to the Trash.
                        let refused = turn(&mut hub.history.clone(), false);
                        assert!(refused.stale_source && refused.moved.is_empty());
                        assert_eq!(sfs::read(&old).unwrap(), b"edited");
                    }
                    hub.undo_redo(!redo, Some(origin));
                    deliver(&mut hub);
                    assert_eq!(sfs::read(new).unwrap(), b"edited");
                    assert!(!old.exists());
                }
            }
            // Close either kind of origin with its Undo question in
            // front or queued behind another rename warning.
            for (i, (desktop, queued)) in [(false, false), (true, false), (false, true), (true, true)].into_iter().enumerate() {
                hub.history = History::default();
                let (owner, close): (u64, Box<dyn FnOnce()>) = if desktop {
                    let id = hub.take_id();
                    let window = olo_kit::open_window(olo_kit::WindowOptions::new("Desktop", 1280., 800.), move |cx| crate::desktop::Desktop::new(id, vec![], cx));
                    window.messenger().send(crate::desktop::first_listing());
                    lint::settle(&window);
                    hub.windows.push(crate::Shown { id, win: crate::Win::Desktop(window.clone()), path: None });
                    (id, Box::new(move || window.close()))
                } else {
                    let id = hub.new_folder_window(root.to_owned(), hub.default_view, (560, 380), None, None, |_| {});
                    let window = hub.folder(id).unwrap().clone();
                    lint::settle(&window);
                    (id, Box::new(move || window.close()))
                };

                let unrelated = |hub: &mut Hub, name: &str| hub.rename_warning(None, None, &root.join(name), name, None, "That name is already in the destination folder.");
                if queued {
                    unrelated(&mut hub, "First");
                }
                let (old, new) = (root.join(format!("closed {i}")), root.join(format!("kept {i}")));
                let id = edited_rename(&new);
                hub.done("Rename", Change::renamed(old.clone(), new.clone(), id.clone(), id));
                hub.undo_redo(false, Some(owner));
                deliver(&mut hub);
                let first = hub.rename_alert.as_ref().unwrap().id();
                unrelated(&mut hub, "Second");
                unrelated(&mut hub, "Third");
                assert_eq!(enabled(), [false, false]);
                close();
                deliver(&mut hub);
                if !queued {
                    deliver(&mut hub);
                }
                assert_eq!(enabled(), [true, false]);
                assert!(!HostedFolders::busy());
                assert!(folder.is_open());
                assert_eq!(hub.rename_alert.as_ref().unwrap().id() == first, queued);
                for name in ["First", "Second", "Third"].into_iter().skip(usize::from(!queued)) {
                    let alert = hub.rename_alert.clone().unwrap();
                    assert!(lint::drawn(&alert, move |cx| cx.agent_nodes().iter().any(|n| n.name.as_ref().is_some_and(|s| s.contains(name)))));
                    alert.close();
                    deliver(&mut hub);
                }
                assert!(hub.rename_alert.is_none());
                assert_eq!(enabled(), [true, false]);
                assert_eq!(sfs::read(new).unwrap(), b"edited");
                assert!(!old.exists());
            }
            folder.close();
            drop(hold);
            end.recv_timeout(lint::DRAWN_GUARD).expect("Tracker did not exit");
        });
    }

    #[test]
    fn the_next_undo_waits_for_a_file_inverse_and_empty_trash() {
        use crate::{FolderAsk, Hub, Notifier, ToHub, to_hub};
        use olo_kit::lint;

        private_trash(|root| {
            // Deliver JobDone only after checking the commands that arrived
            // before it and the ones posted while the result was waiting.
            struct Barrier;
            let (send, read) = mpsc::channel();
            let ended = lint::program_that_ends(move |app| {
                olo_kit::message_handler(app, move |message, _| {
                    if message.is::<Barrier>() || matches!(message.downcast_ref::<ToHub>(), Some(ToHub::JobDone(..) | ToHub::Asked(FolderAsk::UndoRedo(..)))) {
                        send.send(message).unwrap();
                    }
                });
            });
            let hold = olo_kit::expect_window();
            let mut hub = Hub::new(Default::default(), None, Notifier::unconnected());
            let menu = || olo_folder_view::undo_names().map(|(_, enabled)| enabled);
            let receive = || read.recv_timeout(lint::DRAWN_GUARD).expect("a Tracker message");
            let queued = |redo| Box::new(ToHub::Asked(FolderAsk::UndoRedo(redo, Some(2))));
            let finish = |hub: &mut Hub| {
                let answer = receive();
                assert!(matches!(answer.downcast_ref::<ToHub>(), Some(ToHub::JobDone(..))));
                assert_eq!(menu(), [false, false]);
                for redo in [false, true] {
                    hub.message(queued(redo));
                    to_hub(FolderAsk::UndoRedo(redo, Some(1)));
                }
                assert_eq!(crate::jobs().len(), 1);
                olo_kit::proxy().send(Barrier);
                assert!(receive().is::<Barrier>());
                hub.message(answer);
            };

            let (a, b, c) = (root.join("draft"), root.join("review"), root.join("final"));
            sfs::write(&a, "notes").unwrap();
            for (from, to) in [(&a, &b), (&b, &c)] {
                let previous = Identity::at(from);
                sfs::rename(from, to).unwrap();
                hub.done("Rename", Change::renamed(from.clone(), to.clone(), previous, Identity::at(to)));
            }
            assert_eq!(menu(), [true, false]);
            hub.message(queued(false));
            finish(&mut hub);
            assert_eq!(menu(), [true, true]);
            assert!(b.exists());

            let other = root.join("other");
            sfs::write(&other, "old").unwrap();
            let slot = olo_files::trash::move_to_trash(&other).unwrap();
            hub.start_job(Kind::EmptyTrash, vec![], None, None);
            finish(&mut hub);
            assert!(!slot.exists());
            assert_eq!(menu(), [true, true]);

            hub.message(queued(true));
            finish(&mut hub);
            assert_eq!(sfs::read(&c).unwrap(), b"notes");
            assert_eq!(menu(), [true, false]);

            // An ordinary file job leaves the current history available.
            hub.start_job(Kind::Duplicate, vec![c], None, None);
            let answer = receive();
            assert_eq!(menu(), [true, false]);
            hub.message(answer);
            drop(hold);
            ended.recv_timeout(lint::DRAWN_GUARD).expect("Tracker did not exit");
        });
    }

    fn trash_notes(root: &Path, replace: impl FnOnce(&Path, &Path, &Path)) {
        let original = root.join("notes");
        sfs::write(&original, "first").unwrap();
        let mut history = History::default();
        let o = run(Kind::Trash, vec![original.clone()], None, vec![]);
        assert!(o.error.is_none(), "{o:?}");
        history.done(name_of(Kind::Trash), Change::of(Kind::Trash, &o).unwrap());
        let slot = &o.moved[0].1;
        let (_, record) = crate::fs::trash_origin(slot).unwrap();
        replace(&original, slot, &record);
        let before = (sfs::read(slot).unwrap(), sfs::read(&record).unwrap());
        let o = turn(&mut history, false);
        assert!(o.error.as_deref().is_some_and(|e| e.contains("isn’t in the Trash any more")), "Undo took a replacement: {o:?}");
        assert!(!original.exists() && !history.can_redo() && !history.can_undo());
        assert_eq!((sfs::read(slot).unwrap(), sfs::read(record).unwrap()), before);
    }

    #[test]
    fn a_stopped_emptying_keeps_the_ninth_receipt_and_a_reused_slot() {
        private_trash(|root| {
            let originals: Vec<_> = (1..=9).map(|i| root.join(i.to_string())).collect();
            for path in &originals {
                sfs::write(path, "original").unwrap();
            }
            let mut history = History::default();
            let moved = run(Kind::Trash, originals.clone(), None, vec![]);
            assert_eq!(moved.trashed.len(), 9);
            history.done("Trash", Change::of(Kind::Trash, &moved).unwrap());
            let Targets::Emptying(before) = emptying(&mut history) else { panic!() };
            // Free eight slots in the private Trash without emptying it.
            let mut stopped = Outcome { cancelled: true, ..Default::default() };
            for receipt in &moved.trashed[..8] {
                olo_files::trash::put_back(&receipt.at).unwrap();
                stopped.removed_from_trash(&receipt.at, &before);
            }
            let mut first = history.clone();
            emptied(&mut first, &stopped);
            assert_eq!(first.next_undo().unwrap().change.what(), "“9”");

            // Another move finishes before the hub receives the Stop result.
            sfs::write(&originals[0], "later").unwrap();
            let later = run(Kind::Trash, vec![originals[0].clone()], None, vec![]);
            assert_eq!(later.trashed[0].at, moved.trashed[0].at);
            history.done("Trash", Change::of(Kind::Trash, &later).unwrap());
            emptied(&mut history, &stopped);
            assert!(turn(&mut history, false).error.is_none());
            assert_eq!(sfs::read(&originals[0]).unwrap(), b"later");
            assert!(turn(&mut history, false).error.is_none());
            assert_eq!(sfs::read(&originals[8]).unwrap(), b"original");
            assert!(!history.can_undo());
        });
    }

    #[test]
    fn trash_undo_leaves_a_later_file_of_the_same_name() {
        private_trash(|root| {
            trash_notes(root, |original, slot, _| {
                assert_eq!(olo_files::trash::put_back(slot).unwrap(), original);
                sfs::rename(original, root.join("saved")).unwrap();
                sfs::write(original, "second").unwrap();
                assert_eq!(olo_files::trash::move_to_trash(original).unwrap(), slot);
            });
            assert_eq!(sfs::read(root.join("saved")).unwrap(), b"first");
        });
    }

    #[test]
    fn trash_undo_refuses_a_new_record_even_with_the_same_words() {
        private_trash(|root| {
            trash_notes(root, |_, _, record| {
                let replacement = root.join("new.trashinfo");
                sfs::copy(record, &replacement).unwrap();
                sfs::rename(replacement, record).unwrap();
            });
        });
    }

    #[test]
    fn trash_undo_refuses_a_new_file_under_the_old_record() {
        private_trash(|root| {
            trash_notes(root, |_, slot, _| {
                let replacement = root.join("new");
                sfs::write(&replacement, "other").unwrap();
                sfs::rename(replacement, slot).unwrap();
            });
        });
    }

    #[test]
    fn trash_undo_never_creates_a_folder_named_by_an_edited_record() {
        private_trash(|root| {
            trash_notes(root, |_, _, record| {
                sfs::write(record, format!("[Trash Info]\nPath={}/elsewhere/notes\n", root.display())).unwrap();
            });
            assert!(!root.join("elsewhere").exists());
        });
    }

    #[test]
    fn trash_undo_keeps_an_untried_link_and_redo_remembers_its_new_slot() {
        private_trash(|root| {
            let (file, link) = (root.join("notes"), root.join("link"));
            sfs::write(&file, "first").unwrap();
            std::os::unix::fs::symlink("notes", &link).unwrap();
            let mut h = History::default();
            let o = run(Kind::RequestedTrash, vec![file.clone(), link.clone()], None, vec![]);
            assert!(o.error.is_none(), "{o:?}");
            h.done(name_of(Kind::RequestedTrash), Change::of(Kind::RequestedTrash, &o).unwrap());
            let (slot, link_slot) = (&o.moved[0].1, &o.moved[1].1);
            olo_files::trash::put_back(slot).unwrap();
            assert!(turn(&mut h, false).error.is_some());
            assert_eq!(h.next_undo().unwrap().change.what(), "“link”");
            let claim = crate::fs::claim(link_slot).unwrap();
            assert!(turn(&mut h, false).error.is_some());
            drop(claim);
            assert!(turn(&mut h, false).error.is_none());
            assert_eq!(sfs::read_link(&link).unwrap(), Path::new("notes"));
            sfs::write(link_slot, "taken").unwrap();
            assert!(turn(&mut h, true).error.is_none());
            assert!(turn(&mut h, false).error.is_none());
            assert_eq!(sfs::read_link(link).unwrap(), Path::new("notes"));
            assert_eq!(sfs::read(link_slot).unwrap(), b"taken");
        });
    }

    #[test]
    fn undo_keeps_the_completed_move_for_redo_and_the_untried_tail_for_undo() {
        let scratch = crate::test_dir::new("undo-move-");
        let root = scratch.path();
        let into = root.join("into");
        sfs::create_dir(&into).unwrap();
        let sources = ["a", "b", "c"].map(|name| {
            let path = root.join(name);
            sfs::write(&path, name).unwrap();
            path
        });
        let moved = run(Kind::Move, sources.to_vec(), Some(into.clone()), vec![]);
        assert!(moved.error.is_none(), "{moved:?}");
        // The replacement can arrive before the hub receives the outcome.
        let saved = root.join("original-b");
        sfs::rename(into.join("b"), &saved).unwrap();
        sfs::write(into.join("b"), "replacement").unwrap();
        let mut h = History::default();
        h.done("Move", Change::of(Kind::Move, &moved).unwrap());
        let refused = turn(&mut h, false);
        assert!(refused.error.is_some(), "{refused:?}");
        assert_eq!(sfs::read(&sources[0]).unwrap(), b"a");
        assert!(!sources[1].exists() && !sources[2].exists());
        assert_eq!(h.next_redo().unwrap().change.what(), "“a”");
        assert_eq!(h.next_undo().unwrap().change.what(), "“c”");
        assert!(turn(&mut h, false).error.is_none() && !h.can_undo());
        assert_eq!(sfs::read(&sources[2]).unwrap(), b"c");
        assert!(turn(&mut h, true).error.is_none());
        assert!(turn(&mut h, true).error.is_none() && !h.can_redo());
        assert_eq!(sfs::read(into.join("b")).unwrap(), b"replacement");
        assert_eq!(sfs::read(saved).unwrap(), b"b");
    }

    #[test]
    fn undo_does_not_trash_a_link_to_the_duplicate_or_a_later_restored_file() {
        private_trash(|root| {
            let original = root.join("original");
            sfs::write(&original, "first").unwrap();
            let mut h = History::default();
            let made = run(Kind::Duplicate, vec![original.clone()], None, vec![]);
            assert!(made.error.is_none(), "{made:?}");
            h.done("Duplicate", Change::of(Kind::Duplicate, &made).unwrap());
            let copy = &made.created[0];
            let saved = root.join("saved");
            sfs::rename(copy, &saved).unwrap();
            std::os::unix::fs::symlink(&saved, copy).unwrap();
            assert!(turn(&mut h, false).error.is_some());
            assert!(!h.can_undo() && !h.can_redo());
            assert_eq!(sfs::read_link(copy).unwrap(), saved);

            let trash = run(Kind::Trash, vec![original.clone()], None, vec![]);
            assert!(trash.error.is_none(), "{trash:?}");
            h.done("Move to Trash", Change::of(Kind::Trash, &trash).unwrap());
            assert!(turn(&mut h, false).error.is_none());
            sfs::rename(&original, root.join("restored")).unwrap();
            sfs::write(&original, "second").unwrap();
            assert!(turn(&mut h, true).error.is_some());
            assert!(!h.can_redo() && !h.can_undo());
            assert_eq!(sfs::read(&original).unwrap(), b"second");
            assert_eq!(sfs::read(root.join("restored")).unwrap(), b"first");
        });
    }

    /// Icons put back where they were: what that did is the same places
    /// the other way round, so Redo puts them where they were dragged.
    #[test]
    fn icons_back_and_forth() {
        let moved = vec![("a.txt".to_owned(), Some([10.0, 20.0]), Some([300.0, 40.0])), ("b".to_owned(), None, Some([5.0, 5.0]))];
        let Change::Placed(back) = Change::swapped(&moved) else { panic!() };
        assert_eq!(back, vec![("a.txt".to_owned(), Some([300.0, 40.0]), Some([10.0, 20.0])), ("b".to_owned(), Some([5.0, 5.0]), None)]);
        assert!(Change::Placed(moved).inverse().is_none());
    }

    #[test]
    fn returning_a_copy_keeps_its_earlier_step_but_does_not_adopt_a_replacement() {
        private_trash(|root| {
            for replaced in [false, true] {
                let dir = root.join(if replaced { "replacement" } else { "original" });
                let (home, away) = (dir.join("home"), dir.join("away"));
                let (a, b) = (home.join("notes/a"), dir.join("b"));
                sfs::create_dir_all(a.parent().unwrap()).unwrap();
                let mut h = History::default();
                sfs::write(&a, "first").unwrap();
                h.done("New", Change::made(vec![a.clone()], vec![Identity::at(&a)]));

                // Move the parent first. The child will come back before
                // the parent does, at a different path from its New step.
                let folder = Identity::at(&home);
                sfs::rename(&home, &away).unwrap();
                done(&mut h, "Rename", Change::renamed(home, away.clone(), folder, Identity::at(&away)));
                let child = away.join("notes/a");
                if replaced {
                    sfs::rename(&child, dir.join("saved")).unwrap();
                    sfs::write(&child, "second").unwrap();
                }

                // A move between filesystems publishes a copy. Simulate
                // that result without requiring a second mounted volume.
                let before = Identity::at(&child);
                sfs::copy(&child, &b).unwrap();
                sfs::remove_file(&child).unwrap();
                h.done("Move", Change::Moved { items: vec![(Item::new(child.clone(), before), Item::new(b.clone(), Identity::at(&b)))], rename: None });
                assert!(turn(&mut h, false).error.is_none() && child.exists());
                assert!(turn(&mut h, false).error.is_none() && a.exists());
                let undo_new = turn(&mut h, false);
                assert!(!h.can_undo());
                if replaced {
                    assert!(undo_new.error.is_some());
                    assert_eq!(sfs::read(&a).unwrap(), b"second");
                    assert_eq!(sfs::read(dir.join("saved")).unwrap(), b"first");
                } else {
                    assert!(undo_new.error.is_none() && !a.exists());
                    assert!(turn(&mut h, true).error.is_none());
                    assert_eq!(sfs::read(&a).unwrap(), b"first");
                    assert!(turn(&mut h, true).error.is_none() && child.exists());
                    assert!(turn(&mut h, true).error.is_none() && !h.can_redo());
                    assert_eq!(sfs::read(&b).unwrap(), b"first");
                }
            }
        });
    }

    #[test]
    fn a_folder_return_keeps_the_child_rename_only_for_the_copy_it_moved() {
        for replaced in [false, true] {
            let scratch = crate::test_dir::new("undo-folder-");
            let root = scratch.path();
            let (home, renamed, dest) = (root.join("Home"), root.join("Renamed"), root.join("Away"));
            let mut h = History::default();
            sfs::create_dir(&home).unwrap();
            sfs::create_dir(&dest).unwrap();
            sfs::write(home.join("draft"), "original").unwrap();
            for (from, to) in [(home.join("draft"), home.join("child")), (home.clone(), renamed.clone())] {
                let before = Identity::at(&from);
                sfs::rename(&from, &to).unwrap();
                let after = Identity::at(&to);
                done(&mut h, "Rename", Change::renamed(from, to, before, after));
            }

            // Run both real folder jobs. Give each copy a fresh inode as
            // on separate volumes, even on a single-volume test machine.
            for back in [false, true] {
                let step = back.then(|| h.take_undo().unwrap().change);
                let (kind, sources, targets) = step.as_ref().map(|s| s.inverse().unwrap()).unwrap_or_else(|| (Kind::Move, vec![renamed.clone()], Targets::Paths(vec![])));
                let tracked = Tracked::for_move(&mut h, kind, &sources).unwrap();
                let child = sources[0].join("child");
                let before = sfs::symlink_metadata(&child).unwrap();
                let mut moved = run(kind, sources, (!back).then(|| dest.clone()), targets);
                assert!(moved.error.is_none(), "{moved:?}");
                let folder = &moved.moved[0].1;
                let next = folder.join("child");
                let kept = root.join(if back { "second" } else { "first" });
                sfs::rename(&next, &kept).unwrap();
                sfs::copy(&kept, &next).unwrap();
                if tracked.matches(&child, &before) {
                    moved.descendants.push(Transfer::new(child, Identity::local(&before), next.clone(), Identity::at(&next)));
                }
                if replaced && !back {
                    sfs::rename(&next, root.join("saved")).unwrap();
                    sfs::write(&next, "replacement").unwrap();
                }
                moved.identities[0] = Identity::at(folder);
                finish(&mut h, step, if back { Purpose::Undo } else { Purpose::Do }, "Move".into(), kind, &moved);
            }
            assert!(turn(&mut h, false).error.is_none());
            let child = turn(&mut h, false);
            assert!(!h.can_undo());
            if replaced {
                assert!(child.error.is_some() && child.stale_source, "{child:?}");
                assert_eq!(sfs::read(home.join("child")).unwrap(), b"replacement");
                assert_eq!(sfs::read(root.join("saved")).unwrap(), b"original");
                assert!(!home.join("draft").exists());
            } else {
                assert!(child.error.is_none(), "{child:?}");
                assert_eq!(sfs::read(home.join("draft")).unwrap(), b"original");
            }
        }
    }

    #[test]
    fn an_unverified_entry_is_refused_once_without_losing_older_history() {
        let dir = crate::test_dir::new("undo-unknown-");
        let (a, b, c) = (dir.path().join("a"), dir.path().join("b"), dir.path().join("c"));
        sfs::write(&a, "original").unwrap();
        let previous = Identity::at(&a);
        sfs::rename(&a, &b).unwrap();
        let mut h = History::default();
        h.done("Rename", Change::renamed(a.clone(), b.clone(), previous, Identity::at(&b)));
        sfs::write(&c, "unknown").unwrap();
        h.done("Rename", Change::renamed(dir.path().join("other"), c.clone(), Identity::Unverified, Identity::Unverified));
        assert!(turn(&mut h, false).error.is_some());
        assert!(!h.can_redo());
        assert_eq!(sfs::read(c).unwrap(), b"unknown");
        assert_eq!(sfs::read(&b).unwrap(), b"original");
        // An edit through the original inode leaves its birth time alone.
        let can_verify = sfs::symlink_metadata(&b).unwrap().created().is_ok();
        if can_verify {
            sfs::write(&b, "edited").unwrap();
        }
        assert!(turn(&mut h, false).error.is_none());
        assert_eq!(sfs::read_to_string(a).unwrap(), if can_verify { "edited" } else { "original" });
    }
}
