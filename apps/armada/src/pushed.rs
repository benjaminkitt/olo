//! What the host pushed of what a listing of it holds, and when, so that a listing asked
//! before a push is applied with what the window has of it since (re-list-gap, 2026-12-09).
//!
//! A listing is read over a while, one request after another; a change made after it read
//! that part is pushed, and the push can be applied first. Applied as it was read, the
//! listing put back what was there before, till the next push of it: a board told as the
//! listing was read was gone again, an agent started then vanished from the list (only the
//! agents listed were kept), news of an agent on a daemon whose views can't be put in order
//! was taken back, and a terminal that ended came back as running.

use std::collections::HashMap;

use olo_armada_proto::{HostPiecesStatus, HostScreensUpdatePhase, ServerPush};

use crate::{ArmadaApp, FullSnapshot};

/// When the window last applied a push of each kind a listing holds, counted in pushes.
#[derive(Default)]
pub(crate) struct Pushed {
    /// The pushes the window has applied: a listing is asked at a count, and a kind pushed
    /// after it is as the window has it.
    count: u64,
    presence: u64,
    pool: u64,
    providers: u64,
    screens: u64,
    host_pieces: u64,
    host_receipt_read: u64,
    elevation: u64,
    trees: u64,
    /// The host's scrollback ([`ServerPush::ScrollbackChanged`]).
    scrollback: u64,
    slots: u64,
    locks: u64,
    /// When the project shown was chosen: what was asked before that is of an earlier visit,
    /// to it or to another.
    chosen: u64,
    /// Updates to the active project since the window chose it.
    board: u64,
    // A push carries both lists. A read can refresh either one on its own.
    pins: u64,
    pin_bands: u64,
    vault: u64,
    jobs: u64,
    agents: HashMap<String, u64>,
}

impl Pushed {
    pub(crate) fn elevation_changed(&mut self) {
        self.elevation = self.count;
    }

    /// The count a listing asked now is asked at.
    pub(crate) fn count(&self) -> u64 {
        self.count
    }

    /// `push`, applied by the window showing project `shown`.
    pub(crate) fn heard(&mut self, push: &ServerPush, shown: Option<&str>) {
        self.count += 1;
        let n = self.count;
        let ours = |tree: &str| shown == Some(tree);
        match push {
            ServerPush::PresenceUpdated(_) => self.presence = n,
            ServerPush::PoolUpdated(_) => self.pool = n,
            ServerPush::ProvidersUpdated(_) => self.providers = n,
            ServerPush::ScreensUpdated(_) | ServerPush::ScreenInventoryUpdated(_) => self.screens = n,
            ServerPush::HostPiecesUpdated(_) => self.host_pieces = n,
            ServerPush::TreesUpdated(_) => self.trees = n,
            ServerPush::ScrollbackChanged { .. } => self.scrollback = n,
            ServerPush::BoardUpdated { tree_id, .. } if ours(tree_id) => self.board = n,
            ServerPush::PinsUpdated { tree_id, .. } if ours(tree_id) => (self.pins, self.pin_bands) = (n, n),
            ServerPush::VaultUpdated(vault) if ours(&vault.tree_id) => self.vault = n,
            ServerPush::AgentUpdated(view) if ours(&view.tree_id) => {
                self.agents.insert(view.agent_id.clone(), n);
            }
            // (Gone since: a listing read before it is applied without it.)
            ServerPush::AgentRemoved { tree_id, agent_id, .. } if ours(tree_id) => {
                self.agents.insert(agent_id.clone(), n);
            }
            _ => {}
        }
    }

    /// A confirmed update's local reply is just as new as a host-piece push.
    pub(crate) fn host_pieces_replied(&mut self) {
        self.count += 1;
        self.host_pieces = self.count;
    }

    /// A live read that advanced the update receipt protects it against earlier reads.
    pub(crate) fn host_receipt_read(&mut self) {
        self.count += 1;
        self.host_receipt_read = self.count;
    }

