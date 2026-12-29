//! Bind live terminal surfaces to the controls described by the app.
//! Only navigation and available operations cross back into the VM.

use super::*;

#[derive(Default)]
pub(super) struct Presentation {
    pub navigator: Option<navigation_rail::Navigator>,
    pub panes: WorkspaceArea,
    pub status_parts: Option<status_parts::StatusParts>,
    pub compact_terminal: bool,
    pub inline_notice: bool,
    pub menus: Arc<[menu_provider::WorkspaceMenu]>,
    pub visits: HostVisits,
    pub last_host_tools: host_tools::Reported,
    pub quick_layout: quick_terminal::layout::Watch,
    pub toolbar_hover: bool,
    pub toolbar_reveal: u64,
    pub toolbar_visible: bool,
    pub pinned: Option<PinnedWorkspace>,
    pub groups: workspace_actions::Groups,
    pub last: Option<workspace_actions::LastTab>,
    pub hovered: bool,
    pub ghost: bool,
    pub waiting_for_tab: bool,
    pub presented_on: Option<olo_rex_client::ControlClient>,
    pub last_navigation: Option<&'static str>,
    pub(super) guide: onboarding::Guide,
    pub waiting: Option<(&'static str, tokio::sync::oneshot::Sender<()>)>,
}

pub(super) type DrawPane = fn(&str, (f32, f32), &mut WindowCx) -> Option<Element>;

/// A session name or ID can be reused by a replacement server. Keep these
/// visits in the workspace that saw them and on that connection only.
#[derive(Default)]
pub(super) struct HostVisits(Vec<(String, u64, u64, String)>);

impl HostVisits {
    pub(super) fn remember(&mut self, host: &crate::hub::HostRuntime, session: &str) {
        if self.0.last().is_some_and(|(key, generation, connection, last)| key == &host.key && *generation == host.host_instance_id && *connection == host.control_generation() && last == session) {
            return;
        }
        self.0.retain(|(key, ..)| key != &host.key);
        if self.0.len() == 64 {
            self.0.remove(0);
        }
        self.0.push((host.key.clone(), host.host_instance_id, host.control_generation(), session.to_owned()));
    }

    pub(super) fn returning(&self, host: &crate::hub::HostRuntime) -> Option<String> {
        if host.conn_state != HostConnState::Connected {
            return None;
        }
        let selected =
            self.0.iter().find_map(|(key, generation, connection, id)| (key == &host.key && *generation == host.host_instance_id && *connection == host.control_generation()).then_some(id.as_str()));
        let index = selected_session_index(&host.session_summaries, selected, 0)?;
        Some(host.session_summaries[index].session_id.clone())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TerminalSheet {
    Appearance,
    QuickApply,
    QuickShortcut,
    Palette,
    Permissions,
    Shortcuts,
    Agents,
    Migration,
    MigrationAgent,
    MigrationReload,
    MigrationReturn,
    MigrationDismiss,
    Devices,
    Host(&'static str, &'static str),
}

impl TerminalSheet {
    pub fn named(name: &str) -> Option<Self> {
        Some(match name {
            "appearance" => Self::Appearance,
            "quick-apply" => Self::QuickApply,
            "quick-shortcut" => Self::QuickShortcut,
            "palette" => Self::Palette,
            "permissions" => Self::Permissions,
            "shortcuts" => Self::Shortcuts,
            "agents" => Self::Agents,
            "migration" => Self::Migration,
            "migration-agent" => Self::MigrationAgent,
            "migration-reload" => Self::MigrationReload,
            "migration-return" => Self::MigrationReturn,
            "migration-dismiss" => Self::MigrationDismiss,
            "devices" => Self::Devices,
            _ => return host_tools::named(name).map(|(id, title)| Self::Host(id, title)),
        })
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Host(_, title) => title,
            Self::Appearance => "Appearance…",
            Self::QuickApply => "Apply",
            Self::QuickShortcut => "Keyboard Shortcuts…",
            Self::Palette => "Command Palette…",
            Self::Permissions => "Host Permissions…",
            Self::Shortcuts => "Shortcuts…",
            Self::Agents => "Set Up Coding Agents…",
            Self::Migration => "Import Settings…",
            Self::MigrationAgent => "Ask an Agent…",
            Self::MigrationReload => "Reload Settings",
            Self::MigrationReturn => "Return to Setup",
            Self::MigrationDismiss => "Dismiss",
            Self::Devices => "Pair a Device…",
        }
    }
}

pub struct TerminalLayout {
    pub resume: String,
    pub navigator: Option<navigation_rail::Navigator>,
    pub panes: WorkspaceArea,
    pub status: Option<status_parts::StatusParts>,
    pub menus: Vec<menu_provider::WorkspaceMenu>,
}

pub struct TerminalSurface(Child<RexWindow>);

impl TerminalSurface {
    pub fn new(cx: &mut WindowCx, saved: Option<&str>, request: Option<crate::NewWorkspace>) -> Self {
        let id = next_win_id();
        let (restored, opened) = match request {
            Some(request) => (request.state, request.opened),
            None => (saved.and_then(|s| serde_json::from_str(s).ok()), None),
        };
        let child = cx.new_view(move |cx| {
            let workspace = RexWindow::new_workspace(id, restored, cx);
            let selection = WorkspaceSelection { pinned: workspace.presentation.pinned.clone(), ..Default::default() };
            wins().map.insert(id, WinSlot { role: WinRole::Workspace, handle: cx.view_handle(), selection });
            workspace
        });
        let active = cx.is_window_active();
        child.update(cx, |p, cx| {
            p.mount_presentation(cx);
            p.window_activated(active, cx);
        });
        if let Some(sender) = opened {
            cx.on_next_frame(move |_| {
                if wins().map.contains_key(&id) {
                    let _ = sender.send(id.0);
                }
            });
        }
        Self(child)
    }

