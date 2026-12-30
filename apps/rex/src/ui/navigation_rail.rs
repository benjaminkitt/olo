//! OTalk supplies the navigator's presentation. Host records, terminal text,
//! search terms and screen identities stay with their native lists.

use super::*;
use olo_kit::{ClickEvent, SharedString};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavigationList {
    HostTree,
    ActivityList,
}

impl NavigationList {
    fn key(self) -> &'static str {
        match self {
            Self::HostTree => "sessions",
            Self::ActivityList => "activity",
        }
    }

    fn mode(self) -> SidebarMode {
        match self {
            Self::HostTree => SidebarMode::Sessions,
            Self::ActivityList => SidebarMode::Activity,
        }
    }
}

/// Each list handles one local action. Labels never enter command dispatch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NavigationAction {
    owner: NavigationList,
    label: SharedString,
}

impl NavigationAction {
    pub fn new(label: &str, command: &str) -> Option<Self> {
        let owner = match command {
            "app.add_host" => NavigationList::HostTree,
            "activity.clear_filters" => NavigationList::ActivityList,
            _ => return None,
        };
        Some(Self { owner, label: caption(label)? })
    }
}

fn caption(label: &str) -> Option<SharedString> {
    if label.len() > 256 || label.trim().is_empty() || label.chars().any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')) {
        return None;
    }
    // The shipped captions use the desktop catalogs. Preserve any other
    // label the app supplied, including its own localized text.
    Some(match label {
        "Sessions" => "Sessions".into(),
        "Activity" => "Activity".into(),
        "Add Host…" => "Add Host…".into(),
        "Show All" => "Show All".into(),
        _ => SharedString::new(label),
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NavigationItem {
    label: SharedString,
    icon: Option<widgets::Mark>,
    list: NavigationList,
    action: Option<NavigationAction>,
    preview_rows: u8,
    minimap: bool,
}

impl NavigationItem {
    pub fn new(label: &str, key: &str, icon: &str, list: NavigationList, action: Option<NavigationAction>) -> Option<Self> {
        if key != list.key() || action.as_ref().is_some_and(|a| a.owner != list) {
            return None;
        }
        let icon = match icon {
            "" => None,
            "terminal" => Some(widgets::Mark::Terminal),
            "pulse" => Some(widgets::Mark::Pulse),
            "keyboard" => Some(widgets::Mark::Keyboard),
            "bridge" => Some(widgets::Mark::Bridge),
            "book" => Some(widgets::Mark::Book),
            "jar" => Some(widgets::Mark::Jar),
            "backup" => Some(widgets::Mark::Backup),
            _ => return None,
        };
        Some(Self { label: caption(label)?, icon, list, action, preview_rows: 0, minimap: false })
    }

    pub fn with_minimap(mut self, enabled: bool) -> Self {
        self.minimap = enabled && self.list == NavigationList::ActivityList;
        self
    }

    /// Zero leaves the list's usual tips in place.
    pub fn with_preview_rows(mut self, count: i64) -> Option<Self> {
        if !(0..=6).contains(&count) {
            return None;
        }
        self.preview_rows = count as u8;
        Some(self)
    }

    fn segment(&self, waiting: usize) -> widgets::Segment {
        let mut segment = widgets::Segment::new(self.label.clone());
        if let Some(icon) = self.icon {
            segment = segment.mark(icon);
        }
        if self.list == NavigationList::ActivityList {
            segment = segment.waiting(waiting);
        }
        segment
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Navigator {
    mode: Option<NavigationList>,
    items: [NavigationItem; 2],
    pub(super) vault: Option<vault_controls::Layout>,
}

impl Navigator {
    pub fn new(mode: &str, items: Vec<NavigationItem>) -> Option<Self> {
        let items: [NavigationItem; 2] = items.try_into().ok()?;
        if items[0].list == items[1].list {
            return None;
        }
        let mode = match mode {
            "sessions" => Some(NavigationList::HostTree),
            "activity" => Some(NavigationList::ActivityList),
            "focus" | "restore" => None,
            _ => return None,
        };
        Some(Self { mode, items, vault: None })
    }

    pub fn set_vault(&mut self, layout: vault_controls::Layout) {
        self.vault = Some(layout);
    }

    /// Focus can hide either list. Restore follows the last list the user chose.
    pub fn mode(&self) -> Option<&'static str> {
        self.mode.map(NavigationList::key)
    }

    pub fn activity_minimap(&self) -> bool {
        self.items[self.index(SidebarMode::Activity)].minimap
    }

    pub(super) fn activity_title(&self) -> SharedString {
        self.items[self.index(SidebarMode::Activity)].label.clone()
    }

    pub fn preview_rows(&self, list: NavigationList) -> usize {
        self.items[self.index(list.mode())].preview_rows.into()
    }

    fn index(&self, mode: SidebarMode) -> usize {
        usize::from(self.items[0].list.mode() != mode)
    }

    // Standalone Rex and older OTalk packages use the original two lists.
    fn native() -> &'static Self {
        static NATIVE: OnceLock<Navigator> = OnceLock::new();
        NATIVE.get_or_init(|| {
            let hosts = NavigationAction::new("Add Host…", "app.add_host");
            let clear = NavigationAction::new("Show All", "activity.clear_filters");
            Self {
                mode: None,
                vault: None,
                items: [
                    NavigationItem::new("Sessions", "sessions", "terminal", NavigationList::HostTree, hosts).unwrap(),
                    NavigationItem::new("Activity", "activity", "pulse", NavigationList::ActivityList, clear).unwrap(),
                ],
            }
        })
    }
}

/// The selected list shares the workspace's scroll handle across redraws.
pub(super) struct Rail<'a> {
    width: f32,
    header: Element,
    item: &'a NavigationItem,
    vault: bool,
}

impl<'a> Rail<'a> {
    pub(super) fn independent(navigator: &'a Navigator, width: f32, priority: bool, cx: &olo_kit::Cx<RexWindow>) -> Self {
        let item = &navigator.items[navigator.index(SidebarMode::Activity)];
        Self { width, header: activity_window::header(width, priority, cx), item, vault: false }
    }

    pub(super) fn new(model: Option<&'a Navigator>, mode: SidebarMode, width: f32, waiting: usize, cx: &olo_kit::Cx<RexWindow>) -> Self {
        let authored = model.is_some();
        let navigator = match model {
            Some(navigator) => navigator,
            None => Navigator::native(),
        };
        let selected = navigator.index(mode);
        let order = navigator.items.each_ref().map(|i| i.list);
        let segments = widgets::SegmentedControl::new("rex-side", navigator.items.iter().map(|i| i.segment(waiting)), selected).width(((width - 2.0 * m::SPACING) / 2.0).floor() * 2.0).on_choose(
            cx.listener(move |window, index: &usize, cx| {
                let Some(list) = order.get(*index) else { return };
                if authored {
                    cx.emit(list.key().to_owned());
                    return;
                }
                {
                    let mut st = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
                    st.settings.sidebar_mode = list.mode();
                    st.settings.save();
                }
                window.message(WinMsg::Redraw, cx);
            }),
        );
        let rule = canvas(|g, b| {
            let p = theme::palette();
            let (shadow, _) = bevel_colors(&p);
            style::hline_above(g, b.left(), b.right(), b.bottom(), shadow);
        })
        .paint_key(201)
        .absolute()
        .inset_0();
        // The segment labels share a baseline with the tab strip.
        let mut header = div().relative().w_full().h(px(widgets::STRIP_HEIGHT)).flex_shrink_0().pt(px(8.0)).px(px(m::SPACING)).flex().flex_row().items_start().child(rule).child(segments);
        let link = navigator.vault.as_ref().filter(|_| vault_controls::permitted());
        if link.is_some_and(|layout| !layout.link_at_bottom) {
            header = div().flex().flex_col().w_full().flex_shrink_0().child(div().flex().px(px(m::SPACING)).py(px(8.)).child(Self::vault_button(width, cx))).child(widgets::separator()).child(header);
        }
        Self { width, header, item: &navigator.items[selected], vault: link.is_some_and(|layout| layout.link_at_bottom) }
    }

    fn vault_button(width: f32, cx: &olo_kit::Cx<RexWindow>) -> Button {
        Button::new("Secrets Vault").id("nav-vault").max_width(width - 2. * m::SPACING).on_click(cx.listener(|w, _: &ClickEvent, cx| w.open_vault(cx)))
    }

    pub(super) fn list(&self) -> NavigationList {
        self.item.list
    }

    pub(super) fn clear_button(&self, cx: &olo_kit::Cx<RexWindow>) -> Option<Button> {
        let action = self.item.action.as_ref().filter(|a| a.owner == NavigationList::ActivityList)?;
        Some(Button::new(action.label.clone()).min_width(0.0).max_width(self.width - 2.0 * m::SPACING).on_click(cx.msg_with(|_: &ClickEvent| WinMsg::ClearActivityFilters)))
    }

    fn footer(&self, cx: &olo_kit::Cx<RexWindow>) -> Option<Element> {
        let action = self.item.action.as_ref().filter(|a| a.owner == NavigationList::HostTree);
        if action.is_none() && !self.vault {
            return None;
        }
        let rule = canvas(|g, b| {
            let p = theme::palette();
            style::hline(g, b.left(), b.right(), b.top(), style::shade(&p, p.panel_background, 1.25));
        })
        .paint_key(202)
        .absolute()
        .inset_0();
        Some(
            div()
                .relative()
                .w_full()
                .flex_shrink_0()
                .px(px(m::SPACING))
                .py(px(8.0))
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_x(px(m::SPACING))
                .gap_y(px(m::TIGHT))
                .child(rule)
                .children(
                    action.map(|action| Button::new(action.label.clone()).max_width(self.width - 2.0 * m::SPACING).on_click(cx.msg_with(|_: &ClickEvent| WinMsg::Command("app.add_host".into())))),
                )
                .children(self.vault.then(|| Self::vault_button(self.width, cx))),
        )
    }

    pub(super) fn render(self, filters: Option<Element>, list: Element, scroll: &olo_kit::ScrollHandle, cx: &olo_kit::Cx<RexWindow>) -> Element {
        let footer = self.footer(cx);
        let background = canvas(|g, b| {
            let p = theme::palette();
            style::fill_rect(g, b, style::c(p.panel_background));
        })
        .paint_key(2)
        .absolute()
        .inset_0();
        let edge = canvas(|g, b| {
            let p = theme::palette();
            style::vline_left_of(g, b.right(), b.top(), b.bottom(), style::shade(&p, p.panel_background, 1.3));
        })
        .paint_key(1)
        .absolute()
        .right(px(0.))
        .top(px(0.))
        .h_full()
        .w(px(2.));
        let rows = widgets::ScrollView::new(scroll).border(false).auto_hide(true).background(theme::palette().panel_background).child(list);
        div()
            .relative()
            .w(px(self.width))
            .h_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .child(background)
            .child(self.header)
            .children(filters)
            .child(div().flex_1().min_h_0().child(rows))
            .children(footer)
            .child(edge)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_kit::lint::drawn;

    fn reversed(mode: &str) -> Navigator {
        let hosts = NavigationAction::new("Add Server…", "app.add_host").unwrap();
        let clear = NavigationAction::new("Reset Filters", "activity.clear_filters").unwrap();
        let activity = NavigationItem::new("Agents", "activity", "pulse", NavigationList::ActivityList, Some(clear)).unwrap();
        let sessions = NavigationItem::new("Shells", "sessions", "terminal", NavigationList::HostTree, Some(hosts)).unwrap();
        Navigator::new(mode, vec![activity, sessions]).unwrap()
    }

    #[test]
    fn the_selected_list_survives_reordering_and_focus() {
        let model = reversed("activity");
        assert_eq!(model.mode(), Some("activity"));
        assert_eq!(model.activity_title().as_str(), "Agents");
        assert_eq!(model.index(SidebarMode::Activity), 0);
        assert_eq!(model.index(SidebarMode::Sessions), 1);
        assert_eq!(reversed("sessions").mode(), Some("sessions"));
        for mode in ["restore", "focus"] {
            assert_eq!(reversed(mode).mode(), None);
        }
        let native = Navigator::native();
        assert_eq!(native.index(SidebarMode::Sessions), 0);
        assert_eq!(native.index(SidebarMode::Activity), 1);
    }

    #[test]
    fn previews_follow_the_list_through_reordering_and_focus() {
        let mut model = reversed("focus");
        model.items[0] = model.items[0].clone().with_preview_rows(6).unwrap();
        assert_eq!(model.preview_rows(NavigationList::ActivityList), 6);
        assert_eq!(model.preview_rows(NavigationList::HostTree), 0);
        assert_eq!(Navigator::native().preview_rows(NavigationList::ActivityList), 0);
        assert!(model.items[0].clone().with_preview_rows(7).is_none());
        assert!(model.items[1].clone().with_preview_rows(-1).is_none());
    }

    #[test]
    fn only_the_list_owns_its_commands() {
        let list = NavigationList::HostTree;
        let clear = NavigationAction::new("Clear", "activity.clear_filters");
        assert!(NavigationItem::new("Hosts", "sessions", "", list, clear).is_none());
        assert!(NavigationAction::new("Open", "pane.close").is_none());
        assert!(NavigationAction::new(" \n", "app.add_host").is_none());
        assert!(NavigationItem::new("Hosts", "activity", "", list, None).is_none());
        assert!(NavigationItem::new("Hosts", "sessions", "/tmp/icon", list, None).is_none());
        assert!(NavigationItem::new(&"界".repeat(86), "sessions", "", list, None).is_none());
        let hosts = NavigationItem::new("Hosts", "sessions", "", list, None).unwrap();
        assert!(Navigator::new("sessions", vec![hosts.clone()]).is_none());
        assert!(Navigator::new("sessions", vec![hosts.clone(), hosts]).is_none());
        assert!(Navigator::new("unknown", reversed("restore").items.into()).is_none());
    }

    struct Parent(Child<RexWindow>);

    impl View for Parent {
        type Message = ();

        fn body(&mut self, _: &mut olo_kit::Cx<Self>) -> Element {
            self.0.element()
        }
    }

    #[test]
    fn the_app_receives_the_mode_and_controls_the_switch() {
        let Some(desk) = client_tests::Desk::open("ui::navigation_rail::tests::the_app_receives_the_mode_and_controls_the_switch") else { return };
        desk.hub.state.lock().unwrap().settings.sidebar_mode = SidebarMode::Sessions;
        let (tx, rx) = std::sync::mpsc::channel();
        let window = olo_kit::open_window(WindowOptions::new("Navigator", 900., 640.), move |cx| {
            let child = cx.new_view(|cx| {
                let mut view = RexWindow::new_workspace(next_win_id(), None, cx);
                view.side_pane.set_collapsed(false);
                view.presentation.navigator = Some(reversed("sessions"));
                view
            });
            cx.subscribe(&child, move |_: &mut Parent, key: &String, _| tx.send(key.clone()).unwrap());
            Parent(child)
        });
        let click = |role: &'static str, name: &'static str| {
            let center = drawn(&window, move |cx| cx.agent_nodes().into_iter().find(|n| n.role == role && n.name.as_ref().is_some_and(|s| s.as_str() == name) && n.clickable).unwrap().bounds.center());
            for down in [true, false] {
                drawn(&window, move |cx| cx.headless_button(center, MouseButton::Left, down)).recv_timeout(Duration::from_secs(5)).unwrap();
            }
        };
        let visible = |name: &'static str| drawn(&window, move |cx| cx.agent_nodes().iter().any(|n| n.name.as_ref().is_some_and(|s| s.as_str() == name)));
        assert!(visible("Add Server…"));
        click("Segment", "Agents");
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), "activity");
        assert_eq!(desk.hub.state.lock().unwrap().settings.sidebar_mode, SidebarMode::Sessions);
        assert!(visible("Add Server…"));

        // Accept the choice and filter the native list. The query stays in the field.
        window.update(|parent, cx| {
            parent.0.update(cx, |view, cx| {
                view.presentation.navigator = Some(reversed("activity"));
                view.local_action("app.view_activity", cx);
                view.activity_search_field.as_ref().unwrap().update(cx, |field, cx| field.set_text("missing", cx));
                cx.invalidate();
            });
        });
        assert!(!visible("Add Server…"));
        click("Button", "Reset Filters");
        assert!(!visible("Reset Filters"));
        assert!(rx.try_recv().is_err());
        window.close();
    }
}
