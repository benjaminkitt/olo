//! Which screens are chosen in the window.

use std::collections::HashSet;

use olo_screen_pane::ScreenId;

use crate::viewer::Selection;

/// The screen or host shown, and the screens chosen with it.
///
/// Each real change is counted. A question about the chosen screens can
/// then tell that they were left after it was asked, even if the same ones
/// are chosen again. The fields are private so that no change goes
/// uncounted.
pub struct Choice {
    shown: Option<Selection>,
    /// Chosen with ⌘- and ⇧-clicks and Select All.
    also: HashSet<ScreenId>,
    changes: u64,
}

impl Choice {
    pub fn new(shown: Option<Selection>) -> Self {
        Self { shown, also: HashSet::new(), changes: 0 }
    }

    pub fn shown(&self) -> Option<&Selection> {
        self.shown.as_ref()
    }

    pub fn also(&self) -> &HashSet<ScreenId> {
        &self.also
    }

    /// How often the choice has changed.
    pub fn changes(&self) -> u64 {
        self.changes
    }

    /// Show `shown`. False if it was shown already.
    pub fn show(&mut self, shown: Option<Selection>) -> bool {
        let changed = self.shown != shown;
        if changed {
            self.shown = shown;
            self.changes += 1;
        }
        changed
    }

    pub fn set_also(&mut self, also: HashSet<ScreenId>) {
        if self.also != also {
            self.also = also;
            self.changes += 1;
        }
    }

    pub fn toggle_also(&mut self, id: &ScreenId) {
        if !self.also.remove(id) {
            self.also.insert(id.clone());
        }
        self.changes += 1;
    }

    pub fn retain_also(&mut self, keep: impl FnMut(&ScreenId) -> bool) {
        let before = self.also.len();
        self.also.retain(keep);
        if self.also.len() != before {
            self.changes += 1;
        }
    }

    pub fn clear_also(&mut self) {
        self.retain_also(|_| false);
    }
}