    pub(crate) fn host_pieces_since(&self, asked: u64) -> bool {
        self.host_pieces > asked || self.host_receipt_read > asked
    }

    /// Whether the host's projects were pushed since a request asked at `asked`.
    pub(crate) fn trees_since(&self, asked: u64) -> bool {
        self.trees > asked
    }

    /// Whether the host's scrollback was pushed since a request asked at `asked`.
    pub(crate) fn scrollback_since(&self, asked: u64) -> bool {
        self.scrollback > asked
    }

    /// Whether the active project's pins were pushed since a request asked at `asked`, or
    /// listed by one asked after it.
    pub(crate) fn pins_since(&self, asked: u64) -> bool {
        self.pins > asked
    }

    pub(crate) fn pin_bands_since(&self, asked: u64) -> bool {
        self.pin_bands > asked
    }

    /// Whether the active project's vault was pushed since a request asked at `asked`.
    pub(crate) fn vault_since(&self, asked: u64) -> bool {
        self.vault > asked
    }

    /// Advance the monotonic push/read sequence when issuing a snapshot or jobs/slots/locks read.
    pub(crate) fn ask(&mut self) -> u64 {
        self.count += 1;
        self.count
    }

    /// Whether a `JobList` issued after `asked` has already succeeded and applied to the active project.
    pub(crate) fn jobs_since(&self, asked: u64) -> bool {
        self.jobs > asked
    }

    /// Whether a host-wide `SlotList` issued after `asked` has already succeeded and applied.
    pub(crate) fn slots_since(&self, asked: u64) -> bool {
        self.slots > asked
    }

    /// Whether a host-wide `LockList` issued after `asked` has already succeeded and applied.
    pub(crate) fn locks_since(&self, asked: u64) -> bool {
        self.locks > asked
    }

    /// The active project's pins are as the host answered a request asked at `asked`.
    pub(crate) fn pins_loaded(&mut self, asked: u64) {
        self.pins = self.pins.max(asked);
    }

    pub(crate) fn pin_bands_loaded(&mut self, asked: u64) {
        self.pin_bands = self.pin_bands.max(asked);
    }

    /// Record that a `JobList` issued at `asked` succeeded and applied to the active project.
    pub(crate) fn jobs_loaded(&mut self, asked: u64) {
        self.jobs = self.jobs.max(asked);
    }

    /// Record that a host-wide `SlotList` issued at `asked` succeeded and applied.
    pub(crate) fn slots_loaded(&mut self, asked: u64) {
        self.slots = self.slots.max(asked);
    }

    /// Record that a host-wide `LockList` issued at `asked` succeeded and applied.
    pub(crate) fn locks_loaded(&mut self, asked: u64) {
        self.locks = self.locks.max(asked);
    }

    /// Another project chosen: what the window has is of none pushed of this one before, and
    /// what was asked before is of an earlier visit, to this one too.
    pub(crate) fn project_left(&mut self) {
        self.chosen = self.ask();
        (self.board, self.pins, self.pin_bands, self.vault, self.jobs) = (0, 0, 0, 0, 0);
        self.agents.clear();
    }
}

#[derive(PartialEq, Eq)]
enum ReceiptProgress {
    Advances,
    Regresses,
    Other,
}

fn receipt_progress(current: &HostPiecesStatus, incoming: &HostPiecesStatus) -> ReceiptProgress {
    let (a, b) = match (current.screens_update.as_ref(), incoming.screens_update.as_ref()) {
        (None, Some(_)) => return ReceiptProgress::Advances,
        (Some(a), Some(b)) => (a, b),
        _ => return ReceiptProgress::Other,
    };
    if a.id != b.id {
        // The daemon allocates monotonically ordered UUIDv7 update IDs. Earlier
        // queued receipts from the same connection cannot supersede later ones.
        let ordered = |id: &str| id.as_bytes().get(14) == Some(&b'7') && olo_armada_proto::is_full_id(id);
        return if ordered(&a.id) && ordered(&b.id) { if b.id > a.id { ReceiptProgress::Advances } else { ReceiptProgress::Regresses } } else { ReceiptProgress::Other };
    }
    match (matches!(a.phase, HostScreensUpdatePhase::Updating { .. }), matches!(b.phase, HostScreensUpdatePhase::Updating { .. })) {
        (true, false) => ReceiptProgress::Advances,
        (false, true) => ReceiptProgress::Regresses,
        _ => ReceiptProgress::Other,
    }
}

