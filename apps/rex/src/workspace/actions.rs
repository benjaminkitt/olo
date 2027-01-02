//! Workspace command targets are captured on the window looper. The
//! per-host worker returns the result after the server has answered.

use super::*;
use crate::workspace::{self, Edit, Submission};
#[path = "arrange_ui.rs"]
mod arrange_ui;
#[path = "navigation.rs"]
mod navigation;
#[path = "picker.rs"]
mod picker;
pub(crate) use navigation::Groups;
#[path = "last.rs"]
mod last;
pub(crate) use last::{LastTab, exited};
use olo_rex_client::SessionView;

impl RexWindow {
    /// Close only the selection the workspace last drew. Resolving a
    /// missing session by index here could close its neighbor instead.
    pub(super) fn close_workspace_selection(&self, parent: olo_kit::WindowId, terminal_focus: bool) -> Option<ProviderRun> {
        let selected = wins().map.get(&self.id)?.selection.clone();
        let tab = selected.tab.as_deref()?;
        let session = {
            let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
            state.hosts.get(&selected.host).filter(|h| h.conn_state == HostConnState::Connected).and_then(|h| h.sessions.get(selected.session.as_ref()?)).cloned()
        };
        let Some(view) = session.filter(|s| {
            self.active_host == selected.host
                && self.active_session == selected.session
                && s.active_window().or_else(|| s.windows.first()).is_some_and(|w| w.window_id == tab)
                && selected_block(s) == selected.block.as_deref()
                && self.elsewhere(s).is_none()
        }) else {
            return Some(ProviderRun::refused("The selected tab or pane changed."));
        };
        let scope = if terminal_focus && selected.block.is_some() { workspace::Close::Pane } else { workspace::Close::Tab };
        Some(close(parent, &selected.host, &view, scope, None, olo_kit::agent::invoking()))
    }

