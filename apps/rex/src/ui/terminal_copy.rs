//! Copy the selection from the pane that had focus when the request began.
//! The display replies later, even when it refuses a write.
use super::*;
use crate::hub::BlockRuntime;

const DECLINED: &str = "The display did not accept the copy.";

pub(super) fn result(accepted: bool, permit: &automation::Permit) -> Result<Value, String> {
    if accepted {
        return Ok(Value::Null);
    }
    // A refusal leaves the previous clipboard intact.
    permit.waiting()?;
    Err(DECLINED.into())
}

struct Selection {
    key: BlockKey,
    owner: u64,
    revision: u64,
    yank: bool,
}

impl Selection {
    fn reply(self, accepted: bool, window: &mut RexWindow, cx: &mut olo_kit::Cx<RexWindow>) {
        let Some(block) = the_hub().state.lock().unwrap_or_else(|e| e.into_inner()).blocks.get(&self.key).cloned() else { return };
        {
            let mut b = block.lock().unwrap_or_else(|e| e.into_inner());
            if b.frame.owner != self.owner || b.terminal.revision() != self.revision || !b.terminal.has_selection() {
                return;
            }
            if self.yank && accepted {
                let _ = b.terminal.clear_selection();
            }
        }
        if self.yank && accepted {
            window.redraw_panes(cx);
        }
        if !window.window_active || !window.terminals_shown.get() || window.find_open || window.overlay.is_some() || window.focused_block_key().as_ref() != Some(&self.key) {
            return;
        }
        if !accepted {
            window.message(WinMsg::Said(olo_kit::words::tr(DECLINED).to_owned()), cx);
            return;
        }
        let settings = crate::settings::otalk::current();
        if !settings.flag("client.setting.terminal.selection.play_animation_on_copy") {
            return;
        }
        window.message(WinMsg::Said(olo_kit::words::tr("Copied to the clipboard.").to_owned()), cx);
        if !self.yank
            && !olo_kit::reduce_motion()
            && let Some(duration) = settings.animation_time()
            && let Some(visual) = cx.window_state::<PaneVisuals>().0.get(&self.key)
        {
            visual.confirm_copy(duration);
            window.redraw_panes(cx);
        }
    }
}

pub(super) struct Copy {
    text: String,
    selected: Option<Selection>,
}

impl Copy {
    // Capture the revision while holding the same lock as the text read.
    fn new(key: &BlockKey, block: &BlockRuntime, text: String, yank: bool) -> Self {
        let selected = crate::alternate::profile().map(|_| Selection { key: key.clone(), owner: block.frame.owner, revision: block.terminal.revision(), yank });
        Self { text, selected }
    }

    pub(super) fn yank(key: &BlockKey, block: &mut BlockRuntime, text: String) -> Self {
        let copy = Self::new(key, block, text, true);
        if copy.selected.is_none() {
            let _ = block.terminal.clear_selection();
        }
        copy
    }

    pub(super) fn selected(key: &BlockKey, block: &BlockRuntime) -> Option<Self> {
        let text = block.terminal.selection_text().ok().flatten().filter(|s| !s.is_empty())?;
        Some(Self::new(key, block, text, false))
    }

    pub(super) fn send(self, id: WinId, done: impl FnOnce(bool) + Send + 'static) {
        if self.text.is_empty() {
            done(true);
            return;
        }
        let target = self.selected.and_then(|selected| wins().map.get(&id).map(|slot| (selected, slot.handle.clone())));
        crate::hub::copy_terminal_text(self.text, move |accepted| {
            if let Some((selected, handle)) = target {
                handle.update(move |window, cx| selected.reply(accepted, window, cx));
            }
            done(accepted);
        });
    }

    pub(super) fn run(self, id: WinId) -> ProviderRun {
        if self.selected.is_none() {
            self.send(id, |_| {});
            return ProviderRun::done(Value::Null);
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.send(id, move |accepted| {
            let _ = tx.send(accepted);
        });
        ProviderRun::TerminalCopy(rx, automation::Permit::current().unwrap_or_default())
    }
}

impl RexWindow {
    pub(super) fn copy_terminal_selection(&mut self) -> ProviderRun {
        let selected = self.focused_block_key().and_then(|key| {
            let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
            let block = state.blocks.get(&key)?.lock().unwrap_or_else(|e| e.into_inner());
            Copy::selected(&key, &block)
        });
        selected.map_or_else(|| ProviderRun::done(Value::Null), |copy| copy.run(self.id))
    }
}
