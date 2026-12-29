//! The navigator chooses the number of panes. Labels, progress and jump
//! targets stay in the workspace that owns the connection.
use super::*;
use crate::attention::terminal_text;
use crate::hub::{BlockRuntime, client::Source};
use olo_kit::{
    card::{Card, Part, Row},
    tip::CardAction,
};
use olo_rex_client::{ProgramStatusRecord, WindowView};
use std::sync::Weak;

#[derive(Clone)]
pub struct Jump {
    source: Source,
    tab: String,
    key: BlockKey,
    pane: Weak<Mutex<BlockRuntime>>,
    list: navigation_rail::NavigationList,
}

impl Jump {
    pub(super) fn activity(source: &Source, tab: &str, key: &BlockKey, runtime: &Arc<Mutex<BlockRuntime>>) -> Self {
        Self { source: source.clone(), tab: tab.into(), key: key.clone(), pane: Arc::downgrade(runtime), list: navigation_rail::NavigationList::ActivityList }
    }

    pub(super) fn available(&self, navigator: Option<&navigation_rail::Navigator>, mode: SidebarMode) -> bool {
        let active = match mode {
            SidebarMode::Sessions => navigation_rail::NavigationList::HostTree,
            SidebarMode::Activity => navigation_rail::NavigationList::ActivityList,
        };
        self.list == active && navigator.is_some_and(|n| n.preview_rows(active) > 0)
    }

    pub(super) fn resolve(&self, state: &HubState) -> Option<BlockKey> {
        if !self.source.current(state) || !Arc::ptr_eq(&self.pane.upgrade()?, state.blocks.get(&self.key)?) {
            return None;
        }
        let session = state.hosts.get(&self.key.host_key)?.sessions.get(&self.key.session_id)?;
        session.windows.iter().find(|w| w.window_id == self.tab)?.find_block(&self.key.block_id)?;
        Some(self.key.clone())
    }
}

pub(super) enum Origin {
    Tab { host: String, session: String, tab: String },
    Pane(BlockKey),
}

impl Origin {
    fn target<'a>(&self, state: &'a HubState) -> Option<(&'a olo_rex_client::SessionView, &'a WindowView, Option<&'a str>)> {
        let (host, session) = match self {
            Self::Tab { host, session, .. } => (host, session),
            Self::Pane(k) => (&k.host_key, &k.session_id),
        };
        let session = state.hosts.get(host)?.sessions.get(session)?;
        let (window, first) = match self {
            Self::Tab { tab, .. } => {
                let w = session.windows.iter().find(|w| w.window_id == *tab)?;
                (w, w.focused_block_id.as_deref())
            }
            Self::Pane(k) => {
                let w = session.windows.iter().find(|w| w.find_block(&k.block_id).is_some())?;
                (w, w.find_block(&k.block_id).map(|b| b.block_id.as_str()))
            }
        };
        Some((session, window, first))
    }
}

// Keep the message and percentage with the status that won the priority
// comparison. Servers can deliver records in any order.
pub(super) fn report(records: &[ProgramStatusRecord]) -> (Option<String>, Option<u8>) {
    let Some((_, r)) = AgentActivity::from_records(records) else { return (None, None) };
    let text = r.msg.as_deref().filter(|s| !s.is_empty()).or(r.title.as_deref()).map(terminal_text).filter(|s| !s.is_empty());
    (text, r.progress.filter(|p| *p <= 100))
}

fn describe(block: &BlockRuntime, selected: bool) -> Row {
    let name = crate::hub::pane_title(&block.title, &block.label, block.program_title().as_deref(), "");
    let status = match block.display_activity() {
        AgentActivity::Blocked => "Waiting",
        AgentActivity::Error => "Failed",
        AgentActivity::Working => "Working",
        AgentActivity::Done => "Done",
        AgentActivity::Idle => "Idle",
    };
    let (note, progress) = report(&block.program_statuses);
    let progress = progress.or_else(|| block.progress().and_then(|(_, percent)| percent).filter(|n| *n <= 100));
    let status = olo_kit::words::tr(status);
    let value = progress.map_or_else(|| status.to_string(), |percent| format!("{status} · {percent}%"));
    let mut row = Row::new(terminal_text(&name), value).strong(selected);
    if let Some(percent) = progress {
        row = row.level(f32::from(percent) / 100., None);
    }
    if let Some(detail) = note {
        row = row.note(detail);
    }
    row
}

