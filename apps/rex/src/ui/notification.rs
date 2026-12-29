//! Resolve the pane before raising a window. A tab can leave the main
//! workspace while its notification remains in the desktop history.
use super::*;
use crate::attention::Owner;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Place {
    Pinned,
    Session,
    Other,
}

fn place(shown: &WorkspaceSelection, key: &BlockKey, tab: &str) -> Option<Place> {
    if let Some(pin) = &shown.pinned {
        return (pin.location() == (key.host_key.as_str(), key.session_id.as_str()) && pin.tab() == tab).then_some(Place::Pinned);
    }
    Some(if shown.matches(&key.host_key, Some(&key.session_id), None) { Place::Session } else { Place::Other })
}

struct Recipient {
    id: WinId,
    before: WorkspaceSelection,
}

impl Recipient {
    fn can_deliver(&self, view: &RexWindow, key: &BlockKey, tab: &str) -> bool {
        view.id == self.id && view.active_host == self.before.host && view.active_session == self.before.session && self.accepts(key, tab)
    }

    fn accepts(&self, key: &BlockKey, tab: &str) -> bool {
        let windows = wins();
        let Some(slot) = windows.map.get(&self.id).filter(|s| s.role == WinRole::Workspace) else { return false };
        let now = &slot.selection;
        let Some(here) = place(now, key, tab) else { return false };
        if Some(here) != place(&self.before, key, tab) || now.host != self.before.host || now.session != self.before.session {
            return false;
        }
        if now.tab != self.before.tab && !(here == Place::Session && now.tab.as_deref() == Some(tab)) {
            return false;
        }
        // Two windows can learn of a transfer on different frames. Keep
        // the chosen window unless a more specific destination appeared.
        !windows.map.values().any(|s| s.role == WinRole::Workspace && place(&s.selection, key, tab).is_some_and(|other| other < here))
    }
}

fn owner(key: &BlockKey, tab: &str) -> Option<(Recipient, WindowHandle<RexWindow>)> {
    let windows = wins();
    let eligible = windows.map.iter().filter(|(_, w)| w.role == WinRole::Workspace);
    eligible
        .filter_map(|(&id, slot)| {
            let shown = &slot.selection;
            let here = place(shown, key, tab)?;
            let different = here == Place::Session && shown.tab.as_deref() != Some(tab);
            Some(((here, different, !shown.active, id), slot))
        })
        .min_by_key(|(rank, _)| *rank)
        .map(|((_, _, _, id), slot)| (Recipient { id, before: slot.selection.clone() }, slot.handle.clone()))
}

#[derive(Clone)]
struct Destination {
    key: BlockKey,
    tab: String,
    reporter: Owner,
}

impl Destination {
    fn current(&self) -> bool {
        let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
        let key = &self.key;
        self.reporter.current(&state, key)
            && state.hosts[&key.host_key]
                .sessions
                .get(&key.session_id)
                .and_then(|view| view.find_block(&key.block_id))
                .is_some_and(|(tab, _, info)| tab.window_id == self.tab && info.availability.as_ref().is_none_or(|a| a.is_ready()))
    }

    fn needs_workspace(&self) -> bool {
        self.current() && owner(&self.key, &self.tab).is_none()
    }

    fn open(self, token: Option<String>, recipient: Recipient, window: WindowHandle<RexWindow>) {
        window.update(move |w, cx| {
            let key = &self.key;
            if !recipient.can_deliver(w, key, &self.tab) {
                return;
            }
            if the_hub().select_alert(key, &self.tab, &self.reporter) {
                // Focus is already queued for this tab and control. Reuse the
                // activation path without keeping a second, unbound pane request.
                let target = Target::Session { host_key: self.key.host_key, session_id: self.key.session_id };
                w.message(WinMsg::ShowTarget(target, token), cx);
            }
        });
    }
}

