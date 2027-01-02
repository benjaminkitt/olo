//! An approved setup request can open one pane alongside its original
//! pane. Opening it never carries the request text or writes to a terminal.
use super::*;
use olo_rex_client::{LayerKind, LayerState, TerminalProcessSnapshot};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

#[cfg(test)]
mod tests;

const SELECT: &str = "Select the setup pane or a terminal on this computer. Turn off Type in All Panes.";
const STALE: &str = "The setup pane or terminal changed. Choose an agent again.";
const CANCELLED: &str = "Opening the agent was canceled.";
const WAITED: &str = "Rex couldn’t confirm the selected pane in time.";
const CHECK: &str = "Check the current tab before trying again. The agent pane may have opened.";

impl Harness {
    // OpenCode can open a migration pane. The user pastes the prompt.
    pub(crate) const MIGRATION: [Self; 4] = [Self::Claude, Self::Codex, Self::OpenCode, Self::Pi];
}

#[derive(Clone)]
pub(crate) struct MigrationAnchor(Arc<Source>);

struct Source {
    origin: crate::ui::WinId,
    key: BlockKey,
    instance: u64,
    control: ControlClient,
    local_id: Option<String>,
    revision: u64,
    site: Site,
    terminal: Option<(u64, ProcessIds)>,
    sent: AtomicBool,
}

#[derive(PartialEq)]
struct Site {
    tab: String,
    layer: String,
    kind: LayerKind,
    machine: String,
    host: Option<String>,
    terminal: bool,
}

#[derive(Clone, Copy, PartialEq)]
struct ProcessIds {
    child: u32,
    foreground: u32,
}

fn ids(snapshot: &TerminalProcessSnapshot) -> Option<ProcessIds> {
    let child = snapshot.child.as_ref()?;
    let front = snapshot.foreground.as_ref()?;
    (child.pid != 0 && front.pid != 0 && child.user_id == uid() && front.user_id == uid()).then_some(ProcessIds { child: child.pid, foreground: front.pid })
}

fn terminal(st: &HubState, key: &BlockKey) -> Option<(u64, ProcessIds)> {
    let block = st.blocks.get(key)?.lock().unwrap_or_else(|e| e.into_inner());
    if !block.is_terminal || !block.input_ready || !block.data_connected || block.has_ended() || block.other_size_owner || block.password_prompt || block.copy_mode.is_some() {
        return None;
    }
    Some((block.frame.owner, ids(block.process.as_ref()?)?))
}

fn local_id(host: &HostRuntime, control: &ControlClient) -> Option<String> {
    host.server_status.as_ref().and_then(|status| status.host_id.clone()).or_else(|| control.capabilities().host_id())
}

// A local socket can also serve panes on other computers. On older
// peers without machine IDs, reject a pane with a named host.
fn site(view: &SessionView, key: &BlockKey, control: &ControlClient, local_id: Option<&str>) -> Option<Site> {
    let (tab, layer, b) = view.find_block(&key.block_id)?;
    let elsewhere = if b.host_id.is_empty() { b.host.is_some() } else { local_id != Some(b.host_id.as_str()) };
    if key.host_key != LOCAL
        || key.session_id.is_empty()
        || key.block_id.is_empty()
        || view.session_id != key.session_id
        || tab.window_id.is_empty()
        || view.active_window_id.as_ref() != Some(&tab.window_id)
        || layer.layer_state() == LayerState::Minimized
        || tab.zoomed_block_id.is_some()
        || tab.tiled_zoomed_block_id.is_some()
        || b.availability.as_ref().is_some_and(|a| !a.is_ready())
        || b.owner.as_deref().is_some_and(|id| Some(id) != control.client_id())
        || elsewhere
    {
        return None;
    }
    let terminal = match (b.creator_name.as_str(), b.flavor.as_str()) {
        ("com.superlogical.onboarding", "com.superlogical.onboarding.onboarding") => false,
        ("com.superlogical.terminal", "com.superlogical.terminal.shell") => true,
        ("", "com.superlogical.terminal.shell") if control.api_revision() < 47 => true,
        _ => return None,
    };
    Some(Site { tab: tab.window_id.clone(), layer: layer.layer_id.clone(), kind: layer.layer_kind(), machine: b.host_id.clone(), host: b.host.clone(), terminal })
}

fn focused(view: &SessionView, key: &BlockKey) -> bool {
    view.active_window().is_some_and(|tab| tab.focused_block_id.as_ref() == Some(&key.block_id) && crate::workspace::focused(tab) == Some(key.block_id.as_str()))
}

fn managed(st: &HubState, key: &BlockKey, tab: &str) -> bool {
    st.subagents.by_block_any(LOCAL, Some(&key.session_id), &key.block_id).is_some() || st.subagents.by_window(LOCAL, &key.session_id, tab).is_some()
}