fn preview(state: &HubState, origin: &Origin, limit: usize, hint: Option<&str>) -> Option<(Card, Vec<Jump>)> {
    let (host, list) = match origin {
        Origin::Tab { host, .. } => (host, navigation_rail::NavigationList::HostTree),
        Origin::Pane(key) => (&key.host_key, navigation_rail::NavigationList::ActivityList),
    };
    let source = Source::capture(state, host)?;
    let (session, window, first) = origin.target(state)?;
    let label = if session.label.is_empty() { &session.session_id } else { &session.label };
    let name = terminal_text(&format!("{} · {label}", state.hosts.get(host)?.label));
    let mut card = Card::new(name);
    let caption = hint.filter(|s| !s.is_empty()).unwrap_or(&window.label);
    if !caption.is_empty() {
        card = card.caption(terminal_text(caption));
    }
    let mut actions = Vec::new();
    let mut rows = Vec::new();
    let first_pane = first.and_then(|id| window.find_block(id));
    let others = window.all_blocks().filter(|b| Some(b.block_id.as_str()) != first);
    for pane in first_pane.into_iter().chain(others) {
        if rows.len() >= limit {
            break;
        }
        let key = BlockKey { host_key: host.clone(), session_id: session.session_id.clone(), block_id: pane.block_id.clone() };
        let Some(runtime) = state.blocks.get(&key) else { continue };
        let block = runtime.lock().unwrap_or_else(|e| e.into_inner());
        rows.push(describe(&block, Some(key.block_id.as_str()) == first));
        actions.push(Jump { source: source.clone(), tab: window.window_id.clone(), key, pane: Arc::downgrade(runtime), list });
    }
    if rows.is_empty() {
        return None;
    }
    Some((card.part(Part::Rows { heading: None, rows }), actions))
}

pub(super) fn attach(cx: &mut WindowCx, element: Element, tip: String, id: WinId, origin: Origin, limit: usize, hint: Option<String>) -> Element {
    olo_kit::tip::on_row_card(cx, element, tip, move || {
        let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
        let (card, panes) = preview(&state, &origin, limit, hint.as_deref())?;
        drop(state);
        let actions = panes
            .into_iter()
            .map(|target| {
                let key = format!("rex-preview-{}", style::key((&target.key, &target.tab, target.pane.as_ptr())));
                CardAction::new(key, move || {
                    if let Some(slot) = wins().map.get(&id) {
                        slot.handle.messenger().send(WinMsg::PreviewPane(Box::new(target.clone())));
                    }
                })
            })
            .collect();
        Some((card, actions))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocked_pane_detail_and_progress_override_an_earlier_completion() {
        let done = ProgramStatusRecord { state: "done".into(), progress: Some(100), msg: Some("Saved".into()), ..Default::default() };
        let blocked = ProgramStatusRecord { state: "blocked".into(), progress: Some(15), title: Some("Need input".into()), ..Default::default() };
        for statuses in [[done.clone(), blocked.clone()], [blocked, done]] {
            assert_eq!(report(&statuses), (Some("Need input".into()), Some(15)));
        }
    }

    #[test]
    fn an_activity_preview_keeps_the_hovered_pane_first_and_rejects_a_replacement() {
        let hub = RexHub::test_offline(|_| {});
        let (control, _peer) = hub.rt.block_on(hub.test_requests());
        let first = crate::hub::files::install_test_pane(&hub, control);
        let mut state = hub.state.lock().unwrap();
        let second = BlockKey { block_id: "other".into(), ..first.clone() };
        let block = BlockRuntime::new(80, 24, &state.active_theme());
        state.blocks.insert(second.clone(), Arc::new(Mutex::new(block)));
        let pane = olo_rex_client::BlockInfo { block_id: second.block_id.clone(), ..Default::default() };
        let session = state.hosts.get_mut("work").unwrap().sessions.get_mut("S").unwrap();
        session.windows[0].layers[0].blocks.push(pane);
        session.windows[0].focused_block_id = Some(first.block_id.clone());
        let origin = Origin::Tab { host: "work".into(), session: "S".into(), tab: "W".into() };
        let (_, actions) = preview(&state, &origin, 2, None).unwrap();
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[0].resolve(&state), Some(first));
        let (_, actions) = preview(&state, &Origin::Pane(second.clone()), 1, None).unwrap();
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].resolve(&state), Some(second.clone()));
        assert!(!actions[0].available(None, SidebarMode::Activity));
        let tab = &mut state.hosts.get_mut("work").unwrap().sessions.get_mut("S").unwrap().windows[0];
        tab.layers[0].blocks.reverse();
        assert_eq!(actions[0].resolve(&state), Some(second.clone()));
        state.hosts.get_mut("work").unwrap().sessions.get_mut("S").unwrap().windows[0].window_id = "moved".into();
        assert!(actions[0].resolve(&state).is_none());
        state.hosts.get_mut("work").unwrap().sessions.get_mut("S").unwrap().windows[0].window_id = "W".into();
        let block = BlockRuntime::new(80, 24, &state.active_theme());
        state.blocks.insert(second, Arc::new(Mutex::new(block)));
        assert!(actions[0].resolve(&state).is_none());
    }

    #[test]
    fn a_preview_cannot_follow_a_pane_id_to_another_connection() {
        let hub = RexHub::test_offline(|_| {});
        let (control, _first) = hub.rt.block_on(hub.test_requests());
        let key = crate::hub::files::install_test_pane(&hub, control);
        let (replacement, _second) = hub.rt.block_on(hub.test_requests());
        let mut state = hub.state.lock().unwrap();
        let (_, actions) = preview(&state, &Origin::Pane(key), 4, None).unwrap();
        state.hosts.get_mut("work").unwrap().control = Some(replacement);
        assert!(actions[0].resolve(&state).is_none());
    }
}
