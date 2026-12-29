//! A picker belongs to the workspace, terminal and account that opened it.
use super::*;
use crate::hub::{BlockRuntime, HostRuntime, files::SelectionTarget};
use crate::ui::terminal_actions::PasteRoute;
use std::sync::Weak;

struct Owner {
    route: PasteRoute,
    key: BlockKey,
    account: Option<String>,
    machine: Option<String>,
}

impl SelectionTarget for Owner {
    fn shown(&self, key: &BlockKey) -> bool {
        self.key == *key && self.route.shown(key)
    }

    fn selected(&self, host: &HostRuntime, _: &BlockRuntime) -> bool {
        let Some(ctrl) = &host.control else { return false };
        let identity = ctrl.capabilities();
        self.account == identity.account() && self.machine == identity.host_id() && self.route.selected(host, &self.key)
    }
}

pub(super) fn bind(window: WinId, pane: Pane) -> Option<Pane> {
    if crate::alternate::profile().is_none() {
        return Some(pane);
    }
    let route = PasteRoute::for_picker(window)?;
    let identity = pane.ctrl.capabilities();
    let owner = Owner { route, key: pane.key.clone(), account: identity.account(), machine: identity.host_id() };
    Some(pane.for_selection(owner))
}

// Only open pickers get preference and workspace changes. A closing
// picker drops its last strong reference, including on forced closure.
static OPEN: OnceLock<std::sync::Mutex<Vec<Weak<WindowHandle<PathPicker>>>>> = OnceLock::new();

pub(super) fn watch(cx: &Cx<PathPicker>) -> Arc<WindowHandle<PathPicker>> {
    let handle = Arc::new(cx.view_handle());
    let mut open = OPEN.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    open.retain(|window| window.strong_count() != 0);
    open.push(Arc::downgrade(&handle));
    handle
}

pub(in crate::ui) fn changed() {
    let Some(open) = OPEN.get() else { return };
    open.lock().unwrap_or_else(|e| e.into_inner()).retain(|window| {
        let Some(window) = window.upgrade() else { return false };
        window.update(|picker, cx| {
            if picker.active(cx) && picker.hide_recents(cx) {
                cx.invalidate();
            }
        });
        true
    });
}

impl PathPicker {
    pub(super) fn active(&mut self, cx: &mut Cx<Self>) -> bool {
        if self.answer.as_ref().is_none_or(|tx| tx.is_closed()) || self.pane.check().is_err() {
            self.answer.take();
            cx.request_close();
            return false;
        }
        true
    }

    pub(super) fn hide_recents(&mut self, cx: &mut Cx<Self>) -> bool {
        let Some(d) = self.directory.as_mut() else { return false };
        if d.recent.is_empty() || crate::settings::otalk::current().recent_paths() {
            return false;
        }
        d.recent.clear();
        self.history_error = None;
        // Insert Path lists recent visits first. Keep the same ordinary
        // rows selected and in view after those visits disappear.
        let leading = self.visible.iter().take_while(|row| row.recent).count();
        self.visible.retain(|row| !row.recent);
        self.list.cancel_row_press();
        self.list.state_mut().remap_rows(|i| i.checked_sub(leading).filter(|&row| row < self.visible.len()));
        if leading > 0 {
            let scroll = self.list.scroll();
            let at = scroll.offset();
            if at.y < px(0.0) {
                let removed = self.list.row_bounds(0).size.height * leading as f32;
                scroll.set_offset_once_laid_out(cx, point(at.x, at.y + removed));
            }
        }
        true
    }
}
