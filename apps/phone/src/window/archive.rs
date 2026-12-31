//! Archive choices belong to the phone that supplied the list. The
//! old archived.json has no phone identity. Leave it intact. Its keys
//! cannot tell us which conversations to hide.

use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
};

use olo_protocol::phone::{Conversation, ConversationOwner};
use olo_system::phone::pbap;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
struct Id {
    phone: String,
    key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    direct: Option<String>,
}

impl Id {
    fn of(phone: &str, thread: &Conversation) -> Option<Self> {
        let direct = if thread.is_group() {
            None
        } else {
            let address = thread.address.trim();
            if address.is_empty() {
                return None;
            }
            Some(pbap::number(address).unwrap_or_else(|| address.to_lowercase()))
        };
        Some(Self { phone: phone.to_owned(), key: thread.key.clone(), direct })
    }
}

#[derive(Default)]
pub struct Book {
    file: Option<PathBuf>,
    entries: BTreeMap<Id, i64>,
    // Bound when the service's list arrives, never from a later status.
    owner: Option<String>,
}

impl Book {
    pub(super) fn load(dir: &Path) -> Self {
        let path = dir.join("archive-owners.json");
        let entries = match std::fs::read(&path) {
            Ok(data) => serde_json::from_slice::<Vec<(Id, i64)>>(&data).ok(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Vec::new()),
            Err(_) => None,
        };
        let Some(entries) = entries else {
            tracing::warn!("Phone could not read {}. Leaving the archive file unchanged.", path.display());
            return Self::default();
        };
        Self { file: Some(path), entries: entries.into_iter().collect(), ..Default::default() }
    }

    pub(super) fn disconnect(&mut self) {
        self.owner = None;
    }

    pub(super) fn show(&mut self, owner: Option<&ConversationOwner>, threads: &[Conversation], visible: &mut HashMap<String, i64>) {
        let owner = owner.map(|phone| phone.address.trim().to_ascii_uppercase());
        if self.owner != owner {
            visible.clear();
            self.owner = owner;
        }
        let Some(phone) = &self.owner else {
            // An older service cannot identify the phone. Any new
            // choice lasts only while its conversation list is open.
            for t in threads {
                if visible.get(&t.key).is_some_and(|at| t.latest() > *at) {
                    visible.remove(&t.key);
                }
            }
            return;
        };
        visible.clear();
        let mut changed = false;
        for t in threads {
            let Some(id) = Id::of(phone, t) else { continue };
            let Some(&at) = self.entries.get(&id) else { continue };
            if t.latest() <= at {
                visible.insert(t.key.clone(), at);
            } else {
                self.entries.remove(&id);
                changed = true;
            }
        }
        if changed {
            self.save();
        }
    }

    pub(super) fn set(&mut self, t: &Conversation, at: Option<i64>) {
        let Some(id) = self.owner.as_deref().and_then(|owner| Id::of(owner, t)) else { return };
        if let Some(at) = at {
            self.entries.insert(id, at);
        } else {
            self.entries.remove(&id);
        }
    }

    pub(super) fn save(&self) {
        if self.owner.is_some()
            && let Some(path) = &self.file
        {
            // The kit orders quick edits and finishes them on quit and upgrade.
            olo_kit::store::save_private(path.clone(), &self.entries.iter().collect::<Vec<_>>());
        }
    }
}
