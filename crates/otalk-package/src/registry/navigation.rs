//! Source history follows the active revision of one app. Each Undo and
//! Redo publishes a new revision, so its parent records the publication
//! order. The links record where the next Undo and Redo will take us.

use super::*;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Links {
    undo: Option<String>,
    redo: Option<String>,
}

impl Links {
    // Undo points Redo at the previous publication, and vice versa.
    fn follows_undo(&self, parent: Option<&str>) -> Result<bool> {
        let parent = parent.context("Undo and Redo need an earlier revision.")?;
        let back = self.undo.as_deref() == Some(parent);
        let forward = self.redo.as_deref() == Some(parent);
        ensure!(back != forward, "Undo and Redo do not match the published revision.");
        for id in self.undo.iter().chain(&self.redo) {
            check_digest(id)?;
        }
        Ok(forward)
    }
}

// Opening a saved draft starts a new edit. Only the caller that requested
// this move can publish its links, with the exact source it requested.
#[derive(Clone, Debug)]
pub(super) struct Movement {
    from: String,
    target: String,
    links: Links,
}

impl Registry {
    /// Return the installed source immediately before the most recent
    /// publisher update. A subsequent personal edit is part of the
    /// history of the new version and can still be reached with Undo.
    pub fn before_update(&self, app: &str, cancelled: impl Fn() -> bool) -> Result<Option<Draft>> {
        let live = self.status(app)?;
        let head = self.read_revision(app, &live.revision)?;
        let mut previous = head.parent;
        while let Some(id) = previous {
            ensure!(!cancelled(), "Review cancelled.");
            let row = self.read_revision(app, &id)?;
            if row.snapshot.published != head.snapshot.published {
                let mut draft = self.restore_snapshot(&live, row.snapshot, false)?;
                draft.rollback = true;
                return Ok((draft.base.manifest.version < live.version).then_some(draft));
            }
            previous = row.parent;
        }
        Ok(None)
    }

    /// Prepare the previous source for the usual checks and publication.
    pub fn undo(&self, app: &str) -> Result<Draft> {
        self.navigate(app, false)
    }

    /// Prepare the source that Undo set aside. A new edit clears Redo.
    pub fn redo(&self, app: &str) -> Result<Draft> {
        self.navigate(app, true)
    }

    fn navigate(&self, app: &str, redo: bool) -> Result<Draft> {
        let live = self.status(app)?;
        let head = self.read_revision(app, &live.revision)?;
        let links = self.history_links(app, &live.revision, head)?;
        let target = if redo { links.redo.context("There is no undone edit to redo.")? } else { links.undo.context("This app has no earlier revision.")? };
        let destination = self.read_revision(app, &target)?;
        let mut draft = self.restore_snapshot(&live, destination.snapshot.clone(), false)?;
        let mut next = self.history_links(app, &target, destination)?;
        if redo {
            next.undo = Some(live.revision.clone());
        } else {
            next.redo = Some(live.revision.clone());
        }
        draft.rollback = true;
        draft.movement = Some(Movement { from: live.revision, target, links: next });
        Ok(draft)
    }

    pub(super) fn checked_links(&self, draft: &Draft, saved: &Snapshot) -> Result<Option<Links>> {
        let Some(movement) = &draft.movement else { return Ok(None) };
        let source = self.read_revision(&draft.base.manifest.id, &movement.target)?;
        ensure!(draft.expected.as_ref() == Some(&movement.from) && source.snapshot == *saved, "The source changed. Open a new edit or repeat Undo or Redo.");
        Ok(Some(movement.links.clone()))
    }

    fn predecessor(&self, app: &str, row: &Revision) -> Result<(String, Revision)> {
        let id = row.parent.as_ref().context("An earlier edit is missing from the source history.")?;
        Ok((id.clone(), self.read_revision(app, id)?))
    }

    fn legacy_move(&self, app: &str, id: &str, row: &Revision) -> Result<bool> {
        if row.navigation.is_some() || !matches!(row.actor.as_str(), "authoring undo" | "authoring redo") {
            return Ok(false);
        }
        // Older versions let any caller choose these author names. Require
        // the saved rollback and its decision for the same source and parent.
        let draft = self.pending(app, &row.draft)?;
        ensure!(
            draft.expected == row.parent
                && draft.snapshot == row.snapshot
                && draft
                    .events
                    .iter()
                    .any(|event| event.draft == row.draft && event.actor == row.actor && event.revision.as_deref() == Some(id) && matches!(event.phase, Phase::Ready | Phase::Waiting | Phase::Active)),
            "The saved edit does not match its revision."
        );
        Ok(draft.rollback)
    }

    fn history_links(&self, app: &str, id: &str, row: Revision) -> Result<Links> {
        // Both old commands restored the immediate predecessor of the
        // active source. Two consecutive moves therefore cancel. Verify
        // each against the grandparent before counting it.
        let mut current = (id.to_owned(), row);
        let mut grandparent = None;
        let mut odd = false;
        let mut needs_undo = false;
        let mut backward = None;
        let mut forward = None;
        for _ in 0..128 {
            let (key, row) = current;
            let moved = self.legacy_move(app, &key, &row)?;
            let undo = match &row.navigation {
                Some(links) => links.follows_undo(row.parent.as_deref())?,
                None => moved && row.actor == "authoring undo",
            };
            ensure!(!needs_undo || undo, "A saved Redo has no matching Undo.");
            needs_undo = moved && row.actor == "authoring redo";
            if moved {
                let parent = match grandparent.take() {
                    Some(saved) => saved,
                    None => self.predecessor(app, &row)?,
                };
                let prior = self.predecessor(app, &parent.1)?;
                ensure!(row.snapshot == prior.1.snapshot, "The saved rollback does not match its source.");
                grandparent = Some(prior);
                odd = !odd;
                current = parent;
            } else if odd {
                // An old client can restore the revision before a newer
                // Undo. In that case it moved forward. Keep the return
                // path and follow the restored source for the other link.
                let reverse = if undo { &mut backward } else { &mut forward };
                reverse.get_or_insert(key);
                current = grandparent.take().context("The source restored by Undo is missing.")?;
                odd = false;
            } else {
                let links = row.navigation.unwrap_or(Links { undo: row.parent, redo: None });
                return Ok(Links { undo: backward.or(links.undo), redo: forward.or(links.redo) });
            }
        }
        bail!("The saved Undo history is too long to recover.")
    }
}
