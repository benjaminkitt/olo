//! Edit ▸ Undo and Redo in Passwords (`olo_kit::undo`, as every app's): an
//! item changed goes back to as it was, a new one goes, a deleted one is
//! made again (a new item, the same in every field), and moves, archives,
//! unarchives and merges unwind in one step. Each is a normal store change,
//! so syncing with 1Password takes it as one. An item with attached files
//! can't be made again (its files went with it): its Delete still asks, and
//! says so.
//!
//! The steps hold items, secrets and all: they go when Passwords locks.

use std::collections::{HashMap, HashSet};

use onepassword::{Error, Item, ItemCreateParams, ItemOverview, ItemState};

use crate::{
    store::{Job, Tag},
    vault::{self, Vault},
};

/// The item seen when a change was requested. A sync ahead of that
/// request in the queue can give the old ID to a different item.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Target {
    pub id: String,
    pub vault: String,
    created: chrono::DateTime<chrono::Utc>,
}

impl From<&Item> for Target {
    fn from(i: &Item) -> Self {
        Self { id: i.id.clone(), vault: i.vault_id.clone(), created: i.created_at }
    }
}

impl From<&ItemOverview> for Target {
    fn from(i: &ItemOverview) -> Self {
        Self { id: i.id.clone(), vault: i.vault_id.clone(), created: i.created_at }
    }
}

impl Target {
    pub fn matches(&self, i: &Item) -> bool {
        self.id == i.id && self.vault == i.vault_id && self.created == i.created_at
    }
}

/// Scan once for a single edit. For a batch, index the IDs once and
/// leave any ambiguous one without a target.
fn lookup<'a>(v: &'a Vault, count: usize) -> impl Fn(&str) -> Option<&'a Item> {
    let index = (count > 1).then(|| {
        let mut by_id = HashMap::with_capacity(v.data.entries.len());
        for e in &v.data.entries {
            by_id.entry(e.item.id.as_str()).and_modify(|i| *i = None).or_insert(Some(&e.item));
        }
        by_id
    });
    move |id| {
        if let Some(index) = &index {
            return index.get(id).copied().flatten();
        }
        let mut found = v.data.entries.iter().filter(|e| e.item.id == id);
        let first = found.next()?;
        found.next().is_none().then_some(&first.item)
    }
}

fn missing() -> Error {
    Error::Core(vault::ITEM_CHANGED.into())
}

/// Only the worker knows which item a sync replaced before the app sees
/// Renamed. Keep that correspondence for this open store. A first upload
/// can assign a new creation time as well as a new ID.
#[derive(Default)]
pub struct Renames {
    items: HashMap<Target, Target>,
    vaults: HashMap<String, String>,
}

impl Renames {
    pub fn apply(&mut self, v: &mut Vault, changes: Vec<vault::Change>) -> Result<Vec<(String, String)>, Error> {
        let mut before = HashMap::new();
        let mut vaults = Vec::new();
        let count = changes.iter().filter(|c| matches!(c, vault::Change::Pushed { local_id, item, .. } if local_id != &item.id)).count();
        let previous = lookup(v, count);
        for change in &changes {
            match change {
                vault::Change::Pushed { local_id, item, .. } if local_id != &item.id => {
                    if let Some(old) = previous(local_id) {
                        before.insert(local_id.clone(), Target::from(old));
                    }
                }
                vault::Change::VaultMade { local, vault, .. } if v.data.vault_changes.iter().any(|c| matches!(c, vault::VaultChange::Create { id, .. } if id == local)) => {
                    vaults.push((local.clone(), vault.id.clone()));
                }
                _ => {}
            }
        }
        drop(previous);
        let renamed = v.apply(changes)?;
        let present = v.data.vaults.iter().map(|o| o.id.as_str()).collect::<HashSet<_>>();
        self.vaults.extend(vaults);
        self.vaults.retain(|old, new| !present.contains(old.as_str()) && present.contains(new.as_str()));
        let current = lookup(v, renamed.len());
        for (old, new) in &renamed {
            if let Some(original) = before.remove(old)
                && let Some(now) = current(new)
                && self.vault(&original.vault) == now.vault_id
            {
                let confirmed = Target::from(now);
                // An editor that already heard Renamed has the new
                // address but still holds its original creation time.
                if original.created != confirmed.created {
                    self.items.insert(Target { created: original.created, ..confirmed.clone() }, confirmed.clone());
                }
                self.items.insert(original, confirmed);
            }
        }
        Ok(renamed)
    }

    pub fn vault<'a>(&'a self, old: &'a str) -> &'a str {
        self.vaults.get(old).map_or(old, String::as_str)
    }

    fn resolve<'a>(&self, find: &impl Fn(&str) -> Option<&'a Item>, expected: &Target) -> Result<&'a Item, Error> {
        let current = self.items.get(expected).unwrap_or(expected);
        find(&current.id).filter(|i| i.vault_id == self.vault(&expected.vault) && i.created_at == current.created).ok_or_else(missing)
    }

    pub fn item<'a>(&self, v: &'a Vault, expected: &Target) -> Result<&'a Item, Error> {
        self.resolve(&lookup(v, 1), expected)
    }

    pub fn ids(&self, v: &Vault, targets: &[Target]) -> Result<Vec<String>, Error> {
        let find = lookup(v, targets.len());
        let mut seen = HashSet::new();
        let mut ids = Vec::with_capacity(targets.len());
        for target in targets {
            let id = &self.resolve(&find, target)?.id;
            if !seen.insert(id) {
                return Err(missing());
            }
            ids.push(id.clone());
        }
        Ok(ids)
    }
}

