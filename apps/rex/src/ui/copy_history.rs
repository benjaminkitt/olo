//! OTalk copy operations that can cross the visible grid run on a worker.
//! The looper still owns the selection, clipboard and command order.

use super::*;
use crate::hub::BlockRuntime;
use olo_rex_term::copy_mode::{
    CopyCommand,
    history::{Destination as Move, Plan},
};
use std::{collections::VecDeque, sync::Weak};
use tokio::sync::oneshot;

pub(super) enum Input {
    Key(String, Option<String>, olo_kit::Modifiers),
    Action(CopyCommand),
}

impl Input {
    fn plan(&self, cm: &CopyMode, block: &BlockRuntime) -> Option<Plan> {
        match self {
            Self::Key(k, text, mods) => cm.history_key(&block.terminal, k, text.as_deref(), *mods),
            Self::Action(action) => cm.history_command(&block.terminal, *action),
        }
    }

    fn cancel(&self) -> bool {
        match self {
            Self::Action(action) => *action == CopyCommand::Exit,
            Self::Key(k, _, mods) => k == "escape" || (mods.control && k == "c"),
        }
    }

    fn apply(self, block: &mut BlockRuntime) -> Result<CopyModeAction, &'static str> {
        match self {
            Self::Action(action) => terminal_actions::apply_copy(block, action),
            Self::Key(k, text, mods) => {
                let mut cm = block.copy_mode.take().ok_or("Copy Mode closed.")?;
                let result = cm.handle_key_for_clipboard(&mut block.terminal, &k, text.as_deref(), mods);
                if result == CopyModeAction::Continue {
                    block.copy_mode = Some(cm);
                }
                Ok(result)
            }
        }
    }
}

struct Request {
    input: Input,
    permit: automation::Permit,
    local: bool,
    done: oneshot::Sender<Result<Value, String>>,
}

pub(super) struct Pending {
    key: BlockKey,
    owner: u64,
    current: Arc<()>,
    requests: VecDeque<Request>,
}

#[derive(Clone)]
pub(crate) struct Scanned {
    current: Weak<()>,
    result: Option<Move>,
}

impl Pending {
    fn run(&mut self, plan: Plan, block: &Arc<Mutex<BlockRuntime>>, cx: &mut olo_kit::Cx<RexWindow>) {
        self.current = Arc::new(());
        let current = Arc::downgrade(&self.current);
        let owner = self.owner;
        let block = Arc::downgrade(block);
        let send = cx.messenger();
        the_hub().rt.spawn_blocking(move || {
            let result = block.upgrade().and_then(|block| {
                plan.scan(|row, line| {
                    if current.strong_count() == 0 {
                        return false;
                    }
                    let guard = block.lock().unwrap_or_else(|e| e.into_inner());
                    guard.frame.owner == owner && guard.copy_mode.is_some() && line.read(&guard.terminal, row)
                })
            });
            if current.strong_count() > 0 {
                send.send(WinMsg::CopyScanned(Box::new(Scanned { current, result })));
            }
        });
    }
}

impl RexWindow {
    /// Short motions without a queue keep the synchronous path.
    pub(super) fn defer_copy(&mut self, key: &BlockKey, block: &Arc<Mutex<BlockRuntime>>, state: &BlockRuntime, cm: &CopyMode, input: Input, cx: &mut olo_kit::Cx<Self>) -> Option<ProviderRun> {
        if self.copy_history.as_ref().is_some_and(|p| p.key != *key || p.owner != state.frame.owner) || input.cancel() {
            self.copy_history = None;
        }
        let plan = if self.copy_history.is_some() { None } else { Some(input.plan(cm, state)?) };
        let caller = automation::Permit::current();
        let local = caller.is_none();
        let permit = caller.unwrap_or_default();
        if let Err(why) = permit.waiting() {
            return Some(ProviderRun::refused(why));
        }
        let pending = self.copy_history.get_or_insert_with(|| Box::new(Pending { key: key.clone(), owner: state.frame.owner, current: Arc::new(()), requests: VecDeque::new() }));
        let (done, result) = oneshot::channel();
        pending.requests.push_back(Request { input, permit, local, done });
        if let Some(plan) = plan {
            pending.run(plan, block, cx);
        }
        Some(ProviderRun::pending(async move {
            match result.await {
                Ok(result) => result,
                Err(_) if local => Ok(Value::Null),
                Err(_) => Err("Copy movement cancelled.".into()),
            }
        }))
    }

    pub(super) fn copy_scanned(&mut self, scanned: Scanned, cx: &mut olo_kit::Cx<Self>) {
        if !self.copy_history.as_ref().is_some_and(|p| Weak::ptr_eq(&scanned.current, &Arc::downgrade(&p.current))) {
            return;
        }
        let Some(mut pending) = self.copy_history.take() else { return };
        self.redraw_panes(cx);
        if self.focused_block_key().as_ref() != Some(&pending.key) || self.active_screen.is_some() || self.overlay.is_some() || self.find_open {
            return;
        }
        let Some(block) = the_hub().state.lock().unwrap_or_else(|e| e.into_inner()).blocks.get(&pending.key).cloned() else { return };
        let mut g = block.lock().unwrap_or_else(|e| e.into_inner());
        if g.frame.owner != pending.owner || g.copy_mode.is_none() {
            return;
        }
        let Some(request) = pending.requests.pop_front() else { return };
        let Some(result) = scanned.result else { return };
        if request.done.is_closed() || request.permit.begin().is_err() {
            return;
        }
        let b = &mut *g;
        if !b.copy_mode.as_mut().is_some_and(|cm| result.apply(cm, &mut b.terminal)) {
            let _ = request.done.send(Err("The terminal changed during the search.".into()));
            return;
        }
        let _ = request.done.send(Ok(Value::Null));
        // Keys typed during a scan belong to its result, including a yank.
        while let Some(request) = pending.requests.pop_front() {
            if request.done.is_closed() || request.permit.waiting().is_err() {
                continue;
            }
            let Some(cm) = g.copy_mode.as_ref() else { break };
            if let Some(plan) = request.input.plan(cm, &g) {
                pending.requests.push_front(request);
                pending.run(plan, &block, cx);
                self.copy_history = Some(pending);
                return;
            }
            if request.permit.begin().is_err() {
                continue;
            }
            let result = request.input.apply(&mut g);
            if let Ok(CopyModeAction::Yank(text)) = result {
                let copy = terminal_copy::Copy::yank(&pending.key, &mut g, text);
                drop(g);
                copy.send(self.id, move |accepted| {
                    // The terminal reports a refused local copy at the original selection.
                    let result = if request.local { Ok(Value::Null) } else { terminal_copy::result(accepted, &request.permit) };
                    let _ = request.done.send(result);
                });
                return;
            }
            let _ = request.done.send(result.map(|_| Value::Null).map_err(str::to_owned));
        }
    }
}