    pub(super) fn workspace_action(
        &mut self,
        provider: &str,
        args: Option<&Value>,
        origin: Option<&str>,
        source: Option<&BlockKey>,
        remote: Option<&crate::hub::client::Call>,
        cx: &mut olo_kit::Cx<Self>,
    ) -> Option<ProviderRun> {
        let arg = |name: &str| args.and_then(|a| a.get(name));
        let direction = || arg("direction").and_then(Value::as_str).unwrap_or_default();
        let wrap = arg("wrap").and_then(Value::as_bool).unwrap_or(true);
        let hub = the_hub();
        if let Some(call) = remote
            && (!call.allowed(hub) || call.source.host != self.active_host || source != self.focused_block_key().as_ref())
        {
            return Some(ProviderRun::refused("The target or its permissions changed."));
        }
        if self.presentation.ghost && (provider.starts_with("pane.") || provider.starts_with("layer.")) {
            return Some(ProviderRun::refused("Show the tab’s window to change its panes."));
        }
        let edit = match provider {
            "session.collapse" | "session.expand" | "session.collapse_others" if remote.is_none() => {
                return Some(self.group_action(provider, arg("session_id").and_then(Value::as_str), cx));
            }
            "session.switch" | "session.new.on_host" | "pane.go_to" if remote.is_none() => {
                return Some(self.choose_workspace(provider, cx));
            }
            "session.new" | "client.tab.new" | "window.new" if remote.is_none() && (crate::alternate::profile().is_some() || self.presentation.pinned.is_some()) => {
                return Some(self.create_workspace(provider != "session.new", cx));
            }
            "client.quick_terminal.toggle" | "client.tab.move_to_new_window" if remote.is_some() => {
                return Some(ProviderRun::refused("Only this desktop can open or hide a Rex window."));
            }
            "client.quick_terminal.toggle" => return Some(quick_terminal::toggle(Some(self.id))),
            "client.tab.move_to_new_window" => {
                let Some((host, session)) = self.resolve_active_session() else { return Some(ProviderRun::refused("Choose a session.")) };
                let Some(tab) = session.active_window().or_else(|| session.windows.first()) else { return Some(ProviderRun::refused("Choose a tab.")) };
                if self.presentation.pinned.is_some() {
                    let address = quick_terminal::Address::new(&host, &session.session_id, &tab.window_id);
                    quick_terminal::return_tab(&address, Some(self.id));
                    return Some(ProviderRun::done(Value::Null));
                }
                return Some(quick_terminal::detach(self.id, &host, &session.session_id, &tab.window_id, false));
            }
            "session.next" | "session.previous" | "session.select" | "client.tab.goto" | "client.tab.next" | "client.tab.previous" | "window.next" | "window.previous"
                if self.presentation.pinned.is_some() =>
            {
                return Some(ProviderRun::refused("Return the tab to its workspace to switch tabs or sessions."));
            }
            "session.rename" | "client.tab.rename" | "window.rename" if remote.is_none() && crate::alternate::profile().is_some() => {
                let Some((host, view)) = self.resolve_active_session() else { return Some(ProviderRun::refused("Choose a session.")) };
                let target = if provider == "session.rename" {
                    workspace::Label::Session
                } else {
                    let Some(tab) = view.active_window().or_else(|| view.windows.first()) else { return Some(ProviderRun::refused("Choose a tab.")) };
                    workspace::Label::Tab(tab.window_id.clone())
                };
                return Some(picker::rename(&host, &view, target, None));
            }
            "pane.arrange" if remote.is_none() && crate::alternate::profile().is_some() => {
                let Some((host, view)) = self.resolve_active_session() else { return Some(ProviderRun::refused("Choose a session.")) };
                return Some(arrange_ui::open(&host, &view, args));
            }
            "pane.rename" | "pane.move_to_tab" => {
                let Some((host, view)) = self.resolve_active_session() else { return Some(ProviderRun::refused("Choose a session.")) };
                return Some(picker::pane(&host, &view, provider == "pane.rename", remote));
            }
            "session.close" | "client.tab.close" | "window.close" | "client.tab.close_others" | "pane.close" | "pane.close_others" => {
                let Some((host, session)) = self.resolve_active_session() else { return Some(ProviderRun::refused("Choose a session.")) };
                let scope = match provider {
                    "session.close" => workspace::Close::Session,
                    "pane.close" => workspace::Close::Pane,
                    "pane.close_others" => workspace::Close::OtherPanes,
                    "client.tab.close_others" => workspace::Close::OtherTabs,
                    _ => workspace::Close::Tab,
                };
                return Some(close(cx.window_id(), &host, &session, scope, remote, origin.is_some() || olo_kit::agent::invoking()));
            }
            "session.refresh" => {
                let selected = SessionView { session_id: self.active_session.clone().unwrap_or_default(), ..Default::default() };
                return Some(ProviderRun::pending(hub.workspace_edit(&self.active_host, &selected, Edit::Refresh, remote)));
            }
            "session.undo_close" => {
                let host = self.active_host.clone();
                let answer = hub.workspace_edit(&host, &SessionView::default(), Edit::Undo, remote);
                let window = cx.messenger();
                return Some(ProviderRun::pending(async move {
                    let value = answer.await?;
                    if let Some(sid) = value["session_id"].as_str() {
                        window.send(WinMsg::SelectSession(host, sid.to_owned()));
                    }
                    Ok(value)
                }));
            }
            "session.next" | "session.previous" | "session.select" => {
                let host = self.active_host.clone();
                let selected = {
                    let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(h) = st.hosts.get(&host).filter(|h| h.conn_state == HostConnState::Connected) else {
                        return Some(ProviderRun::refused("The host is disconnected."));
                    };
                    let rows = &h.session_summaries;
                    let id = if provider == "session.select" {
                        arg("session_id").and_then(Value::as_str)
                    } else {
                        selected_session_index(rows, self.active_session.as_deref(), self.session_index).map(|i| {
                            let next = if provider == "session.next" { i + 1 } else { i + rows.len() - 1 };
                            rows[next % rows.len()].session_id.as_str()
                        })
                    };
                    id.and_then(|id| h.sessions.get(id)).cloned()
                };
                let Some(session) = selected else { return Some(ProviderRun::refused("The requested session is not attached.")) };
                if let Some(id) = arg("window_id").and_then(Value::as_str) {
                    if !session.windows.iter().any(|w| w.window_id == id) {
                        return Some(ProviderRun::refused("The requested tab is no longer in that session."));
                    }
                    let answer = hub.workspace_edit(&host, &session, Edit::Select(id.to_owned()), remote);
                    let window = cx.messenger();
                    return Some(ProviderRun::pending(async move {
                        let value = answer.await?;
                        window.send(WinMsg::SelectSession(host, session.session_id));
                        Ok(value)
                    }));
                }
                let result = json!({ "session_id": session.session_id });
                self.message(WinMsg::SelectSession(host, session.session_id), cx);
                return Some(ProviderRun::done(result));
            }
            "pane.split" | "pane.split_right" | "pane.split_down" | "pane.split_best_fit" => {
                let dir = match provider {
                    "pane.split_right" => "right",
                    "pane.split_down" => "down",
                    "pane.split_best_fit" => "auto",
                    _ => direction(),
                };
                let dir = if dir == "auto" {
                    let Some(key) = self.focused_block_key() else { return Some(ProviderRun::refused("Choose a pane to split.")) };
                    let bounds = cx.window_state::<PaneVisuals>().0.get(&key).map(|p| p.bounds.get());
                    if bounds.is_some_and(|b| b.size.width >= b.size.height) { "right" } else { "down" }
                } else {
                    dir
                };
                Edit::Split(dir.to_owned())
            }
            "pane.focus" => Edit::Focus { direction: direction().to_owned(), wrap },
            "pane.focus_left" | "pane.focus_right" | "pane.focus_up" | "pane.focus_down" => Edit::Focus { direction: provider["pane.focus_".len()..].to_owned(), wrap },
            "pane.focus_next" | "pane.focus_previous" => Edit::Cycle { forward: provider == "pane.focus_next", wrap },
            "pane.move" => {
                let Some((host, view)) = self.resolve_active_session() else { return Some(ProviderRun::refused("Choose a session.")) };
                let neighbor = view.active_window().or_else(|| view.windows.first()).and_then(|w| workspace::move_target(w, workspace::focused(w)?, direction()));
                let Some(neighbor) = neighbor else { return Some(ProviderRun::refused("There is no adjacent pane in that direction.")) };
                let edit = Edit::Move { direction: direction().to_owned(), neighbor: neighbor.into() };
                return Some(ProviderRun::pending(hub.workspace_edit(&host, &view, edit, remote)));
            }
            "pane.move_to_new_tab" if remote.is_none() => Edit::MoveToNewTab,
            "pane.resize" => Edit::Resize { direction: direction().to_owned(), percent: arg("amount").and_then(Value::as_f64).unwrap_or(5.) },
            "pane.balance" => Edit::Balance,
            "pane.float" => Edit::Float,
            "pane.new_floating" | "layer.new_floating" => Edit::NewFloat,
            "pane.minimize_floating" | "pane.minimize_all_floating" => Edit::Minimize { all: provider == "pane.minimize_all_floating" },
            "pane.zoom" | "pane.zoom_toggle" => Edit::Zoom,
            "client.tab.goto" | "client.tab.next" | "client.tab.previous" | "window.next" | "window.previous" | "client.tab.move" | "window.move_left" | "window.move_right" => {
                let Some((host, view)) = self.resolve_active_session() else { return Some(ProviderRun::refused("Choose a session.")) };
                let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
                let tree = st.tab_tree(&host, &view.session_id);
                let (live, top) = top_level_window_indices(tree, &host, &view);
                let Some(active) = view.active_window() else { return Some(ProviderRun::refused("Choose a tab.")) };
                let root = tree.root_ancestor(&host, &view.session_id, &active.window_id, &live);
                let Some(i) = top.iter().position(|&n| view.windows[n].window_id == root) else { return Some(ProviderRun::refused("The tab closed.")) };
                let count = top.len();
                let edit = if matches!(provider, "client.tab.move" | "window.move_left" | "window.move_right") {
                    let forward = provider == "window.move_right" || direction() == "forward";
                    let next = if forward { top.get(i + 1) } else { i.checked_sub(1).and_then(|n| top.get(n)) };
                    let Some(&next) = next else { return Some(ProviderRun::refused("The tab is already at that end.")) };
                    Edit::Reorder { window: root, neighbor: view.windows[next].window_id.clone(), forward }
                } else {
                    let to = match provider {
                        "client.tab.goto" => arg("index").and_then(Value::as_i64).and_then(|n| workspace::tab_index(n, count)),
                        "client.tab.next" | "window.next" => Some((i + 1) % count),
                        _ => Some((i + count - 1) % count),
                    };
                    let Some(to) = to else { return Some(ProviderRun::refused("There is no tab at that position.")) };
                    Edit::Select(self.tab_to_show(&st, &host, &view, &view.windows[top[to]].window_id, &live))
                };
                drop(st);
                self.exit_screen_for_navigation(cx);
                return Some(ProviderRun::pending(hub.workspace_edit(&host, &view, edit, remote)));
            }
            "client.tab.move_to_previous_session" | "client.tab.move_to_next_session" => {
                let Some((host, view)) = self.resolve_active_session() else { return Some(ProviderRun::refused("Choose a session.")) };
                let target = {
                    let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
                    state.hosts.get(&host).and_then(|h| {
                        let i = h.session_summaries.iter().position(|s| s.session_id == view.session_id)?;
                        let to = if provider == "client.tab.move_to_next_session" { i + 1 } else { i.checked_sub(1)? };
                        Some((h.session_summaries.get(to)?.session_id.clone(), crate::hub::client::Source::capture(&state, &host)?))
                    })
                };
                let Some((to, source)) = target else { return Some(ProviderRun::refused("There is no adjacent session.")) };
                let Some(active) = view.active_window() else { return Some(ProviderRun::refused("Choose a tab.")) };
                let ticket = self.went.follow(source, &view.session_id, &active.window_id);
                let answer = hub.workspace_edit(&host, &view, Edit::Transfer { to: to.clone() }, remote);
                let window = cx.view_handle();
                return Some(ProviderRun::pending(async move {
                    let result = answer.await;
                    let moved = result.is_ok();
                    window.update(move |view, cx| {
                        let following = view.went.finish(&ticket, &the_hub().state.lock().unwrap_or_else(|e| e.into_inner()));
                        if moved && following {
                            view.message(WinMsg::SelectSession(host, to), cx);
                        } else {
                            cx.invalidate();
                        }
                    });
                    result
                }));
            }
            _ => return None,
        };
        let Some((host, view)) = self.resolve_active_session() else { return Some(ProviderRun::refused("Choose a session.")) };
        Some(ProviderRun::pending(hub.workspace_edit(&host, &view, edit, remote)))
    }
}

