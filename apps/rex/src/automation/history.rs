//! Back and Forward use the window's own visits, including child tabs
//! and agent screens. A command reports the place that the window drew.

use super::*;

enum Visit {
    Tab { pin: Source, session: String, tab: String, pane: Option<String> },
    Screen { id: olo_screen_pane::ScreenId, expected: ScreenOpenExpectation, connection: u64 },
}

impl Visit {
    fn shown(&self, view: &mut RexWindow) -> Option<Value> {
        if view.presentation.pinned.is_some() || view.role != WinRole::Workspace {
            return None;
        }
        let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
        match self {
            Visit::Tab { pin, session, tab, pane } => {
                if view.active_screen.is_some() || view.presentation.ghost || !pin.current(&state) || view.active_host != pin.host || view.active_session.as_ref() != Some(session) {
                    return None;
                }
                let current = state.hosts[&pin.host].sessions.get(session)?;
                let shown = current.active_window().or_else(|| current.windows.first())?;
                if shown.window_id != *tab {
                    return None;
                }
                let mut result = json!({"host":pin.host,"session_id":session,"window_id":tab});
                if let Some(id) = pane {
                    if selected_block(current) != Some(id.as_str()) {
                        return None;
                    }
                    result["block_id"] = json!(id);
                }
                Some(result)
            }
            Visit::Screen { id, expected, connection } => {
                let screens = view.resolved_screens_cached(&state);
                let item = RexWindow::lookup_verified_screen(&state, &screens, id)?;
                let active = view.active_screen.as_ref()?;
                (active.id == *id
                    && active.matches_generation(&item)
                    && active.bound_host_conn == *connection
                    && item.conn_id == *connection
                    && Some(active.bound_host_instance_id) == expected.host_instance_id
                    && active.bound_started == expected.started
                    && active.bound_local_launch == expected.local_launch)
                    .then(|| json!({"screen":id}))
            }
        }
    }
}

impl RexWindow {
    pub(in crate::ui) fn history_action(&mut self, provider: &str, cx: &mut olo_kit::Cx<Self>) -> Option<ProviderRun> {
        crate::alternate::profile()?;
        let by = match provider {
            "back" => -1,
            "forward" => 1,
            _ => return None,
        };
        Some(self.visit_history(by, cx))
    }

    pub(in crate::ui) fn visit_history(&mut self, by: isize, cx: &mut olo_kit::Cx<Self>) -> ProviderRun {
        if self.role != WinRole::Workspace || self.presentation.pinned.is_some() {
            return ProviderRun::refused("Choose a workspace window to visit another tab.");
        }
        let detached = wins().map.values().filter_map(|slot| slot.selection.pinned.clone()).collect::<Vec<_>>();
        let mut next = crate::went::Went::restored(self.went.saved());
        let visit = {
            let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
            let screens = self.resolved_screens_cached(&state);
            let place = next.step(by, |place| {
                if let Place::Tab { host, session, window, .. } = place
                    && (detached.iter().any(|p| p.location() == (host.as_str(), session.as_str()) && p.tab() == window) || !Source::capture(&state, host).is_some_and(|s| s.current(&state)))
                {
                    return false;
                }
                place_is_there(&state, &screens, place)
            });
            match place {
                Some(Place::Tab { host, session, window, pane }) => {
                    let Some(pin) = Source::capture(&state, &host) else { return ProviderRun::refused("The host disconnected.") };
                    Visit::Tab { pin, session, tab: window, pane }
                }
                Some(Place::Screen(id)) => {
                    let Some(item) = Self::lookup_verified_screen(&state, &screens, &id) else { return ProviderRun::refused("The screen closed.") };
                    let expected = ScreenOpenExpectation { host_instance_id: Some(item.host_instance_id), started: item.started, local_launch: item.local_launch };
                    Visit::Screen { id, expected, connection: item.conn_id }
                }
                None => return ProviderRun::refused("There’s no available tab or screen in that direction."),
            }
        };
        match &visit {
            Visit::Tab { pin, session, tab, pane } => {
                if !the_hub().select_if_current(&pin.host, session, tab, pane.as_deref(), Some(pin)) {
                    return ProviderRun::refused("That tab or pane is no longer available.");
                }
                crate::activity_watch::close_viewer();
                self.exit_screen_for_navigation(cx);
                self.active_host.clone_from(&pin.host);
                self.active_session = Some(session.clone());
                if self.side_pane.alone() {
                    self.side_pane.show_rest();
                }
                self.focus.focus(cx);
                cx.invalidate();
            }
            Visit::Screen { id, expected, .. } => self.open_screen(id.clone(), None, false, *expected, cx),
        }
        if visit.shown(self).is_none() {
            return ProviderRun::refused("That tab or screen is no longer available.");
        }
        self.went = next;
        let id = self.id;
        let window = cx.view_handle();
        let (answer, result) = tokio::sync::oneshot::channel();
        cx.flush_then(move |_| {
            window.update(move |view, _| {
                let shown = (id == view.id).then(|| visit.shown(view)).flatten();
                let _ = answer.send(shown);
            });
        });
        ProviderRun::pending(async move {
            tokio::time::timeout(Duration::from_secs(5), result)
                .await
                .map_err(|_| "The workspace did not update.")?
                .map_err(|_| "The workspace closed.")?
                .ok_or_else(|| "The requested tab or screen changed.".into())
        })
    }
}
