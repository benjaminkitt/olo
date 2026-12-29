//! One workspace can review the effect of an explicitly requested reload.
//! Only the status crosses the OTalk boundary. The connection and original
//! configuration stay here and are discarded with the window.
use super::*;
use crate::{hub::client::Source, otalk_tabs::LocalTab};
use olo_kit::Cx;
use olo_rex_client::{KeymapConfigInfo, SessionView};
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(test)]
mod tests;

const LOCAL: &str = "local";
const LOST: &str = "The migration workspace changed. Open setup again.";
const WAIT: &str = "Wait for Rex to finish the current step.";

#[derive(Clone)]
pub(crate) struct Review(Arc<Origin>);

struct Origin {
    owner: WinId,
    source: Source,
    pane: BlockKey,
    tab: String,
    config: Option<KeymapConfigInfo>,
    installed: AtomicBool,
}

#[derive(Default)]
pub(super) struct State {
    active: Option<Box<Active>>,
    last: Option<Status>,
}

impl State {
    pub(super) fn reported(&self) -> bool {
        self.last.is_some()
    }
}

struct Active {
    review: Review,
    split: LocalTab,
    seen: bool,
    reply: Option<Result<Receipt, ()>>,
    work: Option<tokio::task::AbortHandle>,
}

impl Drop for Active {
    fn drop(&mut self) {
        if let Some(task) = self.work.take() {
            task.abort();
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Status {
    Idle,
    Waiting,
    Checking,
    Unchanged,
    Problems,
    Loaded,
    Failed,
    Unavailable,
}

impl Status {
    fn event(self) -> &'static str {
        match self {
            Self::Idle => "migration:idle",
            Self::Waiting => "migration:waiting",
            Self::Checking => "migration:checking",
            Self::Unchanged => "migration:unchanged",
            Self::Problems => "migration:problems",
            Self::Loaded => "migration:loaded",
            Self::Failed => "migration:failed",
            Self::Unavailable => "migration:unavailable",
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Receipt {
    generation: u64,
    problems: bool,
}

impl Receipt {
    fn read(payload: &Value, requested: u64) -> Option<Self> {
        let generation = payload.get("generation")?.as_u64()?;
        let problems = !payload.get("diagnostics")?.as_array()?.is_empty();
        (generation >= requested).then_some(Self { generation, problems })
    }

    fn status(self, before: &KeymapConfigInfo, now: &KeymapConfigInfo, published: bool, problems: bool) -> Status {
        if !same_config(before, now) || now.generation > self.generation {
            return Status::Unavailable;
        }
        if self.problems {
            return Status::Problems;
        }
        // The server reply can precede the effective client keymap.
        if !published || now.generation != self.generation {
            return Status::Unavailable;
        }
        if problems {
            return Status::Problems;
        }
        if now.hash == before.hash && now.exists == before.exists {
            return Status::Unchanged;
        }
        if !now.exists || now.hash == before.hash || now.generation == before.generation {
            return Status::Unavailable;
        }
        Status::Loaded
    }
}

fn same_config(before: &KeymapConfigInfo, now: &KeymapConfigInfo) -> bool {
    !before.instance_id.is_empty()
        && !before.path.is_empty()
        && !before.hash.is_empty()
        && !now.hash.is_empty()
        && now.instance_id == before.instance_id
        && now.path == before.path
        && now.generation >= before.generation
}

pub(crate) fn begin(owner: WinId, origin: &BlockKey) -> Result<Review, String> {
    if !olo_xdg::experimental::otalk_enabled() || crate::alternate::profile().is_none() || origin.host_key != LOCAL {
        return Err(LOST.into());
    }
    let tab = {
        let windows = wins();
        let slot = windows.map.get(&owner).ok_or(LOST)?;
        let here = &slot.selection;
        if slot.role != WinRole::Workspace || here.pinned.is_some() || !here.matches(LOCAL, Some(&origin.session_id), Some(&origin.block_id)) {
            return Err(LOST.into());
        }
        here.tab.clone().ok_or(LOST)?
    };
    if !migration_target_ready(owner, origin, &tab) {
        return Err(LOST.into());
    }
    let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
    let source = Source::capture(&state, LOCAL).ok_or(LOST)?;
    let host = &state.hosts[LOCAL];
    let session = host.sessions.get(&origin.session_id).ok_or(LOST)?;
    let win = session.active_window().ok_or(LOST)?;
    if !host.is_local || !source.current(&state) || win.window_id != tab || crate::workspace::focused(win) != Some(origin.block_id.as_str()) {
        return Err(LOST.into());
    }
    Ok(Review(Arc::new(Origin { owner, source, pane: origin.clone(), tab, config: host.keymap_config.clone(), installed: AtomicBool::new(false) })))
}

impl Review {
    /// Called only for the receipt of a split that the person chose.
    pub(crate) fn opened(&self, split: &LocalTab) -> Result<(), String> {
        let origin = &self.0;
        let window = origin.window(&split.key, false).ok_or(LOST)?;
        let seen = origin.checked(split, None).ok_or(LOST)?.0;
        if origin.installed.swap(true, Ordering::AcqRel) {
            return Err(LOST.into());
        }
        let next = Active { review: self.clone(), split: split.clone(), seen, reply: None, work: None };
        window.update(move |view, cx| {
            if !next.review.0.here(view) || next.review.0.checked(&next.split, None).is_none() {
                return;
            }
            view.migration_review.active = Some(Box::new(next));
            changed(view, cx);
        });
        Ok(())
    }
}

impl Origin {
    fn here(&self, view: &RexWindow) -> bool {
        view.id == self.owner
            && view.role == WinRole::Workspace
            && view.active_host == LOCAL
            && view.active_session.as_ref() == Some(&self.pane.session_id)
            && view.presentation.pinned.is_none()
            && !view.presentation.ghost
            && view.active_screen.is_none()
    }

    fn window(&self, agent: &BlockKey, active: bool) -> Option<WindowHandle<RexWindow>> {
        if active && (!olo_xdg::experimental::otalk_enabled() || app().broadcast_windows.contains(&(LOCAL.to_owned(), self.pane.session_id.clone(), self.tab.clone()))) {
            return None;
        }
        let windows = wins();
        let slot = windows.map.get(&self.owner)?;
        let here = &slot.selection;
        (slot.role == WinRole::Workspace
            && here.pinned.is_none()
            && here.host == LOCAL
            && here.session.as_ref() == Some(&self.pane.session_id)
            && here.tab.as_ref() == Some(&self.tab)
            && (!active || here.active && here.terminal)
            && here.block.as_ref().is_some_and(|b| b == &self.pane.block_id || b == &agent.block_id))
        .then(|| slot.handle.clone())
    }

    // The visible session may trail the split receipt by one event.
    // Recheck both snapshots before asking Rex to change anything.
    fn checked(&self, split: &LocalTab, fresh: Option<&SessionView>) -> Option<(bool, Option<u64>)> {
        let st = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
        let host = self.host(&st)?;
        let session = host.sessions.get(&self.pane.session_id)?;
        let seen = split.review_pair(self.owner, &self.pane, &st, session)?;
        if let Some(latest) = fresh
            && (latest.revision < session.revision || !split.review_pair(self.owner, &self.pane, &st, latest)?)
        {
            return None;
        }
        let generation = self.config.as_ref().zip(host.keymap_config.as_ref()).filter(|(a, b)| same_config(a, b)).map(|(_, b)| b.generation);
        Some((seen, generation))
    }

    fn host<'a>(&self, st: &'a HubState) -> Option<&'a crate::hub::HostRuntime> {
        st.hosts.get(LOCAL).filter(|_| self.source.current(st))
    }
}

impl Active {
    fn observe(&mut self, view: &RexWindow) -> Status {
        let origin = &self.review.0;
        if !origin.here(view) || origin.window(&self.split.key, false).is_none() {
            return Status::Idle;
        }
        let app = app();
        if app.broadcast_windows.contains(&(LOCAL.to_owned(), origin.pane.session_id.clone(), origin.tab.clone())) {
            return Status::Idle;
        }
        let st = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = origin.host(&st) else { return Status::Idle };
        let Some(session) = host.sessions.get(&origin.pane.session_id) else { return Status::Idle };
        match self.split.review_pair(origin.owner, &origin.pane, &st, session) {
            Some(true) => self.seen = true,
            // The split receipt can arrive before its session event.
            Some(false) if !self.seen => return Status::Waiting,
            _ => return Status::Idle,
        }
        if self.work.is_some() {
            return Status::Checking;
        }
        let (Some(before), Some(now)) = (&origin.config, &host.keymap_config) else { return Status::Unavailable };
        if !same_config(before, now) {
            return Status::Unavailable;
        }
        let published = app.keymap_version.as_ref().is_some_and(|(ctrl, generation, hash)| ctrl.same_connection(&origin.source.control) && *generation == now.generation && hash == &now.hash);
        match self.reply {
            None => Status::Waiting,
            Some(Err(())) => Status::Failed,
            Some(Ok(receipt)) => receipt.status(before, now, published, !host.keymap_diagnostics.is_empty() || !app.keymap.diagnostics.is_empty()),
        }
    }
}

pub(super) fn changed(view: &mut RexWindow, cx: &mut Cx<RexWindow>) {
    if view.role != WinRole::Workspace || crate::alternate::profile().is_none() {
        return;
    }
    let mut current = view.migration_review.active.take();
    let state = current.as_mut().map_or(Status::Idle, |review| review.observe(view));
    if state != Status::Idle {
        view.migration_review.active = current;
    }
    if view.migration_review.last.replace(state) != Some(state) {
        tracing::debug!(target: "otalk_migration", ?state, "Migration review changed");
        cx.emit(state.event().to_owned());
    }
}

pub(crate) fn clear(view: &mut RexWindow, cx: &mut Cx<RexWindow>) {
    view.migration_review.active = None;
    changed(view, cx);
}

pub(crate) fn reload(view: &mut RexWindow, cx: &mut Cx<RexWindow>) -> Result<(), String> {
    run(view, cx, false)
}

pub(crate) fn return_to_setup(view: &mut RexWindow, cx: &mut Cx<RexWindow>) -> Result<(), String> {
    run(view, cx, true)
}

fn run(view: &mut RexWindow, cx: &mut Cx<RexWindow>, returning: bool) -> Result<(), String> {
    if !olo_xdg::experimental::otalk_enabled() || !cx.is_window_active() || olo_kit::agent::invoking() || !can_focus_otalk(view.overlay.is_some(), view.find_open, view.pending_focus.as_ref()) {
        return Err(LOST.into());
    }
    changed(view, cx);
    let active = view.migration_review.active.as_mut().ok_or(LOST)?;
    if !active.seen || active.work.is_some() {
        return Err(WAIT.into());
    }
    let from = active.review.0.clone();
    let split = active.split.clone();
    let window = from.window(&split.key, true).ok_or(LOST)?;
    active.work = Some(the_hub().spawn(async move {
        let result = tokio::time::timeout(Duration::from_secs(8), request(&from, &split, returning)).await.unwrap_or(Err(()));
        window.update(move |view, cx| {
            let Some(active) = view.migration_review.active.as_mut().filter(|a| Arc::ptr_eq(&a.review.0, &from)) else { return };
            active.work = None;
            match result {
                Ok(Some(receipt)) => active.reply = Some(Ok(receipt)),
                Err(()) => active.reply = Some(Err(())),
                Ok(None) => {}
            }
            changed(view, cx);
            if matches!(result, Ok(None))
                && view.migration_review.active.is_some()
                && cx.is_window_active()
                && can_focus_otalk(view.overlay.is_some(), view.find_open, view.pending_focus.as_ref())
                && from.window(&split.key, true).is_some()
                && from.origin_selected()
            {
                cx.emit("setup:migrate".to_owned());
            }
        });
    }));
    changed(view, cx);
    Ok(())
}

impl Origin {
    fn origin_selected(&self) -> bool {
        let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
        self.host(&state)
            .and_then(|h| h.sessions.get(&self.pane.session_id))
            .and_then(SessionView::active_window)
            .is_some_and(|w| w.window_id == self.tab && w.focused_block_id.as_ref() == Some(&self.pane.block_id))
    }
}

async fn request(from: &Origin, split: &LocalTab, returning: bool) -> Result<Option<Receipt>, ()> {
    let ctrl = &from.source.control;
    let (seen, generation) = from.checked(split, None).ok_or(())?;
    if !seen || (!returning && generation.is_none()) || from.window(&split.key, true).is_none() {
        return Err(());
    }
    let view = ctrl.session_view(&from.pane.session_id).await.map_err(|_| ())?.payload;
    let (seen, current) = from.checked(split, Some(&view)).ok_or(())?;
    if !seen || (!returning && current != generation) || from.window(&split.key, true).is_none() {
        return Err(());
    }
    if !returning {
        let generation = generation.ok_or(())?;
        let reply = ctrl.server_config_reload().await.map_err(|_| ())?;
        return Receipt::read(&reply.payload, generation).map(Some).ok_or(());
    }
    if view.active_window().and_then(|w| w.focused_block_id.as_ref()) != Some(&from.pane.block_id) {
        the_hub().reveal_workspace(LOCAL, ctrl, &view, &from.tab, Some(&from.pane.block_id)).await.map_err(|_| ())?;
    }
    from.origin_selected().then_some(None).ok_or(())
}