pub(super) fn activate(key: BlockKey, token: Option<String>, posted: Option<Owner>) {
    let hub = the_hub();
    let (source, tab, sidebar_collapsed, sidebar_width) = {
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(source) = posted.or_else(|| Owner::capture(&state, &key)) else { return };
        if !source.current(&state, &key) {
            return;
        }
        let Some(view) = state.hosts[&key.host_key].sessions.get(&key.session_id) else { return };
        let Some((tab, _, _)) = view.find_block(&key.block_id) else { return };
        (source, tab.window_id.clone(), state.settings.sidebar_collapsed, state.settings.sidebar_width)
    };
    let target = Destination { key, tab, reporter: source };
    if let Some((recipient, window)) = owner(&target.key, &target.tab) {
        return target.open(token, recipient, window);
    }

    // A different pinned tab, including Quick Terminal, keeps its own session.
    let saved = saved_workspace(target.key.host_key.clone(), Some(target.key.session_id.clone()), sidebar_collapsed, sidebar_width);
    hub.rt.spawn(async move {
        let opening = target.clone();
        let current = move || opening.needs_workspace();
        let Ok(id) = crate::alternate::open_workspace_if(saved, Some(Box::new(current))).await else { return };
        if let Some((found, window)) = owner(&target.key, &target.tab)
            && found.id.0 == id
        {
            target.open(token, found, window);
        }
    });
}

fn saved_workspace(active_host: String, active_session: Option<String>, sidebar_collapsed: bool, sidebar_width: f32) -> SavedWorkspaceState {
    SavedWorkspaceState {
        active_host,
        active_session,
        session_index: 0,
        sidebar_collapsed,
        sidebar_width,
        active_screen: None,
        active_screen_tab: None,
        went: Default::default(),
        pinned: None,
        groups: Default::default(),
        host_filter: Default::default(),
    }
}

// A disconnected host can have a valid notice. A session notice also
// needs the control connection that supplied its session list.
#[derive(Clone)]
struct WorkspaceNotice {
    host: String,
    instance: u64,
    session: Option<(String, crate::hub::client::Source)>,
}

impl WorkspaceNotice {
    fn capture(target: &Target, state: &HubState) -> Option<Self> {
        let (name, session) = match target {
            Target::Host(name) => (name, None),
            Target::Session { host_key, session_id } => (host_key, Some((session_id.clone(), crate::hub::client::Source::capture(state, host_key)?))),
            Target::Pane(_) => return None,
        };
        let notice = Self { host: name.clone(), instance: state.hosts.get(name)?.host_instance_id, session };
        notice.current(state).then_some(notice)
    }

    fn current(&self, state: &HubState) -> bool {
        let Some(host) = state.hosts.get(&self.host) else { return false };
        host.host_instance_id == self.instance && self.session.as_ref().is_none_or(|(id, control)| control.current(state) && host.session_summaries.iter().any(|s| s.session_id == *id))
    }

    fn saved(&self, settings: &Settings) -> SavedWorkspaceState {
        saved_workspace(self.host.clone(), self.session.as_ref().map(|(id, _)| id.clone()), settings.sidebar_collapsed, settings.sidebar_width)
    }

    fn selected(&self, id: WinId, view: &RexWindow) -> bool {
        view.id == id
            && view.role == WinRole::Workspace
            && view.presentation.pinned.is_none()
            && view.active_host == self.host
            && self.session.as_ref().is_none_or(|(id, _)| view.active_session.as_ref() == Some(id))
    }
}