    pub fn subscribe<V: View>(&self, cx: &mut olo_kit::Cx<V>, change: impl Fn(&mut V, &String, &mut olo_kit::Cx<V>) + 'static) {
        cx.subscribe(&self.0, change);
    }

    pub fn element(&self) -> Element {
        self.0.element()
    }

    /// A dismissed OTalk editor may have left the frame holding the keyboard.
    /// Let Find, prompts and other focused controls keep it.
    pub fn resume_if_unfocused(&self, cx: &mut WindowCx) {
        let workspace = self.0.read(cx);
        if workspace.terminals_shown.get() && can_focus_otalk(workspace.overlay.is_some(), workspace.find_open, workspace.pending_focus.as_ref()) {
            self.0.focus_if_none(cx);
        }
    }

    /// Draw the current OTalk panel in its provider's pane. The callback
    /// receives the public slot name and available space, never a block.
    pub fn pane_content(&self, slot: &str, draw: fn(&str, (f32, f32), &mut WindowCx) -> Option<Element>, cx: &mut WindowCx) {
        self.0.update(cx, |p, cx| {
            let Some(view) = &p.panes_view else { return };
            let content = p.presentation.guide.content(slot, draw);
            if content.is_some() || view.read(cx).content.is_some() {
                view.update(cx, |panes, cx| {
                    panes.content = content;
                    cx.invalidate();
                });
            }
        });
    }

    pub fn menus(&self, cx: &mut WindowCx) -> Vec<Menu> {
        self.0.update(cx, |p, _| p.build_menu_bar())
    }