pub(super) fn rename_target(window: WinId, host: &str, session: &str, target: workspace::Label) {
    let view = the_hub().state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get(host).and_then(|h| h.sessions.get(session)).cloned();
    match view {
        Some(view) => picker::rename(host, &view, target, None),
        None => ProviderRun::refused("The session is no longer available."),
    }
    .local(window);
}

#[cfg(test)]
pub(crate) fn transfer_fixture(test: &str) -> Option<Arc<RexHub>> {
    if !super::client_tests::isolated(test, true) {
        return None;
    }
    let root = std::path::PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap()).join("transfer-profile");
    crate::HostedRex::prepare(&root).unwrap();
    let hub = RexHub::test_offline(|_| {});
    assert!(HUB.set(hub.clone()).is_ok());
    let app =
        RexApp { keymap: KeymapEngine::new(&[], &[], &[]), keymap_version: None, ssh_agent: Default::default(), attention: Attention::offline(), renaming: None, broadcast_windows: HashSet::new() };
    assert!(APP.set(Mutex::new(app)).is_ok());
    Some(hub)
}

pub(crate) struct MovingNotes {
    held: Vec<Target>,
    control: olo_rex_client::ControlClient,
}

pub(crate) fn hold_notes(control: &olo_rex_client::ControlClient, owns: impl Fn(&BlockKey) -> bool) -> Option<MovingNotes> {
    crate::alternate::profile()?;
    HUB.get()?;
    let held = APP.get()?.lock().unwrap_or_else(|e| e.into_inner()).attention.hold(owns);
    (!held.is_empty()).then(|| MovingNotes { held, control: control.clone() })
}