impl Source {
    fn same_pane(&self, view: &SessionView) -> bool {
        view.revision >= self.revision && site(view, &self.key, &self.control, self.local_id.as_deref()).as_ref() == Some(&self.site)
    }

    fn current(&self, st: &HubState, host: &HostRuntime) -> bool {
        host.host_instance_id == self.instance
            && local_id(host, &self.control) == self.local_id
            && !managed(st, &self.key, &self.site.tab)
            && self.terminal.is_none_or(|expected| terminal(st, &self.key) == Some(expected))
    }

    fn check(&self, hub: &RexHub, shown: fn(crate::ui::WinId, &BlockKey, &str) -> bool) -> Result<(), String> {
        if !shown(self.origin, &self.key, &self.site.tab) {
            return Err(SELECT.into());
        }
        let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let host = pinned(&st, &self.control)?;
        let view = host.sessions.get(&self.key.session_id).ok_or(STALE)?;
        if !self.current(&st, host) || !self.same_pane(view) || !focused(view, &self.key) {
            return Err(STALE.into());
        }
        Ok(())
    }
}

impl MigrationAnchor {
    pub(crate) fn capture(hub: &RexHub, key: &BlockKey, origin: crate::ui::WinId) -> Result<Self, String> {
        let anchor = Self::snapshot(hub, key, origin)?;
        anchor.0.check(hub, crate::ui::migration_target_ready)?;
        Ok(anchor)
    }

    fn snapshot(hub: &RexHub, key: &BlockKey, origin: crate::ui::WinId) -> Result<Self, String> {
        let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let (host, control) = connected(&st)?;
        let view = host.sessions.get(&key.session_id).ok_or(SELECT)?;
        let local_id = local_id(host, control);
        let site = site(view, key, control, local_id.as_deref()).ok_or(SELECT)?;
        if !focused(view, key) || managed(&st, key, &site.tab) || !control.supports("session.new_split") {
            return Err(SELECT.into());
        }
        let terminal = if site.terminal { Some(terminal(&st, key).ok_or(SELECT)?) } else { None };
        Ok(Self(Arc::new(Source {
            origin,
            key: key.clone(),
            instance: host.host_instance_id,
            control: control.clone(),
            local_id,
            revision: view.revision,
            site,
            terminal,
            sent: AtomicBool::new(false),
        })))
    }

    /// Check installed programs on the chooser's worker.
    pub(crate) fn offers(harness: Harness) -> bool {
        Harness::MIGRATION.contains(&harness) && harness.available()
    }

    /// Only the native chooser calls this, after a person chooses an agent.
    pub(crate) async fn start(&self, hub: &RexHub, harness: Harness, trusted_dir: &Path, cancel: &AtomicBool) -> Result<LocalTab, String> {
        if !Harness::MIGRATION.contains(&harness) {
            return Err("Copy the prompt to use another agent.".into());
        }
        if cancel.load(Ordering::Acquire) {
            return Err(CANCELLED.into());
        }
        tokio::time::timeout(Duration::from_secs(8), async {
            let opts = launch_options(harness, trusted_dir).await?;
            self.create(hub, harness, opts, cancel, crate::ui::migration_target_ready).await
        })
        .await
        .map_err(|_| if self.0.sent.load(Ordering::Acquire) { CHECK } else { WAITED }.to_owned())?
    }

    async fn create(&self, hub: &RexHub, harness: Harness, options: Value, cancel: &AtomicBool, shown: fn(crate::ui::WinId, &BlockKey, &str) -> bool) -> Result<LocalTab, String> {
        let source = &self.0;
        if cancel.load(Ordering::Acquire) {
            return Err(CANCELLED.into());
        }
        if source.sent.load(Ordering::Acquire) {
            return Err(CHECK.into());
        }
        source.check(hub, shown)?;
        let control = &source.control;
        let BlockKey { session_id: sid, block_id: anchor, .. } = &source.key;
        let before = control.session_view(sid).await.map_err(|_| STALE)?.payload;
        if !source.same_pane(&before) || !focused(&before, &source.key) {
            return Err(STALE.into());
        }
        if let Some((_, expected)) = source.terminal {
            let process = control.terminal_process(sid, anchor).await.map_err(|_| STALE)?.payload;
            if ids(&process) != Some(expected) {
                return Err(STALE.into());
            }
        }
        source.check(hub, shown)?;
        if cancel.load(Ordering::Acquire) {
            return Err(CANCELLED.into());
        }
        // Only one click can reach the mutation, even if the reply is lost.
        if source.sent.swap(true, Ordering::AcqRel) {
            return Err(CHECK.into());
        }
        let reply = control.session_new_split(sid, Some(anchor), "right", Some(options)).await.map_err(|_| CHECK)?.payload;
        let [id] = reply["block_ids"].as_array().ok_or(CHECK)?.as_slice() else { return Err(CHECK.into()) };
        let id = id.as_str().filter(|s| !s.is_empty() && before.find_block(s).is_none()).ok_or(CHECK)?;
        if reply["anchor_id"].as_str() != Some(anchor.as_str()) || cancel.load(Ordering::Acquire) {
            return Err(CHECK.into());
        }
        let key = BlockKey { block_id: id.into(), ..source.key.clone() };
        let after = control.session_view(sid).await.map_err(|_| CHECK)?.payload;
        let pane = site(&after, &key, control, source.local_id.as_deref()).filter(|p| p.terminal).ok_or(CHECK)?;
        let split = Arc::new(Split { source: source.clone(), pane, block: OnceLock::new(), frame: OnceLock::new() });
        if !split.matches(&after, &key) || crate::workspace::after_split(&after, anchor, id).is_none() || cancel.load(Ordering::Acquire) {
            return Err(CHECK.into());
        }
        let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let host = pinned(&st, control).map_err(|_| CHECK)?;
        if !source.current(&st, host) {
            return Err(CHECK.into());
        }
        Ok(LocalTab { key, window_id: source.site.tab.clone(), control: control.clone(), harness, first: Arc::default(), split })
    }
}

