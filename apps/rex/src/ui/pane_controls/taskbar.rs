//! The app chooses the taskbar commands and corner. Only a corner
//! change goes back to the app. Layer IDs stay with the tab.

use super::*;
use crate::workspace::{self, Edit, Pin};
use olo_rex_client::{ControlClient, WindowView};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::ui) enum Corner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl Corner {
    fn parse(name: &str) -> Result<Self, String> {
        match name {
            "top_left" => Ok(Self::TopLeft),
            "top_right" => Ok(Self::TopRight),
            "bottom_left" => Ok(Self::BottomLeft),
            "bottom_right" => Ok(Self::BottomRight),
            _ => Err("Use top_left, top_right, bottom_left or bottom_right.".into()),
        }
    }

    pub(in crate::ui) fn event(self) -> &'static str {
        match self {
            Self::TopLeft => "floats:top_left",
            Self::TopRight => "floats:top_right",
            Self::BottomLeft => "floats:bottom_left",
            Self::BottomRight => "floats:bottom_right",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::TopLeft => "Top Left",
            Self::TopRight => "Top Right",
            Self::BottomLeft => "Bottom Left",
            Self::BottomRight => "Bottom Right",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Item {
    Move(Corner),
    RestoreAll,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::ui) struct Dock {
    corner: Corner,
    items: [Option<Item>; 5],
}

impl Dock {
    pub(super) fn parse(name: &str, actions: &[String]) -> Result<Option<Self>, String> {
        if actions.is_empty() && name.is_empty() {
            return Ok(None);
        }
        let corner = if name.is_empty() { Corner::BottomRight } else { Corner::parse(name)? };
        let mut items = [None; 5];
        for (i, action) in actions.iter().enumerate() {
            let item = match action.as_str() {
                "restore_all" => Item::RestoreAll,
                name => Item::Move(Corner::parse(name)?),
            };
            if items.contains(&Some(item)) {
                return Err("Use each taskbar command once.".into());
            }
            items[i] = Some(item);
        }
        Ok(Some(Self { corner, items }))
    }

    fn dropped(self, area: Bounds<Pixels>, start: Point<Pixels>, end: Point<Pixels>) -> Option<Corner> {
        if !area.contains(&end) || (f32::from(end.x - start.x).abs() < m::TIGHT && f32::from(end.y - start.y).abs() < m::TIGHT) {
            return None;
        }
        let middle = area.center();
        let to = match (end.x < middle.x, end.y < middle.y) {
            (true, true) => Corner::TopLeft,
            (false, true) => Corner::TopRight,
            (true, false) => Corner::BottomLeft,
            (false, false) => Corner::BottomRight,
        };
        (self.corner != to && self.items.contains(&Some(Item::Move(to)))).then_some(to)
    }
}

/// A menu, a chip and the focused pane's header share one target.
/// No callback looks up the tab by its position or by its label.
pub(in crate::ui) struct TabTarget {
    window: WinId,
    host: String,
    connection: ControlClient,
    tab: String,
    pin: Pin,
    pub(super) floating: bool,
    pub(super) can_minimize: bool,
    pub(super) zoomed: bool,
}

impl TabTarget {
    pub(in crate::ui) fn new(view: &PanesView, host: &str, session: &SessionView, tab: &WindowView, can_minimize: bool) -> Option<Rc<Self>> {
        let (connection, last_host, last_session, last_tab) = view.presented.as_ref()?;
        if last_host != host || last_session != &session.session_id || last_tab != &tab.window_id {
            return None;
        }
        let pin = Pin::new(session);
        let focused = pin.block.as_deref().and_then(|id| workspace::surfaces(tab).find(|s| workspace::block(s.layer, id).is_some()));
        Some(Rc::new(Self {
            window: view.win_id,
            host: host.to_owned(),
            connection: connection.clone(),
            tab: tab.window_id.clone(),
            pin,
            floating: focused.as_ref().is_some_and(|s| s.layer.layer_kind() == LayerKind::Floating),
            can_minimize,
            zoomed: focused.is_some_and(|s| s.zoomed),
        }))
    }

    pub(super) fn matches(&self, key: &BlockKey) -> bool {
        self.host == key.host_key && self.pin.session == key.session_id && self.pin.window.as_ref() == Some(&self.tab) && self.pin.block.as_ref() == Some(&key.block_id)
    }

    pub(super) fn apply(&self, edit: Edit) {
        let hub = the_hub();
        let current = {
            let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
            state.hosts.get(&self.host).and_then(|h| h.sessions.get(&self.pin.session)).cloned()
        };
        let Some(session) = current.filter(|s| self.pin.check(s).is_ok()) else {
            ProviderRun::refused("The selected tab or pane changed.").local(self.window);
            return;
        };
        ProviderRun::pending(hub.workspace_from_surface(&self.host, &self.connection, &session, edit)).local(self.window);
    }

    fn restore(&self, layers: Vec<String>) {
        self.apply(Edit::Restore { tab: self.tab.clone(), layers });
    }
}

struct Chip {
    layer: String,
    title: String,
    activity: AgentActivity,
    agent: bool,
    help: crate::agent::Help,
}

fn room(width: f32, count: usize) -> (usize, f32) {
    let available = (width - m::SPACING * 2. - crate::settings::PANE_HEADER).max(0.);
    let inset = 3. * m::TIGHT + ROW_ICON + m::SPACING;
    let visible = count.min((available / (inset + 4. * style::PLAIN_SIZE)) as usize);
    let label = available / visible.max(1) as f32 - inset;
    (visible, label.clamp(0., FLOAT_CHIP_NAME))
}

impl Dock {
    // The terminal measures the space left by the row. Moving it to the
    // opposite edge changes the grid origin without covering any cells.
    fn place(self, panes: Element, bar: Element) -> Element {
        let row = div()
            .w_full()
            .h(px(crate::settings::PANE_HEADER + 2. * m::TIGHT))
            .flex_shrink_0()
            .overflow_hidden()
            .flex()
            .flex_row()
            .items_center()
            .px(px(m::SPACING))
            .bg(style::c(theme::palette().panel_background));
        let row = if matches!(self.corner, Corner::TopRight | Corner::BottomRight) { row.justify_end() } else { row };
        let row = row.id("rex-taskbar-row").child(bar);
        let stack = div().size_full().overflow_hidden().flex().flex_col();
        let panes = panes.flex_1().min_h_0();
        if matches!(self.corner, Corner::TopLeft | Corner::TopRight) { stack.child(row).child(panes) } else { stack.child(panes).child(row) }
    }

    pub(in crate::ui) fn render(self, target: Rc<TabTarget>, tab: &WindowView, local: bool, width: f32, cx: &olo_kit::Cx<PanesView>) -> Option<Element> {
        let mut chips = Vec::new();
        for layer in &tab.layers {
            if layer.layer_kind() != LayerKind::Floating || layer.layer_state() != LayerState::Minimized {
                continue;
            }
            let title = layer.blocks.first().map(|b| {
                let key = BlockKey { host_key: target.host.clone(), session_id: target.pin.session.clone(), block_id: b.block_id.clone() };
                let (name, _, activity, runs_agent) = float_said(&key, &b.label, local);
                (name, activity, runs_agent || activity != AgentActivity::Idle, crate::hub::help_of(&key))
            });
            let (title, activity, agent, help) = title.unwrap_or_else(|| (olo_kit::words::tr("Floating Window").to_string(), AgentActivity::Idle, false, crate::agent::Help::default()));
            chips.push(Chip { layer: layer.layer_id.clone(), title, activity, agent, help });
        }
        if chips.is_empty() {
            return None;
        }

        let (visible, limit) = room(width, chips.len());
        let mut bar = div().id("rex-float-tray").flex_shrink_0().occlude().flex().flex_row().gap(px(m::TIGHT));
        for (i, chip) in chips.iter().take(visible).enumerate() {
            let current = target.clone();
            let layer = chip.layer.clone();
            let label = format!("{}  {}", i + 1, chip.title);
            bar = bar.child(float_chip(format!("rex-float-restore-{layer}"), label, chip.activity, chip.agent, chip.help.clone(), limit, move || current.restore(vec![layer.clone()])));
        }

        let choose = Rc::new(cx.listener(|_: &mut PanesView, corner: &Corner, cx| cx.emit(*corner)));
        let drag = choose.clone();
        let n = crate::settings::PANE_HEADER;
        let button = widgets::control("rex-float-options", n, n, |g, bounds, state| {
            widgets::button_face(g, bounds, state);
            let ink = style::c(theme::palette().control_text);
            style::label_fit(g, bounds.center().x, bounds.center().y, style::Align::Center, "…".to_owned(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), ink, bounds.size.width);
        })
        .look("rex-floating")
        .focusable()
        .agent_value("Button", "Restore Windows", olo_kit::words::tr(self.corner.label()).to_string())
        .tip("Restore Windows")
        .on_click(move |_, cx| {
            let mut menu = Menu::new("Restore Windows");
            for item in self.items.into_iter().flatten() {
                menu = match item {
                    Item::Move(corner) => menu.item(corner.label(), corner.event()).checked(corner == self.corner),
                    Item::RestoreAll => menu.item("Show All", "restore_all").separator(),
                };
            }
            let mut layers = Vec::with_capacity(chips.len());
            menu = menu.separator();
            for (i, chip) in chips.iter().enumerate() {
                menu = menu.item(format!("{}  {}", i + 1, chip.title), format!("restore-{i}"));
                layers.push(chip.layer.clone());
            }
            let select = choose.clone();
            let target = target.clone();
            let bounds = cx.listener_bounds();
            menu::popup(cx, menu, bounds, olo_kit::Corner::BottomLeft, move |command, cx| {
                if let Some(index) = command.strip_prefix("restore-").and_then(|s| s.parse::<usize>().ok()) {
                    if let Some(layer) = layers.get(index) {
                        target.restore(vec![layer.clone()]);
                    }
                    return;
                }
                for item in self.items.into_iter().flatten() {
                    match item {
                        Item::Move(corner) if command == corner.event() => select(&corner, cx),
                        Item::RestoreAll if command == "restore_all" => target.restore(layers.clone()),
                        _ => {}
                    }
                }
            });
        });
        let bar = bar
            .child(button)
            .on_mouse_down(MouseButton::Left, move |event, cx| {
                cx.window_state::<GridBounds>().start = Some(event.position);
                cx.stop_propagation();
            })
            .on_mouse_up(MouseButton::Left, move |_, cx| cx.window_state::<GridBounds>().start = None)
            .on_mouse_up_out(MouseButton::Left, move |event, cx| {
                let area = cx.window_state::<GridBounds>();
                if let Some(start) = area.start.take()
                    && let Some(to) = self.dropped(area.frame, start, event.position)
                {
                    drag(&to, cx);
                }
            });
        Some(bar)
    }
}

#[derive(Default)]
pub(in crate::ui) struct GridBounds {
    frame: Bounds<Pixels>,
    start: Option<Point<Pixels>>,
}

impl GridBounds {
    // A view keeps its root bounds across body changes. Give the dock
    // its own child so it receives the first frame even when the tab
    // itself hasn't moved. The pane measures afresh on restore, too.
    pub(in crate::ui) fn layout(dock: Dock, panes: Element, bar: Option<Element>) -> Element {
        let content = match bar {
            Some(bar) => dock.place(panes, bar).id("rex-taskbar-grid").on_bounds_changed(|b, cx| cx.window_state::<Self>().update(*b)),
            None => panes,
        };
        div().size_full().child(content)
    }

    fn update(&mut self, frame: Bounds<Pixels>) {
        if self.frame != frame {
            self.start = None;
            self.frame = frame;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dock(corner: &str, items: &[&str]) -> Result<Option<Dock>, String> {
        Dock::parse(corner, &items.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn the_taskbar_accepts_only_known_positions_and_a_single_show_all() {
        assert_eq!(dock("", &[]), Ok(None));
        assert!(dock("top", &[]).is_err());
        assert!(dock("", &["pane.close"]).is_err());
        assert!(dock("", &["restore_all", "restore_all"]).is_err());
        assert!(dock("", &["top_left", "top_left"]).is_err());
        let bar = dock("", &["restore_all", "bottom_left"]).unwrap().unwrap();
        assert_eq!(bar.corner, Corner::BottomRight);
        assert_eq!(bar.items[0], Some(Item::RestoreAll));
        assert_eq!(bar.items[1], Some(Item::Move(Corner::BottomLeft)));
    }

    #[test]
    fn a_drop_uses_the_terminal_rectangle_and_only_offered_corners() {
        let area = Bounds::new(point(px(220.), px(90.)), olo_kit::Size::new(px(600.), px(400.)));
        let start = point(px(788.), px(473.));
        let dock = dock("bottom_right", &["top_left", "top_right", "bottom_right"]).unwrap().unwrap();
        let drop = |x, y| dock.dropped(area, start, point(px(x), px(y)));
        assert_eq!(drop(492., 267.), Some(Corner::TopLeft));
        assert_eq!(drop(568., 267.), Some(Corner::TopRight));
        assert_eq!(drop(240., 464.), None);
        assert_eq!(drop(180., 152.), None);
        assert_eq!(drop(788., 473.), None);
    }

    #[test]
    fn moving_the_taskbar_leaves_both_panes_clear_in_every_corner() {
        if !crate::ui::client_tests::isolated("ui::pane_controls::taskbar::tests::moving_the_taskbar_leaves_both_panes_clear_in_every_corner", false) {
            return;
        }
        struct Tab(Dock, bool);

        impl View for Tab {
            type Message = ();
            fn body(&mut self, _: &mut olo_kit::Cx<Self>) -> Element {
                let pane = |name: &'static str| div().h_full().flex_1().agent("Terminal", name);
                let panes = div().relative().size_full().overflow_hidden().flex().flex_row().child(pane("Left")).child(pane("Right"));
                let panes = panes.on_bounds_changed(|b, cx| *cx.window_state::<Bounds<Pixels>>() = *b);
                let bar = self.1.then(|| div().w(px(140.)).h(px(crate::settings::PANE_HEADER)).agent("Button", "Restore"));
                GridBounds::layout(self.0, panes, bar)
            }
        }

        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(WindowOptions::new("Taskbar", 346., 235.), |_| Tab(dock("", &["restore_all"]).unwrap().unwrap(), false));
        let grid = || olo_kit::lint::drawn(&window, |cx| *cx.window_state::<Bounds<Pixels>>());
        let full = grid();
        assert!(!full.is_empty());
        for corner in [Corner::TopLeft, Corner::BottomRight, Corner::TopRight, Corner::BottomLeft] {
            window.update(move |tab, cx| {
                tab.0.corner = corner;
                tab.1 = true;
                cx.invalidate();
            });
            let nodes = olo_kit::lint::drawn(&window, move |cx| {
                assert_eq!(cx.window_state::<GridBounds>().frame, full, "drag target after the first minimize");
                cx.agent_nodes()
            });
            let bounds = |name: &str| nodes.iter().find(|n| n.name.as_ref().is_some_and(|s| s.as_ref() == name)).unwrap().bounds;
            let (left, right, tray) = (bounds("Left"), bounds("Right"), bounds("Restore"));
            assert_eq!(grid().size.height, left.size.height);
            assert!(left.size.width > px(0.) && left.right() == right.left() && right.size.width > px(0.));
            for pane in [left, right] {
                assert!(pane.size.height > px(150.));
                if matches!(corner, Corner::TopLeft | Corner::TopRight) {
                    assert_eq!(tray.bottom() + px(m::TIGHT), pane.top());
                } else {
                    assert_eq!(pane.bottom() + px(m::TIGHT), tray.top());
                }
            }
            let gap = if matches!(corner, Corner::TopLeft | Corner::BottomLeft) { tray.left() - left.left() } else { right.right() - tray.right() };
            assert_eq!(gap, px(m::SPACING));
        }
        window.update(|tab, cx| {
            tab.1 = false;
            cx.invalidate();
        });
        assert_eq!(grid(), full, "the restored pane must use the full tab");
        window.close();
    }

    #[test]
    fn a_drag_started_on_the_old_split_cannot_move_the_resized_taskbar() {
        let frame = Bounds::new(point(px(120.), px(30.)), olo_kit::Size::new(px(600.), px(400.)));
        let mut grid = GridBounds { frame, start: Some(frame.center()) };
        grid.update(frame);
        assert_eq!(grid.start, Some(frame.center()));
        grid.update(Bounds::new(frame.origin, olo_kit::Size::new(px(346.), px(400.))));
        assert!(grid.start.is_none());
    }

    #[test]
    fn a_minimized_program_can_change_identity_without_changing_its_title() {
        if !crate::ui::client_tests::isolated("ui::pane_controls::taskbar::tests::a_minimized_program_can_change_identity_without_changing_its_title", false) {
            return;
        }

        struct Label(bool, AgentActivity);
        impl View for Label {
            type Message = ();
            fn body(&mut self, _: &mut olo_kit::Cx<Self>) -> Element {
                div().size_full().child(float_chip("tray".into(), "1 Cargo".into(), self.1, self.0, crate::agent::Help::default(), FLOAT_CHIP_NAME, || {}))
            }
        }

        let _lint = olo_kit::lint::Lint::new();
        let w = olo_kit::open_window(WindowOptions::new("Taskbar", 346., 235.), |_| Label(false, AgentActivity::Idle));
        let show = |agent, state| {
            w.update(move |label, cx| {
                *label = Label(agent, state);
                cx.invalidate();
            });
            olo_kit::lint::drawn(&w, |cx| {
                let restore = cx.agent_nodes().into_iter().find(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_ref() == "Restore 1 Cargo")).unwrap();
                (restore.bounds, restore.value.map(|v| v.to_string()))
            })
        };
        let shell = show(false, AgentActivity::Idle);
        assert!(shell.1.is_none());
        for (activity, words) in [
            (AgentActivity::Idle, "An agent is at rest here"),
            (AgentActivity::Working, "An agent is working here"),
            (AgentActivity::Blocked, "An agent is waiting for you here"),
            (AgentActivity::Error, "An agent stopped on an error here"),
            (AgentActivity::Done, "An agent has finished here"),
            (AgentActivity::Idle, "An agent is at rest here"),
        ] {
            assert_eq!(show(true, activity), (shell.0, Some(olo_kit::words::tr(words).to_string())));
        }
        assert_eq!(show(false, AgentActivity::Idle), shell);
        w.close();
    }

    #[test]
    fn long_titles_fit_and_the_overflow_menu_survives_a_narrow_grid() {
        assert_eq!(room(82., 20).0, 0);
        for width in [128., 330., 520., 1150.] {
            let (visible, label) = room(width, 25);
            let span = visible as f32 * (3. * m::TIGHT + ROW_ICON + m::SPACING + label);
            assert!(span + 2. * m::SPACING + crate::settings::PANE_HEADER <= width + 0.01);
            assert!(label <= FLOAT_CHIP_NAME);
        }
    }
}