impl MovingNotes {
    fn resolve(&mut self, attention: &mut Attention, moved: Option<&workspace::Transfer>) -> Option<crate::attention::MovedClick> {
        let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
        attention.resolve(&mut self.held, &self.control, &state, moved)
    }
}

impl Drop for MovingNotes {
    // On cancellation or an unverified reply, retire any orphaned alerts.
    fn drop(&mut self) {
        if !self.held.is_empty() {
            let _ = self.resolve(&mut app().attention, None);
        }
    }
}

pub(crate) fn transferred(moved: workspace::Transfer, mut held: Option<MovingNotes>) {
    let click = {
        let mut state = app();
        let click = held.as_mut().and_then(|n| n.resolve(&mut state.attention, Some(&moved)));
        moved.move_broadcast(&mut state.broadcast_windows);
        state.attention.transferred(&moved);
        click
    };
    crate::ui::preferences::transferred(&moved);
    quick_terminal::transferred(&moved);
    let windows: Vec<_> = wins().map.values().filter(|s| s.role == WinRole::Workspace).map(|s| s.handle.clone()).collect();
    for handle in windows {
        let moved = moved.clone();
        handle.update(move |window, cx| {
            window.went.transferred(&moved);
            window.moved_presentation(&moved);
            cx.invalidate();
        });
    }
    if let Some(click) = click {
        notification::activate(click.key, click.token, Some(click.owner));
    }
}

/// Capture the affected IDs before showing the alert. The worker checks
/// them again against the server's view before sending a close.
fn close(parent: olo_kit::WindowId, host: &str, session: &SessionView, scope: workspace::Close, remote: Option<&crate::hub::client::Call>, requested: bool) -> ProviderRun {
    let end_last = workspace::preferences().last_tab == crate::settings::otalk::LastTab::CloseSession;
    match workspace::Closing::capture(session, scope, end_last) {
        Ok(plan) => confirm(parent, host, session, plan, remote, requested),
        Err(why) => ProviderRun::refused(why),
    }
}

pub(super) fn close_target(window: WinId, host: &str, sid: &str, tab: Option<&str>, pane: Option<&str>) {
    close_direct(window, host, sid, |view, end_last| workspace::Closing::at(view, tab, pane, end_last));
}

pub(super) fn close_float(window: WinId, host: &str, sid: &str, layer: &str) {
    close_direct(window, host, sid, |view, end_last| workspace::Closing::floating(view, layer, end_last));
}

fn close_direct(window: WinId, host: &str, sid: &str, capture: impl FnOnce(&SessionView, bool) -> Result<workspace::Closing, String>) {
    let Some(parent) = wins().map.get(&window).map(|slot| slot.handle.id()) else { return };
    let view = the_hub().state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get(host).and_then(|h| h.sessions.get(sid).cloned());
    let Some(view) = view else {
        Feedback::start(window).problem(olo_kit::words::tr("Couldn’t close the session."), olo_kit::words::tr("The session is no longer available."));
        return;
    };
    let end_last = workspace::preferences().last_tab == crate::settings::otalk::LastTab::CloseSession;
    match capture(&view, end_last) {
        Ok(plan) => confirm(parent, host, &view, plan, None, olo_kit::agent::invoking()),
        Err(why) => ProviderRun::refused(why),
    }
    .local(window);
}

