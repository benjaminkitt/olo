use std::collections::HashSet;

use olo_rex_client::SessionView;

use crate::subagents::SubagentRegistry;

/// One server tab and the child tabs the strip presents under it.
/// The block IDs also constrain the broadcast group moved to the new
/// session. Arrival at a reused position never grants a pane input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Tab {
    pub id: String,
    pub blocks: HashSet<String>,
}

impl Tab {
    pub(crate) fn tree(host: &str, session: &SessionView, selected: &str, children: &SubagentRegistry) -> Vec<Self> {
        let live = session.windows.iter().map(|w| w.window_id.clone()).collect();
        let root = children.root_ancestor(host, &session.session_id, selected, &live);
        session
            .windows
            .iter()
            .filter(|w| children.root_ancestor(host, &session.session_id, &w.window_id, &live) == root)
            .map(|w| Self { id: w.window_id.clone(), blocks: w.all_blocks().map(|b| b.block_id.clone()).collect() })
            .collect()
    }

    /// Keep the active tab at the source until the other members have
    /// moved. Insert it before its original successor to restore order.
    pub(crate) fn moves<'a>(tabs: &'a [Self], selected: &'a str) -> impl Iterator<Item = (&'a Self, Option<&'a str>)> {
        let at = tabs.iter().position(|tab| tab.id == selected);
        let next = at.and_then(|i| tabs.get(i + 1)).map(|tab| tab.id.as_str());
        tabs.iter().filter(move |tab| tab.id != selected).map(|tab| (tab, None)).chain(at.map(|i| (&tabs[i], next)))
    }

    pub(crate) fn present(&self, view: &SessionView) -> bool {
        let Some(tab) = view.windows.iter().find(|w| w.window_id == self.id) else { return false };
        let mut expected = self.blocks.clone();
        tab.all_blocks().all(|b| expected.remove(&b.block_id)) && expected.is_empty()
    }

    pub(crate) fn absent(&self, view: &SessionView) -> bool {
        view.windows.iter().all(|w| w.window_id != self.id && w.all_blocks().all(|b| !self.blocks.contains(&b.block_id)))
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Transfer {
    pub host: String,
    pub from: String,
    pub to: String,
    pub tabs: Vec<Tab>,
}

impl Transfer {
    pub fn moved(&self, tab: &str) -> bool {
        self.tabs.iter().any(|t| t.id == tab)
    }

    pub fn confirmed(&self, source: &SessionView, dest: &SessionView) -> bool {
        !self.tabs.is_empty() && self.from != self.to && self.from == source.session_id && self.to == dest.session_id && self.tabs.iter().all(|t| t.absent(source) && t.present(dest))
    }

    pub fn move_broadcast(&self, membership: &mut HashSet<(String, String, String)>) {
        for tab in &self.tabs {
            let old = (self.host.clone(), self.from.clone(), tab.id.clone());
            let new = (self.host.clone(), self.to.clone(), tab.id.clone());
            if membership.remove(&old) {
                membership.insert(new);
            } else {
                membership.remove(&new);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moving_a_tab_tree_keeps_the_selection_until_the_last_step_without_reordering() {
        let group = ["root", "child", "sibling"].map(|id| Tab { id: id.to_owned(), blocks: HashSet::new() });
        for active in &group {
            let mut dest = vec!["original"];
            for (index, (tab, before)) in Tab::moves(&group, &active.id).enumerate() {
                assert_eq!(index == group.len() - 1, tab == active);
                let at = before.map_or(dest.len(), |id| dest.iter().position(|entry| *entry == id).unwrap());
                dest.insert(at, &tab.id);
            }
            assert_eq!(dest, ["original", "root", "child", "sibling"]);
        }
    }
}
