//! Keep the selected host block in sync with the setup panel in app.otalk.
//! A page can show color and shortcut samples. It never opens a tool or starts a program.

use super::*;
use olo_rex_client::{ControlClient, SessionView};

mod samples;

#[cfg(test)]
mod tests;

pub(super) const CREATOR: &str = "com.superlogical.onboarding";
type Page = &'static str;

fn known(page: &str) -> Option<Page> {
    ["", "welcome", "styling", "integrations", "migrate", "devices", "finish"].into_iter().find(|p| *p == page)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Step {
    generation: u64,
    page: Page,
}

impl Step {
    fn read(value: &Value) -> Option<Self> {
        let generation = value["generation"].as_u64()?;
        let page = match value.get("step") {
            // A new block has no step yet. Clearing a step also omits it,
            // but keeps the generation reached by set_step.
            None if generation == 0 => "welcome",
            None => "",
            Some(name) => known(name.as_str()?).unwrap_or(""),
        };
        Some(Self { generation, page })
    }
}

struct Target {
    key: BlockKey,
    tab: String,
    pinned: bool,
    ctrl: ControlClient,
}

impl Target {
    fn selected(hub: &RexHub, host: &str, session: &SessionView, pinned: bool) -> Option<Self> {
        let win = session.active_window().or_else(|| session.windows.first())?;
        let block = win.find_block(crate::workspace::focused(win)?)?;
        if block.creator_name != CREATOR || block.flavor != "com.superlogical.onboarding.onboarding" {
            return None;
        }
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let ctrl = state.hosts.get(host)?.control.as_ref()?;
        if ctrl.is_closed() || !ctrl.capabilities().supports_block(block, "state") {
            return None;
        }
        let key = BlockKey { host_key: host.into(), session_id: session.session_id.clone(), block_id: block.block_id.clone() };
        Some(Self { key, tab: win.window_id.clone(), pinned, ctrl: ctrl.clone() })
    }

    fn same(&self, other: &Self) -> bool {
        self.key == other.key && self.tab == other.tab && self.pinned == other.pinned && self.ctrl.same_connection(&other.ctrl)
    }

    fn current(&self, hub: &RexHub) -> bool {
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = state.hosts.get(&self.key.host_key) else { return false };
        let Some(session) = host.sessions.get(&self.key.session_id) else { return false };
        let tab = if self.pinned { session.windows.iter().find(|w| w.window_id == self.tab) } else { session.active_window().or_else(|| session.windows.first()) };
        host.control.as_ref().is_some_and(|c| !c.is_closed() && c.same_connection(&self.ctrl))
            && tab.is_some_and(|w| {
                w.window_id == self.tab
                    && crate::workspace::focused(w) == Some(self.key.block_id.as_str())
                    && w.find_block(&self.key.block_id)
                        .is_some_and(|b| b.creator_name == CREATOR && b.flavor == "com.superlogical.onboarding.onboarding" && self.ctrl.capabilities().supports_block(b, "state"))
            })
    }

    async fn request(&self, hub: &RexHub, page: Option<Page>) -> Option<Step> {
        if !self.current(hub) {
            return None;
        }
        let BlockKey { session_id, block_id, .. } = &self.key;
        let result = match page {
            None => self.ctrl.onboarding_state(session_id, block_id).await,
            Some(page) => self.ctrl.onboarding_set_step(session_id, block_id, page).await,
        };
        Step::read(&result.ok()?.payload)
    }
}

// TerminalSurface.configure runs on every VM frame. Wait for the frame
// showing a page we emitted before treating another change as a user edit.
#[derive(Default)]
struct Mirror {
    shown: Option<Page>,
    emitted: Option<Page>,
    next: Option<Page>,
}

impl Mirror {
    fn show(&mut self, page: Page) -> Option<Page> {
        if self.emitted.is_some() {
            self.next = Some(page);
            return None;
        }
        if self.shown == Some(page) {
            return None;
        }
        self.emitted = Some(page);
        Some(page)
    }

    fn frame(&mut self, page: Page) -> (bool, Option<Page>) {
        let changed = self.shown.replace(page) != Some(page);
        if let Some(waiting) = self.emitted {
            if page != waiting {
                return (false, None);
            }
            self.emitted = None;
            return (false, self.next.take().and_then(|p| self.show(p)));
        }
        (changed, None)
    }
}

#[derive(Default)]
struct Steps {
    latest: Option<Step>,
    writing: Option<Page>,
    queued: Option<(Page, u64)>,
}

impl Steps {
    fn accept(&mut self, step: Step) -> bool {
        if self.latest.is_some_and(|s| s.generation >= step.generation) {
            return false;
        }
        self.latest = Some(step);
        true
    }

    fn edit(&mut self, page: Page, waiting: bool) -> Option<Page> {
        let shown = self.latest?;
        if waiting {
            self.queued = Some((page, shown.generation));
            return None;
        }
        (shown.page != page).then_some(page)
    }

    fn finish(&mut self, result: Option<Step>) -> Option<Page> {
        let writing = self.writing.take();
        let queued = self.queued.take();
        let mut reply = result?;
        if writing == Some("") && reply.generation == 0 && self.latest.is_none_or(|s| s.generation == 0) {
            // On a fresh block, setting an empty step is a no-op. Keep
            // Close local until the next generation or a fresh visit.
            reply.page = "";
            self.latest = Some(reply);
        } else {
            self.accept(reply);
        }
        // If another client advanced past this write, its choice wins.
        if self.latest != Some(reply) {
            return None;
        }
        // A newer generation on a read belongs to another edit. Only
        // our own write can advance the generation under a queued step.
        let (page, generation) = queued?;
        (page != reply.page && (writing.is_some() || generation == reply.generation)).then_some(page)
    }
}

struct Visit {
    target: Arc<Target>,
    steps: Steps,
    request: Option<tokio::task::AbortHandle>,
    refresh: bool,
}

impl Drop for Visit {
    fn drop(&mut self) {
        if let Some(work) = self.request.take() {
            work.abort();
        }
    }
}

impl Visit {
    fn reload(&mut self, cx: &mut olo_kit::Cx<RexWindow>) {
        if self.request.is_some() {
            self.refresh = true;
        } else {
            self.start(None, cx);
        }
    }

    fn start(&mut self, page: Option<Page>, cx: &mut olo_kit::Cx<RexWindow>) {
        let target = self.target.clone();
        let reply = cx.messenger();
        self.steps.writing = page;
        self.request = Some(the_hub().spawn(async move {
            let step = target.request(the_hub(), page).await;
            reply.send(WinMsg::Setup(Message(Update::Answer(target, step))));
        }));
    }
}

#[derive(Default)]
pub(super) struct Guide {
    resume: Option<Page>,
    visit: Option<Visit>,
    mirror: Mirror,
    samples: samples::Samples,
}

#[derive(Clone)]
pub struct Message(Update);

#[derive(Clone)]
enum Update {
    Answer(Arc<Target>, Option<Step>),
    Change(BlockKey, ControlClient, Option<Step>),
    Lost(ControlClient),
}

// Hold no control connection past the visit that supplied the page.
pub(super) struct Content {
    owner: std::sync::Weak<Target>,
    draw: embedded::DrawPane,
}

pub(super) fn pane(key: BlockKey, focused: bool, panes: &PanesView, size: (f32, f32), cx: &mut WindowCx) -> Element {
    if focused
        && let Some(body) = &panes.content
        && let Some(target) = body.owner.upgrade()
        && target.key == key
        && target.current(the_hub())
        && let Some(panel) = (body.draw)("setup", size, cx)
    {
        return panel;
    }
    let id = panes.win_id;
    let label = if focused { "Get Started…" } else { "Focus Pane" };
    div().size_full().flex().items_center().justify_center().child(Button::new(label).on_click(move |_, _| {
        let Some(window) = wins().map.get(&id).filter(|slot| slot.selection.matches(&key.host_key, Some(&key.session_id), focused.then_some(key.block_id.as_str()))).map(|slot| slot.handle.clone())
        else {
            return;
        };
        if focused {
            window.messenger().send(WinMsg::Command("client.onboarding".into()));
        } else {
            the_hub().focus_block(&key.host_key, &key.session_id, &key.block_id);
        }
    }))
}

pub(crate) fn lost(host: &str, ctrl: &ControlClient) {
    if crate::alternate::profile().is_none() {
        return;
    }
    for slot in wins().map.values().filter(|slot| slot.selection.host == host) {
        slot.handle.messenger().send(WinMsg::Setup(Message(Update::Lost(ctrl.clone()))));
    }
}

pub(crate) fn changed(key: BlockKey, ctrl: &ControlClient, payload: Option<&Value>) {
    if crate::alternate::profile().is_none() {
        return;
    }
    let step = payload.and_then(Step::read);
    let message = Message(Update::Change(key.clone(), ctrl.clone(), step));
    for slot in wins().map.values().filter(|slot| slot.selection.matches(&key.host_key, Some(&key.session_id), Some(&key.block_id))) {
        slot.handle.messenger().send(WinMsg::Setup(message.clone()));
    }
}

impl Guide {
    pub(super) fn content(&self, slot: &str, draw: embedded::DrawPane) -> Option<Content> {
        let visit = self.visit.as_ref().filter(|_| slot == "setup")?;
        Some(Content { owner: Arc::downgrade(&visit.target), draw })
    }

    // Only an explicit Get Started request resumes a local page.
    // Server events and the frame acknowledgement keep their exact step.
    pub(super) fn remember(&mut self, page: &str) {
        self.resume = known(page).filter(|s| !s.is_empty());
    }

    pub(super) fn entry(&self) -> Page {
        self.resume.unwrap_or("welcome")
    }

    pub(super) fn accepts(&self, window: &RexWindow) -> bool {
        self.visit.as_ref().is_none_or(|visit| {
            let key = &visit.target.key;
            key.host_key == window.active_host && window.active_session.as_ref() == Some(&key.session_id) && !window.presentation.ghost && window.active_screen.is_none()
        })
    }

    fn show(&mut self, page: Page, cx: &mut olo_kit::Cx<RexWindow>) {
        if let Some(next) = self.mirror.show(page) {
            cx.emit(format!("setup:{next}"));
        }
    }

    pub(super) fn focus(&mut self, session: Option<&(String, SessionView)>, pinned: bool, cx: &mut olo_kit::Cx<RexWindow>) {
        let next = session.and_then(|(host, session)| Target::selected(the_hub(), host, session, pinned));
        if let Some(old) = &self.visit {
            if next.as_ref().is_some_and(|new| new.same(&old.target)) {
                return;
            }
            self.visit = None;
            self.show("", cx);
            if next.is_none() {
                cx.emit("pane:".to_owned());
            }
        } else if next.is_some() {
            cx.emit("pane:setup".to_owned());
        }
        if let Some(target) = next {
            let mut visit = Visit { target: Arc::new(target), steps: Steps::default(), request: None, refresh: false };
            visit.start(None, cx);
            self.visit = Some(visit);
        }
    }

    pub(super) fn frame(&mut self, setup: &str, current: bool, cx: &mut olo_kit::Cx<RexWindow>) {
        let Some(page) = known(setup) else { return };
        let (changed, next) = self.mirror.frame(page);
        if let Some(next) = next {
            cx.emit(format!("setup:{next}"));
        }
        if changed {
            self.report_samples(cx);
        }
        if !changed || !current {
            return;
        }
        let Some(visit) = self.visit.as_mut() else { return };
        if !visit.target.current(the_hub()) {
            return;
        }
        if let Some(page) = visit.steps.edit(page, visit.request.is_some()) {
            visit.start(Some(page), cx);
        }
    }

    pub(super) fn receive(&mut self, message: Message, cx: &mut olo_kit::Cx<RexWindow>) {
        let Some(visit) = self.visit.as_mut() else { return };
        match message.0 {
            Update::Lost(ctrl) => {
                if !visit.target.ctrl.same_connection(&ctrl) || !visit.target.current(the_hub()) {
                    return;
                }
                visit.reload(cx);
                return;
            }
            Update::Change(key, ctrl, step) => {
                if visit.target.key != key || !visit.target.ctrl.same_connection(&ctrl) || !visit.target.current(the_hub()) {
                    return;
                }
                if let Some(step) = step {
                    if !visit.steps.accept(step) || visit.steps.writing.is_some() {
                        return;
                    }
                } else {
                    visit.reload(cx);
                    return;
                }
            }
            Update::Answer(target, step) => {
                if !Arc::ptr_eq(&visit.target, &target) {
                    return;
                }
                if !target.current(the_hub()) {
                    self.visit = None;
                    self.show("", cx);
                    cx.emit("pane:".to_owned());
                    cx.invalidate();
                    return;
                }
                visit.request = None;
                let writing = visit.steps.writing.is_some();
                if let Some(next) = visit.steps.finish(step) {
                    if std::mem::take(&mut visit.refresh) {
                        // A missing event may hide a later edit on another client.
                        // Check the server before sending the queued step.
                        let _ = visit.steps.edit(next, true);
                        visit.start(None, cx);
                    } else {
                        visit.start(Some(next), cx);
                    }
                    return;
                }
                if step.is_none() {
                    cx.send(WinMsg::Said("The setup page did not open.".into()));
                }
                if std::mem::take(&mut visit.refresh) || (writing && step.is_none()) {
                    visit.start(None, cx);
                }
            }
        }
        if let Some(step) = visit.steps.latest {
            self.show(step.page, cx);
        }
    }
}
