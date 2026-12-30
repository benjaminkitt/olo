//! The Agent Settings review window's record: this computer's carried
//! agent settings against a far host's account, item by item, with what
//! the person has chosen for each. Olo Rex Client keeps the comparison
//! whole, the files' bytes with it, and does the work
//! (`apps/rex/src/carry.rs`); what the window draws from is this, said
//! over the manage socket (the `carry` page): the items with their
//! previews, never the files.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use olo_protocol::{RexCarryChoice as Choice, RexCarryRemembered as Remembered};
use olo_rex_client::carry::{DiffItem, DiffKind, Summary};
use serde::{Deserialize, Serialize};

/// The comparison, as the window needs it: each differing item with its
/// previews, and the counts.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Compared {
    pub items: Vec<DiffItem>,
    pub summary: Summary,
    /// Files already the same on the host.
    pub same_files: usize,
}

impl Compared {
    pub fn summary(&self) -> Summary {
        self.summary
    }
}

/// State of the Agent Settings review window for one host at a time.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Shown {
    /// Host key in `RexHub`.
    pub key: String,
    /// The host behind this saved key when Rex made the comparison.
    #[serde(default, skip_serializing_if = "crate::account::legacy_instance")]
    pub host_instance_id: u64,
    /// Host display name.
    pub name: String,
    /// Active tab: 0 = Changes, 1 = Remembered.
    pub tab: usize,
    /// Inspecting the host over SSH.
    pub checking: bool,
    /// Applying selected choices over SSH.
    pub applying: bool,
    /// Last error from checking or applying.
    pub error: Option<String>,
    /// Confirmation note after a successful apply.
    pub applied_note: Option<String>,
    /// The latest comparison with the host.
    pub plan: Option<Compared>,
    /// Ordered pending item ids (Conflicts first, then New, then Remembered updates).
    pub order: Vec<String>,
    /// Per-item resolution chosen in the UI, keyed by `DiffItem::id`.
    /// (Ordered so the manage socket's JSON stays identical while unchanged.)
    pub choices: BTreeMap<String, Choice>,
    /// Conflict item ids whose action has been explicitly decided by the user
    /// (or covered by a remembered choice). Untouched conflict suggestions render
    /// in secondary ink until decided.
    pub decided: BTreeSet<String>,
    /// Per-item "Remember" flag toggled in the UI, keyed by `DiffItem::id`.
    pub remember: BTreeMap<String, bool>,
    /// All remembered choices stored for this host.
    pub remembered: Vec<Remembered>,
    /// Preview mode: false = Both Versions (side-by-side aligned diff),
    /// true = Result on host (under chosen action with provenance tints).
    pub preview_result: bool,
    /// How many files Apply would write now.
    pub files_to_write: usize,
    /// Optional demo initial selection for headless visual QA (row indices).
    #[serde(default)]
    pub demo_selection: Option<Vec<usize>>,
}

/// Earlier Preferences versions sent only the key and action.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CarryAction {
    pub target: String,
    #[serde(default, skip_serializing_if = "crate::account::legacy_instance")]
    pub host_instance_id: u64,
    pub action: CarryAsk,
}

/// What the window asks of the app. (Which rows a choice is for is the
/// window's to say: the selection is its own.)
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CarryAsk {
    Tab(usize),
    /// The host compared again.
    Check,
    SetChoice {
        ids: Vec<String>,
        choice: Choice,
    },
    SetRemember {
        ids: Vec<String>,
        remember: bool,
    },
    SetPreviewResult(bool),
    Apply,
    /// Remembered choices forgotten: these items', or (none) all of the host's.
    Forget {
        items: Option<Vec<String>>,
    },
}

impl Shown {
    /// Pending items in display order (Conflicts first, then New, then Remembered updates).
    pub fn ordered_pending(&self) -> Vec<&DiffItem> {
        let Some(plan) = &self.plan else {
            return Vec::new();
        };
        let by_id: HashMap<&str, &DiffItem> = plan.items.iter().filter(|it| !it.resolved_same).map(|it| (it.id.as_str(), it)).collect();
        self.order.iter().filter_map(|id| by_id.get(id.as_str()).copied()).collect()
    }

    pub fn choice_of(&self, item: &DiffItem) -> Choice {
        let raw = self.choices.get(&item.id).copied().unwrap_or_else(|| item.interactive_default());
        if raw == Choice::Merge && !item.can_merge { Choice::TakeDesktop } else { raw }
    }