fn confirm_close(policy: crate::settings::otalk::Confirm, scope: workspace::Close, work: bool, requested: bool) -> bool {
    use crate::settings::otalk::Confirm;
    use workspace::Close;
    requested || matches!(scope, Close::OtherPanes | Close::OtherTabs) || policy == Confirm::Always || (policy == Confirm::Automatic && (work || scope == Close::Session))
}

#[test]
fn close_policy_distinguishes_running_work_from_explicit_and_bulk_requests() {
    use crate::settings::otalk::Confirm::{Always, Automatic, Never};
    use workspace::Close::{Layer, OtherPanes, OtherTabs, Pane, Session, Tab};

    for scope in [Pane, Tab, Layer, Session] {
        assert_eq!(confirm_close(Automatic, scope, false, false), scope == Session);
        assert!(confirm_close(Automatic, scope, true, false));
        for running in [false, true] {
            assert!(confirm_close(Always, scope, running, false));
            assert!(!confirm_close(Never, scope, running, false));
        }
    }
    for policy in [Always, Automatic, Never] {
        for scope in [Pane, Tab, Layer, Session, OtherPanes, OtherTabs] {
            assert!(confirm_close(policy, scope, false, true));
            assert!(confirm_close(policy, scope, true, true));
        }
        for scope in [OtherPanes, OtherTabs] {
            assert!(confirm_close(policy, scope, false, false));
            assert!(confirm_close(policy, scope, true, false));
        }
    }
}

#[test]
fn automatic_close_protects_a_report_after_the_process_exits() {
    use olo_kit::lint::drawn;
    use std::task::{Context, Waker};

    let Some(desk) = super::client_tests::Desk::open_otalk("ui::workspace_actions::automatic_close_protects_a_report_after_the_process_exits") else { return };
    let (control, _wire) = desk.hub.rt.block_on(desk.hub.test_requests_at(Some(75)));
    let key = BlockKey { host_key: "local".into(), session_id: "work".into(), block_id: "result".into() };
    let pane = Arc::new(Mutex::new(crate::hub::BlockRuntime::new(48, 12, &TerminalTheme::default())));
    {
        let mut state = desk.hub.state.lock().unwrap();
        state.hosts.get_mut("local").unwrap().control = Some(control);
        state.blocks.insert(key, pane.clone());
    }
    for report in ["working", "blocked", "done", "error"] {
        {
            let mut block = pane.lock().unwrap();
            block.ended = true;
            block.program_statuses = vec![olo_rex_client::ProgramStatusRecord { state: report.into(), ..Default::default() }];
            assert!(!block.unread);
        }
        let request = drawn(&desk.window, |cx| {
            let view = serde_json::from_value(json!({
                "session_id":"work","revision":1,"active_window_id":"done","windows":[
                    {"window_id":"done","layers":[{"layer_id":"grid","kind":"tiled","blocks":[{"block_id":"result"}]}]}
                ]
            }))
            .unwrap();
            let plan = workspace::Closing::at(&view, Some("done"), None, false).unwrap();
            confirm(cx.window_id(), "local", &view, plan, None, false)
        });
        let mut answer = Box::pin(request.finish());
        assert!(answer.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending(), "Automatic skipped {report}");
        cancel_close_tab(None);
        let error = desk.hub.rt.block_on(async { tokio::time::timeout(Duration::from_secs(3), answer).await.unwrap().unwrap_err() });
        assert_eq!(error.message, "The action was canceled.");
        assert_eq!(pane.lock().unwrap().program_statuses[0].state, report);
    }
}

#[cfg(test)]
fn cancel_close_tab(owner: Option<WindowHandle<RexWindow>>) {
    let wait = Duration::from_secs(3);
    let end = Instant::now() + wait;
    let close_owner = owner.is_some();
    loop {
        let canceled = olo_kit::ask_windows(wait, move |cx| {
            if cx.window_title().as_ref() != olo_kit::words::tr("Close Tab") {
                return None;
            }
            let protected = olo_kit::agent::tree(cx).nodes.is_empty();
            if !close_owner {
                cx.request_close();
            }
            Some(protected)
        });
        if !canceled.is_empty() {
            assert_eq!(canceled, [true]);
            if let Some(owner) = owner {
                owner.close();
            }
            break;
        }
        assert!(Instant::now() < end, "Close Tab did not appear");
        std::thread::yield_now();
    }
}

