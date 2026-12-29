//! Keep explicit marks and the identity of a reporting program across a
//! disconnect. The new connection supplies every record and trust decision.

use super::{Arc, BlockKey, BlockRuntime, HashMap, HashSet, HostRuntime, Mutex};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PaneMark {
    pub(super) unread: bool,
    pub(super) reporter: Option<Arc<olo_rex_client::ProcessOwner>>,
}

pub(super) struct ManualMarks {
    server: String,
    sessions: HashMap<String, HashMap<String, PaneMark>>,
}

impl HostRuntime {
    pub(super) fn remember_marks(&mut self, blocks: &HashMap<BlockKey, Arc<Mutex<BlockRuntime>>>) {
        let Some(server) = crate::attention::instance(self) else { return };
        // A second disconnect may interrupt the first set of session views.
        let mut saved = self.pending_marks.take().filter(|m| m.server == server).map(|m| m.sessions).unwrap_or_default();
        for (key, pane) in blocks.iter().filter(|(key, _)| key.host_key == self.key) {
            let pane = pane.lock().unwrap_or_else(|e| e.into_inner());
            let mark = PaneMark { unread: pane.unread && pane.explicit_unread, reporter: pane.resume_reporter() };
            if mark.unread || mark.reporter.is_some() {
                saved.entry(key.session_id.clone()).or_default().insert(key.block_id.clone(), mark);
            }
        }
        if !saved.is_empty() {
            self.pending_marks = Some(Box::new(ManualMarks { server, sessions: saved }));
        }
    }

    pub(super) fn check_marks(&mut self) {
        if self.pending_marks.is_none() {
            return;
        }
        let server = crate::attention::instance(self);
        self.pending_marks = self.pending_marks.take().filter(|marks| server.as_ref() == Some(&marks.server));
        if let Some(marks) = &mut self.pending_marks {
            let live: HashSet<_> = self.session_summaries.iter().map(|row| row.session_id.as_str()).collect();
            marks.sessions.retain(|id, _| live.contains(id.as_str()));
            if marks.sessions.is_empty() {
                self.pending_marks = None;
            }
        }
    }

    // An accepted session view consumes its whole set. A pane that has
    // closed cannot pass its mark to a later pane with the same ID.
    pub(super) fn take_marks(&mut self, session: &str) -> Option<HashMap<String, PaneMark>> {
        let marks = self.pending_marks.as_mut()?;
        let result = marks.sessions.remove(session);
        if marks.sessions.is_empty() {
            self.pending_marks = None;
        }
        result
    }
}

#[cfg(test)]
mod tests;