/// Apply the screen-specific result without changing other pieces reported by a newer answer.
fn replace_screen_piece(current: &mut HostPiecesStatus, incoming: &HostPiecesStatus) {
    current.screens.clone_from(&incoming.screens);
    current.screens_isolate = incoming.screens_isolate;
    current.screens_update.clone_from(&incoming.screens_update);
    current.pending_updates.retain(|piece| piece.piece != "screens");
    drop(current.pending_updates.splice(0..0, incoming.pending_updates.iter().filter(|piece| piece.piece == "screens").cloned()));
}

pub(crate) fn merge_host_pieces(current: Option<&HostPiecesStatus>, mut incoming: HostPiecesStatus, older: bool) -> HostPiecesStatus {
    let Some(current) = current else { return incoming };
    // Within one daemon connection an absent receipt cannot supersede an observed one.
    if current.screens_update.is_some() && incoming.screens_update.is_none() {
        if older {
            return current.clone();
        }
        replace_screen_piece(&mut incoming, current);
        return incoming;
    }
    match receipt_progress(current, &incoming) {
        ReceiptProgress::Regresses => current.clone(),
        ReceiptProgress::Advances if older => {
            let mut merged = current.clone();
            replace_screen_piece(&mut merged, &incoming);
            merged
        }
        _ if older => current.clone(),
        _ => incoming,
    }
}

/// A confirmation reply describes its screen update. A terminal reply for the visible
/// update may finish it even if a newer push has already reported its progress.
pub(crate) fn accept_screen_reply(current: &mut HostPiecesStatus, incoming: &HostPiecesStatus, older: bool) -> bool {
    let Some(update) = incoming.screens_update.as_ref() else { return false };
    let progress = receipt_progress(current, incoming);
    if progress == ReceiptProgress::Advances || progress != ReceiptProgress::Regresses && !older && current.screens_update.as_ref().is_none_or(|existing| existing.id != update.id) {
        replace_screen_piece(current, incoming);
        true
    } else {
        false
    }
}

impl ArmadaApp {
    pub(crate) fn keep_newer_host_status(&self, status: &mut olo_armada_proto::DaemonStatus, asked: u64) {
        if self.pushed.elevation > asked {
            status.elevation_holder = self.status.as_ref().and_then(|s| s.elevation_holder.clone());
        }
        let current = self.status.as_ref().and_then(|status| status.host_pieces.as_ref());
        let older = self.pushed.host_pieces_since(asked);
        if let Some(incoming) = status.host_pieces.take() {
            status.host_pieces = Some(merge_host_pieces(current, incoming, older));
        } else if older || current.is_some_and(|pieces| pieces.screens_update.is_some()) {
            status.host_pieces = current.cloned();
        }
    }