    pub fn configure(&self, navigation: &str, setup: &str, layout: TerminalLayout, cx: &mut WindowCx) {
        self.0.update(cx, |p, cx| {
            if crate::alternate::profile().is_some() {
                p.presentation.guide.remember(&layout.resume);
                let current = p.presentation.guide.accepts(p);
                p.presentation.guide.frame(setup, current, cx);
            }
            if p.presentation.waiting.as_ref().is_some_and(|(step, _)| *step == setup)
                && let Some((_, sender)) = p.presentation.waiting.take()
            {
                cx.on_next_frame(move |_| {
                    let _ = sender.send(());
                });
            }
            let TerminalLayout { navigator, panes, status, menus, .. } = layout;
            let navigation = if navigation == "focus" || navigator.is_none() { "focus" } else { navigator.as_ref().and_then(|n| n.mode()).unwrap_or(navigation) };
            if p.presentation.navigator != navigator || p.presentation.panes != panes || p.presentation.status_parts != status || p.presentation.menus.as_ref() != menus.as_slice() {
                if p.presentation.navigator != navigator {
                    activity_window::configure(p.id, navigator.as_ref());
                }
                p.presentation.navigator = navigator;
                p.presentation.panes = panes;
                p.presentation.status_parts = status;
                p.presentation.menus = menus.into();
                cx.invalidate();
            }
            if p.presentation.pinned.is_some() || p.presentation.last_navigation == Some(navigation) {
                return;
            }
            // A click can change the sidebar between a worker request and
            // its reply. Let the next draw report that choice first.
            if p.presentation.last_navigation.is_some_and(|mode| mode != p.navigation_mode()) {
                return;
            }
            let applied = match navigation {
                "focus" => {
                    p.side_pane.set_collapsed(true);
                    p.side_pane.show_rest();
                    p.focus.focus(cx);
                    cx.invalidate();
                    "focus"
                }
                "sessions" => {
                    p.local_action("app.view_sessions", cx);
                    "sessions"
                }
                "activity" => {
                    p.local_action("app.view_activity", cx);
                    "activity"
                }
                _ => return,
            };
            // A wide window already shows the requested list beside the
            // terminal. Keep the terminal in front if the window narrows.
            if matches!(p.side_pane.panes(f32::from(cx.viewport_size().width), 460.), SidePanes::Both(_)) {
                p.side_pane.show_rest();
            }
            // Report the opening state once. After that, a VM reply can
            // trail a second sidebar toggle. Sending each reply back as
            // fresh input would keep the two views alternating.
            if p.presentation.last_navigation.is_some() {
                p.presentation.last_navigation = Some(applied);
            }
        })
    }

    /// Complete a page request only when its tool appears in the accepted view.
    pub fn confirm_tools(&self, visible: impl FnOnce(&str) -> bool, cx: &mut WindowCx) {
        if let Some(sheet) = self.0.read(cx).window_requests.pending_sheet()
            && visible(sheet)
        {
            self.0.update(cx, |p, cx| p.page_presented(cx));
        }
    }

    pub fn open_sheet(&self, sheet: TerminalSheet, cx: &mut WindowCx) {
        self.open_tool(sheet, "", cx);
    }

    /// A click on the current workspace tool. Only Quick Terminal accepts
    /// a payload, limited to its display and appearance choices.
    pub fn open_tool(&self, sheet: TerminalSheet, data: &str, cx: &mut WindowCx) {
        self.0.update(cx, |p, cx| {
            let result = match sheet {
                TerminalSheet::Host(id, _) => return p.open_host_tool(id, cx),
                TerminalSheet::QuickShortcut => {
                    if data.is_empty() && crate::alternate::desktop_profile() {
                        windows::blocking(|| {
                            windows::preferences("keyboard", Some("Shortcuts".into()))?;
                            Ok(Value::Null)
                        })
                        .local(p.id);
                    }
                    return;
                }
                TerminalSheet::QuickApply => quick_terminal::layout::submit(p.id, data),
                TerminalSheet::Appearance => preferences::open(Some("client.setting.interface.appearance.style")),
                TerminalSheet::Palette => return p.execute_action("client.palette.toggle", None, cx),
                TerminalSheet::Permissions => return p.execute_action("host.permissions", None, cx),
                TerminalSheet::Shortcuts => return p.execute_action("client.shortcuts.edit", None, cx),
                TerminalSheet::Agents => migration::agents(),
                TerminalSheet::Migration => migration::open(),
                TerminalSheet::MigrationAgent => crate::otalk::migration::assist(p.id, p.focused_block_key()),
                TerminalSheet::MigrationReload => migration_review::reload(p, cx),
                TerminalSheet::MigrationReturn => migration_review::return_to_setup(p, cx),
                TerminalSheet::MigrationDismiss => return migration_review::clear(p, cx),
                TerminalSheet::Devices => return p.execute_action("client.pair_device", None, cx),
            };
            if let Err(error) = result {
                Feedback::start(p.id).problem(sheet.title(), error);
            }
        });
    }

    pub fn command(&self, cmd: &str, cx: &mut WindowCx) -> bool {
        self.0.update(cx, |p, cx| p.command(cmd, cx))
    }

    pub fn active(&self, active: bool, cx: &mut WindowCx) {
        self.0.update(cx, |p, cx| p.window_activated(active, cx));
    }

    pub fn close(&self, cx: &mut WindowCx) {
        self.0.update(cx, |p, cx| p.window_closing(cx));
    }

    pub fn drop_over(&self, offer: Option<&DropOffer>, at: Point<Pixels>, cx: &mut WindowCx) -> Option<DropAccept> {
        self.0.update(cx, |p, cx| p.drop_over(offer, at, cx))
    }