pub(super) struct Split {
    source: Arc<Source>,
    pane: Site,
    block: OnceLock<std::sync::Weak<olo_sync::Mutex<crate::hub::BlockRuntime>>>,
    frame: OnceLock<u64>,
}

impl Split {
    pub(super) fn visible(&self, key: &BlockKey) -> bool {
        crate::ui::migration_target_ready(self.source.origin, key, &self.pane.tab)
    }

    pub(super) fn matches(&self, view: &SessionView, key: &BlockKey) -> bool {
        let source = &self.source;
        source.same_pane(view)
            && focused(view, key)
            && site(view, key, &source.control, source.local_id.as_deref()).as_ref() == Some(&self.pane)
            && self.pane.layer == source.site.layer
            && self.pane.kind == source.site.kind
            && self.pane.tab == source.site.tab
    }

    // A pending stream keeps the review open but cannot take input.
    // None means the original target is no longer here.
    pub(super) fn ready(&self, st: &HubState, host: &HostRuntime, view: &SessionView, key: &BlockKey) -> Option<bool> {
        if !self.source.current(st, host) || !self.matches(view, key) {
            let source = &self.source;
            tracing::debug!(target: "otalk_migration", instance = host.host_instance_id == source.instance,
                local = local_id(host, &source.control) == source.local_id, managed = managed(st, &source.key, &source.site.tab),
                program = source.terminal.is_none_or(|p| terminal(st, &source.key) == Some(p)),
                source = source.same_pane(view), selected = focused(view, key),
                agent = site(view, key, &source.control, source.local_id.as_deref()).as_ref() == Some(&self.pane),
                "The migration split changed");
            return None;
        }
        self.stream_ready(st, key)
    }

    fn stream_ready(&self, st: &HubState, key: &BlockKey) -> Option<bool> {
        // The first snapshot replaces the placeholder frame on the same
        // block. Pin the block now and the frame when it can take input.
        let Some(block) = st.blocks.get(key) else { return self.block.get().is_none().then_some(false) };
        if !self.block.get_or_init(|| Arc::downgrade(block)).ptr_eq(&Arc::downgrade(block)) {
            return None;
        }
        let live = block.lock().unwrap_or_else(|e| e.into_inner());
        if live.other_size_owner || self.frame.get().is_some_and(|&owner| owner != live.frame.owner) {
            tracing::debug!(target: "otalk_migration", another_owner = live.other_size_owner, "The terminal stream changed");
            return None;
        }
        if !live.input_ready || !live.data_connected {
            return Some(false);
        }
        self.frame.get_or_init(|| live.frame.owner);
        Some(true)
    }
}

impl LocalTab {
    // A review can survive focus moving between these panes. Placing
    // a prompt still requires focus on the agent itself.
    pub(crate) fn review_pair(&self, owner: crate::ui::WinId, origin: &BlockKey, state: &HubState, view: &SessionView) -> Option<bool> {
        let split = &self.split;
        let source = &split.source;
        if owner != source.origin
            || origin != &source.key
            || self.key.host_key != LOCAL
            || self.key.session_id != origin.session_id
            || self.key.block_id == origin.block_id
            || self.window_id != source.site.tab
            || !source.control.same_connection(&self.control)
            || !source.current(state, pinned(state, &self.control).ok()?)
            || !source.same_pane(view)
        {
            return None;
        }
        if view.find_block(&self.key.block_id).is_none() {
            // The worker can receive the split receipt before this client's
            // first session update. No actions are available at that point.
            return focused(view, origin).then_some(false);
        }
        let agent = site(view, &self.key, &self.control, source.local_id.as_deref())?;
        (agent == split.pane && (focused(view, origin) || focused(view, &self.key)) && split.stream_ready(state, &self.key).is_some()).then_some(true)
    }
}
