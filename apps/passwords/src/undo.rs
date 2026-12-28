//! Edit ▸ Undo and Redo in Passwords (`olo_kit::undo`, as every app's): an
//! item changed goes back to as it was, a new one goes, a deleted one is
//! made again (a new item, the same in every field), and moves, archives,
//! unarchives and merges unwind in one step. Each is a normal store change,
//! so syncing with 1Password takes it as one. An item with attached files
//! can't be made again (its files went with it): its Delete still asks, and
//! says so.
//!
//! The steps hold items, secrets and all: they go when Passwords locks.

use onepassword::{Item, ItemCreateParams, ItemState};

use crate::store::{Job, Tag};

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
    Batch(Vec<Step>),
}

impl Change {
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
            Change::Created(item) => Job::Delete { vault: item.vault_id.clone(), item: item.id.clone(), tag },
            Change::Deleted(item) => Job::Create { params: Box::new(params_of(&item)), editor: None, tag },
            Change::Batch(steps) => Job::ApplySteps { steps, tag },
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
