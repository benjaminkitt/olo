//! Session disclosure is local to a workspace. The rows refer to Rex
//! IDs even when two hosts have sessions or panes with the same title.

use super::*;
use crate::keymap::WorkspaceChoice;
use std::collections::BTreeMap;

#[derive(Default, Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Groups(BTreeMap<String, BTreeMap<String, bool>>);

impl Groups {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn open(&self, host: &str, session: &str, selected: bool) -> bool {
        self.0.get(host).and_then(|rows| rows.get(session)).copied().unwrap_or(selected)
    }

    fn set(&mut self, host: &str, session: &str, open: bool) {
        self.0.entry(host.to_owned()).or_default().insert(session.to_owned(), open);
    }

    fn collapse_others<'a>(&mut self, host: &str, keep: &str, sessions: impl Iterator<Item = &'a str>) {
        for id in sessions {
            if id != keep {
                self.set(host, id, false);
            }
        }
    }
}

pub(crate) struct SessionTab {
    root: String,
    id: String,
    title: String,
    selected: bool,
}

impl RexWindow {
    pub(super) fn group_action(&mut self, provider: &str, session: Option<&str>, cx: &mut olo_kit::Cx<Self>) -> ProviderRun {
        let host = &self.active_host;
        let Some(id) = session.or(self.active_session.as_deref()) else { return ProviderRun::refused("Choose a session.") };
        {
            let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(h) = state.hosts.get(host).filter(|h| h.session_summaries.iter().any(|s| s.session_id == id)) else {
                return ProviderRun::refused("The session is no longer available.");
            };
            if provider == "session.collapse_others" {
                self.presentation.groups.collapse_others(host, id, h.session_summaries.iter().map(|s| s.session_id.as_str()));
            } else {
                self.presentation.groups.set(host, id, provider == "session.expand");
            }
        }
        cx.invalidate();
        ProviderRun::done(json!({"session_id":id,"expanded":self.presentation.groups.open(host,id,self.active_session.as_deref()==Some(id))}))
    }