#[test]
fn a_shared_result_and_an_unavailable_time_limit_require_local_review() {
    use crate::settings::otalk;
    use olo_kit::lint::drawn;

    let Some(desk) = super::client_tests::Desk::open_otalk("ui::workspace_actions::a_shared_result_and_an_unavailable_time_limit_require_local_review") else { return };
    let key = BlockKey { host_key: "local".into(), session_id: "work".into(), block_id: "result".into() };
    let pane = Arc::new(Mutex::new(crate::hub::BlockRuntime::new(48, 12, &TerminalTheme::default())));
    pane.lock().unwrap().ended = true;
    desk.hub.state.lock().unwrap().blocks.insert(key, pane);
    for api in [19, 31, 75] {
        let policy = if api < 33 { "never" } else { "automatic" };
        otalk::update(|model| {
            model.apply("client.setting.interface.undo_close.confirm", &json!({"value":policy}))?;
            model.apply(otalk::UNDO_LIMIT, &json!({"value":37}))
        })
        .unwrap();
        let (control, mut peer) = desk.hub.rt.block_on(desk.hub.test_requests_at(Some(api)));
        let empty = {
            let mut state = desk.hub.state.lock().unwrap();
            let local = state.hosts.get_mut("local").unwrap();
            local.control = Some(control);
            local.test_close_queue()
        };
        let run = drawn(&desk.window, |cx| {
            let view = serde_json::from_value(json!({
                "session_id":"work","revision":1,"active_window_id":"done","windows":[
                    {"window_id":"done","layers":[{"layer_id":"grid","kind":"tiled","blocks":[{"block_id":"result"}]}]}
                ]
            }))
            .unwrap();
            let plan = workspace::Closing::at(&view, Some("done"), None, false).unwrap();
            confirm(cx.window_id(), "local", &view, plan, None, false)
        });
        desk.hub.rt.block_on(async {
            let replies = async {
                if api >= 33 {
                    let (call, reply) = peer.recv().await.unwrap();
                    assert_eq!(call["method"], "session.list_clients");
                    assert_eq!(call["payload"], json!({"session_id":"work"}));
                    reply.send(json!({"clients":[{"client_id":"fixture"},{"client_id":"another"}]})).unwrap();
                }
            };
            // A question opened after the server reply still belongs to
            // the initiating workspace. Closing it must cancel the request.
            let owner = (api == 75).then(|| desk.window.clone());
            let cancel = tokio::task::spawn_blocking(move || cancel_close_tab(owner));
            let (result, _, dismissed) = tokio::time::timeout(Duration::from_secs(6), async { tokio::join!(run.finish(), replies, cancel) }).await.unwrap();
            dismissed.unwrap();
            assert_eq!(result.unwrap_err().message, "The action was canceled.");
        });
        assert!(empty() && peer.try_recv().is_err());
    }
}

#[test]
fn automatic_close_protects_unread_output_after_the_program_exits() {
    use olo_kit::lint::drawn;
    use std::task::{Context, Poll, Waker};
    let Some(desk) = super::client_tests::Desk::open_otalk("ui::workspace_actions::automatic_close_protects_unread_output_after_the_program_exits") else { return };
    let key = BlockKey { host_key: "local".into(), session_id: "work".into(), block_id: "result".into() };
    let pane = Arc::new(Mutex::new(crate::hub::BlockRuntime::new(48, 12, &TerminalTheme::default())));
    desk.hub.state.lock().unwrap().blocks.insert(key, pane.clone());

    for reason in ["read", "unnamed", "marked", "output"] {
        {
            let mut block = pane.lock().unwrap();
            block.ended = reason != "unnamed";
            block.label = "  ".into();
            if reason == "output" {
                block.set_user_unread(false);
                block.marked_unread(Some(AgentActivity::Done));
            } else {
                block.set_user_unread(reason == "marked");
            }
        }
        let run = drawn(&desk.window, |cx| {
            let view = serde_json::from_value(json!({
                "session_id":"work","revision":1,"active_window_id":"done","windows":[
                    {"window_id":"done","layers":[{"layer_id":"grid","kind":"tiled","blocks":[{"block_id":"result"}]}]}
                ]
            }))
            .unwrap();
            let target = workspace::Closing::at(&view, Some("done"), None, false).unwrap();
            confirm(cx.window_id(), "local", &view, target, None, false)
        });
        // This desktop has no window worker. An immediate close reaches
        // the disconnected queue. A protected one waits for the dialog.
        let mut answer = Box::pin(run.finish());
        let ready = answer.as_mut().poll(&mut Context::from_waker(Waker::noop()));
        if reason == "read" {
            assert!(matches!(ready, Poll::Ready(Err(e)) if e.message == "The host is disconnected."));
            continue;
        }
        assert!(ready.is_pending(), "Automatic did not wait for {reason}");
        let wait = Duration::from_secs(3);
        let end = Instant::now() + wait;
        loop {
            let canceled = olo_kit::ask_windows(wait, |cx| {
                if cx.window_title().as_ref() != olo_kit::words::tr("Close Tab") {
                    return None;
                }
                let question = cx.agent_nodes().into_iter().find(|node| node.role == "Label")?.name?;
                cx.request_close();
                Some(question)
            });
            if !canceled.is_empty() {
                assert_eq!(canceled.len(), 1);
                if reason == "unnamed" {
                    assert!(canceled[0].contains(olo_kit::words::tr("Unknown program")));
                }
                break;
            }
            assert!(Instant::now() < end, "Close Tab did not appear");
            std::thread::yield_now();
        }
        let error = desk.hub.rt.block_on(async { tokio::time::timeout(wait, answer).await.unwrap().unwrap_err() });
        assert_eq!(error.message, "The action was canceled.");
        assert_eq!(pane.lock().unwrap().unread, reason != "unnamed");
    }
}