/// One atomic sub-step of a multi-item or state-changing Undo/Redo operation.
#[derive(Debug, Clone)]
pub enum Step {
    /// Restore item `current_id` to `target` (including its vault and state).
    RestoreItem { current_id: String, target: Box<Item>, state: ItemState },
    /// Move active item `id` into the Archive.
    Archive(String),
    /// Restore archived item `id` to Active.
    Unarchive(String),
    /// Move item `id` to `to_vault` with state `state`.
    Move { id: String, to_vault: String, state: ItemState },
    /// Recreate a deleted item in `state`.
    Recreate { item: Box<Item>, state: ItemState },
    /// Delete item `id`.
    Delete(String),
}

impl Step {
    fn current(&mut self) -> Option<&mut String> {
        match self {
            Step::RestoreItem { current_id: id, .. } | Step::Archive(id) | Step::Unarchive(id) | Step::Move { id, .. } | Step::Delete(id) => Some(id),
            Step::Recreate { .. } => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Batch(Vec<(Step, Option<Target>)>);

impl Batch {
    /// Resolve every source and destination before applying the first step.
    pub fn checked(self, v: &Vault, renamed: &Renames) -> Result<Vec<Step>, Error> {
        let mut steps = Vec::with_capacity(self.0.len());
        let mut seen = HashSet::new();
        let find = lookup(v, self.0.len());
        let vaults = v.data.vaults.iter().map(|o| o.id.as_str()).collect::<HashSet<_>>();
        for (mut step, expected) in self.0 {
            if let Some(id) = step.current() {
                id.clone_from(&renamed.resolve(&find, &expected.ok_or_else(missing)?)?.id);
                if !seen.insert(id.clone()) {
                    return Err(missing());
                }
            }
            let dest = match &mut step {
                Step::RestoreItem { target: item, .. } | Step::Recreate { item, .. } => Some(&mut item.vault_id),
                Step::Move { to_vault, .. } => Some(to_vault),
                _ => None,
            };
            if let Some(dest) = dest {
                *dest = renamed.vault(dest).to_owned();
                if !vaults.contains(dest.as_str()) {
                    return Err(Error::Core(vault::VAULT_GONE.into()));
                }
            }
            steps.push(step);
        }
        Ok(steps)
    }
}

/// What a step did.
#[derive(Debug, Clone)]
pub enum Change {
    /// Changed: as it was, as it became.
    Edited { before: Box<Item>, after: Box<Item> },
    /// Made.
    Created(Box<Item>),
    /// Deleted, as it was.
    Deleted(Box<Item>),
    /// One or more inverse steps to apply atomically in one save (move, archive, unarchive, batch delete, merge).
    Batch(Batch),
}

impl Change {
    pub fn batch(v: &Vault, steps: Vec<Step>) -> Self {
        let find = lookup(v, steps.len());
        let steps = steps
            .into_iter()
            .map(|mut step| {
                let expected = step.current().and_then(|id| find(id)).map(Target::from);
                (step, expected)
            })
            .collect();
        Self::Batch(Batch(steps))
    }

    /// What a save's reply says was done: made, or changed from `tag`'s
    /// item as it was.
    pub fn of_saved(item: &Item, created: bool, tag: &Tag) -> Option<Change> {
        if created { Some(Change::Created(Box::new(item.clone()))) } else { tag.before.clone().map(|before| Change::Edited { before, after: Box::new(item.clone()) }) }
    }

    /// The job that takes it back, its reply tagged `tag`. An edit is taken
    /// back from the item as it is by then: what was changed since stays.
    /// (One that moved the item gave it another id: that is the one there.)
    pub fn inverse(self, tag: Option<Tag>) -> Job {
        match self {
            Change::Edited { mut before, after } => {
                before.id.clone_from(&after.id);
                Job::Put { base: after, item: before, editor: None, tag }
            }
            Change::Created(item) => Job::Delete { target: Target::from(item.as_ref()), tag },
            Change::Deleted(item) => Job::Create { params: Box::new(params_of(&item)), editor: None, tag },
            Change::Batch(batch) => Job::ApplySteps { batch, tag },
        }
    }
}

/// Whether a deleted `item` can be made again (no files went with it).
pub fn can_come_back(item: &Item) -> bool {
    item.files.is_empty() && item.document.is_none()
}

/// What makes `item` again, in its vault, every field as it was.
pub fn params_of(item: &Item) -> ItemCreateParams {
    ItemCreateParams {
        category: item.category,
        vault_id: item.vault_id.clone(),
        title: item.title.clone(),
        fields: item.fields.clone(),
        sections: item.sections.clone(),
        notes: (!item.notes.is_empty()).then(|| item.notes.clone()),
        tags: item.tags.clone(),
        websites: item.websites.clone(),
        files: Vec::new(),
        document: None,
    }
}
