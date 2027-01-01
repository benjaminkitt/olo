//! A folder copied across volumes gets new inodes for its contents.
//! Follow only names already covered by an earlier Undo or Redo step.

use std::{
    collections::{HashMap, HashSet},
    fs::Metadata,
    path::{Path, PathBuf},
};

use super::{Change, History, Identity, Item, Kind, Outcome};

#[derive(Debug, Default)]
pub struct Tracked(HashMap<PathBuf, Vec<Identity>>);

impl Tracked {
    /// One snapshot of the relevant history, without reading the disk.
    pub fn for_move(history: &mut History<Change>, kind: Kind, sources: &[PathBuf]) -> Option<Self> {
        if !matches!(kind, Kind::Move | Kind::PutBack | Kind::Trash | Kind::RequestedTrash | Kind::Restore) {
            return None;
        }
        let roots = sources.iter().map(PathBuf::as_path).filter(|p| !crate::fs::is_remote(p)).collect::<HashSet<_>>();
        if roots.is_empty() {
            return None;
        }
        let mut tracked = Self::default();
        visit(history, |item| {
            let path = item.here();
            if matches!(item.identity, Identity::Local(_)) && path.ancestors().skip(1).any(|p| roots.contains(p)) {
                tracked.0.entry(path.to_owned()).or_default().push(item.identity.clone());
            }
        });
        (!tracked.0.is_empty()).then_some(tracked)
    }

    pub fn matches(&self, path: &Path, metadata: &Metadata) -> bool {
        self.0.get(path).is_some_and(|keys| keys.iter().any(|key| key.matches_local(metadata) == Some(true)))
    }
}

/// The worker observed both objects in one completed transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transfer {
    from: PathBuf,
    before: Identity,
    to: PathBuf,
    after: Identity,
}

impl Transfer {
    pub fn new(from: PathBuf, before: Identity, to: PathBuf, after: Identity) -> Self {
        Self { from, before, to, after }
    }
}

impl Item {
    fn here(&self) -> &Path {
        self.location.as_deref().unwrap_or(&self.path)
    }
}

// Only a live end of a move can be inside the folder that moved.
// A Trash receipt has its own independent verification.
fn visit(history: &mut History<Change>, mut apply: impl FnMut(&mut Item)) {
    history.retain_mut(|step| {
        match step {
            Change::Moved { items, .. } => items.iter_mut().for_each(|(_, item)| apply(item)),
            Change::Made(items) | Change::Restored(items) => items.iter_mut().for_each(&mut apply),
            Change::Trashed(_) | Change::Placed(_) => {}
        }
        true
    });
}

pub(super) fn follow<'a>(history: &mut History<Change>, folders: impl Iterator<Item = (&'a Path, &'a Path)>, children: &[Transfer]) {
    let roots: HashMap<_, _> = folders.collect();
    if roots.is_empty() {
        return;
    }
    let copies: HashMap<_, _> = children.iter().map(|t| (t.from.as_path(), t)).collect();
    visit(history, |item| {
        if !matches!(item.identity, Identity::Local(_)) {
            return;
        }
        let here = item.here();
        let Some((root, to)) = here.ancestors().skip(1).find_map(|dir| Some((dir, *roots.get(dir)?))) else { return };
        let next = to.join(here.strip_prefix(root).expect("ancestor"));
        // A path is only a hint for the next worker. Never adopt an
        // occupant by name, even after a folder returns to its old name.
        if let Some(copy) = copies.get(here)
            && copy.before == item.identity
            && next == copy.to
            && matches!(copy.after, Identity::Local(_))
        {
            item.identity = copy.after.clone();
        }
        item.location = (next != item.path).then_some(next);
    });
}

pub(super) fn moved(history: &mut History<Change>, outcome: &Outcome) {
    let folders = outcome.moved.iter().enumerate().filter_map(|(i, (from, to))| {
        let item = outcome.previous.get(i).or_else(|| outcome.identities.get(i))?;
        item.local_folder().then_some((from.as_path(), to.as_path()))
    });
    follow(history, folders, &outcome.descendants);
}

/// An inline folder rename can precede a later move across filesystems.
pub fn done(history: &mut History<Change>, name: &str, change: Change) {
    if let Change::Moved { items: pairs, .. } = &change {
        let folders = pairs.iter().filter(|(from, _)| from.identity.local_folder()).map(|(from, to)| (from.path.as_path(), to.path.as_path()));
        follow(history, folders, &[]);
    }
    history.done(name, change);
}