    pub(crate) fn session_tabs(&self, state: &HubState, host: &str, session: &SessionView, labels: &[String], group: Option<&str>, terms: &[String]) -> Vec<SessionTab> {
        let selected = host == self.active_host && self.active_session.as_ref() == Some(&session.session_id);
        if group.is_none() && !self.presentation.groups.open(host, &session.session_id, selected) {
            return vec![];
        }
        let tree = state.tab_tree(host, &session.session_id);
        let (live, top) = top_level_window_indices(tree, host, session);
        top.into_iter()
            .filter_map(|i| {
                let top = &session.windows[i].window_id;
                let id = self.tab_to_show(state, host, session, top, &live);
                let active = session.active_window_id.as_deref().is_some_and(|id| tree.root_ancestor(host, &session.session_id, id, &live) == *top);
                let title = labels.get(i).cloned().unwrap_or_else(|| top.clone());
                if let Some(group) = group {
                    // Search names only. The terminal contents never enter the filter.
                    let names = format!("{} {}", group, title.to_ascii_lowercase());
                    if !terms_match(&names, terms)
                        && !session.windows[i].all_blocks().any(|pane| {
                            let key = BlockKey { host_key: host.into(), session_id: session.session_id.clone(), block_id: pane.block_id.clone() };
                            state.blocks.get(&key).is_some_and(|pane| {
                                let pane = pane.lock().unwrap_or_else(|e| e.into_inner());
                                terms_match(&format!("{names} {} {}", pane.title, pane.label).to_ascii_lowercase(), terms)
                            })
                        })
                    {
                        return None;
                    }
                }
                Some(SessionTab { root: top.clone(), id, title, selected: selected && active })
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn group_rows(
        &self,
        host: &str,
        session: &str,
        title: String,
        heading: Element,
        tabs: Vec<SessionTab>,
        size: f32,
        selected: bool,
        filtering: bool,
        cx: &mut olo_kit::Cx<Self>,
    ) -> Element {
        let (hk, sid) = (host.to_owned(), session.to_owned());
        // Search reveals matches without changing the saved disclosure.
        let open = filtering || self.presentation.groups.open(host, session, selected);
        // Snap the pitch once so adjacent session and tab highlights
        // stay the same height at 1.25 and 1.75 scale.
        let scale = cx.scale_factor();
        let height = ((m::LABEL_ROW + m::TIGHT + sidebar_growth(size)) * scale).round() / scale;
        let heading = heading.h(px(height));
        let latch = widgets::control(format!("rex-fold-{}", style::key(&(host, session))), m::CONTROL_HEIGHT, height, move |g, b, s| {
            let p = theme::palette();
            let ink = if s.pressed { style::c(p.keyboard_navigation) } else { style::secondary_text(&p) };
            crate::transcript_view::paint_disclosure(g, b.center(), open, ink);
        })
        .look(open)
        .agent("DisclosureTriangle", title, Some(open))
        .enabled(!filtering)
        .focusable()
        .pointing()
        .on_click(cx.listener(move |v: &mut Self, _, cx| {
            v.presentation.groups.set(&hk, &sid, !open);
            cx.invalidate();
        }));
        let heading = div().flex().flex_row().items_center().child(latch).child(div().flex_1().min_w_0().child(heading));
        let mut rows = div().flex().flex_col().w_full().flex_shrink_0().child(heading);
        let limit = self.presentation.navigator.as_ref().map_or(0, |n| n.preview_rows(navigation_rail::NavigationList::HostTree));
        for tab in tabs {
            let (hk, sid) = (host.to_owned(), session.to_owned());
            let id = tab.id;
            let label = tab.title;
            let chosen = tab.selected;
            let tip = (limit > 0).then(|| {
                let key = format!("rex-tab-preview-{}", style::key((&hk, &sid, &id)));
                let origin = activity_preview::Origin::Tab { host: hk.clone(), session: sid.clone(), tab: id.clone() };
                (key, origin, label.clone())
            });
            let name = label.clone();
            let row = widgets::control(format!("rex-group-tab-{}", style::key(&(host, session, &id))), 0., height, move |g, b, state| {
                let p = theme::palette();
                if chosen {
                    style::fill_rect(g, b, style::c(style::selection_ground(&p, p.panel_background, state.focused)));
                }
                let ink = if chosen { style::c(style::selection_text(&p, p.panel_text, state.focused)) } else { style::c(p.panel_text) };
                let left = b.left() + px(m::TIGHT);
                style::label_fit(g, left, b.center().y, style::Align::Left, name.clone(), size, style::ui_font(FontWeight::NORMAL), ink, (b.right() - left).max(px(0.)));
            })
            .look((&label, chosen, size.to_bits()))
            .agent("Tab", label, Some(chosen))
            .fills()
            .pointing()
            .focusable()
            .on_click(cx.listener(move |v: &mut Self, _, cx| {
                if !quick_terminal::reveal_tab(v.id, &hk, &sid, &id) {
                    v.show_window(hk.clone(), sid.clone(), id.clone(), cx);
                }
            }));
            // A child of the session starts under its caption. Keep the
            // disclosure and icon gutters outside the tab's click target.
            let gutter = div().w(px(m::CONTROL_HEIGHT + m::WINDOW_INSET + ROW_ICON)).flex_shrink_0();
            let (host, session, window) = (host.to_owned(), session.to_owned(), self.id);
            let row = div().flex().flex_row().w_full().h(px(height)).child(gutter).child(div().flex_1().min_w_0().child(row)).on_mouse_down(MouseButton::Right, move |event, cx| {
                let references = {
                    let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
                    state
                        .hosts
                        .get(&host)
                        .and_then(|h| h.sessions.get(&session))
                        .and_then(|view| view.windows.iter().find(|w| w.window_id == tab.root))
                        .map_or_else(ReferenceMenu::default, |w| ReferenceMenu::tab(&state, &host, &session, w))
                };
                menu::context_menu(cx, references.add_to(Menu::new("")), event.position, move |cmd, _| {
                    references.choose(window, cmd);
                });
                cx.stop_propagation();
            });
            let row = match tip {
                Some((key, origin, label)) => activity_preview::attach(cx, row, key, self.id, origin, limit, Some(label)),
                None => row,
            };
            rows = rows.child(row);
        }
        rows
    }

    pub(in crate::ui) fn choose_workspace(&self, provider: &str, cx: &mut olo_kit::Cx<Self>) -> ProviderRun {
        if self.presentation.pinned.is_some() {
            return ProviderRun::refused("Return the tab to its workspace to change sessions.");
        }
        let permit = crate::ui::automation::Permit::current();
        let picker = match keymap::workspace_choice(provider) {
            Ok(rx) => rx,
            Err(why) => return ProviderRun::refused(why),
        };
        let create = provider == "session.new.on_host";
        let sidebar = (self.side_pane.collapsed(), self.side_pane.width());
        let source = self.id;
        let window = cx.view_handle();
        ProviderRun::pending(async move {
            let request = picker.await.map_err(|_| "The choice was canceled.")?;
            let WorkspaceChoice { host, connection, session, tab, pane, new_window } = request;
            if !window.is_open() {
                return Err("The workspace closed.".into());
            }
            let hub = the_hub();
            let session = if create {
                let view = hub.automation_create_until(&host, &connection, None, None, None, None, permit.clone()).await?;
                view.session_id
            } else {
                session.ok_or("Choose a session.")?
            };
            let selected = {
                let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
                let h = state.hosts.get(&host).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(&connection))).ok_or("The host reconnected.")?;
                let view = h.sessions.get(&session).ok_or("The session closed.")?;
                if let Some(id) = &tab {
                    let target = view.windows.iter().find(|w| &w.window_id == id).ok_or("The tab closed.")?;
                    if pane.as_ref().is_some_and(|id| target.find_block(id).is_none()) {
                        return Err("The pane moved or closed.".into());
                    }
                } else if pane.is_some() {
                    return Err("This pane has no tab.".into());
                }
                view.clone()
            };
            if let Some(id) = &tab {
                hub.reveal_workspace_until(&host, &connection, &selected, id, pane.as_deref(), permit).await?;
            } else if !create && let Some(permit) = permit {
                permit.begin()?;
            }
            if new_window {
                let tab = tab.or_else(|| selected.active_window().or_else(|| selected.windows.first()).map(|w| w.window_id.clone()));
                let result = json!({"session_id":session, "window_id":tab, "block_id":pane});
                let destination = DestinationWindow { host, session, tab, pane, connection };
                if !destination.current() {
                    return Err("The destination changed. Choose it again.".into());
                }
                if let Some(tab) = &destination.tab
                    && quick_terminal::reveal_tab(source, &destination.host, &destination.session, tab)
                {
                    return Ok(result);
                }
                let saved = SavedWorkspaceState {
                    active_host: destination.host.clone(),
                    active_session: Some(destination.session.clone()),
                    session_index: 0,
                    sidebar_collapsed: sidebar.0,
                    sidebar_width: sidebar.1,
                    active_screen: None,
                    active_screen_tab: None,
                    went: Default::default(),
                    pinned: None,
                    groups: Default::default(),
                    host_filter: Default::default(),
                };
                let current = move || window.is_open() && destination.current() && !destination.pinned();
                let id = crate::alternate::open_workspace_if(saved, Some(Box::new(current))).await?;
                let mut result = result;
                result["workspace_id"] = json!(id);
                return Ok(result);
            }
            show(window, host, session, tab, pane, connection).await
        })
    }

    pub(super) fn create_workspace(&mut self, tab: bool, cx: &mut olo_kit::Cx<Self>) -> ProviderRun {
        if self.presentation.pinned.is_some() {
            return ProviderRun::refused("Return the tab to its workspace to open another tab or session.");
        }
        let host = self.active_host.clone();
        let control = the_hub().state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get(&host).and_then(|h| h.control.clone());
        let Some(control) = control else { return ProviderRun::refused("The host is disconnected.") };
        let window = cx.view_handle();
        if tab && self.active_session.is_some() {
            let Some((chosen, view)) = self.resolve_active_session().filter(|(key, _)| *key == host) else {
                return ProviderRun::refused("The selected session is not attached.");
            };
            let result = the_hub().new_workspace_tab(&chosen, &view);
            let started = crate::activity_watch::active_transcript();
            self.exit_screen_for_navigation(cx);
            return ProviderRun::pending(async move {
                let tab = result.await?;
                if let Some(transcript) = started {
                    crate::activity_watch::close_viewer_if(&transcript);
                }
                Ok(json!({"session_id":view.session_id,"window_id":tab}))
            });
        }
        let answer = the_hub().automation_create_until(&host, &control, None, None, None, None, crate::ui::automation::Permit::current());
        ProviderRun::pending(async move {
            let view = answer.await?;
            show(window, host, view.session_id, view.active_window_id, None, control).await
        })
    }
}

/// Keep the selected record pinned until the desktop handles the launch.
struct DestinationWindow {
    host: String,
    session: String,
    tab: Option<String>,
    pane: Option<String>,
    connection: olo_rex_client::ControlClient,
}

impl DestinationWindow {
    fn current(&self) -> bool {
        if self.connection.is_closed() {
            return false;
        }
        let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(server) = state.hosts.get(&self.host).filter(|h| h.conn_state == HostConnState::Connected && h.control.as_ref().is_some_and(|c| c.same_connection(&self.connection))) else {
            return false;
        };
        server.sessions.get(&self.session).is_some_and(|view| destination_shown(view, self.tab.as_deref(), self.pane.as_deref()))
    }