    /// `listed`, asked when the window had applied `asked` pushes, with each part of it the
    /// host pushed since as the window has it: the window's is the push's, or newer, and
    /// what changes after it is pushed again. Of the project the window shows alone (what
    /// it has is of no other). The agents': each pushed since, as the window has it, there
    /// or gone (a terminal ended, an agent pruned); where the daemon's views are ordered, one listed newer
    /// than the window's is kept (`newest_views`, as the listing is applied). False where
    /// the listing's project was taken away since: told, the window chose another and asked
    /// a listing of that. False too where another project was shown after it was asked, even
    /// if its own is shown again: the pushes of that earlier visit are no longer counted, and
    /// coming back asks for a listing of its own. (Applied, such a listing took away a pin
    /// pushed after it was asked, and what was written in that pin.)
    pub(crate) fn as_pushed_since(&mut self, listed: &mut FullSnapshot, asked: u64) -> bool {
        let pushed = &self.pushed;
        if asked < pushed.chosen {
            return false;
        }
        let since = |n: u64| n > asked;
        if since(pushed.trees) && listed.active_tree.as_ref().is_some_and(|tree| !self.trees.iter().any(|t| t.tree_id == *tree)) {
            return false;
        }
        // A project read never installs the host's tables.
        if !listed.project_only {
            if since(pushed.trees) {
                listed.trees.clone_from(&self.trees);
            }
            if since(pushed.presence) {
                listed.presence.clone_from(&self.presence);
            }
            if since(pushed.pool) {
                listed.pool = self.pool.clone();
            }
            if since(pushed.providers) {
                listed.providers.clone_from(&self.providers);
            }
            if since(pushed.screens) {
                listed.screens.clone_from(&self.screens);
                listed.screen_completeness = self.screen_completeness.clone();
                listed.screens_inventory_revision = Some(self.screens_inventory_revision);
                listed.screens_helper_revision = Some(self.screens_helper_revision);
            }
            if let Some(status) = listed.status.as_mut() {
                self.keep_newer_host_status(status, asked);
            }
            if let Some(status) = &mut listed.status {
                self.scrollback_as_pushed(status, asked);
            }
            if since(pushed.slots) {
                listed.slots.clone_from(&self.slots);
                listed.slots_failed = false;
            }
            if since(pushed.locks) {
                listed.locks.clone_from(&self.locks);
                listed.locks_failed = false;
            }
        }
        if listed.active_tree.is_none() || listed.active_tree != self.active_tree {
            return true;
        }
        if since(pushed.board) {
            listed.board.clone_from(&self.board);
        }
        if pushed.pins_since(asked) {
            listed.pins.clone_from(&self.pins);
            listed.pins_failed = self.pins_pane.unsure;
        }
        if pushed.pin_bands_since(asked) {
            listed.pin_bands.clone_from(&self.pin_bands);
        }
        if since(pushed.vault) {
            listed.vault = self.vault.clone();
        }
        if since(pushed.jobs) {
            listed.jobs.clear();
            listed.jobs_failed = false;
            listed.jobs_kept = true;
        }
        listed.agents = self.merge_listed_agents(std::mem::take(&mut listed.agents), asked);
        // apply_snapshot installs the bands only when it accepts the pins.
        // A separate PinList also calls pins_loaded, but carries no bands.
        if !listed.pins_failed {
            self.pushed.pin_bands_loaded(asked);
        }
        true
    }

    /// Merge a targeted or snapshot `AgentList` requested at push count `asked`
    /// with every `AgentUpdated` / `AgentRemoved` push applied since, using the
    /// same `newest_views` ordering rules as the full snapshot path.
    pub(crate) fn merge_listed_agents(&self, mut listed: Vec<olo_armada_proto::AgentView>, asked: u64) -> Vec<olo_armada_proto::AgentView> {
        let since = |n: u64| n > asked;
        let ordered = self.views_ordered();
        for (id, _) in self.pushed.agents.iter().filter(|(_, n)| since(**n)) {
            let shown = self.agents.iter().find(|a| a.agent_id == *id);
            match (listed.iter().position(|a| a.agent_id == *id), shown) {
                (Some(at), Some(shown)) if !ordered => listed[at] = shown.clone(),
                (Some(at), None) => {
                    listed.remove(at);
                }
                (None, Some(shown)) => listed.push(shown.clone()),
                _ => {}
            }
        }
        if ordered { olo_armada_proto::newest_views(listed, &self.agents) } else { listed }
    }
}
