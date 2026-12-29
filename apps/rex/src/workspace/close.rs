use olo_rex_client::SessionView;
use std::collections::HashSet;

use super::{Tab, focused};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Close {
    Pane,
    OtherPanes,
    Layer,
    Tab,
    OtherTabs,
    Session,
}

/// An exact scope for one confirmation. New arrivals never become part
/// of a pending close, including a new pane in an existing tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Closing {
    pub scope: Close,
    pub tabs: Vec<Tab>,
    pub panes: Vec<String>,
    explicit: bool,
    layer: Option<String>,
}

impl Closing {
    /// API 20 through 32 offers the server's fixed hold or an immediate close.
    pub fn retention(seconds: u32, control: &olo_rex_client::ControlClient) -> u32 {
        if seconds == 0 || !control.supports("client.undo_close") {
            0
        } else if control.api_revision() < 33 {
            crate::settings::otalk::DEFAULT_UNDO_SECONDS
        } else {
            seconds
        }
    }

    pub(crate) fn retention_note(requested: u32, seconds: u32) -> Option<&'static str> {
        if requested == 0 {
            Some(olo_kit::words::tr("Undo Close is off."))
        } else if seconds == 0 {
            Some(olo_kit::words::tr("This server cannot undo the close."))
        } else if seconds != requested {
            Some(olo_kit::words::tr("This server uses a fixed Undo Close limit of about 60 seconds."))
        } else {
            None
        }
    }

    /// Even a shell reading its own input can be in a blocking builtin
    /// or have a draft from a different client. Only a finished terminal
    /// with no unread output or outstanding report can skip a question.
    pub fn quiet(block: &crate::hub::BlockRuntime) -> bool {
        block.has_ended()
            && !block.unread
            && !block.explicit_unread
            && block.unread_activity.is_none()
            && !block.other_size_owner
            && block.program_statuses.is_empty()
            && block.display_activity() == crate::agent::AgentActivity::Idle
    }

    /// Some(false) identifies another client. Missing evidence, including
    /// a missing ID for this client, still needs the person's decision.
    pub(crate) async fn only_reader(ctrl: &olo_rex_client::ControlClient, sid: &str) -> Option<bool> {
        let me = ctrl.client_id().filter(|id| !id.is_empty())?;
        let list = ctrl.call_raw("session.list_clients", Some(serde_json::json!({"session_id":sid}))).await.ok()?;
        let clients = list.payload["clients"].as_array()?;
        for client in clients {
            let id = client["client_id"].as_str().filter(|value| !value.is_empty())?;
            if id != me {
                return Some(false);
            }
        }
        (clients.len() == 1).then_some(true)
    }

    pub(crate) async fn finished(ctrl: &olo_rex_client::ControlClient, sid: &str, pane: &str) -> Option<()> {
        let process = ctrl.terminal_process(sid, pane).await.ok()?.payload;
        if process.last_exit.is_none() || process.foreground.is_some() || process.child.is_some() {
            return None;
        }
        // The ordinary status reader tolerates missing fields from an
        // older server. Closing requires an explicit empty list.
        #[derive(serde::Deserialize)]
        struct Status {
            records: Vec<olo_rex_client::ProgramStatusRecord>,
        }
        let status = ctrl.call_block::<Status>("com.superlogical.terminal.program_status", sid, pane, None).await.ok()?;
        status.payload.records.is_empty().then_some(())
    }

    pub async fn finished_alone(&self, ctrl: &olo_rex_client::ControlClient, sid: &str) -> Option<bool> {
        let verify = async {
            if !Self::only_reader(ctrl, sid).await? {
                return Some(false);
            }
            for pane in &self.panes {
                Self::finished(ctrl, sid, pane).await?;
            }
            (!self.panes.is_empty()).then_some(true)
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), verify).await.ok().flatten()
    }

    pub fn capture(session: &SessionView, scope: Close, end_last: bool) -> Result<Self, String> {
        if scope == Close::Layer {
            return Err("Choose a floating layer.".into());
        }
        let selected = session.active_window().or_else(|| session.windows.first());
        let mut scope = scope;
        if end_last && session.windows.len() == 1 && (scope == Close::Tab || (scope == Close::Pane && session.windows[0].all_blocks().count() == 1)) {
            scope = Close::Session;
        }
        let mut tabs = Vec::new();
        let mut panes = Vec::new();
        for w in &session.windows {
            let active = selected.is_some_and(|chosen| chosen.window_id == w.window_id);
            match scope {
                Close::Tab | Close::Pane | Close::OtherPanes if !active => continue,
                Close::OtherTabs if active => continue,
                _ => {}
            }
            let focus = focused(w);
            if matches!(scope, Close::Pane | Close::OtherPanes) && focus.is_none() {
                return Err("Choose a visible pane.".into());
            }
            let blocks: HashSet<String> = w.all_blocks().map(|b| b.block_id.clone()).collect();
            tabs.push(Tab { id: w.window_id.clone(), blocks });
            panes.extend(
                w.all_blocks()
                    .filter(|b| match scope {
                        Close::Pane => Some(b.block_id.as_str()) == focus,
                        Close::OtherPanes => Some(b.block_id.as_str()) != focus,
                        _ => true,
                    })
                    .map(|b| b.block_id.clone()),
            );
        }
        if (matches!(scope, Close::Tab | Close::OtherTabs) && tabs.is_empty()) || (matches!(scope, Close::Pane | Close::OtherPanes) && panes.is_empty()) {
            return Err("There is nothing to close.".into());
        }
        Ok(Self { scope, tabs, panes, explicit: false, layer: None })
    }

    /// The close box names its own target even when another tab or
    /// pane has focus. A tab that gained a pane needs a fresh prompt.
    pub fn at(view: &SessionView, tab: Option<&str>, block: Option<&str>, end_last: bool) -> Result<Self, String> {
        if tab.is_none() && block.is_none() {
            return Self::capture(view, Close::Session, end_last);
        }
        let window = view.windows.iter().find(|w| tab.is_none_or(|id| id == w.window_id) && block.is_none_or(|id| w.find_block(id).is_some())).ok_or("The tab or pane closed.")?;
        let blocks: HashSet<_> = window.all_blocks().map(|b| b.block_id.clone()).collect();
        if end_last && view.windows.len() == 1 && (block.is_none() || blocks.len() == 1) {
            return Self::capture(view, Close::Session, false);
        }
        let (scope, panes) = match block {
            Some(id) => (Close::Pane, vec![id.to_owned()]),
            None => (Close::Tab, window.all_blocks().map(|b| b.block_id.clone()).collect()),
        };
        Ok(Self { scope, tabs: vec![Tab { id: window.window_id.clone(), blocks }], panes, explicit: true, layer: None })
    }

    pub fn floating(view: &SessionView, id: &str, end_last: bool) -> Result<Self, String> {
        let (window, layer) = view
            .windows
            .iter()
            .find_map(|w| w.layers.iter().find(|l| !id.is_empty() && l.layer_id == id && l.layer_kind() == olo_rex_client::LayerKind::Floating).map(|l| (w, l)))
            .ok_or("The floating layer closed.")?;
        if layer.blocks.is_empty() {
            return Err("The floating layer has no panes.".into());
        }
        let mut plan = Self::at(view, Some(&window.window_id), None, false)?;
        if plan.panes.len() == layer.blocks.len() {
            return Self::at(view, Some(&window.window_id), None, end_last);
        }
        plan.scope = Close::Layer;
        plan.layer = Some(id.to_owned());
        plan.panes = layer.blocks.iter().map(|b| b.block_id.clone()).collect();
        Ok(plan)
    }

    /// Compare the remaining scope with the original selection minus
    /// exactly the operations the server has already confirmed.
    pub(crate) fn current_after(&self, view: &SessionView, closed: usize) -> bool {
        let mut pending = self.clone();
        match self.scope {
            Close::OtherTabs => {
                let removed: HashSet<_> = pending.tabs.drain(..closed).flat_map(|t| t.blocks).collect();
                pending.panes.retain(|id| !removed.contains(id));
            }
            Close::OtherPanes | Close::Layer => {
                for pane in pending.panes.drain(..closed) {
                    pending.tabs[0].blocks.remove(&pane);
                }
            }
            _ => return false,
        }
        pending.current(view)
    }

    pub fn current(&self, view: &SessionView) -> bool {
        if let Some(id) = &self.layer {
            return Self::floating(view, id, false).is_ok_and(|layer| layer == *self);
        }
        if self.explicit {
            return self.tabs.iter().all(|tab| tab.present(view));
        }
        Self::capture(view, self.scope, false).is_ok_and(|present| present == *self)
    }
}
