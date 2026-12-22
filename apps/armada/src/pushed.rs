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

use olo_armada_proto::ServerPush;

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
    trees: u64,
    /// The host's scrollback ([`ServerPush::ScrollbackChanged`]).
    scrollback: u64,
    /// Of the project shown, since it was chosen: its board, pins and vault, its jobs and
    /// slots asked for again, and each of its agents, by id.
    board: u64,
    pins: u64,
    vault: u64,
    jobs: u64,
    agents: HashMap<String, u64>,
}

impl Pushed {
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
            ServerPush::ScreensUpdated(_) => self.screens = n,
            ServerPush::TreesUpdated(_) => self.trees = n,
            ServerPush::ScrollbackChanged { .. } => self.scrollback = n,
            ServerPush::BoardUpdated { tree_id, .. } if ours(tree_id) => self.board = n,
            ServerPush::PinsUpdated { tree_id, .. } if ours(tree_id) => self.pins = n,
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

    /// Whether the host's projects were pushed since a request asked at `asked`.
    pub(crate) fn trees_since(&self, asked: u64) -> bool {
        self.trees > asked
    }

    /// Whether the host's scrollback was pushed since a request asked at `asked`.
    pub(crate) fn scrollback_since(&self, asked: u64) -> bool {
        self.scrollback > asked
    }

    /// The project's jobs, slots and locks asked for again, for the push just applied (a job or a
    /// place changed, which is told, not pushed): the answer is newer than a listing's.
    pub(crate) fn jobs_asked(&mut self) {
        self.jobs = self.count;
    }

    /// Another project chosen: what the window has is of none pushed of this one before.
    pub(crate) fn project_left(&mut self) {
        (self.board, self.pins, self.vault, self.jobs) = (0, 0, 0, 0);
        self.agents.clear();
    }
}

impl ArmadaApp {
    /// `listed`, asked when the window had applied `asked` pushes, with each part of it the
    /// host pushed since as the window has it: the window's is the push's, or newer, and
    /// what changes after it is pushed again. Of the project the window shows alone (what
    /// it has is of no other). The agents': each pushed since, as the window has it, there
    /// or gone (a terminal ended, an agent pruned); where the daemon's views are ordered, one listed newer
    /// than the window's is kept (`newest_views`, as the listing is applied). False where
    /// the listing's project was taken away since: told, the window chose another and asked
    /// a listing of that.
    pub(crate) fn as_pushed_since(&self, listed: &mut FullSnapshot, asked: u64) -> bool {
        let pushed = &self.pushed;
        let since = |n: u64| n > asked;
        if since(pushed.trees) {
            if listed.active_tree.as_ref().is_some_and(|tree| !self.trees.iter().any(|t| t.tree_id == *tree)) {
                return false;
            }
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
        }
        if let Some(status) = &mut listed.status {
            self.scrollback_as_pushed(status, asked);
        }
        if listed.active_tree.is_none() || listed.active_tree != self.active_tree {
            return true;
        }
        if since(pushed.board) {
            listed.board.clone_from(&self.board);
        }
        if since(pushed.pins) {
            listed.pins.clone_from(&self.pins);
        }
        if since(pushed.vault) {
            listed.vault = self.vault.clone();
        }
        if since(pushed.jobs) {
            listed.jobs.clone_from(&self.jobs);
            listed.slots.clone_from(&self.slots);
            listed.locks.clone_from(&self.locks);
        }
        let ordered = self.views_ordered();
        for (id, _) in pushed.agents.iter().filter(|(_, n)| since(**n)) {
            let shown = self.agents.iter().find(|a| a.agent_id == *id);
            match (listed.agents.iter().position(|a| a.agent_id == *id), shown) {
                (Some(at), Some(shown)) if !ordered => listed.agents[at] = shown.clone(),
                (Some(at), None) => {
                    listed.agents.remove(at);
                }
                (None, Some(shown)) => listed.agents.push(shown.clone()),
                _ => {}
            }
        }
        true
    }
}
