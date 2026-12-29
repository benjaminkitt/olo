//! Visual links between ordinary tabs. The host can forget the link
//! while a tab is away. Only a confirmed transfer or Undo reinstates it.
//! The service's agent list, permissions and lifecycle stay separate.

use super::{HostRuntime, HubState};
use crate::subagents::{AgentCli, NativeSubagent, SubagentRegistry};
use crate::workspace::{Close, Closing, Tab, Transfer};
use olo_rex_client::{ControlClient, SessionView};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Instant;

/// Both halves must still be the original tabs, down to their panes.
#[derive(Clone)]
pub(super) struct Link {
    child: Arc<Tab>,
    parent: Arc<Tab>,
    id: String,
    host: String,
    session: String,
    block: String,
    title: String,
}

impl Link {
    pub(super) fn capture(host: &str, view: &SessionView, tree: &SubagentRegistry, targets: &[Tab]) -> Vec<Self> {
        let mut stamps: HashMap<String, Arc<Tab>> = HashMap::new();
        let mut tab = |id: &str| {
            if let Some(saved) = stamps.get(id) {
                return Some(saved.clone());
            }
            let window = view.windows.iter().find(|w| w.window_id == id)?;
            let blocks = window.all_blocks().map(|b| b.block_id.clone()).collect();
            let stamp = Arc::new(Tab { id: id.to_owned(), blocks });
            stamps.insert(id.to_owned(), stamp.clone());
            Some(stamp)
        };
        let mut links = Vec::new();
        for row in &tree.entries {
            if row.host_key != host
                || row.session_id != view.session_id
                || !row.tab
                || row.cli != AgentCli::Command
                || row.exited_at.is_some()
                || row.window_id == row.parent_window_id
                || row.is_minder()
                || row.minded_by.is_some()
                || !row.command.is_empty()
                || !targets.iter().any(|t| t.id == row.window_id || t.id == row.parent_window_id)
            {
                continue;
            }
            let (Some(child), Some(parent)) = (tab(&row.window_id), tab(&row.parent_window_id)) else { continue };
            if child.blocks.contains(&row.block_id) && !parent.blocks.is_empty() && row.parent_block_id.as_ref().is_none_or(|id| parent.blocks.contains(id)) {
                links.push(Self { child, parent, id: row.id.clone(), host: host.to_owned(), session: view.session_id.clone(), block: row.block_id.clone(), title: row.display_title() });
            }
        }
        links
    }

    /// The strip and breadcrumb share the tree reader. Supply only a
    /// title and its address. This row never enters the service registry.
    fn display(&self) -> NativeSubagent {
        NativeSubagent {
            id: self.id.clone(),
            name: None,
            host_key: self.host.clone(),
            session_id: self.session.clone(),
            window_id: self.child.id.clone(),
            block_id: self.block.clone(),
            parent_window_id: self.parent.id.clone(),
            parent_block_id: None,
            cli: AgentCli::Command,
            model: String::new(),
            effort: String::new(),
            title: self.title.clone(),
            role: None,
            cwd: None,
            resume_id: None,
            cli_session_id: None,
            transcript_path: None,
            desktop_policy: Default::default(),
            stream_mode: false,
            started_at: 0,
            exited_at: None,
            exit_code: None,
            last_pid: None,
            created_rev: 0,
            seen_live: false,
            exited_by_sync: false,
            session_confidence: None,
            add_dirs: Vec::new(),
            command: Vec::new(),
            minds: None,
            minded_by: None,
            shared_minder: false,
            tab: true,
        }
    }

    fn exact(&self, view: &SessionView) -> bool {
        self.child.present(view) && self.parent.present(view)
    }
}

struct Waiting {
    link: Link,
    until: Instant,
    child: bool,
    parent: bool,
}

#[derive(Default)]
pub(super) struct Placement {
    pub(super) incoming: std::sync::Weak<super::move_reports::Incoming>,
    waiting: VecDeque<Waiting>,
    live: Vec<Link>,
    trees: HashMap<String, SubagentRegistry>,
}

