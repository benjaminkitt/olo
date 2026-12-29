//! Closing a server session is unconditional. A live exit can offer that
//! choice, but an empty snapshot, transfer or reconnect cannot make it.

use super::*;
use olo_rex_client::ControlClient;

pub(crate) struct LastTab {
    key: BlockKey,
    tab: String,
    revision: u64,
    control: ControlClient,
    exited: bool,
}

impl LastTab {
    fn observed(&self, host: &str, session: &SessionView, control: &ControlClient) -> bool {
        self.key.host_key == host && self.key.session_id == session.session_id && self.control.same_connection(control)
    }

    fn ended(&mut self, key: &BlockKey, control: &ControlClient) {
        if self.key == *key && self.control.same_connection(control) {
            self.exited = true;
        }
    }

    fn offers_close(&self, host: &str, session: &SessionView, control: &ControlClient, moved: bool) -> bool {
        self.exited && !moved && self.observed(host, session, control) && session.revision > self.revision && session.windows.is_empty()
    }
}

pub(crate) fn exited(key: &BlockKey, control: &ControlClient) {
    if crate::alternate::profile().is_none() || WINS.get().is_none() {
        return;
    }
    let handles: Vec<_> = wins().map.values().filter(|s| s.selection.active && s.selection.matches(&key.host_key, Some(&key.session_id), None)).map(|s| s.handle.clone()).collect();
    for window in handles {
        let (key, control) = (key.clone(), control.clone());
        window.update(move |view, cx| {
            if let Some(last) = &mut view.presentation.last {
                last.ended(&key, &control);
                cx.invalidate();
            }
        });
    }
}

impl RexWindow {
    pub(crate) fn watch_last_tab(&mut self, parent: olo_kit::WindowId, shown: Option<&(String, SessionView)>) {
        let last = &mut self.presentation.last;
        let Some((host, session)) = shown.filter(|_| {
            self.window_active
                && self.presentation.pinned.is_none()
                && !self.presentation.ghost
                && crate::alternate::profile().is_some()
                && crate::settings::otalk::current().text("client.setting.interface.tab_closing.last_tab") == "close_session"
        }) else {
            *last = None;
            return;
        };
        let hub = the_hub();
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(server) = state.hosts.get(host) else {
            *last = None;
            return;
        };
        let Some(control) = &server.control else {
            *last = None;
            return;
        };
        if session.windows.len() == 1
            && let Some(block) = selected_block(session)
        {
            let tab = &session.windows[0].window_id;
            if !last.as_ref().is_some_and(|old| old.observed(host, session, control) && old.key.block_id == block && &old.tab == tab) {
                *last = Some(LastTab {
                    key: BlockKey { host_key: host.clone(), session_id: session.session_id.clone(), block_id: block.to_owned() },
                    tab: tab.clone(),
                    revision: session.revision,
                    control: control.clone(),
                    exited: false,
                });
            }
            return;
        }
        let Some(old) = last.as_ref() else { return };
        if !session.windows.is_empty() || !old.observed(host, session, control) {
            *last = None;
            return;
        }
        let moved = server.sessions.values().any(|s| s.session_id != session.session_id && s.windows.iter().any(|w| w.window_id == old.tab));
        if moved || !old.offers_close(host, session, control, moved) {
            if moved {
                *last = None;
            }
            return;
        }
        let label = if session.label.is_empty() { &session.session_id } else { &session.label };
        let mut message = olo_kit::tr!(
            "The last terminal in “{}” on “{}” exited. Close the empty session?\n\nClosing a session stops any programs another client starts there before the server receives the request.",
            style::one_line(label),
            style::one_line(&server.label)
        );
        let connection = control.clone();
        drop(state);
        let requested = crate::workspace::preferences().undo_seconds;
        let seconds = crate::workspace::Closing::retention(requested, &connection);
        if let Some(note) = crate::workspace::Closing::retention_note(requested, seconds) {
            message.push('\n');
            message.push_str(note);
        }
        *last = None;
        let (window, host, session) = (self.id, host.clone(), session.clone());
        widgets::alert::open_protected_alert_over(parent, "Close Empty Session", "warning", &message, &["Close Session", "Keep Session"], move |answer| {
            if answer == Some(0) {
                ProviderRun::pending(the_hub().close_empty_session(&host, &session, &connection, seconds)).local(window);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_tab_needs_a_live_exit_from_the_same_connection() {
        let hub = RexHub::test_offline(|_| {});
        let (control, _wire) = hub.rt.block_on(hub.test_requests());
        let (other, _other_wire) = hub.rt.block_on(hub.test_requests());
        let key = BlockKey { host_key: "host".into(), session_id: "s".into(), block_id: "shell".into() };
        let mut last = LastTab { key: key.clone(), tab: "tab".into(), revision: 4, control: control.clone(), exited: false };
        let mut view = SessionView { session_id: "s".into(), revision: 5, ..Default::default() };
        assert!(!last.offers_close("host", &view, &control, false));
        last.ended(&key, &other);
        last.ended(&BlockKey { block_id: "not-this-pane".into(), ..key.clone() }, &control);
        assert!(!last.offers_close("host", &view, &control, false));
        last.ended(&key, &control);
        assert!(last.offers_close("host", &view, &control, false));
        assert!(!last.offers_close("host", &view, &other, false));
        assert!(!last.offers_close("host", &view, &control, true));
        assert!(!last.offers_close("other", &view, &control, false));
        view.revision = 4;
        assert!(!last.offers_close("host", &view, &control, false));
        view.revision = 6;
        view.windows.push(Default::default());
        assert!(!last.offers_close("host", &view, &control, false));
    }
}
