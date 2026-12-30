//! A second view of one workspace's Activity list. The workspace still
//! owns its panes and screens, even when another workspace is in front.
use super::*;
use crate::hub::{BlockRuntime, client::Source};
use activity_preview::Jump;
use navigation_rail::Navigator;

fn panel(owner: WinId) -> Option<WindowHandle<RexWindow>> {
    wins().map.values().find(|slot| slot.role == WinRole::Activity(owner)).map(|slot| slot.handle.clone())
}

fn paired(windows: &WinRegistry, owner: WinId, panel: WinId) -> bool {
    windows.map.get(&owner).is_some_and(|slot| slot.role == WinRole::Workspace) && windows.map.get(&panel).is_some_and(|slot| slot.role == WinRole::Activity(owner))
}

pub(super) fn close(owner: WinId) {
    let handle = {
        let mut windows = wins();
        let Some(id) = windows.map.iter().find_map(|(id, slot)| (slot.role == WinRole::Activity(owner)).then_some(*id)) else { return };
        windows.map.remove(&id).map(|slot| slot.handle)
    };
    if let Some(handle) = handle {
        handle.close();
    }
}

pub(super) fn selected(owner: WinId) -> Option<BlockKey> {
    let windows = wins();
    let selection = &windows.map.get(&owner)?.selection;
    if !selection.terminal {
        return None;
    }
    Some(BlockKey { host_key: selection.host.clone(), session_id: selection.session.clone()?, block_id: selection.block.clone()? })
}

pub(super) fn selection_changed(owner: WinId) {
    if let Some(handle) = panel(owner) {
        handle.messenger().send(WinMsg::ActivityChanged);
    }
}

pub(super) fn changed() {
    if crate::alternate::profile().is_none() {
        return;
    }
    let panels: Vec<_> = wins().map.values().filter(|slot| matches!(slot.role, WinRole::Activity(_))).map(|slot| slot.handle.clone()).collect();
    for panel in panels {
        panel.messenger().send(WinMsg::ActivityChanged);
    }
}

pub(super) fn configure(owner: WinId, model: Option<&Navigator>) {
    let Some(panel) = panel(owner) else { return };
    let Some(model) = model.cloned() else { return close(owner) };
    panel.update(move |window, cx| {
        cx.set_window_title(olo_kit::words::of(model.activity_title()));
        window.presentation.navigator = Some(model);
        cx.invalidate();
    });
}

struct Filters {
    query: String,
    kind: ActivityTypeFilter,
    state: ActivityStateFilter,
    priority: bool,
    hosts: host_filter::HostFilter,
}

impl Filters {
    fn read(view: &RexWindow, cx: &WindowCx) -> Self {
        Self {
            query: view.activity_search_field.as_ref().map(|field| field.read(cx).text().to_owned()).unwrap_or_default(),
            kind: view.activity_type_filter.clone(),
            state: view.activity_state_filter,
            priority: view.activity_priority,
            hosts: view.host_filter.clone(),
        }
    }

    fn install(self, view: &mut RexWindow, cx: &mut olo_kit::Cx<RexWindow>) {
        view.activity_type_filter = self.kind;
        view.activity_state_filter = self.state;
        view.activity_priority = self.priority;
        view.host_filter = self.hosts;
        view.message(WinMsg::SetActivitySearch(self.query), cx);
    }
}

pub(super) fn search(cx: &mut olo_kit::Cx<RexWindow>) -> Child<TextField> {
    let field = widgets::text_field(cx, |f| f.name("Filter Activity").hint("Filter agents & screens…"));
    cx.subscribe(&field, |_: &mut RexWindow, event: &TextFieldEvent, cx| match event {
        TextFieldEvent::Changed | TextFieldEvent::Entered => cx.invalidate(),
        TextFieldEvent::Typed(_) => {}
    });
    field
}

#[derive(Default)]
pub(super) struct Targets(HashMap<BlockKey, Jump>);

impl Targets {
    pub(super) fn add(&mut self, source: &Source, tab: &str, key: &BlockKey, runtime: &Arc<Mutex<BlockRuntime>>) {
        self.0.insert(key.clone(), Jump::activity(source, tab, key, runtime));
    }
}

impl RexWindow {
    pub(super) fn can_open_activity(&self) -> bool {
        self.role == WinRole::Workspace && self.presentation.pinned.is_none() && self.presentation.navigator.is_some() && self.overlay.is_none()
    }