    fn pinned(&self) -> bool {
        self.tab.as_ref().is_some_and(|tab| quick_terminal::markers(&self.host, &self.session).contains_key(tab))
    }
}

fn destination_shown(view: &SessionView, tab: Option<&str>, pane: Option<&str>) -> bool {
    let active = view.active_window().or_else(|| view.windows.first());
    active.map(|w| w.window_id.as_str()) == tab
        && pane.is_none_or(|id| active.is_some_and(|w| crate::workspace::focused(w) == Some(id) && w.find_block(id).is_some_and(|b| b.availability.as_ref().is_none_or(|a| a.is_ready()))))
}

async fn show(window: WindowHandle<RexWindow>, host: String, session: String, tab: Option<String>, pane: Option<String>, connection: olo_rex_client::ControlClient) -> Result<Value, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    window.update(move |view, cx| {
        let present = {
            let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
            state.hosts.get(&host).is_some_and(|h| {
                h.control.as_ref().is_some_and(|c| c.same_connection(&connection))
                    && h.sessions.get(&session).is_some_and(|s| tab.as_ref().is_none_or(|id| s.windows.iter().any(|w| &w.window_id == id && pane.as_deref().is_none_or(|p| w.find_block(p).is_some()))))
            })
        };
        if !present {
            let _ = tx.send(Err("The selection changed before the window could show it.".to_owned()));
            return;
        }
        view.exit_screen_for_navigation(cx);
        crate::activity_watch::close_viewer();
        view.message(WinMsg::SelectSession(host.clone(), session.clone()), cx);
        if let Some(id) = &tab {
            quick_terminal::reveal_tab(view.id, &host, &session, id);
        }
        let _ = tx.send(Ok(json!({"session_id":session,"window_id":tab,"block_id":pane})));
    });
    rx.await.map_err(|_| "The workspace closed.")?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycling_keeps_the_selection_until_the_next_session_is_attached() {
        use olo_kit::lint::drawn;
        let Some(desk) = crate::ui::client_tests::Desk::open_otalk("ui::workspace_actions::navigation::tests::cycling_keeps_the_selection_until_the_next_session_is_attached") else { return };
        let run = |id: &'static str| {
            let request = drawn(&desk.window, move |cx| cx.update_main_view(|view: &mut RexWindow, cx| view.workspace_action(id, None, None, None, None, cx).unwrap()).unwrap());
            desk.hub.rt.block_on(request.finish()).map_err(|e| e.message)
        };
        let selected = || drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.active_session.clone()).unwrap());
        let blocked = Err("The requested session is not attached.".to_owned());
        for id in ["session.next", "session.previous"] {
            assert_eq!(run(id), blocked);
            assert_eq!(selected(), None);
        }

        let session = |id: &str| SessionView { session_id: id.to_owned(), ..Default::default() };
        {
            let mut st = desk.hub.state.lock().unwrap();
            let local = st.hosts.get_mut("local").unwrap();
            local.session_summaries = ["first", "second"].map(|id| olo_rex_client::SessionSummary { session_id: id.into(), label: "Report".into() }).into();
            local.sessions.insert("first".into(), session("first"));
        }
        drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.message(WinMsg::SelectSession("local".into(), "first".into()), cx)).unwrap());
        for id in ["session.next", "session.previous"] {
            assert_eq!(run(id), blocked);
            assert_eq!(selected().as_deref(), Some("first"));
        }
        desk.hub.state.lock().unwrap().hosts.get_mut("local").unwrap().sessions.insert("second".into(), session("second"));
        for (id, target) in [("session.next", "second"), ("session.next", "first"), ("session.previous", "second"), ("session.previous", "first")] {
            assert_eq!(run(id).unwrap(), json!({"session_id":target}));
            assert_eq!(selected().as_deref(), Some(target));
        }
    }

    #[test]
    fn a_late_refresh_does_not_replace_the_displayed_tab() {
        use olo_kit::lint::drawn;
        let Some(desk) = crate::ui::client_tests::Desk::open_otalk("ui::workspace_actions::navigation::tests::a_late_refresh_does_not_replace_the_displayed_tab") else { return };
        let (ctrl, mut wire) = desk.hub.rt.block_on(desk.hub.test_requests_at(Some(31)));
        let view = |revision: u64, tab: &str| SessionView {
            session_id: "s".into(),
            revision,
            active_window_id: Some(tab.into()),
            windows: vec![olo_rex_client::WindowView { window_id: tab.into(), label: tab.into(), ..Default::default() }],
            ..Default::default()
        };
        let worker = desk.hub.test_workspace_request(&ctrl);
        {
            let mut st = desk.hub.state.lock().unwrap();
            let local = st.hosts.get_mut("local").unwrap();
            local.session_summaries.push(olo_rex_client::SessionSummary { session_id: "s".into(), label: "Report".into() });
            local.sessions.insert("s".into(), view(1, "original"));
        }
        let current = || {
            drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.message(WinMsg::Redraw, cx)).unwrap());
            drawn(&desk.window, |_| ());
            crate::ui::automation::inventory().unwrap().current.unwrap().window_id.unwrap()
        };
        drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.message(WinMsg::SelectSession("local".into(), "s".into()), cx)).unwrap());
        assert_eq!(current(), "original");
        let request = drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.run_command("session.refresh", None, cx)).unwrap());
        desk.hub.rt.block_on(async {
            let peer = async {
                let (call, reply) = wire.recv().await.unwrap();
                assert_eq!(call["method"], "session.list");
                reply.send(json!({"sessions":[{"session_id":"s"}]})).unwrap();
                let (call, reply) = wire.recv().await.unwrap();
                assert_eq!(call["method"], "session.view");
                assert_eq!(call["payload"]["session_id"], "s");
                desk.hub.state.lock().unwrap().hosts.get_mut("local").unwrap().sessions.insert("s".into(), view(3, "latest"));
                assert_eq!(current(), "latest");
                reply.send(json!(view(2, "late"))).unwrap();
            };
            let answer = async { tokio::join!(worker, peer, request.finish()).2 };
            assert_eq!(tokio::time::timeout(Duration::from_secs(5), answer).await.unwrap().map_err(|e| e.message).unwrap(), json!({"session_id":"s"}));
        });
        assert_eq!(current(), "latest");
    }

    #[test]
    fn an_interrupted_move_keeps_the_source_and_shows_which_tabs_to_check() {
        use olo_kit::lint::drawn;
        let Some(desk) = crate::ui::client_tests::Desk::open_otalk("ui::workspace_actions::navigation::tests::an_interrupted_move_keeps_the_source_and_shows_which_tabs_to_check") else { return };
        let (ctrl, mut wire) = desk.hub.rt.block_on(desk.hub.test_requests_at(Some(31)));
        let worker = desk.hub.test_workspace_request(&ctrl);
        let owner = ctrl.client_id().unwrap();
        let tab = |name: &str, block: &str| {
            json!({
                "window_id":name,"focused_block_id":block,
                "layers":[{"layer_id":name,"kind":"tiled","blocks":[{"block_id":block,"creator_name":"fixture","owner":owner}]}]
            })
        };
        let old = tab("original", "shell");
        let initial = json!({"session_id":"s","revision":1,"active_window_id":"original","windows":[old]});
        let partial = json!({"session_id":"s","revision":2,"active_window_id":"original","windows":[old,tab("extra","anchor")]});
        {
            let mut st = desk.hub.state.lock().unwrap();
            let local = st.hosts.get_mut("local").unwrap();
            local.session_summaries.push(olo_rex_client::SessionSummary { session_id: "s".into(), label: "Move".into() });
            local.sessions.insert("s".into(), serde_json::from_value(initial).unwrap());
        }
        drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.message(WinMsg::SelectSession("local".into(), "s".into()), cx)).unwrap());
        drawn(&desk.window, |cx| {
            cx.update_main_view(|v: &mut RexWindow, cx| {
                v.run_command("pane.move_to_new_tab", None, cx).local(v.id);
            })
            .unwrap()
        });
        desk.hub.rt.block_on(async {
            let server = async {
                for method in ["session.new_window", "com.superlogical.terminal.process", "session.view", "session.move_block", "session.view"] {
                    let (call, reply) = wire.recv().await.unwrap();
                    assert_eq!(call["method"], method);
                    let args = &call["payload"];
                    assert_eq!(args["session_id"], "s");
                    let value = match method {
                        "session.new_window" => {
                            assert_eq!(args["focus"], false);
                            assert_eq!(args["layout"]["block"]["options"]["command"], json!(["/bin/true"]));
                            json!({"window_id":"extra","block_ids":["anchor"],"revision":2})
                        }
                        "com.superlogical.terminal.process" => {
                            assert_eq!(args["block_id"], "anchor");
                            json!({"last_exit":{"exit_code":0}})
                        }
                        "session.move_block" => {
                            assert_eq!(args["block_id"], "shell");
                            assert_eq!(args["anchor_block_id"], "anchor");
                            json!({"$test_rpc_error":{"code":"conflict","message":"Layout changed","status":409}})
                        }
                        _ => partial.clone(),
                    };
                    reply.send(value).unwrap();
                }
            };
            let check = async {
                tokio::join!(worker, server);
                loop {
                    let shown = drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.problem.is_some()).unwrap());
                    if shown {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(5), check).await.unwrap();
        });
        assert!(wire.try_recv().is_err());
        let detail = drawn(&desk.window, |cx| {
            cx.update_main_view(|v: &mut RexWindow, cx| {
                assert!(!v.retrying && v.retry.is_none());
                v.problem.as_ref().unwrap().1.as_ref().unwrap().0.read(cx).text().to_owned()
            })
            .unwrap()
        });
        assert!(detail.contains("Check both tabs") && detail.contains("Layout changed"), "{detail}");
        let st = desk.hub.state.lock().unwrap();
        let live = &st.hosts["local"].sessions["s"];
        assert_eq!(live.active_window_id.as_deref(), Some("original"));
        let (tab, _, pane) = live.find_block("shell").unwrap();
        assert_eq!(tab.window_id, "original");
        assert_eq!(pane.owner.as_deref(), Some(owner));
        assert_eq!(live.find_block("anchor").unwrap().0.window_id, "extra");
    }

    #[test]
    fn a_new_workspace_requires_the_requested_tab_and_focused_pane() {
        let mut view: SessionView = serde_json::from_value(json!({
            "revision":1, "session_id":"s", "active_window_id":"one",
            "windows":[
                {"window_id":"one", "layers":[{"kind":"tiled","layer_id":"l","blocks":[{"block_id":"a"}]}]},
                {"window_id":"two", "layers":[{"kind":"tiled","layer_id":"m","blocks":[{"block_id":"b"}]}]}
            ]
        }))
        .unwrap();
        assert!(destination_shown(&view, Some("one"), Some("a")));
        assert!(!destination_shown(&view, Some("two"), Some("b")));
        assert!(!destination_shown(&view, Some("one"), Some("b")));
        view.windows.reverse();
        assert!(destination_shown(&view, Some("one"), Some("a")));
        view.active_window_id = Some("two".into());
        assert!(!destination_shown(&view, Some("one"), None));
        assert!(destination_shown(&view, Some("two"), Some("b")));
    }

    #[test]
    fn collapse_others_keeps_the_named_group_and_its_namesake_on_another_host() {
        let mut groups = Groups::default();
        groups.set("bench", "same", true);
        groups.set("local", "same", true);
        groups.set("bench", "keep", true);
        groups.collapse_others("bench", "keep", ["same", "keep"].into_iter());
        assert!(!groups.open("bench", "same", true));
        assert!(groups.open("bench", "keep", false));
        assert!(groups.open("local", "same", false));
        let saved = serde_json::to_string(&groups).unwrap();
        assert_eq!(serde_json::from_str::<Groups>(&saved).unwrap(), groups);
    }

    #[test]
    fn a_queued_launch_cannot_follow_focus_or_another_connection() {
        let Some(desk) = crate::ui::client_tests::Desk::open("ui::workspace_actions::navigation::tests::a_queued_launch_cannot_follow_focus_or_another_connection") else { return };
        let session: SessionView = serde_json::from_value(json!({
            "revision":1, "session_id":"s", "active_window_id":"one",
            "windows":[{"window_id":"one", "layers":[{"kind":"tiled","layer_id":"l","blocks":[{"block_id":"a"}]}]}, {"window_id":"two"}]
        }))
        .unwrap();
        let connection = {
            let mut state = desk.hub.state.lock().unwrap();
            let host = state.hosts.get_mut("local").unwrap();
            host.sessions.insert("s".into(), session.clone());
            host.control.clone().unwrap()
        };
        let target = DestinationWindow { host: "local".into(), session: "s".into(), tab: Some("one".into()), pane: Some("a".into()), connection };
        assert!(target.current());
        desk.hub.state.lock().unwrap().hosts.get_mut("local").unwrap().sessions.get_mut("s").unwrap().active_window_id = Some("two".into());
        assert!(!target.current());
        let (control, _requests) = desk.hub.rt.block_on(desk.hub.test_requests());
        {
            let mut state = desk.hub.state.lock().unwrap();
            let host = state.hosts.get_mut("local").unwrap();
            host.sessions.insert("s".into(), session);
            host.control = Some(control);
        }
        assert!(!target.current());
    }
}