    pub fn dropped(&self, files: Dropped, cx: &mut WindowCx) {
        self.0.update(cx, |p, cx| p.dropped(files, cx));
    }

    pub fn snapshot(&self, cx: &WindowCx) -> Option<String> {
        self.0.read(cx).workspace_state(cx)
    }

    pub fn prepare_upgrade(&self, cx: &mut WindowCx) {
        self.0.update(cx, |p, cx| p.release_screen(cx));
    }
}

impl RexWindow {
    fn navigation_mode(&self) -> &'static str {
        if self.side_pane.collapsed() {
            "focus"
        } else if the_hub().state.lock().unwrap_or_else(|e| e.into_inner()).settings.sidebar_mode == SidebarMode::Sessions {
            "sessions"
        } else {
            "activity"
        }
    }

    pub(super) fn report_navigation(&mut self, cx: &mut olo_kit::Cx<Self>) {
        self.presentation.guide.report_samples(cx);
        self.report_host_tools(cx);
        self.presentation.quick_layout.report(self.presentation.pinned.as_ref().is_some_and(PinnedWorkspace::quick), cx);
        let mode = self.navigation_mode();
        if self.presentation.last_navigation.replace(mode) != Some(mode) {
            cx.emit(mode.to_owned());
        }
    }
}

impl RexWindow {
    pub(super) fn reveal_toolbar(&mut self, cx: &mut olo_kit::Cx<Self>) -> ProviderRun {
        if self.presentation.pinned.is_some() || !self.presentation.panes.has_tabs() || self.active_session.is_none() {
            return ProviderRun::refused("Open a session with a tab bar first.");
        }
        self.presentation.toolbar_reveal = self.presentation.toolbar_reveal.wrapping_add(1);
        self.presentation.toolbar_visible = true;
        let generation = self.presentation.toolbar_reveal;
        cx.after_do(Duration::from_secs(3), move |v, cx| {
            if v.presentation.toolbar_reveal == generation {
                v.presentation.toolbar_visible = false;
                cx.invalidate();
            }
        });
        cx.invalidate();
        ProviderRun::done(Value::Null)
    }

    // A transient strip floats over the terminal. Moving the pointer
    // across the edge never sends a resize to a remote process.
    pub(super) fn transient_strip(&self, strip: Element, side: bool, hover: bool, shown: bool, cx: &olo_kit::Cx<Self>) -> Element {
        let mut region = div().absolute().hover_key("rex-transient-tabs").on_hover(cx.listener(move |v: &mut Self, inside: &bool, cx| {
            if v.presentation.toolbar_hover != *inside {
                v.presentation.toolbar_hover = *inside;
                if hover || shown {
                    cx.invalidate();
                }
            }
        }));
        let below = !side && self.presentation.panes.bottom_tabs(&crate::settings::otalk::current());
        region = if below { region.bottom(px(0.)) } else { region.top(px(0.)) };
        if side {
            region = region.h_full().w(px(if shown { widgets::STRIP_SIDE_WIDTH } else { m::TIGHT }));
            region = if self.presentation.panes.right_tabs(&crate::settings::otalk::current()) { region.right(px(0.)) } else { region.left(px(0.)) };
        } else {
            region = region.left(px(0.)).w_full().h(px(if shown { widgets::STRIP_HEIGHT } else { m::TIGHT }));
        }
        if shown { region.occlude().child(strip) } else { region }
    }
}

#[cfg(test)]
mod navigation_tests {
    use super::*;
    use navigation_rail::{NavigationItem, NavigationList, Navigator};
    use olo_kit::lint::drawn;

    #[test]
    fn switching_hosts_remembers_only_the_surviving_session_on_that_connection() {
        let mut visits = HostVisits::default();
        let mut studio = crate::hub::HostRuntime::test_connected("studio", Default::default());
        let mut office = crate::hub::HostRuntime::test_connected("office", Default::default());
        let rows = ["alpha", "beta", "gamma"].map(|id| olo_rex_client::SessionSummary { session_id: id.into(), label: "Work".into() });
        studio.session_summaries = rows.to_vec();
        office.session_summaries = rows.to_vec();
        visits.remember(&studio, "gamma");
        visits.remember(&office, "beta");
        assert_eq!(visits.returning(&studio).as_deref(), Some("gamma"));
        assert_eq!(visits.returning(&office).as_deref(), Some("beta"));
        assert_eq!(HostVisits::default().returning(&office).as_deref(), Some("alpha"));
        studio.session_summaries.pop();
        assert_eq!(visits.returning(&studio).as_deref(), Some("alpha"));
        studio.session_summaries = rows.to_vec();
        studio.host_instance_id += 1;
        assert_eq!(visits.returning(&studio).as_deref(), Some("alpha"));
        office.screens_conn_id += 1;
        assert_eq!(visits.returning(&office).as_deref(), Some("alpha"));
        office.conn_state = HostConnState::Disconnected;
        assert!(visits.returning(&office).is_none());
    }