    pub(super) fn open_activity(&self, cx: &mut WindowCx) {
        if !self.can_open_activity() {
            return;
        }
        olo_kit::tip::cancel(cx);
        let owner = self.id;
        if let Some(window) = panel(owner) {
            window.messenger().send(WinMsg::Raise);
            return;
        }
        let navigator = self.presentation.navigator.clone().unwrap();
        let filters = Filters::read(self, cx);
        let id = next_win_id();
        let role = WinRole::Activity(owner);
        let options = WindowOptions::new(navigator.activity_title(), 380., 480.).min_size(300., 210.).floating();
        let handle = crate::ui::open_tool_window(options, move |cx| {
            let mut view = RexWindow::new_panel(id, role, cx);
            view.presentation.navigator = Some(navigator);
            let field = search(cx);
            field.focus(cx);
            view.activity_search_field = Some(field);
            filters.install(&mut view, cx);
            view
        });
        let mut windows = wins();
        if windows.map.contains_key(&owner) {
            windows.map.insert(id, WinSlot { role, handle, selection: Default::default() });
        } else {
            drop(windows);
            handle.close();
        }
    }

    fn send_to_owner(&self, action: impl FnOnce(&mut RexWindow, &mut olo_kit::Cx<RexWindow>) + Send + 'static) {
        let WinRole::Activity(owner) = self.role else { return };
        let id = self.id;
        let recipient = {
            let windows = wins();
            if !paired(&windows, owner, id) {
                return;
            }
            windows.map[&owner].handle.clone()
        };
        recipient.update(move |workspace, cx| {
            if workspace.id == owner && workspace.can_open_activity() && paired(&wins(), owner, id) {
                action(workspace, cx);
            }
        });
    }

    pub(super) fn show_in_sidebar(&self, cx: &WindowCx) {
        let filters = Filters::read(self, cx);
        self.send_to_owner(move |workspace, cx| {
            filters.install(workspace, cx);
            if workspace.presentation.navigator.as_ref().and_then(Navigator::mode) == Some("activity") {
                workspace.side_pane.show_pane();
            }
            cx.emit("activity".to_owned());
            cx.activate_window();
            close(workspace.id);
        });
    }

    // A mouse press and a keyboard activation both refer to the last
    // rendered row. Recheck its connection and pane on the owner's looper.
    pub(super) fn activity_destination(&self, msg: &WinMsg, cx: &mut WindowCx) -> bool {
        let key = match msg {
            WinMsg::FocusBlock(key) | WinMsg::OpenPaneTranscript(key, _) => Some(key),
            WinMsg::PreviewPane(_) | WinMsg::OpenScreen { .. } | WinMsg::ScreenStopConfirm(_) | WinMsg::ScreenStart(_) | WinMsg::ScreenArchive(_) | WinMsg::ConfirmStopSubagents { .. } => None,
            _ => return false,
        };
        let jump = if let Some(key) = key {
            let Some(target) = cx.window_state::<Targets>().0.get(key) else { return true };
            Some(target.clone())
        } else {
            None
        };
        let msg = msg.clone();
        self.send_to_owner(move |workspace, cx| {
            if let Some(jump) = jump
                && jump.resolve(&the_hub().state.lock().unwrap_or_else(|e| e.into_inner())).is_none()
            {
                return;
            }
            let msg = match msg {
                WinMsg::PreviewPane(jump) => {
                    if !jump.available(workspace.presentation.navigator.as_ref(), SidebarMode::Activity) {
                        return;
                    }
                    let Some(key) = jump.resolve(&the_hub().state.lock().unwrap_or_else(|e| e.into_inner())) else { return };
                    WinMsg::FocusBlock(key)
                }
                other => other,
            };
            workspace.message(msg, cx);
            cx.activate_window();
        });
        true
    }

    pub(super) fn render_activity_window(&mut self, owner: WinId, cx: &mut olo_kit::Cx<Self>) -> Element {
        if !wins().map.contains_key(&owner) {
            cx.request_close();
            return div();
        }
        let mut panel = self.render_sidebar(f32::from(cx.viewport_size().width), None, cx);
        self.due.at(self.notice.until(), cx, |_, cx| cx.invalidate());
        if let Some(text) = self.notice.text() {
            let notice = StringView::new(text.clone()).size(style::SMALL_SIZE).wrap(true);
            panel = panel.child(widgets::separator()).child(div().w_full().flex_shrink_0().px(px(m::SPACING)).py(px(m::TIGHT)).child(notice));
        }
        panel.on_window_key_down(|event, cx| {
            let k = &event.keystroke;
            if !k.composing && !k.modifiers.modified() && k.key == "escape" {
                cx.stop_propagation();
                cx.request_close();
            }
        })
    }
}

