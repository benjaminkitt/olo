//! The app chooses the order and controls. Rex fills them from the
//! current session and keeps every block ID and callback on this side.

use super::*;
use crate::settings::otalk::SettingsModel;
use olo_rex_client::SessionView;
use olo_rex_term::settings::MotionStyle;

mod taskbar;
pub(super) use taskbar::{Corner, Dock, GridBounds, TabTarget};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaneControl {
    TabStrip { new_tab: bool, child_tabs: bool, icons: bool, orientation: String },
    Breadcrumbs,
    FindBar,
    PaneGrid { actions: Vec<String>, empty: String, corner: String, taskbar: Vec<String> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
    Tabs,
    Breadcrumbs,
    Find,
    Panes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Orientation {
    Preference,
    Above,
    Below,
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Tabs {
    new_tab: bool,
    child_tabs: bool,
    icons: bool,
    orientation: Orientation,
}

impl Tabs {
    fn icon_limit(self, requested: usize) -> usize {
        match self.orientation {
            Orientation::Left | Orientation::Right => requested.min(3),
            _ => requested.min(5),
        }
    }
}

pub(super) fn tab_preview_counts(requested: usize) -> [usize; 2] {
    [Orientation::Above, Orientation::Left].map(|orientation| Tabs { orientation, ..Tabs::default() }.icon_limit(requested))
}

impl Default for Tabs {
    fn default() -> Self {
        Self { new_tab: true, child_tabs: true, icons: true, orientation: Orientation::Preference }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum HeaderAction {
    Zoom,
    Float,
    Minimize,
    CopyReference,
    Right,
    Down,
    Close,
}

impl HeaderAction {
    fn button(self) -> (&'static str, Option<Glyph>) {
        match self {
            Self::Zoom => ("Zoom", None),
            Self::Float => ("Float", None),
            Self::Minimize => ("Minimize Floating Pane", Some(Glyph::Minimize)),
            Self::CopyReference => ("Copy Reference", Some(Glyph::Copy)),
            Self::Right => ("Split Right", Some(Glyph::SplitRight)),
            Self::Down => ("Split Down", Some(Glyph::SplitDown)),
            Self::Close => ("Close Pane", Some(Glyph::Close)),
        }
    }
}

#[derive(Clone, Copy, Default)]
struct HeaderFocus {
    zoomed: bool,
    floating: bool,
    can_minimize: bool,
}

/// The ordered pane controls, independent of any session or clipboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PaneHeader([Option<HeaderAction>; 7]);

impl Default for PaneHeader {
    fn default() -> Self {
        Self([Some(HeaderAction::CopyReference), Some(HeaderAction::Right), Some(HeaderAction::Down), Some(HeaderAction::Close), None, None, None])
    }
}

const WITH_SPLITS: f32 = 230.;
const WITH_COPY: f32 = WITH_SPLITS + widgets::GLYPH_BUTTON.0 + m::TIGHT;

pub(super) fn copy_button(window: WinId, bk: &BlockKey, title: &str, focused: bool, location: &str) -> Element {
    let chosen = the_hub().pane_reference(bk, title);
    GlyphButton::new("Copy Reference", Glyph::Copy)
        .id(format!("rex-{location}-copy-reference-{}", style::key(bk)))
        .quiet(!focused)
        .enabled(chosen.is_some())
        .on_click(move |_, _| copy_pane_reference(window, chosen.as_ref()))
        .into_element()
        // A press here must never start a drag or give the pane focus.
        .on_mouse_down(MouseButton::Left, |_, cx| cx.stop_propagation())
}

/// Keep a readable title and room for the buttons. A long host name
/// or Git branch must never push a control out of its pane.
#[derive(Clone, Copy)]
pub(super) struct HeaderSpace {
    available: f32,
    copy: bool,
}

impl HeaderSpace {
    fn reserve(&mut self, width: f32) -> bool {
        let left = self.available - width - m::TIGHT;
        if left < WITH_SPLITS {
            return false;
        }
        self.available = left;
        true
    }

    pub(super) fn link(&mut self, text: &str) -> bool {
        self.available >= 260. && self.reserve(widgets::link_button_width(text))
    }

    pub(super) fn label(&mut self, text: &str, weight: FontWeight) -> bool {
        self.available >= 260. && self.reserve(f32::from(style::text_width(text.to_owned(), style::PLAIN_SIZE, style::ui_font(weight))).ceil() + 1.)
    }
}

impl PaneHeader {
    pub(super) fn shows_copy(self, width: f32) -> bool {
        width >= WITH_COPY && self.0.contains(&Some(HeaderAction::CopyReference))
    }

    pub(super) fn header(self, width: f32) -> HeaderSpace {
        // Reserve the icon before fitting optional labels. It keeps the
        // position the layout gave it even when other actions disappear.
        let copy = self.shows_copy(width);
        let available = width - if copy { widgets::GLYPH_BUTTON.0 + m::TIGHT } else { 0. };
        HeaderSpace { available, copy }
    }

    fn parse(actions: &[String]) -> Result<Self, String> {
        let mut buttons = [None; 7];
        for (i, name) in actions.iter().enumerate() {
            let action = match name.as_str() {
                "pane.zoom" => HeaderAction::Zoom,
                "pane.float" => HeaderAction::Float,
                "pane.minimize_floating" => HeaderAction::Minimize,
                "pane.copy_ref" => HeaderAction::CopyReference,
                "pane.split.right" => HeaderAction::Right,
                "pane.split.down" => HeaderAction::Down,
                "pane.close" => HeaderAction::Close,
                _ => return Err("PaneGrid accepts pane.zoom, pane.float, pane.minimize_floating, pane.copy_ref, pane.split.right, pane.split.down and pane.close.".into()),
            };
            if buttons.contains(&Some(action)) {
                return Err("Use each PaneGrid action once.".into());
            }
            buttons[i] = Some(action);
        }
        Ok(Self(buttons))
    }

    fn visible(self, space: HeaderSpace, focused: Option<HeaderFocus>) -> impl Iterator<Item = HeaderAction> {
        let mut spare = space.available - 260.;
        self.0.into_iter().flatten().filter(move |a| match a {
            HeaderAction::Zoom | HeaderAction::Float => {
                let Some(pane) = focused else { return false };
                if spare < 0. || (*a == HeaderAction::Zoom && pane.zoomed) || (*a == HeaderAction::Float && pane.floating) {
                    return false;
                }
                let text = olo_kit::words::tr(a.button().0);
                let cost = f32::from(style::text_width(text.to_string(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))).ceil() + 2. * m::TIGHT;
                if cost > spare {
                    return false;
                }
                spare -= cost;
                true
            }
            HeaderAction::Minimize => focused.is_some_and(|pane| pane.floating && pane.can_minimize) && space.available >= 260.,
            HeaderAction::CopyReference => space.copy,
            HeaderAction::Right | HeaderAction::Down => space.available >= WITH_SPLITS,
            HeaderAction::Close => space.available >= split_fit::WITH_CLOSE,
        })
    }

    /// Show the controls of a focused, unzoomed tiled pane at its normal
    /// padding, without a host name, branch or port beside its title.
    pub fn preview(self, width: f32) -> impl Iterator<Item = (&'static str, Option<Glyph>)> {
        self.visible(self.header(width), Some(HeaderFocus::default())).map(|action| {
            let (name, glyph) = action.button();
            (olo_kit::words::tr(name), glyph)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn append(self, mut bar: Element, bk: &BlockKey, title: &str, space: HeaderSpace, focused: bool, window: WinId, current: Option<&Rc<TabTarget>>) -> Element {
        let current = current.filter(|c| focused && c.matches(bk));
        let focus = current.map(|c| HeaderFocus { zoomed: c.zoomed, floating: c.floating, can_minimize: c.can_minimize });
        for action in self.visible(space, focus) {
            let (label, glyph) = action.button();
            if action == HeaderAction::CopyReference {
                bar = bar.child(copy_button(window, bk, title, focused, "pane"));
                continue;
            }
            let Some(glyph) = glyph else {
                let Some(tab) = current.cloned() else { continue };
                let id = format!("rex-{label}-{}", bk.block_id);
                bar = bar.child(widgets::LinkButton::new(label).id(id).size(style::PLAIN_SIZE).on_click(move |_, _| {
                    tab.apply(if action == HeaderAction::Zoom { crate::workspace::Edit::Zoom } else { crate::workspace::Edit::Float });
                }));
                continue;
            };
            let key = match action {
                HeaderAction::Minimize => {
                    let Some(tab) = current.cloned() else { continue };
                    bar = bar.child(GlyphButton::new(label, glyph).id(format!("rex-minimize-{}", bk.block_id)).on_click(move |_, _| {
                        tab.apply(crate::workspace::Edit::Minimize { all: false });
                    }));
                    continue;
                }
                HeaderAction::Right => "split-right",
                HeaderAction::Down => "split-down",
                HeaderAction::Close => "close-pane",
                HeaderAction::Zoom | HeaderAction::Float | HeaderAction::CopyReference => unreachable!(),
            };
            let target = bk.clone();
            let button = GlyphButton::new(label, glyph).id(format!("rex-{key}-{}", bk.block_id)).quiet(!focused).on_click(move |_, _| match action {
                HeaderAction::Right | HeaderAction::Down => {
                    let direction = if action == HeaderAction::Right { "right" } else { "down" };
                    the_hub().split_pane(&target.host_key, &target.session_id, &target.block_id, direction, None);
                }
                HeaderAction::Zoom | HeaderAction::Float | HeaderAction::Minimize | HeaderAction::CopyReference => unreachable!(),
                HeaderAction::Close => workspace_actions::close_target(window, &target.host_key, &target.session_id, None, Some(&target.block_id)),
            });
            bar = bar.child(button);
        }
        bar
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Empty {
    NewTab,
    NewSession,
    None,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CursorOptions {
    hundredths: Option<u16>,
    rounded: bool,
    glide: bool,
}

impl CursorOptions {
    fn look(self, motion: Option<MotionStyle>) -> terminal_pane::CursorLook {
        terminal_pane::CursorLook { thickness: self.hundredths.map(|n| f32::from(n) / 100.0), rounded: self.rounded, glide: motion.filter(|_| self.glide) }
    }
}

/// Parsed once per recipe change. The terminal can repaint without
/// reparsing action names or consulting the app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkspaceArea {
    rows: [Option<Row>; 4],
    tabs: Option<Tabs>,
    buttons: PaneHeader,
    cursor: CursorOptions,
    dock: Option<Dock>,
    empty: Empty,
}

impl Default for WorkspaceArea {
    fn default() -> Self {
        Self {
            rows: [Some(Row::Tabs), Some(Row::Breadcrumbs), Some(Row::Find), Some(Row::Panes)],
            tabs: Some(Tabs::default()),
            buttons: PaneHeader::default(),
            cursor: CursorOptions::default(),
            dock: None,
            empty: Empty::NewTab,
        }
    }
}

impl WorkspaceArea {
    pub fn pane_header(&self) -> PaneHeader {
        self.buttons
    }

    pub fn new(parts: Vec<PaneControl>) -> Result<Self, String> {
        let mut area = Self { tabs: None, rows: [None; 4], ..Self::default() };
        for (index, part) in parts.into_iter().enumerate() {
            let row = match part {
                PaneControl::TabStrip { new_tab, child_tabs, icons, orientation } => {
                    let orientation = match orientation.as_str() {
                        "" | "preference" => Orientation::Preference,
                        "above" => Orientation::Above,
                        "below" => Orientation::Below,
                        "left" => Orientation::Left,
                        "right" => Orientation::Right,
                        _ => return Err("Use preference, above, below, left or right for the tab strip.".into()),
                    };
                    area.tabs = Some(Tabs { new_tab, child_tabs, icons, orientation });
                    Row::Tabs
                }
                PaneControl::Breadcrumbs => Row::Breadcrumbs,
                PaneControl::FindBar => Row::Find,
                PaneControl::PaneGrid { actions, empty, corner, taskbar } => {
                    area.dock = Dock::parse(&corner, &taskbar)?;
                    area.buttons = PaneHeader::parse(&actions)?;
                    area.empty = match empty.as_str() {
                        "" | "client.tab.new" => Empty::NewTab,
                        "session.new" => Empty::NewSession,
                        "none" => Empty::None,
                        _ => return Err("For an empty PaneGrid, use client.tab.new, session.new or none.".into()),
                    };
                    Row::Panes
                }
            };
            if area.rows.contains(&Some(row)) {
                return Err("Use each WorkspaceArea control once.".into());
            }
            area.rows[index] = Some(row);
        }
        if [Row::Breadcrumbs, Row::Find, Row::Panes].iter().any(|r| !area.rows.contains(&Some(*r))) {
            return Err("WorkspaceArea needs Breadcrumbs, FindBar and PaneGrid.".into());
        }
        Ok(area)
    }

    /// Omitted attributes keep the native caret measurements.
    pub fn with_cursor(mut self, thickness: Option<f64>, rounded: bool, glide: bool) -> Result<Self, String> {
        if thickness.is_some_and(|v| !(0.5..=3.0).contains(&v)) {
            return Err("Choose a cursor thickness from 0.5 to 3 pixels.".into());
        }
        self.cursor = CursorOptions { hundredths: thickness.map(|v| (v * 100.0).round() as u16), rounded, glide };
        Ok(self)
    }

    pub(super) fn has_tabs(self) -> bool {
        self.tabs.is_some()
    }

    fn orientation(self, native: ToolbarLayout, settings: Option<&SettingsModel>) -> Orientation {
        let Some(tabs) = self.tabs else { return Orientation::Above };
        if let Some(model) = settings {
            // A former right-hand rail can still be the preferred side when
            // the user switches back to a horizontal strip.
            if tabs.orientation == Orientation::Below && model.text("client.setting.interface.toolbar.layout") == "above" {
                return Orientation::Below;
            }
            if tabs.orientation != Orientation::Preference && crate::settings::otalk::SETTINGS.iter().find(|s| s.id == "client.setting.interface.toolbar.layout").is_some_and(|s| model.at_default(s)) {
                return tabs.orientation;
            }
            if model.right_tabs() {
                return Orientation::Right;
            }
        }
        if native == ToolbarLayout::Side { Orientation::Left } else { Orientation::Above }
    }

    pub(super) fn right_tabs(self, settings: &SettingsModel) -> bool {
        self.orientation(ToolbarLayout::Above, Some(settings)) == Orientation::Right
    }

    pub(super) fn bottom_tabs(self, settings: &SettingsModel) -> bool {
        self.orientation(ToolbarLayout::Above, Some(settings)) == Orientation::Below
    }

    pub(super) fn empty_action(self) -> Option<(&'static str, &'static str)> {
        match self.empty {
            Empty::NewTab => Some(("New Terminal", "window.new")),
            Empty::NewSession => Some(("New Session", "session.new")),
            Empty::None => None,
        }
    }

    fn install(self, preferences: Option<&SettingsModel>, child: Option<&Child<PanesView>>, cx: &mut olo_kit::Cx<RexWindow>) {
        let cursor = self.cursor.look(preferences.and_then(SettingsModel::animation_style));
        let dock = cx.window_state::<Option<Dock>>();
        let moved = *dock != self.dock;
        *dock = self.dock;
        if moved || *cx.window_state::<PaneHeader>() != self.buttons || *cx.window_state::<terminal_pane::CursorLook>() != cursor {
            *cx.window_state::<PaneHeader>() = self.buttons;
            *cx.window_state::<terminal_pane::CursorLook>() = cursor;
            if let Some(child) = child {
                child.update(cx, |_, cx| cx.invalidate());
            }
        }
    }

    fn strip(self, pinned: bool, hide: &str, hover: bool, reveal: bool) -> Option<Tabs> {
        self.tabs.filter(|_| !pinned && (hide == "always_show" || hover || reveal))
    }
}

// Only a docked strip consumes space. A strip shown on hover floats
// above the grid so the terminal keeps its row and column counts.
const SIDE_WIDTH: f32 = 196.;

pub(super) struct PaneFrame {
    rows: [Option<Row>; 4],
    position: Orientation,
    strip: Option<Element>,
    overlay: Option<Element>,
    overlay_visible: bool,
    pub(super) crumbs: Option<Element>,
}

impl PaneFrame {
    pub(super) fn side(&self) -> bool {
        self.strip.is_some() && matches!(self.position, Orientation::Left | Orientation::Right)
    }

    pub(super) fn width(&self, available: f32) -> f32 {
        (available - if self.side() { SIDE_WIDTH } else { 0. }).max(200.)
    }

    pub(super) fn strip_height(&self) -> f32 {
        if self.strip.is_some() && !self.side() { widgets::STRIP_HEIGHT } else { 0. }
    }

    pub(super) fn place_modes(&mut self, modes: &mut mode_status::Modes) {
        if !modes.active() {
            return;
        }
        let side = self.side();
        let Some(strip) = self.strip.take() else { return };
        let labels = std::mem::take(modes).row();
        self.strip = Some(if side {
            div().w(px(SIDE_WIDTH)).h_full().flex_shrink_0().flex().flex_col().child(div().flex_1().min_h_0().child(strip)).child(div().w_full().flex_shrink_0().p(px(m::TIGHT)).children(labels))
        } else {
            div()
                .w_full()
                .h(px(widgets::STRIP_HEIGHT))
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .child(div().flex_1().min_w_0().child(strip))
                .child(div().max_w(olo_kit::relative(0.4)).min_w_0().px(px(m::TIGHT)).children(labels))
        });
    }

    pub(super) fn notice_area(&self, header: f32) -> Element {
        let area = div().absolute().inset_0().top(px(header));
        if !self.overlay_visible {
            return area;
        }
        match self.position {
            Orientation::Left => area.left(px(widgets::STRIP_SIDE_WIDTH)),
            Orientation::Right => area.right(px(widgets::STRIP_SIDE_WIDTH)),
            Orientation::Below => area.bottom(px(widgets::STRIP_HEIGHT)),
            _ => area.top(px(header.max(widgets::STRIP_HEIGHT))),
        }
    }

    pub(super) fn compose(mut self, mut find: Option<Element>, panes: Element) -> Element {
        let mut panes = Some(panes);
        let rail = if self.side() { self.strip.take() } else { None };
        let column = div().flex_1().min_w_0().min_h_0().flex().flex_col();
        let mut column = if rail.is_none() { column.relative() } else { column };
        for row in self.rows.into_iter().flatten() {
            column = column.children(match row {
                Row::Tabs if self.position == Orientation::Below => None,
                Row::Tabs => self.strip.take(),
                Row::Breadcrumbs => self.crumbs.take(),
                Row::Find => find.take(),
                Row::Panes => panes.take(),
            });
        }
        column = column.children(self.strip);
        let center = match rail {
            None => column,
            Some(strip) => {
                let row = div().relative().flex_1().min_w_0().min_h_0().flex().flex_row();
                if self.position == Orientation::Right { row.child(column).child(strip) } else { row.child(strip).child(column) }
            }
        };
        center.children(self.overlay)
    }
}

impl RexWindow {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn pane_frame(
        &self,
        session: Option<&(String, SessionView)>,
        show_path: bool,
        width: f32,
        settings: &Settings,
        active_theme: &TerminalTheme,
        preferences: Option<&SettingsModel>,
        cx: &mut olo_kit::Cx<Self>,
    ) -> PaneFrame {
        let area = self.presentation.panes;
        area.install(preferences, self.panes_view.as_ref(), cx);
        let position = area.orientation(settings.toolbar_layout, preferences);
        let side = matches!(position, Orientation::Left | Orientation::Right);
        let hide = preferences.map_or("always_show", |m| m.text("client.setting.interface.toolbar.auto_hide_toolbar"));
        let hover = hide == "on_hover";
        let temporary = hide != "always_show";
        let reveal = self.presentation.toolbar_visible || hover && self.presentation.toolbar_hover;
        let mut frame = PaneFrame { rows: area.rows, position, strip: None, overlay: None, overlay_visible: false, crumbs: None };
        let Some((host, session)) = session else { return frame };
        let tabs = area.strip(self.presentation.pinned.is_some(), hide, hover, reveal);
        let strip = tabs.and_then(|options| self.session_strip(Tabs { orientation: position, ..options }, host, session, active_theme, preferences, cx));
        if show_path {
            let rail = if side && !temporary && strip.is_some() { SIDE_WIDTH } else { 0. };
            frame.crumbs = self.child_crumbs(host, session, (width - rail).max(200.), cx);
        }
        let Some(strip) = strip else { return frame };
        let multiple = session.active_window().or_else(|| session.windows.first()).is_some_and(|w| w.all_blocks().count() > 1 || crate::workspace::zoomed(w));
        let (ground, ink) = if (multiple && settings.pane_header_behavior != BarBehavior::Hidden) || frame.crumbs.is_some() {
            let look = theme::palette();
            let bars = preferences.map(|model| preferences::appearance::Bars::new(model, active_theme)).unwrap_or_default();
            (style::c(bars.ground(&look)), style::c(look.panel_text))
        } else {
            (hsla(active_theme.background), hsla(active_theme.foreground))
        };
        let strip = strip.content(ground, ink);
        let element = if side {
            let width = if temporary { widgets::STRIP_SIDE_WIDTH } else { SIDE_WIDTH };
            div().w(px(width)).h_full().flex_shrink_0().child(strip.side())
        } else {
            let fill = preferences.is_some_and(|model| model.flag("client.setting.interface.tab_behavior.fill"));
            let strip = if fill { strip.fill_row(true) } else { strip.max_tab_width(220.) };
            div().w_full().h(px(widgets::STRIP_HEIGHT)).flex_shrink_0().child(strip)
        };
        if temporary {
            frame.overlay_visible = reveal;
            frame.overlay = Some(self.transient_strip(element, side, hover, reveal, cx));
        } else {
            frame.strip = Some(element);
        }
        frame
    }

    fn session_strip(&self, tabs: Tabs, hk: &str, sess: &SessionView, active_theme: &TerminalTheme, preferences: Option<&SettingsModel>, cx: &mut olo_kit::Cx<Self>) -> Option<TabStrip> {
        let hub = the_hub().clone();
        let mut strip_tabs = Vec::new();
        let icons = preferences.filter(|_| tabs.icons).map(|model| {
            let mut icons = preferences::appearance::TabIcons::new(model, active_theme);
            icons.limit = tabs.icon_limit(icons.limit);
            icons
        });
        let draw_icons = tabs.icons && icons.is_none_or(|icons| icons.limit > 0);
        let tab_icons = icons.filter(|_| draw_icons);
        let mut extra_icons = Vec::new();
        let mut top_ids: Vec<String> = Vec::new();
        // Clicks on the active group go to the parent. Moving its
        // presentation must keep the child currently on screen.
        let mut shown_ids = Vec::new();
        let mut active_tab_idx = 0usize;
        let mut menu_owner = None;
        {
            let marks = quick_terminal::markers(hk, &sess.session_id);
            let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
            let owner = cx
                .window_state::<Option<TabPopup>>()
                .as_ref()
                .map(|popup| &popup.target)
                .filter(|target| target.host == hk && target.session == sess.session_id && target.connection == st.hosts.get(hk).map(|h| (h.host_instance_id, h.screens_conn_id)));
            let names = crate::hub::session_tab_names(&st, hk, sess);
            let tree = st.tab_tree(hk, &sess.session_id);
            let (live, top_indices) = top_level_window_indices(tree, hk, sess);
            let active_raw_id = sess.active_window_id.as_deref().or_else(|| sess.windows.first().map(|w| w.window_id.as_str()));
            let active_root_id = active_raw_id.map(|id| tree.root_ancestor(hk, &sess.session_id, id, &live));
            let active_is_child = active_raw_id.is_some_and(|raw| active_root_id.as_deref() != Some(raw));

            for (strip_idx, &w_idx) in top_indices.iter().enumerate() {
                let w = &sess.windows[w_idx];
                top_ids.push(w.window_id.clone());
                let is_active_root = active_root_id.as_deref() == Some(w.window_id.as_str());
                let shown = active_raw_id.filter(|_| is_active_root).map(str::to_owned).unwrap_or_else(|| self.tab_to_show(&st, hk, sess, &w.window_id, &live));
                if is_active_root {
                    active_tab_idx = strip_idx;
                }
                if owner.is_some_and(|target| target.top == w.window_id && target.shown == shown) {
                    menu_owner = Some(strip_idx);
                }
                let descendants = tree.descendants_tree(hk, &sess.session_id, &w.window_id, &live);
                let children_count = if tabs.child_tabs { descendants.len() } else { 0 };
                let child_active = tabs.child_tabs && is_active_root && active_is_child;

                let mut tab_act = AgentActivity::Idle;
                let mut tab_unread: Option<Option<Instant>> = None;
                let mut tab_help = crate::agent::Help::default();
                let mut first = (false, false);
                let mut panes = Vec::new();
                let mut hidden = 0;
                let mut accum_block = |bk: BlockKey, position: Option<usize>| {
                    let h = crate::hub::help_of(&bk);
                    tab_help.keep_going |= h.keep_going;
                    tab_help.auto_approve |= h.auto_approve;
                    if let Some(br) = st.blocks.get(&bk) {
                        let g = br.lock().unwrap_or_else(|e| e.into_inner());
                        let activity = g.display_activity();
                        let show = preferences.as_ref().is_none_or(|model| model.signals(Some(activity)).tab);
                        if let (Some(icons), Some(i)) = (tab_icons, position) {
                            let focused = w.focused_block_id.as_ref().map_or(i == 0, |id| *id == bk.block_id);
                            if i == 0 {
                                first = (focused, g.runs_agent());
                            } else if i < icons.limit {
                                panes.push(icons.icon(is_active_root, focused, g.runs_agent(), if show { activity } else { AgentActivity::Idle }, h));
                            } else {
                                hidden += 1;
                            }
                        }
                        if !show {
                            return;
                        }
                        if g.unread {
                            tab_unread = Some(None);
                        } else if let Some(cleared) = g.unread_cleared_at
                            && tab_unread.is_none()
                        {
                            tab_unread = Some(Some(cleared));
                        }
                        tab_act = higher_activity(tab_act, activity);
                    }
                };
                for (i, b) in w.all_blocks().enumerate() {
                    accum_block(BlockKey { host_key: hk.to_owned(), session_id: sess.session_id.clone(), block_id: b.block_id.clone() }, Some(i));
                }
                for row in &descendants {
                    accum_block(BlockKey { host_key: hk.to_owned(), session_id: sess.session_id.clone(), block_id: row.entry.block_id.clone() }, None);
                }
                if !panes.is_empty() || hidden > 0 {
                    extra_icons.push((strip_idx, panes, hidden));
                }
                let label = names.get(w_idx).cloned().unwrap_or_default();
                // A waiting or error badge needs the space normally used by the loop.
                let icon_help = if matches!(tab_act, AgentActivity::Blocked | AgentActivity::Error) { crate::agent::Help { keep_going: false, ..tab_help.clone() } } else { tab_help.clone() };
                let icon_fn: Option<widgets::strip::PaintFn> = if !draw_icons {
                    None
                } else if let Some(icons) = tab_icons {
                    Some(icons.icon(is_active_root, first.0, first.1, tab_act, icon_help))
                } else {
                    Some(Rc::new(move |g: &mut Painter, r: Bounds<Pixels>| paint_activity_icon(g, r, tab_act, &icon_help)))
                };
                let what = match tab_act {
                    AgentActivity::Blocked => Some(olo_kit::words::tr("Waiting for approval").to_string()),
                    AgentActivity::Working => Some(olo_kit::words::tr("Working").to_string()),
                    AgentActivity::Error => Some(olo_kit::words::tr("Error").to_string()),
                    AgentActivity::Done => Some(olo_kit::words::tr("Done").to_string()),
                    AgentActivity::Idle => None,
                };
                let words: Vec<String> = [what, help_words(&tab_help)].into_iter().flatten().collect();
                strip_tabs.push(StripTab {
                    label: label.into(),
                    faded: marks.get(&shown).map(|reason| olo_kit::words::tr(reason).into()),
                    icon: icon_fn,
                    status: (!words.is_empty()).then(|| words.join("; ").into()),
                    unread: tab_unread,
                    children_count,
                    child_active,
                    ..Default::default()
                });
                shown_ids.push(shown);
            }
        }
        if strip_tabs.is_empty() {
            return None;
        }
        let win_id = self.id;
        let (hk, sid) = (hk.to_owned(), sess.session_id.clone());
        let ids = top_ids;
        let mut strip =
            TabStrip::new("rex-tabs", strip_tabs, active_tab_idx).tree_open(self.open_tree_tab).menu_owner(menu_owner).in_window(cx.surface_id()).on_action(cx.msg_with(move |act: &StripAction| {
                match act {
                    StripAction::Select(i) => {
                        crate::activity_watch::close_viewer();
                        if let Some(id) = shown_ids.get(*i)
                            && !quick_terminal::reveal_tab(win_id, &hk, &sid, id)
                        {
                            hub.select_window(&hk, &sid, if *i == active_tab_idx { &ids[*i] } else { id });
                        }
                    }
                    StripAction::Close(i) => {
                        if let Some(id) = ids.get(*i) {
                            workspace_actions::close_target(win_id, &hk, &sid, Some(id), None);
                        }
                    }
                    StripAction::New => return WinMsg::NewTab(hk.clone(), sid.clone()),
                    StripAction::TearOff { tab, .. } if crate::alternate::profile().is_some() => {
                        if let Some(id) = shown_ids.get(*tab) {
                            quick_terminal::detach(win_id, &hk, &sid, id, true).local(win_id);
                        }
                    }
                    StripAction::Menu(i, at) => {
                        if let (Some(top), Some(shown)) = (ids.get(*i), shown_ids.get(*i)) {
                            return WinMsg::TabMenu { host: hk.clone(), session: sid.clone(), top: top.clone(), shown: shown.clone(), at: *at };
                        }
                    }
                    StripAction::TreeMenu(i, bounds) => return WinMsg::TabTreeMenu(*i, *bounds),
                    StripAction::Move { from, to, .. } => {
                        if let Some(before) = crate::hub::moved_before(&ids, *from, *to) {
                            hub.move_window(&hk, &sid, &ids[*from], before);
                        }
                    }
                    _ => return WinMsg::Redraw,
                }
                WinMsg::TabChanged
            }));
        for (index, icons, hidden) in extra_icons {
            strip = strip.extra_icons(index, icons, hidden);
        }
        let strip = strip.with_overflow();
        Some(if tabs.new_tab { strip } else { strip.no_new_tab() })
    }

    fn child_crumbs(&self, hk: &str, sess: &SessionView, width: f32, cx: &mut olo_kit::Cx<Self>) -> Option<Element> {
        let hub = the_hub();
        let active_wid = sess.active_window_id.as_deref()?;
        let info = {
            let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
            let live: HashSet<String> = sess.windows.iter().map(|w| w.window_id.clone()).collect();
            let tree = st.tab_tree(hk, &sess.session_id);
            tree.by_window(hk, &sess.session_id, active_wid).filter(|_| tree.is_child_window(hk, &sess.session_id, active_wid, &live)).map(|entry| {
                let names = crate::hub::session_tab_names(&st, hk, sess);
                let mut chain: Vec<(String, String)> = Vec::new();
                let mut cur = entry.parent_window_id.clone();
                let mut seen = HashSet::new();
                seen.insert(entry.window_id.clone());
                while seen.insert(cur.clone()) {
                    if let Some(sub) = tree.by_window(hk, &sess.session_id, &cur) {
                        let next = sub.parent_window_id.clone();
                        let t = activity_child_title(sub);
                        chain.push((cur.clone(), t));
                        if live.contains(&next) {
                            cur = next;
                            continue;
                        }
                        break;
                    } else if let Some(widx) = sess.windows.iter().position(|w| w.window_id == cur) {
                        let t = names.get(widx).cloned().unwrap_or_else(|| "Tab".into());
                        chain.push((cur.clone(), t));
                        break;
                    } else {
                        break;
                    }
                }
                chain.reverse();
                let bk = BlockKey { host_key: hk.to_owned(), session_id: sess.session_id.clone(), block_id: entry.block_id.clone() };
                let (act, running) = st
                    .blocks
                    .get(&bk)
                    .map(|br| {
                        let g = br.lock().unwrap_or_else(|e| e.into_inner());
                        (g.agent_activity, g.runs_agent() || g.agent_activity != AgentActivity::Idle)
                    })
                    .unwrap_or((AgentActivity::Idle, false));
                // The header shows what the selected child is running.
                let held = st.made_tab_holds(&bk, entry).1;
                (hk.to_owned(), sess.session_id.clone(), chain, entry.clone(), act, running, held)
            })
        };
        info.map(|(host, session, ancestors, entry, act, running, held)| render_child_breadcrumb_header(host, session, ancestors, entry, held, act, running, width, cx))
    }

    pub(super) fn pane_find_bar(&mut self, tr_active: Option<&Arc<Mutex<crate::activity_watch::TranscriptSession>>>, cx: &mut olo_kit::Cx<Self>) -> (Option<Element>, Option<Element>) {
        let hub = the_hub();
        let focused_bk_for_find = if self.find_open { self.focused_block_key() } else { None };
        if self.find_open
            && let Some(ff) = &self.find_field
        {
            let query = ff.read(cx).text().to_owned();
            if let Some(tr) = tr_active {
                let (total, sel) = {
                    let g = tr.lock().unwrap_or_else(|e| e.into_inner());
                    (g.matches.len(), g.match_idx)
                };
                let said = find_said(&query, total, sel, None);
                (Some(crate::transcript_view::render_transcript_find_bar(cx, ff, said, total > 0, cx.msg_with(|back: &bool| WinMsg::FindStep(*back)), cx.msg_with(|_: &()| WinMsg::FindClose))), None)
            } else {
                let (total, sel, finding) = focused_bk_for_find
                    .and_then(|bk| {
                        let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.blocks.get(&bk).map(|br| {
                            let g = br.lock().unwrap_or_else(|e| e.into_inner());
                            (g.search.total_matches(), g.search.selected_index(), g.finding)
                        })
                    })
                    .unwrap_or((0, None, false));
                let said = if finding { "Searching…".into() } else { find_said(&query, total, sel, None) };
                (None, Some(find_bar(cx, ff, said, !finding && total > 0, cx.msg_with(|back: &bool| WinMsg::FindStep(*back)), cx.msg_with(|_: &()| WinMsg::FindClose))))
            }
        } else {
            (None, None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tabs(orientation: &str) -> PaneControl {
        PaneControl::TabStrip { new_tab: true, child_tabs: true, icons: true, orientation: orientation.into() }
    }

    #[test]
    fn a_restored_parent_without_a_title_keeps_its_service_id_out_of_the_breadcrumb() {
        use olo_kit::lint::drawn;
        let Some(desk) = client_tests::Desk::open("ui::pane_controls::tests::a_restored_parent_without_a_title_keeps_its_service_id_out_of_the_breadcrumb") else { return };
        client_tests::select_copy_test_pane(&desk);
        {
            let mut st = desk.hub.state.lock().unwrap();
            let view = st.hosts.get_mut("work").unwrap().sessions.get_mut("S").unwrap();
            for id in ["parent", "leaf"] {
                let mut window = view.windows[0].clone();
                window.window_id = id.into();
                window.layers[0].blocks[0].block_id = id.into();
                window.focused_block_id = Some(id.into());
                view.windows.push(window);
            }
            view.active_window_id = Some("leaf".into());
        }
        let agent = |id, tab, parent, title| {
            json!({
                "id":id, "host_key":"", "session_id":"S", "window_id":tab, "block_id":tab,
                "parent_window_id":parent, "title":title, "cli":"claude", "model":"", "effort":"", "state":"working"
            })
        };
        let snapshot = json!({"t":"snapshot","proto":1,"cursor":1,"agents":[
            agent("sa-private", "parent", "W", ""), agent("sa-leaf", "leaf", "parent", "Tests")
        ]});
        desk.hub.test_agent_follower("work")(Some(&snapshot.to_string()));
        drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.message(WinMsg::Redraw, cx)).unwrap());
        let names = drawn(&desk.window, |cx| cx.agent_nodes().into_iter().filter(|n| n.role == "Button").filter_map(|n| n.name.map(|s| s.to_string())).collect::<Vec<_>>());
        assert!(!names.iter().any(|name| name.contains("sa-private")), "{names:?}");
        activity_tests::click_breadcrumb(&desk.window, olo_kit::words::tr("Agent"));
        drawn(&desk.window, |_| ());
        let state = desk.hub.state.lock().unwrap();
        assert_eq!(state.hosts["work"].sessions["S"].active_window_id.as_deref(), Some("parent"));
    }

    #[test]
    fn the_workspace_validates_cursor_width_and_respects_reduced_motion() {
        let panes = WorkspaceArea::default();
        assert_eq!(panes.cursor.look(Some(MotionStyle::Snappy)), terminal_pane::CursorLook::default());
        for bad in [f64::NAN, f64::INFINITY, 0.49, 3.01] {
            assert!(panes.with_cursor(Some(bad), true, true).is_err());
        }
        for width in [0.5, 1.5, 3.0] {
            let cursor = panes.with_cursor(Some(width), true, true).unwrap().cursor;
            let configured = cursor.look(Some(MotionStyle::Snappy));
            assert_eq!(configured.thickness, Some(width as f32));
            assert!(configured.rounded && configured.glide.is_some());
            assert_eq!(cursor.look(None).glide, None);
        }
    }

    fn grid(names: &[&str], empty: &str) -> PaneControl {
        PaneControl::PaneGrid { actions: names.iter().map(|s| s.to_string()).collect(), empty: empty.into(), corner: String::new(), taskbar: Vec::new() }
    }

    fn area(strip: Option<PaneControl>) -> WorkspaceArea {
        let mut parts: Vec<_> = strip.into_iter().collect();
        parts.extend([PaneControl::Breadcrumbs, PaneControl::FindBar, grid(&["pane.copy_ref", "pane.split.right", "pane.split.down", "pane.close"], "client.tab.new")]);
        WorkspaceArea::new(parts).unwrap()
    }

    #[test]
    fn a_workspace_without_tabs_reserves_no_rail_or_hover_region() {
        let native = area(Some(tabs("preference")));
        assert_eq!(native, WorkspaceArea::default());
        let focus = area(None);
        assert!(!focus.has_tabs());
        assert_eq!(focus.orientation(ToolbarLayout::Side, None), Orientation::Above);
        for hide in ["always_show", "on_hover", "hidden"] {
            assert_eq!(focus.strip(false, hide, true, true), None);
            assert_eq!(native.strip(true, hide, true, true), None);
        }
        assert_eq!(native.strip(false, "hidden", false, false), None);
        assert!(native.strip(false, "hidden", false, true).is_some());
        assert!(native.strip(false, "on_hover", true, false).is_some());
    }

    #[test]
    fn a_saved_side_wins_over_bottom_tabs_and_limits_the_icons() {
        let mut settings = SettingsModel::from_native(&Settings::default());
        let below = area(Some(tabs("below")));
        assert!(below.bottom_tabs(&settings));
        let count = "client.setting.interface.tabs.count";
        for request in [0, 2, 12] {
            settings.apply(count, &json!({"value":request})).unwrap();
            let saved = settings.number(count) as usize;
            assert_eq!(saved, request);
            for (hint, maximum) in [("left", 3), ("right", 3), ("above", 5), ("below", 5)] {
                assert_eq!(area(Some(tabs(hint))).tabs.unwrap().icon_limit(saved), saved.min(maximum));
            }
        }
        settings.apply("client.setting.interface.toolbar.layout", &json!({"value":"left"})).unwrap();
        assert!(!below.bottom_tabs(&settings));
        settings.apply("client.setting.interface.toolbar.layout", &json!({"value":"right"})).unwrap();
        assert!(below.right_tabs(&settings));
        settings.apply("client.setting.interface.toolbar.layout", &json!({"value":"above"})).unwrap();
        assert!(below.bottom_tabs(&settings));
    }

    #[test]
    fn the_users_tab_side_wins_over_an_app_hint() {
        let mut settings = SettingsModel::from_native(&Settings::default());
        let preferred = area(Some(tabs("preference")));
        let suggested = area(Some(tabs("right")));
        assert!(!preferred.right_tabs(&settings));
        assert!(suggested.right_tabs(&settings));
        settings.apply("client.setting.interface.toolbar.layout", &json!({"value":"left"})).unwrap();
        assert!(!suggested.right_tabs(&settings));
        assert_eq!(suggested.orientation(ToolbarLayout::Side, Some(&settings)), Orientation::Left);
        settings.apply("client.setting.interface.toolbar.layout", &json!({"value":"right"})).unwrap();
        assert!(preferred.right_tabs(&settings));
        assert!(area(Some(tabs("left"))).right_tabs(&settings));
    }

    #[test]
    fn source_order_and_empty_action_follow_the_recipe_even_in_compact_panes() {
        let area = WorkspaceArea::new(vec![
            PaneControl::TabStrip { new_tab: false, child_tabs: false, icons: false, orientation: "above".into() },
            PaneControl::Breadcrumbs,
            grid(&["pane.close", "pane.split.down"], "session.new"),
            PaneControl::FindBar,
        ])
        .unwrap();
        let tabs = area.tabs.unwrap();
        assert!(!tabs.new_tab && !tabs.child_tabs && !tabs.icons);
        assert_eq!(area.rows, [Some(Row::Tabs), Some(Row::Breadcrumbs), Some(Row::Panes), Some(Row::Find)]);
        assert_eq!(area.empty_action(), Some(("New Session", "session.new")));
        let header = area.pane_header();
        let glyphs = |width| header.preview(width).filter_map(|(_, glyph)| glyph).collect::<Vec<_>>();
        assert_eq!(glyphs(400.), [Glyph::Close, Glyph::SplitDown]);
        assert_eq!(glyphs(split_fit::WITH_CLOSE), [Glyph::Close]);
        assert!(glyphs(split_fit::WITH_CLOSE - 1.).is_empty());
        let quiet = WorkspaceArea::new(vec![PaneControl::Breadcrumbs, PaneControl::FindBar, grid(&[], "none")]).unwrap();
        assert!(quiet.empty_action().is_none());
        assert_eq!(quiet.pane_header().preview(500.).count(), 0);
    }

    #[test]
    fn a_recipe_cannot_redirect_header_buttons_or_launch_an_arbitrary_command() {
        for invalid in [grid(&["session.close"], "none"), grid(&["pane.close", "pane.close"], "none"), grid(&[], "pane.close"), grid(&[], "terminal.paste"), PaneControl::FindBar] {
            assert!(WorkspaceArea::new(vec![PaneControl::Breadcrumbs, PaneControl::FindBar, invalid]).is_err());
        }
        let valid = vec![PaneControl::Breadcrumbs, PaneControl::FindBar, grid(&[], "none")];
        for extra in [tabs("other"), tabs("left")] {
            let mut parts = valid.clone();
            if matches!(&extra, PaneControl::TabStrip { orientation, .. } if orientation == "left") {
                parts.push(tabs("above"));
            }
            parts.push(extra);
            assert!(WorkspaceArea::new(parts).is_err());
        }
        assert!(WorkspaceArea::new(vec![grid(&[], "none")]).is_err());
    }
}