    struct Host {
        surface: TerminalSurface,
        requests: Vec<String>,
    }

    impl View for Host {
        type Message = ();

        fn body(&mut self, _: &mut olo_kit::Cx<Self>) -> Element {
            self.surface.element()
        }
    }

    fn layout(mode: &str) -> TerminalLayout {
        let sessions = NavigationItem::new("Sessions", "sessions", "", NavigationList::HostTree, None).unwrap();
        let activity = NavigationItem::new("Activity", "activity", "", NavigationList::ActivityList, None).unwrap();
        TerminalLayout { resume: String::new(), navigator: Some(Navigator::new(mode, vec![sessions, activity]).unwrap()), panes: WorkspaceArea::default(), status: None, menus: vec![] }
    }

    #[test]
    fn delayed_sidebar_replies_do_not_restart_the_navigation_cycle() {
        let Some(desk) = client_tests::Desk::open("ui::embedded::navigation_tests::delayed_sidebar_replies_do_not_restart_the_navigation_cycle") else { return };
        desk.hub.state.lock().unwrap().settings.sidebar_mode = SidebarMode::Sessions;
        let host = olo_kit::open_window(WindowOptions::new("Sidebar", 900., 600.), |cx| {
            let surface = TerminalSurface::new(cx, None, None);
            surface.subscribe(cx, |host: &mut Host, event, _| {
                if matches!(event.as_str(), "sessions" | "activity" | "focus") {
                    host.requests.push(event.clone());
                }
            });
            Host { surface, requests: Vec::new() }
        });
        let drain = || drawn(&host, |cx| cx.update_main_view(|view: &mut Host, _| std::mem::take(&mut view.requests)).unwrap());
        host.update(|app, cx| {
            app.surface.configure("sessions", "", layout("sessions"), cx);
            app.surface.0.update(cx, |v, cx| v.report_navigation(cx));
        });
        assert_eq!(drain(), ["sessions"]);

        // Two user changes can reach the worker before the first reply.
        host.update(|app, cx| {
            app.surface.0.update(cx, |v, cx| {
                v.side_pane.set_collapsed(true);
                v.report_navigation(cx);
                v.side_pane.set_collapsed(false);
                v.report_navigation(cx);
            });
        });
        let pending = drain();
        assert_eq!(pending, ["focus", "sessions"]);
        for mode in pending {
            host.update(move |app, cx| {
                app.surface.configure(&mode, "", layout(&mode), cx);
                app.surface.0.update(cx, |v, cx| {
                    assert_eq!(v.side_pane.collapsed(), mode == "focus");
                    if mode == "sessions" {
                        // After both replies, narrowing the workspace keeps the terminal.
                        assert!(matches!(v.side_pane.panes(900., 460.), SidePanes::Both(_)));
                        assert!(v.shows_terminals(346.));
                        v.side_pane.toggle();
                        assert!(!v.shows_terminals(346.));
                        v.side_pane.toggle();
                        assert!(v.shows_terminals(346.));
                        assert!(matches!(v.side_pane.panes(900., 460.), SidePanes::Both(_)));
                    }
                    v.report_navigation(cx);
                });
            });
        }
        assert_eq!(drain(), Vec::<String>::new());

        // A third choice reached the window before the worker's older
        // reply and has yet to be reported. Keep that choice intact.
        host.update(|app, cx| {
            app.surface.0.update(cx, |v, cx| v.local_action("app.view_activity", cx));
            app.surface.configure("focus", "", layout("focus"), cx);
            app.surface.0.update(cx, |v, cx| {
                assert_eq!(v.navigation_mode(), "activity");
                v.report_navigation(cx);
                v.report_navigation(cx);
            });
        });
        assert_eq!(drain(), ["activity"]);
        host.close();
    }
}