    pub fn is_decided(&self, item: &DiffItem) -> bool {
        item.kind != DiffKind::Conflict || item.remembered.is_some() || self.decided.contains(&item.id)
    }

    pub fn remember_of(&self, id: &str) -> bool {
        self.remember.get(id).copied().unwrap_or(false)
    }

    /// `(total_unremembered_conflicts, decided_unremembered_conflicts)`.
    pub fn conflict_progress(&self) -> (usize, usize) {
        let mut total = 0usize;
        let mut done = 0usize;
        for it in self.ordered_pending() {
            if it.kind == DiffKind::Conflict && it.remembered.is_none() {
                total += 1;
                if self.decided.contains(&it.id) {
                    done += 1;
                }
            }
        }
        (total, done)
    }

    /// How many files will actually be written if Apply is clicked right
    /// now (the app's count, said with the page: it has the files).
    pub fn files_to_write(&self) -> usize {
        self.files_to_write
    }

    /// How many remembered-choice updates (new, changed, or unchecked) Apply will persist.
    pub fn remember_edits(&self) -> Vec<(String, Option<Choice>)> {
        let Some(plan) = &self.plan else {
            return Vec::new();
        };
        let existing: HashMap<&str, Choice> = self.remembered.iter().map(|r| (r.item.as_str(), r.choice)).collect();
        let mut edits = Vec::new();
        for item in plan.items.iter().filter(|it| !it.resolved_same) {
            let want_rem = self.remember_of(&item.id);
            let ch = self.choice_of(item);
            match (existing.get(item.id.as_str()).copied(), want_rem) {
                (None, true) => edits.push((item.id.clone(), Some(ch))),
                (Some(old), true) if old != ch => edits.push((item.id.clone(), Some(ch))),
                (Some(_), false) => edits.push((item.id.clone(), None)),
                _ => {}
            }
        }
        edits
    }

    /// Whether Apply has work to do (writing files or saving remembered choices).
    pub fn can_apply(&self) -> bool {
        !self.checking && !self.applying && self.plan.is_some() && (self.files_to_write() > 0 || !self.remember_edits().is_empty())
    }

    /// Structured JSON snapshot exposed on the Carry window's agent node so
    /// agents can read every difference, preview, and remembered choice.
    pub fn agent_json(&self) -> String {
        #[derive(Serialize)]
        struct AgentItem<'a> {
            id: &'a str,
            file: &'a str,
            item: &'a str,
            kind: DiffKind,
            can_merge: bool,
            choice: Choice,
            decided: bool,
            remember: bool,
            remembered: Option<Choice>,
            here: &'a str,
            there: Option<&'a str>,
            merged_preview: Option<&'a str>,
        }
        #[derive(Serialize)]
        struct AgentRemembered<'a> {
            item: &'a str,
            choice: Choice,
        }
        #[derive(Serialize)]
        struct AgentSnapshot<'a> {
            host: &'a str,
            #[serde(skip_serializing_if = "crate::account::legacy_instance")]
            host_instance_id: u64,
            host_name: &'a str,
            checking: bool,
            applying: bool,
            error: Option<&'a str>,
            applied_note: Option<&'a str>,
            same_files: usize,
            files_to_write: usize,
            items: Vec<AgentItem<'a>>,
            remembered: Vec<AgentRemembered<'a>>,
        }
        let pending = self.ordered_pending();
        let items = pending
            .iter()
            .map(|it| AgentItem {
                id: &it.id,
                file: &it.file,
                item: &it.item,
                kind: it.kind,
                can_merge: it.can_merge,
                choice: self.choice_of(it),
                decided: self.is_decided(it),
                remember: self.remember_of(&it.id),
                remembered: it.remembered,
                here: &it.here,
                there: it.there.as_deref(),
                merged_preview: it.merged_preview.as_deref(),
            })
            .collect();
        let remembered = self.remembered.iter().map(|r| AgentRemembered { item: &r.item, choice: r.choice }).collect();
        let snap = AgentSnapshot {
            host: &self.key,
            host_instance_id: self.host_instance_id,
            host_name: &self.name,
            checking: self.checking,
            applying: self.applying,
            error: self.error.as_deref(),
            applied_note: self.applied_note.as_deref(),
            same_files: self.plan.as_ref().map_or(0, |p| p.same_files),
            files_to_write: self.files_to_write(),
            items,
            remembered,
        };
        serde_json::to_string(&snap).unwrap_or_default()
    }
}