pub(super) fn open_missing(target: Target, token: Option<String>) {
    let hub = the_hub();
    let (notice, saved) = {
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(notice) = WorkspaceNotice::capture(&target, &state) else { return };
        let saved = notice.saved(&state.settings);
        (notice, saved)
    };
    hub.rt.spawn(async move {
        let pending = notice.clone();
        let current = move || workspace().is_none() && pending.current(&the_hub().state.lock().unwrap_or_else(|e| e.into_inner()));
        let Ok(id) = crate::alternate::open_workspace_if(saved, Some(Box::new(current))).await else { return };
        let id = WinId(id);
        let window = wins().map.get(&id).map(|slot| slot.handle.clone());
        if let Some(window) = window {
            window.update(move |view, cx| {
                if notice.selected(id, view) && notice.current(&the_hub().state.lock().unwrap_or_else(|e| e.into_inner())) {
                    view.message(WinMsg::ShowTarget(target, token), cx);
                }
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::client_tests::Desk;

    #[test]
    fn hosted_notices_restore_the_requested_host_or_session_and_expire_when_it_is_replaced() {
        let Some(desk) = Desk::open_otalk("ui::notification::tests::hosted_notices_restore_the_requested_host_or_session_and_expire_when_it_is_replaced") else { return };
        let host = Target::Host("offline".into());
        let session = Target::Session { host_key: "local".into(), session_id: "second".into() };
        let offline = || {
            let mut host = crate::hub::HostRuntime::test_connected("offline", HashMap::new());
            host.conn_state = HostConnState::Disconnected;
            host
        };
        let (notice, disconnected) = {
            let mut st = desk.hub.state.lock().unwrap();
            st.hosts.insert("offline".into(), offline());
            st.hosts.get_mut("local").unwrap().session_summaries = ["first", "second"].map(|s| olo_rex_client::SessionSummary { session_id: s.into(), label: "Studio".into() }).into();
            let disconnected = WorkspaceNotice::capture(&host, &st).unwrap();
            let notice = WorkspaceNotice::capture(&session, &st).unwrap();
            let saved = disconnected.saved(&st.settings);
            assert_eq!(saved.active_host, "offline");
            assert!(saved.active_session.is_none() && saved.pinned.is_none());
            let saved = notice.saved(&st.settings);
            assert_eq!(saved.active_session.as_deref(), Some("second"));
            assert_eq!(saved.active_host, "local");
            assert!(saved.pinned.is_none());
            (notice, disconnected)
        };
        let recipient = notice.clone();
        olo_kit::lint::drawn(&desk.window, move |cx| {
            cx.update_main_view(|view: &mut RexWindow, _| {
                let original = view.active_session.replace("second".into());
                assert!(recipient.selected(view.id, view));
                assert!(!recipient.selected(next_win_id(), view));
                view.active_session = Some("first".into());
                assert!(!recipient.selected(view.id, view));
                view.active_session = original;
            })
            .unwrap();
        });
        let mut state = desk.hub.state.lock().unwrap();
        state.hosts.insert("offline".into(), offline());
        assert!(!disconnected.current(&state));
        assert!(notice.current(&state));
        state.hosts.get_mut("local").unwrap().session_summaries.pop();
        assert!(!notice.current(&state));
        assert!(WorkspaceNotice::capture(&session, &state).is_none());
    }

    #[test]
    fn switching_sessions_before_paint_cancels_the_prior_window_choice() {
        let Some(desk) = Desk::open_otalk("ui::notification::tests::switching_sessions_before_paint_cancels_the_prior_window_choice") else { return };
        olo_kit::lint::drawn(&desk.window, |cx| {
            cx.update_main_view(|view: &mut RexWindow, _| {
                let key = BlockKey { host_key: "local".into(), session_id: "Studio".into(), block_id: "job".into() };
                let (chosen, _) = owner(&key, "tab").unwrap();
                assert!(chosen.can_deliver(view, &key, "tab"));
                let session = view.active_session.replace("elsewhere".into());
                assert!(!chosen.can_deliver(view, &key, "tab"));
                view.active_session = session;
            })
            .unwrap();
        });
    }

    #[test]
    fn two_views_of_the_transferred_tab_cannot_cancel_a_live_click() {
        let Some(desk) = Desk::open_otalk("ui::notification::tests::two_views_of_the_transferred_tab_cannot_cancel_a_live_click") else { return };
        olo_kit::lint::drawn(&desk.window, |cx| {
            let id = cx.update_main_view(|v: &mut RexWindow, _| v.id).unwrap();
            let peer = next_win_id();
            let key = BlockKey { host_key: "local".into(), session_id: "Lookout".into(), block_id: "task".into() };
            let selection = |session: &str, tab: &str| WorkspaceSelection { host: "local".into(), session: Some(session.into()), tab: Some(tab.into()), ..Default::default() };
            let mut slot = wins().map.remove(&id).unwrap();
            let original = std::mem::replace(&mut slot.selection, selection("Lookout", "neighbor"));
            let other = WinSlot { role: slot.role, handle: slot.handle.clone(), selection: selection("Studio", "job") };
            wins().map.insert(id, slot);
            wins().map.insert(peer, other);
            let (chosen, _) = owner(&key, "job").unwrap();
            assert_eq!(chosen.id, id);

            wins().map.get_mut(&peer).unwrap().selection = selection("Lookout", "job");
            assert_eq!(owner(&key, "job").unwrap().0.id, peer);
            assert!(chosen.accepts(&key, "job"));
            wins().map.get_mut(&id).unwrap().selection = selection("Lookout", "job");
            assert!(chosen.accepts(&key, "job"));
            wins().map.get_mut(&id).unwrap().selection = selection("Lookout", "another");
            assert!(!chosen.accepts(&key, "job"));
            wins().map.get_mut(&id).unwrap().selection = selection("Studio", "neighbor");
            assert!(!chosen.accepts(&key, "job"));
            wins().map.get_mut(&id).unwrap().selection = selection("Lookout", "neighbor");
            wins().map.get_mut(&peer).unwrap().selection.pinned = Some(
                serde_json::from_value(serde_json::json!({
                    "address":{"host":"local","session":"Lookout","tab":"job"}, "quick":false
                }))
                .unwrap(),
            );
            assert!(!chosen.accepts(&key, "job"));
            wins().map.remove(&peer);
            let mut slot = wins().map.remove(&id).unwrap();
            assert!(!chosen.accepts(&key, "job"));
            slot.selection = original;
            wins().map.insert(id, slot);
        });
    }

    #[test]
    fn a_live_alert_can_open_beside_an_unrelated_pin_until_its_tab_or_pane_goes_away() {
        let Some(desk) = Desk::open_otalk("ui::notification::tests::a_live_alert_can_open_beside_an_unrelated_pin_until_its_tab_or_pane_goes_away") else { return };
        let control = desk.hub.state.lock().unwrap().hosts["local"].control.clone().unwrap();
        let key = crate::hub::files::install_test_pane(&desk.hub, control);
        let reporter = Owner::capture(&desk.hub.state.lock().unwrap(), &key).unwrap();
        let alert = Destination { key, tab: "W".into(), reporter };
        olo_kit::lint::drawn(&desk.window, move |cx| {
            let id = cx.update_main_view(|v: &mut RexWindow, _| v.id).unwrap();
            let selected = || owner(&alert.key, &alert.tab).map(|(recipient, _)| recipient.id);
            let mut slot = wins().map.remove(&id).unwrap();
            assert!(alert.needs_workspace());
            for quick in [false, true] {
                for tab in ["other", "W"] {
                    slot.selection.pinned = Some(
                        serde_json::from_value(serde_json::json!({
                            "address": {"host": "work", "session": "S", "tab": tab}, "quick": quick
                        }))
                        .unwrap(),
                    );
                    wins().map.insert(id, slot);
                    assert_eq!(selected(), (tab == "W").then_some(id));
                    assert_eq!(alert.needs_workspace(), tab == "other");
                    slot = wins().map.remove(&id).unwrap();
                }
            }
            {
                let mut state = the_hub().state.lock().unwrap();
                state.hosts.get_mut("work").unwrap().sessions.get_mut("S").unwrap().windows[0].window_id = "replacement".into();
            }
            assert!(!alert.needs_workspace());
            {
                let mut state = the_hub().state.lock().unwrap();
                state.hosts.get_mut("work").unwrap().sessions.get_mut("S").unwrap().windows[0].window_id = "W".into();
                state.blocks.remove(&alert.key);
            }
            assert!(!alert.needs_workspace());
            slot.selection.pinned = None;
            wins().map.insert(id, slot);
        });
    }
}