impl HostRuntime {
    pub(super) fn remember_close(&mut self, control: &ControlClient, links: Vec<Link>, plan: &Closing, until: Instant) {
        if !self.control.as_ref().is_some_and(|c| c.same_connection(control)) {
            return;
        }
        let pending = &mut self.placement.waiting;
        let now = Instant::now();
        pending.retain(|item| item.until > now);
        let needs = |id: &str| plan.scope != Close::Session && plan.tabs.iter().any(|tab| tab.id == id);
        for link in links {
            if plan.scope != Close::Session && !needs(&link.child.id) && !needs(&link.parent.id) {
                continue;
            }
            // Match the per-window history bound. Expiry needs no timer.
            if pending.len() >= 100 {
                pending.pop_front();
            }
            pending.push_back(Waiting { child: needs(&link.child.id), parent: needs(&link.parent.id), link, until });
        }
    }
}

impl HubState {
    /// Use only for presentation and navigation. Permission checks,
    /// state reports and agent commands must read the service registry.
    pub(crate) fn tab_tree(&self, host: &str, session: &str) -> &SubagentRegistry {
        self.hosts.get(host).and_then(|h| h.placement.trees.get(session)).unwrap_or(&self.subagents)
    }

    pub(super) fn restore_links(&mut self, control: &ControlClient, host: &str, session: &str, tab: &str, block: &str) {
        let Some(h) = self.hosts.get_mut(host).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(control))) else { return };
        let Some(view) = h.sessions.get(session) else { return };
        let now = Instant::now();
        let placement = &mut h.placement;
        let mut changed = false;
        placement.waiting.retain_mut(|item| {
            let link = &item.link;
            if item.until <= now {
                return false;
            }
            let child = item.child && link.child.id == tab;
            let parent = item.parent && link.parent.id == tab;
            if link.host != host || link.session != session || (item.child || item.parent) && !(child || parent) {
                return true;
            }
            if !view.windows.iter().any(|w| w.window_id == tab && w.find_block(block).is_some()) {
                return false;
            }
            // A bulk close can take two Undo operations to bring both
            // tabs back. Seeing a tab in a view alone cannot restore it.
            item.child &= !child;
            item.parent &= !parent;
            if item.parent || item.child {
                return true;
            }
            if link.exact(view) {
                placement.live.retain(|old| old.session != session || old.child.id != link.child.id);
                placement.live.push(link.clone());
                changed = true;
            }
            false
        });
        if changed {
            self.update_links(host, None);
        }
    }

    pub(super) fn move_links(&mut self, control: &ControlClient, moved: &Transfer, links: Vec<Link>) {
        let Some(h) = self.hosts.get_mut(&moved.host).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(control))) else { return };
        let (Some(src), Some(dst)) = (h.sessions.get(&moved.from), h.sessions.get(&moved.to)) else { return };
        if links.is_empty() || !moved.confirmed(src, dst) {
            return;
        }
        for mut link in links {
            if link.host == moved.host && link.session == moved.from && moved.moved(&link.child.id) && moved.moved(&link.parent.id) && link.exact(dst) {
                link.session.clone_from(&moved.to);
                h.placement.live.retain(|old| old.session != moved.to || old.child.id != link.child.id);
                h.placement.live.push(link);
            }
        }
        self.update_links(&moved.host, None);
    }

    /// A normal end retires the link. Rebuild only when the set changes
    /// or the host sends a new account of its children.
    pub(super) fn update_links(&mut self, host: &str, changed: Option<&str>) {
        let Some(h) = self.hosts.get_mut(host) else { return };
        let placement = &mut h.placement;
        if placement.live.is_empty() {
            return;
        }
        let original = placement.live.len();
        placement.live.retain(|link| {
            if changed.is_some_and(|sid| sid != link.session) {
                return true;
            }
            let Some(view) = h.sessions.get(&link.session) else { return false };
            // Adding a split after restoration is fine. A missing or
            // replaced original pane ends the visual relationship.
            [&link.parent, &link.child].iter().all(|tab| view.windows.iter().any(|w| w.window_id == tab.id && tab.blocks.iter().all(|id| w.find_block(id).is_some())))
                && self
                    .subagents
                    .by_window(host, &link.session, &link.child.id)
                    .is_none_or(|entry| entry.tab && entry.id == link.id && entry.parent_window_id == link.parent.id && entry.block_id == link.block)
        });
        if changed.is_some() && placement.live.len() == original {
            return;
        }
        placement.trees.clear();
        for link in &placement.live {
            let sid = &link.session;
            if self.subagents.by_window(host, sid, &link.child.id).is_some() {
                continue;
            }
            let tree = placement.trees.entry(sid.clone()).or_insert_with(|| SubagentRegistry {
                entries: self.subagents.entries.iter().filter(|e| e.host_key == host && e.session_id == *sid && e.exited_at.is_none()).cloned().collect(),
                ..Default::default()
            });
            if !tree.is_placed(host, sid, &link.child.id) && !tree.placed_under(host, sid, &link.child.id, &link.parent.id) {
                tree.entries.push(link.display());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::RexHub;
    use serde_json::json;
    use std::time::Duration;

    fn view(session: &str) -> SessionView {
        let tab = |w: &str, b: &str| json!({"window_id":w,"layers":[{"layer_id":w,"kind":"tiled","blocks":[{"block_id":b}]}]});
        serde_json::from_value(json!({"session_id":session,"revision":3,"active_window_id":"child",
            "windows":[tab("parent","a"),tab("child","b"),tab("other","c")]}))
        .unwrap()
    }

    fn ordinary() -> NativeSubagent {
        serde_json::from_value(json!({"host_key":"lab","session_id":"s","id":"plain","window_id":"child","block_id":"b",
            "parent_window_id":"parent","parent_block_id":"a","cli":"command","title":"Output","model":"","effort":"","tab":true,
            "cwd":"not copied","transcript_path":"not copied","desktop_policy":{"mode":"inherit"}}))
        .unwrap()
    }

    fn count(state: &HubState, sid: &str) -> usize {
        let session = &state.hosts["lab"].sessions[sid];
        Tab::tree("lab", session, "parent", state.tab_tree("lab", sid)).len()
    }

    #[test]
    fn queued_closes_keep_the_reviewed_limit_and_saved_deadline() {
        use crate::hub::HostWindowOp;
        use crate::settings::otalk::{self, UNDO_LIMIT};
        use crate::workspace::{self, Edit};
        use olo_rex_client::{RexEndpoint, SessionSummary};

        let Some(hub) = crate::ui::workspace_actions::transfer_fixture("hub::placement::tests::queued_closes_keep_the_reviewed_limit_and_saved_deadline") else { return };
        let set = |value: u32| otalk::update(|model| model.apply(UNDO_LIMIT, &json!({"value":value}))).unwrap();
        for (api, requested, expected) in [(19, 37, 0), (31, 37, 60), (31, 0, 0), (33, 37, 37), (75, 600, 600), (75, 0, 0)] {
            hub.rt.block_on(async {
                let (control, mut peer) = hub.test_requests_at(Some(api)).await;
                let (send, mut queue) = tokio::sync::mpsc::unbounded_channel();
                let mut original = view("s");
                for tab in &mut original.windows {
                    tab.layers[0].blocks[0].creator_name = "fixture".into();
                }
                let mut host = HostRuntime::test_connected("lab", HashMap::from([("s".into(), original.clone())]));
                host.session_summaries.push(SessionSummary { session_id: "s".into(), label: "Test".into() });
                host.control = Some(control.clone());
                host.window_tx = Some(send);
                {
                    let mut state = hub.state.lock().unwrap();
                    state.hosts.insert("lab".into(), host);
                    state.subagents.entries = vec![ordinary()];
                }
                set(requested);
                let seconds = Closing::retention(workspace::preferences().undo_seconds, &control);
                assert_eq!(seconds, expected, "API {api}");
                let plan = Closing::capture(&original, Close::Tab, false).unwrap();
                let answer = hub.workspace_edit("lab", &original, Edit::Close { plan, seconds }, None);
                let HostWindowOp::Workspace(job) = queue.try_recv().unwrap() else { panic!() };
                set(if requested == 0 { 37 } else { 0 });
                let endpoint = RexEndpoint::Unix(Default::default());
                let server = async {
                    let (call, reply) = peer.recv().await.unwrap();
                    assert_eq!(call["method"], "session.view");
                    reply.send(json!(original)).unwrap();
                    let (call, reply) = peer.recv().await.unwrap();
                    assert_eq!(call["method"], "session.close_window");
                    let mut payload = json!({"session_id":"s","window_id":"child"});
                    if expected > 0 {
                        if api < 33 {
                            payload["undoable"] = json!(true);
                        } else {
                            payload["undoable_for_secs"] = json!(expected);
                        }
                    }
                    assert_eq!(call["payload"], payload);
                    reply.send(json!({"revision":4})).unwrap();
                    let (call, reply) = peer.recv().await.unwrap();
                    assert_eq!(call["method"], "session.view");
                    let mut after = original.clone();
                    after.windows.remove(1);
                    after.active_window_id = Some("parent".into());
                    after.revision = 4;
                    reply.send(json!(after)).unwrap();
                };
                let start = Instant::now();
                tokio::time::timeout(Duration::from_secs(4), async {
                    tokio::join!(job.run(&hub.inner, "lab", &control, &endpoint), server);
                    answer.await.unwrap();
                })
                .await
                .unwrap();
                let end = Instant::now();
                let expiry = || hub.state.lock().unwrap().hosts["lab"].placement.waiting.iter().map(|row| row.until).collect::<Vec<_>>();
                let deadlines = expiry();
                if expected == 0 {
                    assert!(deadlines.is_empty());
                } else {
                    let interval = Duration::from_secs(u64::from(expected));
                    assert_eq!(deadlines.len(), 1);
                    assert!((start + interval..=end + interval).contains(&deadlines[0]));
                }
                set(12);
                assert_eq!(expiry(), deadlines);
            });
        }
    }

    #[test]
    fn undo_restores_only_the_held_child_and_its_original_parent_on_the_same_connection() {
        let hub = RexHub::test_offline(|_| {});
        hub.rt.block_on(async {
            let (ctrl, _wire) = hub.test_requests_at(Some(31)).await;
            let (other, _wire2) = hub.test_requests_at(Some(31)).await;
            for case in ["undo", "wrong child", "wrong parent", "different control", "expired", "wrong reply", "not a tab", "reparented"] {
                let mut state = hub.state.lock().unwrap();
                let before = view("s");
                let plan = Closing::capture(&before, Close::Tab, false).unwrap();
                state.subagents.entries = vec![NativeSubagent { tab: case != "not a tab", ..ordinary() }];
                let links = Link::capture("lab", &before, &state.subagents, &plan.tabs);
                let mut after = before.clone();
                if case == "wrong parent" || case == "wrong child" {
                    after.windows[usize::from(case == "wrong child")].layers[0].blocks[0].block_id = "new".into();
                }
                let mut host = HostRuntime::test_connected("lab", HashMap::from([("s".into(), after)]));
                host.control = Some(ctrl.clone());
                let until = if case == "expired" { Instant::now() } else { Instant::now() + Duration::from_secs(60) };
                host.remember_close(&ctrl, links, &plan, until);
                state.hosts.insert("lab".into(), host);
                state.subagents.entries.clear();
                assert_eq!(count(&state, "s"), 1);
                state.restore_links(if case == "different control" { &other } else { &ctrl }, "lab", "s", "child", if case == "wrong reply" { "a" } else { "b" });
                if case == "reparented" {
                    state.subagents.entries.push(NativeSubagent { parent_window_id: "other".into(), parent_block_id: Some("c".into()), ..ordinary() });
                    state.update_links("lab", None);
                    state.subagents.entries.clear();
                    state.update_links("lab", None);
                }
                assert_eq!(count(&state, "s"), if case == "undo" { 2 } else { 1 }, "{case}");
                assert!(state.subagents.entries.is_empty());
                if case == "undo" {
                    let row = state.tab_tree("lab", "s").by_window("lab", "s", "child").unwrap();
                    assert!(row.tab && row.command.is_empty() && row.cwd.is_none() && row.transcript_path.is_none());
                    assert_eq!(row.desktop_policy, crate::subagents::DesktopPolicy::None);
                }
                state.hosts.get_mut("lab").unwrap().clear_protocol();
                assert_eq!(count(&state, "s"), 1);
            }
        });
    }

    #[test]
    fn a_forgotten_visual_link_follows_both_transferred_tabs_and_ends_with_either_one() {
        let hub = RexHub::test_offline(|_| {});
        hub.rt.block_on(async {
            let (ctrl, _wire) = hub.test_requests_at(Some(31)).await;
            for closed in ["parent", "child"] {
                let mut state = hub.state.lock().unwrap();
                let mut source = view("s");
                let mut dest = SessionView { session_id: "d".into(), ..Default::default() };
                state.subagents.entries = vec![ordinary()];
                let tabs = Tab::tree("lab", &source, "child", &state.subagents);
                let links = Link::capture("lab", &source, &state.subagents, &tabs);
                let moved = Transfer { host: "lab".into(), from: "s".into(), to: "d".into(), tabs };
                dest.windows.extend(source.windows.drain(..2));
                let mut host = HostRuntime::test_connected("lab", HashMap::from([("s".into(), source), ("d".into(), dest.clone())]));
                host.control = Some(ctrl.clone());
                state.hosts.insert("lab".into(), host);
                crate::subagents::transferred(&mut state.subagents, &moved);
                state.move_links(&ctrl, &moved, links);
                // The helper forgets the old entry after the move.
                state.subagents.entries.clear();
                state.update_links("lab", None);
                assert_eq!(count(&state, "d"), 2);
                assert!(state.subagents.entries.is_empty());
                state.hosts.get_mut("lab").unwrap().sessions.get_mut("d").unwrap().windows.retain(|w| w.window_id != closed);
                state.update_links("lab", Some("d"));
                state.hosts.get_mut("lab").unwrap().sessions.insert("d".into(), dest);
                state.update_links("lab", Some("d"));
                assert_eq!(count(&state, "d"), 1);
            }
        });
    }

    #[test]
    fn a_bulk_close_needs_both_undo_results_and_a_whole_session_takes_one() {
        let hub = RexHub::test_offline(|_| {});
        hub.rt.block_on(async {
            let (ctrl, _wire) = hub.test_requests_at(Some(31)).await;
            for scope in [Close::OtherTabs, Close::Session] {
                let mut state = hub.state.lock().unwrap();
                let mut session = view("s");
                session.active_window_id = Some("other".into());
                let plan = Closing::capture(&session, scope, false).unwrap();
                state.subagents.entries = vec![ordinary()];
                let links = Link::capture("lab", &session, &state.subagents, &plan.tabs);
                let mut host = HostRuntime::test_connected("lab", HashMap::from([("s".into(), session)]));
                host.control = Some(ctrl.clone());
                host.remember_close(&ctrl, links, &plan, Instant::now() + Duration::from_secs(60));
                state.hosts.insert("lab".into(), host);
                state.subagents.entries.clear();
                // A view can already show both tabs before both replies
                // arrive. An unrelated Undo never confirms a sibling.
                state.restore_links(&ctrl, "lab", "s", "other", "c");
                if scope == Close::OtherTabs {
                    assert_eq!(count(&state, "s"), 1);
                    state.restore_links(&ctrl, "lab", "s", "child", "b");
                    assert_eq!(count(&state, "s"), 1);
                    state.restore_links(&ctrl, "lab", "s", "parent", "a");
                }
                assert_eq!(count(&state, "s"), 2);
                assert!(state.subagents.entries.is_empty());
            }
        });
    }
}