pub(super) fn header(width: f32, priority: bool, cx: &olo_kit::Cx<RexWindow>) -> Element {
    let actions = widgets::MenuField::new("activity-group", vec!["Group by Session".into(), "Group by Priority".into()], usize::from(priority))
        .name("Group Activity")
        .width((width * 0.5 - m::SPACING).floor())
        .on_change(cx.listener(|v: &mut RexWindow, index: &usize, cx| {
            v.activity_priority = *index == 1;
            cx.invalidate();
        }));
    let dock = Button::new("Show in Sidebar").min_width(0.).max_width(width * 0.5 - m::SPACING - m::TIGHT).on_click(cx.listener(|view: &mut RexWindow, _, cx| view.show_in_sidebar(cx)));
    div().w_full().flex().items_center().justify_between().gap(px(m::TIGHT)).px(px(m::SPACING)).pt(px(m::SPACING)).flex_shrink_0().child(actions).child(dock)
}

pub(super) fn keyboard(row: Element, id: String, scroll: &olo_kit::ScrollHandle, press: RowClick) -> Element {
    let scroll = scroll.clone();
    row.id(id)
        .tab_stop()
        .on_focus_changed(move |on, cx| {
            if *on {
                let origin = scroll.bounds().top() + scroll.offset().y;
                let bounds = cx.listener_bounds();
                scroll.reveal(cx, bounds.top() - origin, bounds.bottom() - origin);
            }
        })
        .on_key_down(move |event, cx| {
            let key = &event.keystroke;
            if key.composing || key.modifiers.modified() {
                return;
            }
            match key.key.as_str() {
                "up" | "down" => cx.focus_next(key.key == "up"),
                "enter" | "space" if !event.is_held => press(&ClickInfo { count: 1 }, cx),
                _ => return,
            }
            cx.stop_propagation();
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use navigation_rail::{NavigationAction, NavigationItem, NavigationList};
    use olo_kit::lint::drawn;

    fn recipe() -> Navigator {
        let clear = NavigationAction::new("Reset Filters", "activity.clear_filters");
        let activity = NavigationItem::new("Agents", "activity", "pulse", NavigationList::ActivityList, clear).unwrap();
        let sessions = NavigationItem::new("Work", "sessions", "", NavigationList::HostTree, None).unwrap();
        Navigator::new("sessions", vec![activity, sessions]).unwrap()
    }

    fn open(workspace: &WindowHandle<RexWindow>) -> WinId {
        drawn(workspace, |cx| {
            cx.update_main_view(|v: &mut RexWindow, cx| {
                v.presentation.navigator = Some(recipe());
                v.open_activity(cx);
                v.id
            })
            .unwrap()
        })
    }

    fn identity(handle: &WindowHandle<RexWindow>) -> WinId {
        drawn(handle, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.id).unwrap())
    }

    #[test]
    fn a_detached_activity_reply_stays_in_the_window_that_asked() {
        let Some(desk) = client_tests::Desk::open_otalk("ui::activity_window::tests::a_detached_activity_reply_stays_in_the_window_that_asked") else { return };
        let owner = open(&desk.window);
        let panel = panel(owner).unwrap();
        let id = identity(&panel);
        let message = olo_kit::tr!("“{}” wasn’t closed: the list changed since you opened the menu. Try again.", "Check the project’s build and test results");
        for mode in [olo_theme::ThemeMode::Light, olo_theme::ThemeMode::Dark] {
            theme::set_standalone_mode(mode);
            for (scale, w, h) in [(1., 300., 210.), (1.25, 320., 224.), (1.5, 380., 480.), (1.75, 400., 256.), (2., 420., 260.)] {
                let size = olo_kit::size(px(w), px(h));
                drawn(&panel, move |cx| {
                    cx.set_headless_scale(scale);
                    cx.resize_window(size);
                });
                olo_kit::lint::until_drawn(&panel, "the detached Activity window", move |_: &mut RexWindow, cx| !cx.resize_pending() && cx.viewport_size() == size && cx.scale_factor() == scale);
                Feedback::start(id).say(&message);
                drawn(&panel, |_| ());
                let text = message.clone();
                let bounds = drawn(&panel, move |cx| cx.agent_nodes().into_iter().find(|n| n.name.as_ref().is_some_and(|s| s.as_ref() == text.as_str())).map(|n| n.bounds));
                let bounds = bounds.expect("Activity must show the result of the menu choice");
                assert!(bounds.left() >= px(0.) && bounds.right() <= size.width && bounds.top() >= px(0.) && bounds.bottom() <= size.height, "{bounds:?}");
                assert!(bounds.size.height > px(STATUS_ROW_H), "the whole message needs more than one line");
            }
        }
        assert!(drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.notice.text().is_none()).unwrap()));
        close(owner);
    }

    #[test]
    fn the_window_follows_its_opener_even_after_another_workspace_activates() {
        let Some(desk) = client_tests::Desk::open("ui::activity_window::tests::the_window_follows_its_opener_even_after_another_workspace_activates") else { return };
        let (control, _peer) = desk.hub.rt.block_on(desk.hub.test_requests());
        let key = crate::hub::files::install_test_pane(&desk.hub, control);
        {
            let mut state = desk.hub.state.lock().unwrap();
            state.settings.sidebar_mode = SidebarMode::Sessions;
            state.host_order = vec!["local".into(), key.host_key.clone()];
            let host = state.hosts.get_mut(&key.host_key).unwrap();
            host.session_summaries.push(olo_rex_client::SessionSummary { session_id: key.session_id.clone(), label: "Reports".into() });
            let pane = &mut *state.blocks[&key].lock().unwrap();
            pane.agent_activity = AgentActivity::Working;
            pane.title = "Files".into();
        }
        let owner = open(&desk.window);
        let first = panel(owner).unwrap();
        let id = identity(&first);
        assert_eq!(open(&desk.window), owner);
        assert_eq!(identity(&panel(owner).unwrap()), id);
        assert_eq!(desk.hub.state.lock().unwrap().settings.sidebar_mode, SidebarMode::Sessions);
        first.messenger().send(WinMsg::SetActivitySearch("no matches".into()));
        let reset = drawn(&first, |cx| cx.agent_nodes().iter().any(|node| node.name.as_ref().is_some_and(|name| name.as_ref() == "Reset Filters")));
        assert!(reset);
        assert!(drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, cx| Filters::read(v, cx).query).unwrap()).is_empty());

        let other_id = next_win_id();
        let other = olo_kit::open_window(WindowOptions::new("Other workspace", 640., 460.), move |cx| RexWindow::new_workspace(other_id, None, cx));
        wins().map.insert(other_id, WinSlot { role: WinRole::Workspace, handle: other.clone(), selection: Default::default() });
        assert_eq!(open(&other), other_id);
        let second = panel(other_id).unwrap();
        assert_ne!(identity(&second), id);
        assert!(!paired(&wins(), other_id, id));
        let (send, recv) = std::sync::mpsc::channel();
        first.update(move |view, _| view.send_to_owner(move |workspace, _| send.send(workspace.id).unwrap()));
        assert_eq!(recv.recv_timeout(Duration::from_secs(5)).unwrap(), owner);
        first.messenger().send(WinMsg::ClearActivityFilters);
        let at = drawn(&first, |cx| cx.agent_nodes().into_iter().find(|n| n.role == "ListItem" && n.clickable).expect("the active pane").bounds.center());
        for down in [true, false] {
            drawn(&first, move |cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(Duration::from_secs(5)).unwrap();
        }
        drawn(&first, |_| ());
        let host = |handle: &WindowHandle<RexWindow>| drawn(handle, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.active_host.clone()).unwrap());
        assert_eq!(host(&desk.window), key.host_key);
        assert_eq!(host(&other), "local");
        drawn(&second, |cx| {
            let index = cx.agent_nodes().iter().position(|n| n.role == "ListItem" && n.clickable).unwrap();
            assert!(cx.focus_agent_node(index));
        });
        drawn(&second, |cx| cx.headless_key("enter")).recv_timeout(Duration::from_secs(5)).unwrap();
        drawn(&second, |_| ());
        assert_eq!(host(&other), key.host_key);

        // Removing the navigator from a live layer retires just its window.
        configure(owner, None);
        assert!(!paired(&wins(), owner, id));
        assert!(panel(owner).is_none());
        assert!(panel(other_id).is_some());
        drawn(&other, |cx| cx.update_main_view(|view: &mut RexWindow, cx| view.window_closing(cx)).unwrap());
        assert!(panel(other_id).is_none());
        other.close();
    }

    #[test]
    fn closing_a_pane_between_a_click_and_dispatch_cancels_the_jump() {
        let hub = RexHub::test_offline(|_| {});
        let (control, _peer) = hub.rt.block_on(hub.test_requests());
        let key = crate::hub::files::install_test_pane(&hub, control);
        let mut state = hub.state.lock().unwrap();
        let mut targets = Targets::default();
        let source = Source::capture(&state, &key.host_key).unwrap();
        targets.add(&source, "W", &key, &state.blocks[&key]);
        let jump = targets.0[&key].clone();
        assert_eq!(jump.resolve(&state), Some(key.clone()));
        let old = state.blocks.remove(&key).unwrap();
        assert!(jump.resolve(&state).is_none());
        state.blocks.insert(key.clone(), old);
        state.hosts.get_mut(&key.host_key).unwrap().sessions.remove(&key.session_id);
        assert!(jump.resolve(&state).is_none());
    }
}