fn confirm(parent: olo_kit::WindowId, host: &str, session: &SessionView, plan: workspace::Closing, remote: Option<&crate::hub::client::Call>, requested: bool) -> ProviderRun {
    use workspace::Close;
    let prefs = workspace::preferences();
    let hub = the_hub();
    let (host_name, running, unread, attention, shell, control) = {
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(server) = state.hosts.get(host) else { return ProviderRun::refused("The host is disconnected.") };
        let mut running = Vec::new();
        let mut unread = 0u64;
        let mut attention = false;
        let mut shell = false;
        for id in &plan.panes {
            let key = BlockKey { host_key: host.to_owned(), session_id: session.session_id.clone(), block_id: id.clone() };
            if let Some(block) = state.blocks.get(&key) {
                let block = block.lock().unwrap_or_else(|e| e.into_inner());
                if !block.has_ended() {
                    let title = block.program_title();
                    let name = title.as_deref().map(str::trim).filter(|name| !name.is_empty()).unwrap_or_else(|| block.label.trim());
                    running.push(if name.is_empty() { olo_kit::words::tr("Unknown program") } else { name }.to_owned());
                    // A matching process name is a reason to explain
                    // the question. It cannot authorize a close.
                    shell |= block.process.as_ref().is_some_and(|p| {
                        matches!((&p.child, &p.foreground), (Some(child), Some(front)) if child.pid != 0 && child.pid == front.pid
                            && matches!(front.name.as_str(), "sh" | "bash" | "zsh" | "dash" | "fish" | "ksh" | "tcsh" | "nu"))
                    });
                } else if block.unread || block.explicit_unread {
                    unread += 1;
                } else if !workspace::Closing::quiet(&block) {
                    attention = true;
                }
            } else {
                running.push(olo_kit::words::tr("Unknown program").to_owned());
            }
        }
        (server.label.clone(), running, unread, attention, shell, server.close_control().cloned())
    };
    let hold = control.as_ref().map(|c| workspace::Closing::retention(prefs.undo_seconds, c));
    let seconds = hold.unwrap_or(0);
    let different = hold.is_some() && seconds != prefs.undo_seconds && crate::alternate::profile().is_some();
    let permit = crate::ui::automation::Permit::current();
    let requested = requested || remote.is_some() || permit.is_some();
    let ask = different || confirm_close(prefs.confirm, plan.scope, attention || !running.is_empty() || unread != 0, requested);
    if !ask && control.is_none() {
        return ProviderRun::failed("The host is disconnected.");
    }
    let check = control.as_ref().filter(|_| !ask && prefs.confirm == crate::settings::otalk::Confirm::Automatic);
    let submission = if ask || check.is_some() {
        let title = match plan.scope {
            Close::Session => "Close Session",
            Close::Tab => "Close Tab",
            Close::OtherTabs => "Close Other Tabs",
            Close::Pane => "Close Pane",
            Close::OtherPanes => "Close Other Panes",
            Close::Layer => "Close Floating Panes",
        };
        let short = |name: &str| style::one_line(name).chars().take(64).collect::<String>();
        let label = if session.label.is_empty() { &session.session_id } else { &session.label };
        let mut message = olo_kit::tr!("{} in “{}” on “{}”?", olo_kit::words::tr(title), short(label), short(&host_name));
        if !running.is_empty() {
            let names = running.iter().take(4).map(|p| short(p)).collect::<Vec<_>>().join(", ");
            message.push('\n');
            message.push_str(&olo_kit::tr!("Running programs ({})  {}", running.len(), names));
            if running.len() > 4 {
                message.push('…');
            }
        }
        if shell {
            message.push('\n');
            message.push_str(olo_kit::words::tr("The shell may be waiting for input or have an unfinished command."));
        }
        if attention {
            message.push('\n');
            message.push_str(olo_kit::words::tr("Review the last activity in this pane before closing."));
        }
        if unread != 0 {
            message.push('\n');
            message.push_str(&olo_kit::words::count(unread, "{n} unread", "{n} unread"));
        }
        if (different || prefs.undo_seconds == 0 || !running.is_empty() || unread != 0)
            && let Some(note) = workspace::Closing::retention_note(prefs.undo_seconds, seconds)
        {
            message.push('\n');
            message.push_str(note);
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        let show = move |message: &str, tx: tokio::sync::oneshot::Sender<Edit>, plan: workspace::Closing| -> Result<(), String> {
            let answer = std::sync::Mutex::new(Some((tx, plan)));
            let window = olo_kit::widgets::alert::open_protected_alert_over(parent, title, "warning", message, &[title, "Cancel"], move |choice| {
                if let Some((tx, plan)) = answer.lock().unwrap_or_else(|e| e.into_inner()).take()
                    && choice == Some(0)
                {
                    let _ = tx.send(Edit::Close { plan, seconds });
                }
            });
            if let Some(permit) = permit {
                permit.prompt(&window)?;
            }
            Ok(())
        };
        if let Some(control) = check {
            // Keep the host queue free while checking for another
            // client and while the person reads any resulting question.
            let sid = session.session_id.clone();
            let pending = hub.workspace_close(host, session, Some(control), Submission::Ask(rx), remote);
            let control = control.clone();
            return ProviderRun::pending(async move {
                let alone = plan.finished_alone(&control, &sid).await;
                if alone == Some(true) {
                    let _ = tx.send(Edit::QuietClose { plan, seconds });
                } else {
                    message.push('\n');
                    message.push_str(olo_kit::words::tr(if alone == Some(false) {
                        "Another client is attached to this session."
                    } else {
                        "Rex couldn’t verify the programs and clients using this session."
                    }));
                    show(&message, tx, plan)?;
                }
                pending.await
            });
        }
        if let Err(why) = show(&message, tx, plan) {
            return ProviderRun::refused(why);
        }
        Submission::Ask(rx)
    } else {
        Submission::Now(Edit::Close { plan, seconds })
    };
    ProviderRun::pending(hub.workspace_close(host, session, control.as_ref(), submission, remote))
}

#[test]
fn reactivating_the_same_terminal_preserves_only_a_deliberate_mark() {
    use crate::hub::BlockRuntime;
    use olo_kit::lint::drawn;
    let Some(desk) = super::client_tests::Desk::open_otalk("ui::workspace_actions::reactivating_the_same_terminal_preserves_only_a_deliberate_mark") else { return };
    let view = serde_json::from_value(json!({
        "session_id":"work","revision":1,"active_window_id":"report","windows":[
            {"window_id":"report","focused_block_id":"a","layers":[{"layer_id":"grid","kind":"tiled","blocks":[{"block_id":"a"},{"block_id":"b"}],
             "layout":{"split":{"split_id":"halves","direction":"horizontal","ratio":0.5,"before":{"block_id":"a"},"after":{"block_id":"b"}}}}]},
            {"window_id":"other","focused_block_id":"c","layers":[{"layer_id":"grid2","kind":"tiled","blocks":[{"block_id":"c"}],"layout":{"block_id":"c"}}]}
        ]
    }))
    .unwrap();
    let install = |id: &str| {
        let key = BlockKey { host_key: "local".into(), session_id: "work".into(), block_id: id.into() };
        let pane = Arc::new(Mutex::new(BlockRuntime::new(48, 12, &TerminalTheme::default())));
        desk.hub.state.lock().unwrap().blocks.insert(key, pane.clone());
        pane
    };
    let [a, b, c] = ["a", "b", "c"].map(install);
    {
        let mut state = desk.hub.state.lock().unwrap();
        state.host_order = vec!["local".into()];
        let local = state.hosts.get_mut("local").unwrap();
        local.session_summaries.push(olo_rex_client::SessionSummary { session_id: "work".into(), label: "Reports".into() });
        local.sessions.insert("work".into(), view);
    }
    let activate = |active| {
        drawn(&desk.window, move |cx| {
            cx.update_main_view(|v: &mut RexWindow, cx| v.window_activated(active, cx)).unwrap();
        });
        drawn(&desk.window, |_| ());
    };
    let visit = |id: &str| {
        let mut state = desk.hub.state.lock().unwrap();
        let session = state.hosts.get_mut("local").unwrap().sessions.get_mut("work").unwrap();
        session.active_window_id = Some(id.into());
        session.revision += 1;
        drop(state);
        drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.message(WinMsg::SelectSession("local".into(), "work".into()), cx)).unwrap());
        drawn(&desk.window, |_| ());
    };
    visit("report");
    activate(true);
    a.lock().unwrap().set_user_unread(true);
    activate(false);
    b.lock().unwrap().marked_unread(Some(AgentActivity::Blocked));
    c.lock().unwrap().marked_unread(None);
    activate(true);
    assert!(a.lock().unwrap().unread, "The same tab returned from the dialog");
    assert!(!b.lock().unwrap().unread, "A visible sibling became read");
    assert!(c.lock().unwrap().unread, "The background tab stayed unread");
    visit("other");
    assert!(!c.lock().unwrap().unread);
    assert!(a.lock().unwrap().unread);
    visit("report");
    assert!(!a.lock().unwrap().unread, "Revisiting the tab reads the mark");

    a.lock().unwrap().set_user_unread(true);
    activate(false);
    let new = install("a");
    new.lock().unwrap().set_user_unread(true);
    activate(true);
    assert!(!new.lock().unwrap().unread, "A replacement must have its own first visit");
}
