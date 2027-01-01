//! A sidebar of sections (a Mac's source list; Haiku's preference apps
//! list theirs the same way, in a BListView down the left): rows of an
//! icon, a name and, at the right, a quiet value ("12%") or a count in a
//! disc ([`Row::count`]), under optional headings, the chosen one in the
//! list's selection. A heading can have a quiet value at its right too
//! ("14 of 39 running"). Click a row, or use ↑ and ↓ while it has the
//! keyboard (a click gives it, or Tab); rows past its height scroll.
//! Agents find each row as a selectable `ListItem` named by it, its
//! value (or what its count counts, [`Row::tip`]) as the row's value,
//! and each heading as a `Heading` with its value.
//!
//! One selection for a sidebar and a list under it (pages, then the
//! things of one page: Agent Armada's pages over its agents): the
//! sidebar is built with no row chosen while the list has the selection
//! ([`Sidebar::chosen`]), ↓ on its last row and ↑ on its first tell the
//! app ([`Sidebar::on_past_end`]), which gives the keyboard to what is
//! there, and the list is a `ColumnListView::bare()`, whose rows are
//! selected and lit under the pointer as these are ([`row_ground`],
//! [`row_text`]). [`focus`] gives a sidebar the keyboard from outside.
//!
//! Each row is an element of its own: the pointer coming over one draws
//! that row again and nothing else.
//!
//! Several chosen together, where the app takes it: rows chosen with the
//! chosen one ([`Sidebar::also`]) are drawn selected too; ⌘- and ⇧-clicks
//! go to [`Sidebar::on_pick`] (the app adds a row, or the run to it), ⌘A
//! while it has the keyboard to [`Sidebar::on_select_all`], and a
//! secondary click to [`Sidebar::on_menu`] (the row and where).
//!
//! Rows the person may put in their own order ([`Sidebar::on_reorder`]:
//! Weather's places) are dragged: a press on one, moved past a few
//! points, shows a line where it would go among the rows of its section
//! (between its headings), and the release there tells the app where
//! from and where to. Its keyboard and agents' way is the app's (a menu's
//! Move Up and Move Down).
//!
//! It keeps its scroller and its keyboard with the window, by its id, so
//! it's built with the window to hand:
//!
//! ```ignore
//! let rows = vec![Row::heading("Monitor"), Row::new("cpu", "CPU").value("12%"), Row::new("memory", "Memory")];
//! Sidebar::new("sections", rows, chosen).on_choose(cx.msg_with(|i: &usize| Msg::Section(*i))).build(cx)
//! ```

use std::{cell::Cell, rc::Rc};

use olo_interface::{
    Bounds, Element, FocusHandle, FontWeight, Hsla, InteractiveElement as _, IntoElement as _, KeyDownEvent, Modifiers, MouseButton, ParentElement as _, Pixels, Point, ScrollHandle, SharedString,
    Styled as _, WindowCx, agent, canvas, control_canvas, div, point, px, size,
};
use olo_kit_base::metrics as m;

use crate::{icons, review, style, theme, widgets::ScrollView};

/// A row's height.
pub const ROW: f32 = 24.0;
/// The height of a row of two lines in a bare list under a sidebar's
/// rows (a name over a smaller line; `ColumnListView::bare`): two rows
/// less the room between two lines of one thing. Its lines' middles are
/// `style::two_line_centres`.
pub const TWO_LINE_ROW: f32 = 2.0 * ROW - 8.0;
/// A heading's.
pub const HEADING: f32 = 22.0;
/// How far over the foot of its row a heading's words have their middle:
/// low in the row, over its own rows. For what an app sets on a
/// heading's line beside its words (the marks of who else is in a
/// project, on Agent Armada's Agents heading).
pub const HEADING_MIDDLE: f32 = HEADING / 2.0 - 2.0;
/// What a heading after other rows has over it besides, so its group
/// stands apart from the one before (with a heading a row's step from
/// the row over it, two groups read as one list with a small word in it:
/// Opus's reviews of To-Do, 2026-11-19).
pub const HEADING_OVER: f32 = 6.0;

/// How tall row `i` of `rows` stands.
pub fn tall_at(rows: &[Row], i: usize) -> f32 {
    let Some(row) = rows.get(i) else { return 0.0 };
    row.tall() + if i > 0 && row.heading && !row.label.is_empty() { HEADING_OVER } else { 0.0 }
}

/// Where row `i` starts under the sidebar's top (past the last: where
/// they end).
fn top_of(rows: &[Row], i: usize) -> f32 {
    m::TIGHT + (0..i.min(rows.len())).map(|n| tall_at(rows, n)).sum::<f32>()
}

/// One row of a [`Sidebar`], or a heading over the rows after it.
#[derive(Clone, Debug, PartialEq, Hash)]
pub struct Row {
    pub icon: SharedString,
    pub label: SharedString,
    /// Its value at the right, if it has one.
    pub value: Option<SharedString>,
    /// A heading's value can lose its middle to keep both ends.
    pub middle_cut: bool,
    /// A heading over the rows that follow (not chosen).
    pub heading: bool,
    /// A dot of this colour where its icon would be (To-Do's lists,
    /// each in its own colour).
    pub dot: Option<olo_theme::Hue>,
    /// A count in a disc at its right ([`Row::count`]): its figures and
    /// the disc's colour.
    pub count: Option<(SharedString, olo_theme::Rgba)>,
    /// What its count or its value says, in words ([`Row::tip`]).
    pub tip: Option<SharedString>,
}

impl Row {
    pub fn new(icon: impl Into<SharedString>, label: impl Into<SharedString>) -> Row {
        Row { icon: icon.into(), label: crate::words::of(label), value: None, middle_cut: false, heading: false, dot: None, count: None, tip: None }
    }

    /// A heading; with no words, a gap setting what follows apart
    /// (Passwords' Archive, under its categories).
    pub fn heading(label: impl Into<SharedString>) -> Row {
        Row { icon: SharedString::default(), label: crate::words::of(label), value: None, middle_cut: false, heading: true, dot: None, count: None, tip: None }
    }

    /// How tall it stands by itself ([`tall_at`]: among its rows).
    pub fn tall(&self) -> f32 {
        match (self.heading, self.label.is_empty()) {
            (false, _) => ROW,
            (true, false) => HEADING,
            (true, true) => 2.0 * m::TIGHT,
        }
    }

    /// A quiet value at its right ("12%"). A heading's is on the
    /// heading's line, in its size, and gives way whole where the
    /// heading's own words need the room.
    pub fn value(mut self, value: impl Into<SharedString>) -> Row {
        self.value = Some(crate::words::of(value));
        self.middle_cut = false;
        self
    }

    /// A host name or other identifier beside the heading. Keep the
    /// start and the distinguishing suffix when the whole name won't fit.
    pub fn identifier(mut self, value: impl Into<SharedString>) -> Row {
        self.value = Some(value.into());
        self.middle_cut = true;
        self
    }

    /// A count in a disc at its right, the disc a tab's count is in
    /// ([`style::count`]): `figures` on `fill`, which says what kind of
    /// count it is (the warning's amber for faults that stand, a neutral
    /// slate for what is new). After its value, where it has both, and
    /// agents read both then, the value first ("3 hosts · 18").
    pub fn count(mut self, figures: impl Into<SharedString>, fill: olo_theme::Rgba) -> Row {
        self.count = Some((figures.into(), fill));
        self
    }

    /// What its count says, in words ("2 agents need you"), or its
    /// value where it has no count: the row's tip, and what agents read
    /// in place of the figures (or of the value).
    pub fn tip(mut self, text: impl Into<SharedString>) -> Row {
        self.tip = Some(crate::words::of(text));
        self
    }

    /// A dot of `hue` in its icon's place: something of the person's
    /// own, told apart by its colour (a list, a calendar).
    pub fn dot(mut self, hue: olo_theme::Hue) -> Row {
        self.dot = Some(hue);
        self
    }
}

/// A dot of `fill` in the middle of `icon` (an icon's 16 points): 12
/// points across, its edge a little darker, so a pale colour holds its
/// own on a pale ground and a dark one on a dark.
pub fn paint_dot(g: &mut olo_interface::Painter, icon: Bounds<Pixels>, fill: olo_theme::Rgba, p: &olo_theme::Palette) {
    let across = 12.0;
    let r = style::snap_centred(g, icon.center(), across, across);
    let rim = if p.mode == olo_theme::ThemeMode::Light { olo_theme::mix(fill, p.panel_text, 0.28) } else { olo_theme::mix(fill, [255, 255, 255, 255], 0.3) };
    g.paint_quad(olo_interface::fill(r, style::c(rim)).corner_radii(px(across / 2.0)));
    let line = 1.0 / g.scale_factor();
    let inner = Bounds { origin: point(r.left() + px(line), r.top() + px(line)), size: size(r.size.width - px(2.0 * line), r.size.height - px(2.0 * line)) };
    g.paint_quad(olo_interface::fill(inner, style::c(fill)).corner_radii(px(across / 2.0 - line)));
}

/// How tall `rows` stand in a sidebar.
pub fn height(rows: &[Row]) -> f32 {
    top_of(rows, rows.len())
}

/// Whether `rows` reserve space for an icon before their labels (true
/// when any non-heading row has an icon or a dot). A sidebar of names
/// alone, such as a window's sections, starts them at its inset under its
/// headings. (Previously every row reserved that space, so the five
/// sections of Armada's Advanced window sat 22 points inside the inset
/// and looked like missing icons; Ben, 2026-12-17.)
fn icon_place(rows: &[Row]) -> bool {
    rows.iter().any(|row| !row.heading && (!row.icon.is_empty() || row.dot.is_some()))
}

/// How wide a sidebar must be to show every row whole in the current
/// language: its widest row (including icon space only when `icon_place`
/// is true, plus label, value, count and insets; or a heading's capitals)
/// and its edge. For a sidebar of a few fixed rows whose words are longer
/// in some languages: a width set for English cut two of the Advanced
/// window's three sections in Russian.
pub fn width(rows: &[Row]) -> f32 {
    let (plain, bold) = (style::ui_font(FontWeight::NORMAL), style::ui_font(FontWeight::BOLD));
    let icon = if icon_place(rows) { 16.0 + m::TIGHT } else { 0.0 };
    let widest = rows
        .iter()
        .map(|row| {
            let value = |size: f32| row.value.as_ref().map_or(0.0, |v| f32::from(style::text_width(v.clone(), size, plain.clone())) + m::SPACING);
            if row.heading {
                f32::from(style::text_width(row.label.to_uppercase(), style::SMALL_SIZE, bold.clone())) + value(style::SMALL_SIZE)
            } else {
                let value = value(style::PLAIN_SIZE);
                let count = row.count.as_ref().map_or(0.0, |(figures, _)| style::count_width(figures) + m::TIGHT);
                icon + f32::from(style::text_width(row.label.clone(), style::PLAIN_SIZE, plain.clone())) + value + count
            }
        })
        .fold(0.0, f32::max);
    // (Its insets either side, and the edge line: a point at most.)
    (m::WINDOW_INSET + widest + m::WINDOW_INSET + 1.0).ceil()
}

/// The sidebar's ground: the panel's, a little darker.
pub fn ground(p: &olo_theme::Palette) -> Hsla {
    style::c(ground_rgba(p))
}

fn ground_rgba(p: &olo_theme::Palette) -> olo_theme::Rgba {
    p.shade(p.panel_background, 1.04)
}

/// The line down its right edge, against what it lists for.
pub fn edge(p: &olo_theme::Palette) -> Hsla {
    style::shade(p, p.panel_background, 1.25)
}

/// What is behind a row's words: the selection where it is chosen (in
/// full colour while its list has the keyboard), a little light under
/// the pointer, else nothing. One answer for a sidebar's rows and for a
/// list drawn on a sidebar's ground (`ColumnListView::bare`), so the two
/// can't come apart.
///
/// The chosen row is the strongest band of the three in every look,
/// with the keyboard and without it. Its selection is worked out over
/// the sidebar's own ground ([`ground`], darker than a panel), so a row
/// chosen without the keyboard stands as far from what is round it as
/// one in any other list. The row under the pointer has none of the
/// selection's colour and half that row's step ([`style::hovered_ground`]).
pub fn row_ground(p: &olo_theme::Palette, selected: bool, focused: bool, hovered: bool) -> Option<Hsla> {
    if selected {
        Some(style::c(style::selection_ground(p, ground_rgba(p), focused)))
    } else if hovered {
        Some(style::c(style::hovered_ground(p, ground_rgba(p))))
    } else {
        None
    }
}

/// The colour behind a row's words, band or bare ground: for an ink that
/// must be read against it (a failed agent's name in red on the
/// selection), in a list drawn on a sidebar's ground.
pub fn row_behind(p: &olo_theme::Palette, selected: bool, focused: bool) -> olo_theme::Rgba {
    if selected { style::selection_ground(p, ground_rgba(p), focused) } else { ground_rgba(p) }
}

/// The colour of a row's words on [`row_ground`].
pub fn row_text(p: &olo_theme::Palette, selected: bool, focused: bool) -> Hsla {
    style::c(if selected { style::selection_text(p, p.panel_text, focused) } else { p.panel_text })
}

type ChooseFn = Rc<dyn Fn(&usize, &mut WindowCx)>;
type EndFn = Rc<dyn Fn(&bool, &mut WindowCx)>;
type PressFn = Rc<dyn Fn(&usize, &mut WindowCx)>;
type SymbolFn = Rc<dyn Fn(&mut olo_interface::Painter, Bounds<Pixels>, &str, Hsla)>;
type PickFn = Rc<dyn Fn(&(usize, Modifiers), &mut WindowCx)>;
type MenuFn = Rc<dyn Fn(&(usize, Point<Pixels>), &mut WindowCx)>;
type AllFn = Rc<dyn Fn(&(), &mut WindowCx)>;
type ReorderFn = Rc<dyn Fn(&(usize, usize), &mut WindowCx)>;

/// How far a press moves before it's a drag (points).
const DRAG: f32 = 4.0;

/// A sidebar filling its box: see the module.
pub struct Sidebar {
    id: SharedString,
    rows: Rc<[Row]>,
    /// None: no row is chosen ([`Sidebar::chosen`]).
    chosen: Option<usize>,
    /// Rows chosen along with `chosen`.
    also: Rc<[usize]>,
    on_choose: Option<ChooseFn>,
    on_past_end: Option<EndFn>,
    on_press: Option<PressFn>,
    symbols: Option<SymbolFn>,
    on_pick: Option<PickFn>,
    on_menu: Option<MenuFn>,
    on_select_all: Option<AllFn>,
    on_reorder: Option<ReorderFn>,
    bare: bool,
    /// Tab passes it by ([`Sidebar::tab_stop`]).
    passed: bool,
    checked: Option<Pixels>,
    /// Its rows name pages (`sections`): one cut short is a fault.
    sections: bool,
    optional_values: bool,
}

// A checked list can lose room when controls above it appear.
type Reveal = (usize, Option<(Pixels, Pixels)>);

/// What a sidebar keeps with its window, by its id.
struct SidebarState {
    focus: FocusHandle,
    scroll: ScrollHandle,
    /// The row last brought into view (the chosen one moves: it's shown).
    revealed: Cell<Option<Reveal>>,
    /// A press on a row (its index, where), and once it's a drag, where
    /// the row would go: the index of the row it would go before (one
    /// past its section's last: after it).
    press: Cell<Option<(usize, Point<Pixels>)>>,
    drop_at: Cell<Option<usize>>,
    /// The top of its rows as last drawn (in the window: scrolled too).
    top: Cell<Pixels>,
}

impl Sidebar {
    /// `chosen` is a row's index (never a heading's).
    pub fn new(id: impl Into<SharedString>, rows: impl Into<Rc<[Row]>>, chosen: usize) -> Sidebar {
        Sidebar {
            id: id.into(),
            rows: rows.into(),
            chosen: Some(chosen),
            also: Rc::from([]),
            on_choose: None,
            on_past_end: None,
            on_press: None,
            symbols: None,
            on_pick: None,
            on_menu: None,
            on_select_all: None,
            on_reorder: None,
            bare: false,
            passed: false,
            checked: None,
            sections: false,
            optional_values: false,
        }
    }

    /// The row chosen, or none: for a sidebar that shares one selection
    /// with a list under it, while that list has it. No row is drawn or
    /// read as selected then, and ↓ goes to its first row, ↑ to its last.
    pub fn chosen(mut self, row: Option<usize>) -> Self {
        self.chosen = row;
        self
    }

    /// ↑ pressed on its first row (false) or ↓ on its last (true): the
    /// app gives the keyboard to what is there, a field over it or a
    /// list under it, so the arrows go down a sidebar of two lists as
    /// down one. Without this the keys stop at its ends.
    pub fn on_past_end(mut self, f: impl Fn(&bool, &mut WindowCx) + 'static) -> Self {
        self.on_past_end = Some(Rc::new(f));
        self
    }

    /// A row pressed with the pointer, chosen before or by this press
    /// (`on_choose` hears that first): the app gives the keyboard to what
    /// the row shows, a page's own list. Chosen with the arrow keys, a
    /// row leaves the keyboard in the sidebar, which goes on down its
    /// rows. Without this a press leaves it in the sidebar too.
    pub fn on_press(mut self, f: impl Fn(&usize, &mut WindowCx) + 'static) -> Self {
        self.on_press = Some(Rc::new(f));
        self
    }

    /// Without its ground and edge: over what's behind it (a list's well:
    /// Passwords' sources).
    pub fn bare(mut self) -> Self {
        self.bare = true;
        self
    }

    /// Whether Tab stops at it (it does, unless told). A sidebar and the
    /// list under it are one stop: the one that holds the selection takes
    /// Tab (`ColumnListView::tab_stop` is the list's), so the keyboard
    /// lands on the chosen row and never in a list with nothing chosen.
    /// A press and the arrow keys still give it the keyboard.
    pub fn tab_stop(mut self, stop: bool) -> Self {
        self.passed = !stop;
        self
    }

    /// Show a flat list of filters below the page list. The current filter gets
    /// a checkmark so the page keeps the only selection band. Each row has a
    /// 16 point icon slot and a 28 point pitch, including the keyboard target.
    /// Pass the height of controls that come and go above the list.
    pub fn checked_scope(mut self, controls: Pixels) -> Self {
        self.checked = Some(controls);
        self
    }

    /// Agents read each page as a Tab with its position among the sections.
    /// A name cut short with "…", or a heading run past its row, is a
    /// fault the review finds ("text-cut"), as a tab's is. Size it with [`width`]. (A list
    /// of things, to-do lists or screens, may be cut: their whole is in a tip.)
    pub fn sections(mut self) -> Self {
        self.sections = true;
        self
    }

    /// Give the name the full row before fitting a live reading at the right.
    /// A reading that won't fit stays in the row's tip and agent value.
    pub fn optional_values(mut self) -> Self {
        self.optional_values = true;
        self
    }

    /// A row is chosen (clicked, or ↑ ↓): its index. (Clicked while
    /// others are chosen with it, it's chosen alone: told again.)
    pub fn on_choose(mut self, f: impl Fn(&usize, &mut WindowCx) + 'static) -> Self {
        self.on_choose = Some(Rc::new(f));
        self
    }

    /// Its rows' icons are the app's own symbols, drawn by `paint` (the
    /// painter, the icon's 16 points, the row's icon name and the ink) in
    /// place of the kit's picture of that name: one quiet ink for all of
    /// them, a heading's, and the row's own words' on a chosen row. For a
    /// sidebar whose rows have counts or lights in colour beside them,
    /// which icons in colour would be read with.
    pub fn symbols(mut self, paint: impl Fn(&mut olo_interface::Painter, Bounds<Pixels>, &str, Hsla) + 'static) -> Self {
        self.symbols = Some(Rc::new(paint));
        self
    }

    /// Rows chosen along with the chosen one, drawn selected too.
    pub fn also(mut self, rows: impl Into<Rc<[usize]>>) -> Self {
        self.also = rows.into();
        self
    }

    /// A row ⌘- or ⇧-clicked: its index and the modifiers (the app adds
    /// it to what's chosen, or the run to it). Without this, such a click
    /// chooses as any does.
    pub fn on_pick(mut self, f: impl Fn(&(usize, Modifiers), &mut WindowCx) + 'static) -> Self {
        self.on_pick = Some(Rc::new(f));
        self
    }

    /// A row secondary-clicked: its index and where (for its menu).
    pub fn on_menu(mut self, f: impl Fn(&(usize, Point<Pixels>), &mut WindowCx) + 'static) -> Self {
        self.on_menu = Some(Rc::new(f));
        self
    }

    /// ⌘A while it has the keyboard.
    pub fn on_select_all(mut self, f: impl Fn(&(), &mut WindowCx) + 'static) -> Self {
        self.on_select_all = Some(Rc::new(f));
        self
    }

    /// Rows dragged into another order, within their section: the row's
    /// index and the index it's to have (both among `rows`, headings
    /// counted), as the app should move it.
    pub fn on_reorder(mut self, f: impl Fn(&(usize, usize), &mut WindowCx) + 'static) -> Self {
        self.on_reorder = Some(Rc::new(f));
        self
    }
}

/// The rows of row `i`'s section: from after the heading before it to
/// the next heading (or the end).
fn section(rows: &[Row], i: usize) -> std::ops::Range<usize> {
    let start = rows[..i].iter().rposition(|r| r.heading).map_or(0, |h| h + 1);
    let end = rows[i..].iter().position(|r| r.heading).map_or(rows.len(), |n| i + n);
    start..end
}

/// Where row `from` would go with the pointer `y` points below the rows'
/// top: the index of the row it would go before, within its section
/// (its end: after the last).
fn drop_slot(rows: &[Row], from: usize, y: f32) -> usize {
    let s = section(rows, from);
    (s.start..s.end).find(|&i| y < top_of(rows, i) + tall_at(rows, i) / 2.0).unwrap_or(s.end)
}

/// The index row `from` is to have, dropped before `slot`.
fn moved_to(from: usize, slot: usize) -> usize {
    if slot > from { slot - 1 } else { slot }
}

/// The row `step` on from `from` (↑ −1, ↓ +1), over headings; from no
/// row, the first going down and the last going up.
fn stepped(rows: &[Row], from: Option<usize>, step: i32) -> Option<usize> {
    let mut i = match from {
        Some(from) => from as i32,
        None if step > 0 => -1,
        None => rows.len() as i32,
    };
    loop {
        i += step;
        if i < 0 || i >= rows.len() as i32 {
            return None;
        }
        if !rows[i as usize].heading {
            return Some(i as usize);
        }
    }
}

impl SidebarState {
    fn new() -> Self {
        Self { focus: FocusHandle::new(), scroll: ScrollHandle::new(), revealed: Cell::new(None), press: Cell::new(None), drop_at: Cell::new(None), top: Cell::new(px(0.0)) }
    }
}

/// What the sidebar `id` keeps with its window.
fn kept(cx: &mut WindowCx, id: &str) -> Rc<SidebarState> {
    cx.keyed_state(SharedString::from(format!("olo-sidebar-{id}")), |_| SidebarState::new())
}

/// Gives the sidebar `id` of this window the keyboard: for the app that
/// hands it on from a list under it ([`Sidebar::on_past_end`], the other
/// way).
pub fn focus(cx: &mut WindowCx, id: &str) {
    kept(cx, id).focus.focus(cx);
}

impl Sidebar {
    /// The sidebar, in the window `cx` is (which keeps its scroller and
    /// its keyboard, by its id).
    pub fn build(self, cx: &mut WindowCx) -> Element {
        let state = kept(cx, &self.id);
        self.with_state(state, cx)
    }

    /// Keep the keyboard and scroll position with the owning view.
    /// Two comparison panes can use the same sidebar ID independently.
    pub fn build_in_view<V: olo_interface::View>(self, cx: &mut olo_interface::Cx<V>) -> Element {
        let state = cx.keyed_view_state(self.id.clone(), |_| SidebarState::new());
        self.with_state(state, cx)
    }

    fn with_state(self, state: Rc<SidebarState>, cx: &mut WindowCx) -> Element {
        let focused = state.focus.contains_focused(cx);
        let Sidebar { id, rows, chosen, also, on_choose, on_past_end, on_press, symbols, on_pick, on_menu, on_select_all, on_reorder, bare, passed, checked, sections, optional_values } = self;
        let scroll = ScrollView::new(&state.scroll).border(false).auto_hide(true);
        let compact = optional_values && scroll.vertical_bar_space() > 0.0;
        let controls = checked.filter(|_| on_reorder.is_none() && !rows.iter().any(|r| r.heading));
        let checked = controls.is_some();
        let pitch = if checked { 28.0 } else { ROW };
        // A checked list's check mark uses the icon space.
        let icons = checked || icon_place(&rows);
        // A resize or extra filters can hide the same checked row.
        let reveal = chosen.map(|chosen| (chosen, controls.map(|h| (cx.viewport_size().height, h))));
        if state.revealed.replace(reveal) != reveal
            && let Some(chosen) = chosen
        {
            let top = if checked { pitch * chosen as f32 } else { top_of(&rows, chosen) };
            state.scroll.reveal_span(px((top - m::TIGHT).max(0.0)), px(top + pitch));
        }
        // Up to its edge line, on device pixels.
        let line = if checked && bare { 0.0 } else { 1.0 / cx.scale_factor() };
        let several = !also.is_empty();
        let tips = id.clone();
        let pages = sections.then(|| rows.iter().filter(|row| !row.heading).count());
        let mut page = 0;
        let list = div().w_full().flex().flex_col().pt(px(if checked { 0.0 } else { m::TIGHT })).children(rows.iter().enumerate().map(|(i, row)| {
            let tall = if checked { pitch } else { tall_at(&rows, i) };
            if row.heading && row.label.is_empty() {
                return div().h(px(tall)).flex_shrink_0();
            }
            let selected = !row.heading && (chosen == Some(i) || also.contains(&i));
            let active = focused && chosen == Some(i);
            let position = (sections && !row.heading).then(|| {
                let here = page;
                page += 1;
                here
            });
            let key = style::key((row, checked, icons, selected, selected && focused, active, position, pages, optional_values, compact));
            let painted = row.clone();
            let symbol = symbols.clone();
            let el = control_canvas(move |g, r, state| {
                let p = theme::palette();
                let (plain, bold) = (style::ui_font(FontWeight::NORMAL), style::ui_font(FontWeight::BOLD));
                let row = &painted;
                if row.heading {
                    // (Low in its row, where it's taller: over its own rows.)
                    let middle = r.bottom() - px(HEADING_MIDDLE);
                    let (left, right) = (r.left() + px(m::WINDOW_INSET), r.right() - px(m::WINDOW_INSET));
                    let t = style::label(g, left, middle, style::Align::Left, row.label.to_uppercase(), style::SMALL_SIZE, bold, style::secondary_text(&p));
                    if sections && t.right() > right + px(0.5) {
                        crate::review::cut_name(g, t, &row.label);
                    }
                    // Counts such as "14 of 39 running" must fit in full.
                    if let Some(v) = &row.value {
                        let room = right - t.right() - px(m::SPACING);
                        let ink = style::secondary_text(&p);
                        if row.middle_cut && room >= style::text_width("…", style::SMALL_SIZE, plain.clone()) {
                            style::label_fit_middle(g, right, middle, style::Align::Right, v.clone(), style::SMALL_SIZE, plain, ink, room);
                        } else if style::text_width(v.clone(), style::SMALL_SIZE, plain.clone()) <= room + px(0.5) {
                            style::label(g, right, middle, style::Align::Right, v.clone(), style::SMALL_SIZE, plain, ink);
                        }
                    }
                    g.agent(agent::Node { role: "Heading", name: Some(row.label.clone()), value: row.value.clone(), bounds: t, enabled: true, ..Default::default() });
                    return;
                }
                if checked && selected && focused {
                    style::frame_rect(g, r, style::c(p.navigation_base));
                } else if let Some(ground) = row_ground(&p, selected && !checked, focused, state.hovered) {
                    style::fill_rect(g, r, ground);
                }
                let text = row_text(&p, selected && !checked, focused);
                let inset = if checked { 2.0 } else { m::WINDOW_INSET };
                let icon = Bounds { origin: point(r.left() + px(inset), r.center().y - px(8.0)), size: size(px(16.0), px(16.0)) };
                if checked && selected {
                    let mark = style::snap_centred(g, icon.center(), 11., 8.);
                    style::check_mark(g, mark, text);
                } else if !checked && let Some(hue) = row.dot {
                    paint_dot(g, icon, p.hue(hue), &p);
                } else if !row.icon.is_empty() {
                    match &symbol {
                        Some(paint) => paint(g, icon, &row.icon, if selected { text } else { style::secondary_text(&p) }),
                        None => {
                            icons::paint(g, icon, &row.icon);
                        }
                    }
                }
                let value = row.value.as_ref().map(|v| (v, style::text_width(v.clone(), style::PLAIN_SIZE, plain.clone())));
                let left = if icons { icon.right() + px(if checked { m::STACK } else { m::TIGHT }) } else { icon.left() };
                // The bar takes part of the usual end inset. Keep one edge
                // for every reading, however wide the current figures are.
                let mut right = r.right() - px(if compact && !checked { m::TIGHT } else { inset });
                // Its count, last: the disc on the middle of the name's
                // capitals, in its own colour on a chosen row too.
                if let Some((figures, fill)) = &row.count {
                    let wide = style::count_width(figures);
                    let caps = style::baseline_at(g, r.center().y, style::PLAIN_SIZE) - px(style::PLAIN_SIZE * style::CAP_HEIGHT / 2.0);
                    style::count(g, right - px(wide), caps, figures, style::c(*fill), style::ink_on(*fill), (r.top(), r.bottom()));
                    right -= px(wide + m::TIGHT);
                }
                let show_dot = checked && row.dot.is_some();
                let reserve = if show_dot { 8.0 + m::TIGHT } else { 0.0 };
                let keep = if optional_values { 0.0 } else { value.map_or(0.0, |(_, w)| f32::from(w) + m::SPACING) };
                let room = (right - px(keep + reserve) - left).max(px(0.0));
                let at = style::label_fit(g, left, r.center().y, style::Align::Left, row.label.clone(), style::PLAIN_SIZE, if checked && selected { bold } else { plain.clone() }, text, room);
                if sections && style::text_width(row.label.clone(), style::PLAIN_SIZE, plain.clone()) > room + px(0.5) {
                    crate::review::cut_name(g, at, &row.label);
                }
                let value = value.filter(|(_, w)| !optional_values || at.right() + px(m::TIGHT + reserve) + *w <= right);
                if let Some((v, _)) = value {
                    // (Read, not disabled: a count, a temperature.)
                    let quiet = if selected && !checked { text } else { style::secondary_text(&p) };
                    style::label(g, right, r.center().y, style::Align::Right, v.clone(), style::PLAIN_SIZE, plain, quiet);
                } else if row.tip.is_none()
                    && let Some(v) = &row.value
                {
                    g.note_cut(format!("{} · {v}", row.label).into(), r);
                }
                if checked && let Some(hue) = row.dot {
                    let gap = value.map_or(0.0, |(_, w)| f32::from(w) + m::TIGHT);
                    style::dot(g, point(right - px(gap + 4.0), r.center().y), 8.0, style::c(p.hue(hue)));
                }
                // (What agents read of it is what a person does: its
                // value, then what its count says, as a tab's is. The
                // tip's words stand for what the tip is about: the count,
                // or the value of a row with no count.)
                let read = match (&row.count, &row.value) {
                    (Some((figures, _)), value) => {
                        let counted = row.tip.clone().unwrap_or_else(|| figures.clone());
                        Some(value.as_ref().map_or(counted.clone(), |value| format!("{value} · {counted}").into()))
                    }
                    (None, value) => row.tip.clone().or_else(|| value.clone()),
                };
                g.agent(agent::Node {
                    role: if sections { "Tab" } else { "ListItem" },
                    name: Some(row.label.clone()),
                    value: read,
                    bounds: r,
                    enabled: true,
                    clickable: true,
                    focused: active,
                    selected: Some(selected),
                    row: position,
                    rows: pages,
                    ..Default::default()
                });
            })
            .paint_key(key)
            .h(px(tall))
            .flex_shrink_0()
            .mr(px(line));
            if row.heading {
                return el;
            }
            let (focus, choose, pick, menu, press) = (state.focus.clone(), on_choose.clone(), on_pick.clone(), on_menu.clone(), on_press.clone());
            let (kept, reorders) = (state.clone(), on_reorder.is_some());
            // (A row's tip waits for the pointer to rest on it: rows are
            // crossed on the way to others.)
            let el = match &row.tip {
                Some(tip) => crate::tip::on_row(el, format!("{tips}-tip-{i}"), tip.clone()),
                None => el,
            };
            el.on_any_mouse_down(move |e, cx| {
                focus.focus(cx);
                // (A press that may become a drag into another order.)
                kept.drop_at.set(None);
                kept.press.set((reorders && e.button == MouseButton::Left && !e.modifiers.modified()).then_some((i, e.position)));
                if e.button == MouseButton::Right {
                    if let Some(f) = &menu {
                        f(&(i, e.position), cx);
                    }
                    return;
                }
                if e.button != MouseButton::Left {
                    return;
                }
                let held = e.modifiers;
                if (held.platform || held.control || held.shift)
                    && let Some(f) = &pick
                {
                    f(&(i, held), cx);
                    return;
                }
                if (chosen != Some(i) || several)
                    && let Some(f) = &choose
                {
                    f(&i, cx);
                }
                if let Some(f) = &press {
                    f(&i, cx);
                }
            })
        }));
        // (Its rows go where their own heights put them; where they start,
        // kept for a drag.)
        let kept = state.clone();
        let grid = canvas(move |g, b| {
            kept.top.set(b.top());
            review::own_grid(g, b)
        })
        .absolute()
        .inset_0();
        // A drag's line, where the row would go.
        let (kept, line_rows) = (state.clone(), rows.clone());
        let drop_line = canvas(move |g, b| {
            let Some(slot) = kept.drop_at.get() else { return };
            let y = b.top() + px(top_of(&line_rows, slot));
            let p = theme::palette();
            let thick = 2.0;
            let r = style::snap_centred(g, point(b.center().x, y), f32::from(b.size.width) - 2.0 * m::TIGHT, thick);
            g.paint_quad(olo_interface::fill(r, style::c(p.control_highlight)).corner_radii(px(thick / 2.0)));
        })
        .paint_key(style::key(state.drop_at.get()))
        .absolute()
        .inset_0();
        let keys_rows = rows.clone();
        let backdrop = canvas(|g, b| {
            let p = theme::palette();
            style::fill_rect(g, b, ground(&p));
            style::vline_left_of(g, b.right(), b.top(), b.bottom(), edge(&p));
        })
        .paint_key(0)
        .absolute()
        .inset_0();
        // A press on a row moved past `DRAG`: the row's new place followed
        // (anywhere in the window), and taken on release.
        let (kept, drag_rows) = (state.clone(), rows.clone());
        let on_drag = move |e: &olo_interface::MouseMoveEvent, cx: &mut WindowCx| {
            let Some((from, at)) = kept.press.get() else { return };
            if e.pressed_button != Some(MouseButton::Left) {
                return;
            }
            let d = e.position - at;
            if kept.drop_at.get().is_none() && (f32::from(d.x).powi(2) + f32::from(d.y).powi(2)).sqrt() < DRAG {
                return;
            }
            let slot = drop_slot(&drag_rows, from, f32::from(e.position.y - kept.top.get()));
            if kept.drop_at.replace(Some(slot)) != Some(slot) {
                cx.invalidate_owner();
            }
        };
        let (kept, done) = (state.clone(), on_reorder.clone());
        let on_release = move |_: &olo_interface::MouseUpEvent, cx: &mut WindowCx| {
            let (press, slot) = (kept.press.take(), kept.drop_at.take());
            if let (Some((from, _)), Some(slot)) = (press, slot) {
                cx.invalidate_owner();
                let to = moved_to(from, slot);
                if to != from
                    && let Some(f) = &done
                {
                    f(&(from, to), cx);
                }
            }
        };
        let on_release_out = on_release.clone();
        let reorders = on_reorder.is_some();
        let mut sidebar = div().id(SharedString::from(format!("sidebar-{id}"))).track_focus(&state.focus);
        if reorders {
            sidebar = sidebar.on_drag_move(on_drag).on_mouse_up(MouseButton::Left, on_release).on_mouse_up_out(MouseButton::Left, on_release_out);
        }
        if !passed {
            sidebar = sidebar.tab_stop();
        }
        sidebar
            // (Its chosen row shows whether it has the keyboard.)
            .on_focus_changed(|_, cx| cx.invalidate_owner())
            .relative()
            .size_full()
            .on_key_down(move |e: &KeyDownEvent, cx| {
                if e.keystroke.key == "a"
                    && (e.keystroke.modifiers.platform || e.keystroke.modifiers.control)
                    && let Some(f) = &on_select_all
                {
                    cx.stop_propagation();
                    f(&(), cx);
                    return;
                }
                if e.keystroke.modifiers.modified() {
                    return;
                }
                // ↑ and ↓ step a row, and past an end hand on. Home and
                // End go to its own first and last row, never past them.
                let (to, past) = match e.keystroke.key.as_str() {
                    "up" => (stepped(&keys_rows, chosen, -1), Some(false)),
                    "down" => (stepped(&keys_rows, chosen, 1), Some(true)),
                    "home" => (stepped(&keys_rows, None, 1), None),
                    "end" => (stepped(&keys_rows, None, -1), None),
                    _ => return,
                };
                cx.stop_propagation();
                match (to, past) {
                    (Some(to), _) => {
                        if chosen != Some(to)
                            && let Some(f) = &on_choose
                        {
                            f(&to, cx);
                        }
                    }
                    (None, Some(down)) => {
                        if let Some(f) = &on_past_end {
                            f(&down, cx);
                        }
                    }
                    (None, None) => {}
                }
            })
            .children((!bare).then_some(backdrop))
            .child(scroll.child(div().relative().w_full().child(grid).child(list).children(reorders.then_some(drop_line))).into_element())
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use olo_interface::{Cx, View, WindowHandle};
    use olo_kit_base::{
        commands::UiNode,
        layout_review::{Fill, Parts, Rect},
    };

    use super::*;
    use crate::widgets::{Column, ColumnListView, ListModel, WARNING_AMBER};

    /// Pages in a sidebar over a bare list of agents on the same ground,
    /// wired as an app wires them: one selection between the two, and the
    /// arrow keys handed from one to the other.
    struct Two {
        page: Option<usize>,
        agents: ListModel,
        /// The ends the keys ran past with nothing there to go to: of the
        /// pages or not, and going down or not.
        stopped: Vec<(bool, bool)>,
        /// How many agents it lists: three fit, eight scroll.
        listed: usize,
        /// Counted up to make the list a new element where it was (what
        /// holds it is keyed by this).
        made: u32,
    }

    #[derive(Clone)]
    enum Past {
        Page(usize),
        Agent,
        Pages(bool),
        Agents(bool),
    }

    const AGENTS: [&str; 8] = ["lead", "builder", "reviewer", "tester", "writer", "painter", "courier", "keeper"];
    const WIDE: f32 = 200.0;

    fn pages() -> Vec<Row> {
        vec![
            Row::new("", "Status").count("2", WARNING_AMBER).tip("2 agents need you"),
            Row::new("", "Activity").value("1,428"),
            Row::heading("Host").value("harbor"),
            Row::new("", "Providers").value("3 hosts").count("18", WARNING_AMBER),
            Row::heading("Agents").value("2 of 3 running"),
        ]
    }

    impl View for Two {
        type Message = Past;

        fn message(&mut self, message: Past, cx: &mut Cx<Self>) {
            match message {
                Past::Page(row) => {
                    self.page = Some(row);
                    self.agents.state_mut().selected.clear();
                }
                Past::Agent => {
                    if self.agents.state().single().is_some() {
                        self.page = None;
                    }
                }
                Past::Pages(true) => {
                    self.page = None;
                    self.agents.state_mut().select(0);
                    self.agents.focus(cx);
                }
                Past::Agents(false) => {
                    self.page = pages().iter().rposition(|row| !row.heading);
                    self.agents.state_mut().selected.clear();
                    focus(cx, "pages");
                }
                Past::Pages(down) => self.stopped.push((true, down)),
                Past::Agents(down) => self.stopped.push((false, down)),
            }
            cx.invalidate();
        }

        fn body(&mut self, cx: &mut Cx<Self>) -> Element {
            let rows = pages();
            let tall = height(&rows);
            // (One Tab stop between the two: the one with the chosen row.)
            let agent = self.agents.state().single().is_some();
            let pages = Sidebar::new("pages", rows, 0)
                .chosen(self.page)
                .bare()
                .tab_stop(!agent)
                .on_choose(cx.msg_with(|row: &usize| Past::Page(*row)))
                .on_past_end(cx.msg_with(|down: &bool| Past::Pages(*down)))
                .build(cx);
            let agents = ColumnListView::new(cx, "agents", &self.agents, [Column::new("Agent", 120.0)], self.listed, |_: &Self, cell, g| cell.text(g, AGENTS[cell.row]))
                .no_header()
                .bare()
                .tab_stop(agent)
                .row_height(TWO_LINE_ROW)
                .on_select(cx.msg(Past::Agent))
                .on_past_end(cx.msg_with(|down: &bool| Past::Agents(*down)));
            // (The sidebar's rows stop a device pixel short of its edge
            // line: so does the list, as an app lays it.)
            let line = 1.0 / cx.scale_factor();
            let agents = div().id(format!("agents {}", self.made)).flex_1().min_h_0().mr(px(line)).child(agents);
            let side = div().w(px(WIDE)).h_full().flex_shrink_0().flex().flex_col().child(div().h(px(tall)).flex_shrink_0().child(pages)).child(agents);
            div().size_full().flex().flex_row().child(side).child(div().flex_1()).into_element()
        }
    }

    const HANG_GUARD: Duration = crate::lint::DRAWN_GUARD;

    fn two() -> WindowHandle<Two> {
        crate::open_window(crate::WindowOptions::new("Two", 420.0, 320.0), |_| Two { page: Some(0), agents: ListModel::new(false), stopped: Vec::new(), listed: 3, made: 0 })
    }

    /// The window at `scale`, once the display has given it: asked again
    /// until it has (the display's answer is on its way, and the guard
    /// only ends a test where it never comes).
    fn at_scale(window: &WindowHandle<Two>, scale: f32) {
        let began = Instant::now();
        while crate::lint::on(window, move |cx| {
            cx.set_headless_scale(scale);
            cx.scale_factor() == scale
        }) != Some(true)
        {
            assert!(began.elapsed() < HANG_GUARD, "{scale}×: never taken");
            std::thread::sleep(Duration::from_millis(3));
        }
    }

    /// What agents read of the window once it has drawn what changed
    /// (`lint::drawn`): asked after what was pressed reached its looper,
    /// so one answer, with no asking again.
    fn read<V: View>(window: &WindowHandle<V>) -> Vec<UiNode> {
        crate::lint::drawn(window, |cx| crate::agent::tree(cx).nodes)
    }

    /// The rows agents read as selected, pages and agents alike.
    fn selected(nodes: &[UiNode]) -> Vec<String> {
        nodes.iter().filter(|n| matches!(n.role.as_str(), "ListItem" | "Row") && n.selected == Some(true)).map(|n| n.name.clone().unwrap_or_default()).collect()
    }

    /// The rows the window shows selected, once it has drawn.
    fn selects(window: &WindowHandle<Two>) -> Vec<String> {
        selected(&read(window))
    }

    /// The row agents call `name`: where it is.
    fn row(nodes: &[UiNode], name: &str) -> Rect {
        let n = nodes.iter().find(|n| matches!(n.role.as_str(), "ListItem" | "Row") && n.name.as_deref() == Some(name)).unwrap_or_else(|| panic!("no row named {name}"));
        Rect::from_min_size(olo_kit_base::layout_review::pos2(n.x, n.y), n.width, n.height)
    }

    /// A key pressed, through the display to what has the keyboard.
    fn key(window: &WindowHandle<Two>, name: &'static str) {
        crate::lint::on(window, move |cx| cx.headless_key(name)).expect("the window answers").recv_timeout(HANG_GUARD).expect("the display took the key");
    }

    /// The pointer moved to `at`, and with `press` a click there.
    fn point_at(window: &WindowHandle<Two>, at: olo_kit_base::layout_review::Pos2, press: bool) {
        let at = point(px(at.x), px(at.y));
        crate::lint::on(window, move |cx| cx.headless_move(at, None, Default::default())).expect("the window answers").recv_timeout(HANG_GUARD).expect("the display took the move");
        for down in [true, false].into_iter().filter(|_| press) {
            crate::lint::on(window, move |cx| cx.headless_button(at, MouseButton::Left, down)).expect("the window answers").recv_timeout(HANG_GUARD).expect("the display took the button");
        }
    }

    /// Everything the window fills, once it has drawn what changed.
    fn fills(window: &WindowHandle<Two>) -> Vec<Fill> {
        crate::lint::drawn(window, crate::review::drawn_parts).fills
    }

    /// The band drawn behind the row at `row` (its selection, or the
    /// light under the pointer): the fill as tall as the row that holds
    /// its middle.
    fn band(window: &WindowHandle<Two>, row: Rect) -> Option<Fill> {
        fills(window).into_iter().find(|f| f.rect.contains(row.center()) && (f.rect.height() - row.height()).abs() < 0.6 && f.rect.width() > row.width() / 2.0)
    }

    /// What the window fills again for a turn of the wheel, `down` points
    /// with the pointer at `at`. Only the drawings the wheel marks are
    /// run, so a band found here was drawn again where the rows now are.
    /// (`fills` draws everything again, and would find the right row lit
    /// whether the list had it drawn again or not.)
    fn drawn_for_wheel(window: &WindowHandle<Two>, at: olo_kit_base::layout_review::Pos2, down: f32) -> Vec<Fill> {
        let at = point(px(at.x), px(at.y));
        let turned = crate::lint::on(window, move |cx| {
            cx.set_paint_ext(Some(Box::new(Parts::default())));
            cx.headless_wheel(at, point(px(0.0), px(down)))
        });
        turned.expect("the window answers").recv_timeout(HANG_GUARD).expect("the display took the wheel");
        crate::lint::drawn(window, |cx| cx.set_paint_ext(None).and_then(|parts| parts.downcast::<Parts>().ok()).expect("what the window drew for the wheel").fills)
    }

    /// A colour in CIE L*a*b*: its lightness, and where it is between
    /// green and red and between blue and yellow.
    fn lab(c: Hsla) -> [f32; 3] {
        let c = c.to_rgb();
        let f = |v: f32| if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) };
        let (r, g, b) = (f(c.r), f(c.g), f(c.b));
        let (x, y, z) = ((0.4124 * r + 0.3576 * g + 0.1805 * b) / 0.95047, 0.2126 * r + 0.7152 * g + 0.0722 * b, (0.0193 * r + 0.1192 * g + 0.9505 * b) / 1.08883);
        let t = |v: f32| if v > 0.008856 { v.cbrt() } else { 7.787 * v + 16.0 / 116.0 };
        [116.0 * t(y) - 16.0, 500.0 * (t(x) - t(y)), 200.0 * (t(y) - t(z))]
    }

    /// In every look, light and dark, the chosen row is the strongest
    /// band in a sidebar, with the keyboard and without it, and in a
    /// list a program draws on a plain panel with the same two colours
    /// (Mail's mailboxes). The row under the pointer goes the way the
    /// row chosen without the keyboard goes from the ground (darker, or
    /// lighter) and stops short of it in lightness. In colour it is at
    /// most seven tenths as far from the ground as either chosen row,
    /// and far enough to be seen. (In the light looks a row chosen
    /// without the keyboard was paler than the row under the pointer,
    /// which read as the chosen one: Preferences' General beside a lit
    /// Appearance, 2026-12-17. In the dark looks the row under the
    /// pointer was darker than the ground, where the selection is
    /// lighter.)
    #[test]
    fn the_chosen_row_is_the_strongest_band_in_every_look() {
        let mut faults = Vec::new();
        for theme in olo_theme::looks::THEMES {
            for mode in [olo_theme::ThemeMode::Light, olo_theme::ThemeMode::Dark] {
                let p = olo_theme::looks::palette(theme.id, mode);
                let row = |selected, focused, hovered| lab(row_ground(&p, selected, focused, hovered).expect("a band"));
                let on_panel = |focused| lab(style::c(style::selection_ground(&p, p.panel_background, focused)));
                let lists = [
                    ("a sidebar", lab(ground(&p)), row(false, false, true), row(true, false, false), row(true, true, false)),
                    ("a list on a panel", lab(style::c(p.panel_background)), lab(style::c(style::hovered_ground(&p, p.panel_background))), on_panel(false), on_panel(true)),
                ];
                for (list, ground, lit, chosen, typed) in lists {
                    let far = |c: [f32; 3]| ((c[0] - ground[0]).powi(2) + (c[1] - ground[1]).powi(2) + (c[2] - ground[2]).powi(2)).sqrt();
                    let (lighter, chosen_lighter) = (lit[0] - ground[0], chosen[0] - ground[0]);
                    let which = format!("{} {mode:?}, {list}", theme.id);
                    // (Where a look's selection stands out by its colour and is
                    // within 2.5 of the ground in lightness, the row under the
                    // pointer may be as light: it is at the least step seen.)
                    if lighter * chosen_lighter <= 0.0 || (lighter.abs() >= chosen_lighter.abs() && lighter.abs() > 2.5) {
                        faults.push(format!("{which}: the row under the pointer is {lighter:+.1} in lightness from the ground, the row chosen without the keyboard {chosen_lighter:+.1}"));
                    }
                    if far(lit) > 0.7 * far(chosen).min(far(typed)) {
                        faults.push(format!("{which}: the row under the pointer is {:.1} from the ground in colour, the chosen row {:.1} without the keyboard and {:.1} with it", far(lit), far(chosen), far(typed)));
                    }
                    if far(lit) < 1.5 {
                        faults.push(format!("{which}: the row under the pointer is {:.1} from the ground in colour: not seen", far(lit)));
                    }
                }
            }
        }
        assert!(faults.is_empty(), "{}", faults.join("\n"));
    }

    /// In every look, light and dark, on a sidebar's ground, a panel's
    /// and the look's own list ground: the row chosen with the keyboard
    /// stands a step further from the ground than the unfocused row and
    /// on the same side of it in lightness, the unfocused row keeps a
    /// minimum step, selection text remains readable on the focused row,
    /// and a white list keeps the look's own selection. The order also
    /// holds under Night Light, which screenshots do not capture; this
    /// test applies the default 3,600 K gains (`night::white_point`).
    /// (On a sidebar the look's own selection was lighter than the
    /// unfocused row in 26 of the 28 light looks, so clicking into the
    /// list made the chosen row fade; in four it was lighter than the
    /// sidebar itself, in the BeOS look the two rows were the same grey,
    /// and Nord's dark unfocused row stood 3.7 from a panel.)
    #[test]
    fn the_row_with_the_keyboard_is_the_deeper_band_in_every_look() {
        const NIGHT: [f32; 3] = [1.0, 0.769, 0.585];
        let mut faults = Vec::new();
        for theme in olo_theme::looks::THEMES {
            for mode in [olo_theme::ThemeMode::Light, olo_theme::ThemeMode::Dark] {
                let p = olo_theme::looks::palette(theme.id, mode);
                for (list, ground) in [("a sidebar", ground_rgba(&p)), ("a panel", p.panel_background), ("a list", p.list_background)] {
                    let (without, with) = (style::selection_ground(&p, ground, false), style::selection_ground(&p, ground, true));
                    let which = format!("{} {mode:?}, {list}", theme.id);
                    for (when, gains, step) in [("by day", [1.0; 3], 2.5), ("at night", NIGHT, 1.5)] {
                        let seen = |c: olo_theme::Rgba| lab(style::c([(c[0] as f32 * gains[0]).round() as u8, (c[1] as f32 * gains[1]).round() as u8, (c[2] as f32 * gains[2]).round() as u8, c[3]]));
                        let (g, u, f) = (seen(ground), seen(without), seen(with));
                        let far = |c: [f32; 3]| ((c[0] - g[0]).powi(2) + (c[1] - g[1]).powi(2) + (c[2] - g[2]).powi(2)).sqrt();
                        if far(f) < far(u) + step {
                            faults.push(format!("{which}, {when}: the row with the keyboard is {:.1} from the ground in colour, the row without it {:.1}", far(f), far(u)));
                        }
                        if (f[0] - g[0]) * (u[0] - g[0]) <= 0.0 {
                            faults.push(format!("{which}, {when}: the row with the keyboard is {:+.1} in lightness from the ground, the row without it {:+.1}", f[0] - g[0], u[0] - g[0]));
                        }
                        if when == "by day" && far(u) < 5.5 {
                            faults.push(format!("{which}: the row without the keyboard is {:.1} from the ground in colour", far(u)));
                        }
                    }
                    let reads = olo_theme::contrast(p.list_selected_item_text, with);
                    if reads < 4.5 {
                        faults.push(format!("{which}: the selection's words are {reads:.1}:1 on the row with the keyboard"));
                    }
                    if ground == olo_theme::WHITE && with != p.list_selected_background {
                        faults.push(format!("{which}: a white list's row with the keyboard is {with:?}, the look's selection {:?}", p.list_selected_background));
                    }
                }
            }
        }
        assert!(faults.is_empty(), "{}", faults.join("\n"));
    }

    /// A person's own colours (Preferences ▸ Themes ▸ Customize…) keep
    /// both rows. On a sidebar's ground, a panel's and the look's list
    /// ground, the row chosen without the keyboard stands a step off the
    /// ground and the row chosen with it a step further the same way.
    /// The row under the pointer stops short of both. A row's own words
    /// can be read on the row without the keyboard, and the selection's
    /// words on the keyboard's row wherever they can be read on the
    /// ground. The row under the pointer goes the way the chosen row
    /// goes and leaves the words readable. It stops short on vivid
    /// panels and towards a vivid ink too, where a small step in
    /// lightness is a long way in colour. A highlight that stands clear
    /// of its panels stays the keyboard's row, lighter than them or
    /// darker, and where Documents and the highlight are of different
    /// hues too. A highlight the colour of its panels, or close to it,
    /// leaves grey steps towards the ink, or away from it where a grey
    /// ink could not be read on them. An ink only just read on white
    /// leaves the look's own rows, a white list's selection among them:
    /// no row there can hold its words. (With Panels #c8c8c8 and Highlight
    /// #c0c0c0, giving a list the keyboard left its chosen row the
    /// sidebar's own grey. So did a dark look with Panels #282828,
    /// Documents #242424 and Highlight #272727. Each search ended on a
    /// colour no further from the ground than where it began.)
    /// The first case changes the highlight alone, so its sidebar has
    /// the stock look's ground: the rows kept for the stock look must
    /// not be given for it.
    #[test]
    fn a_persons_own_colours_keep_both_rows() {
        use olo_theme::ThemeMode::{Dark, Light};
        /// Where a case's rows must go on a sidebar and on a panel.
        #[derive(PartialEq)]
        enum Rows {
            /// Grey steps towards the ink.
            TowardsInk,
            /// Grey steps away from the ink.
            AwayFromInk,
            /// The highlight itself with the keyboard.
            Highlight,
            /// The stock look's own rows, on every ground: no row can
            /// hold the ink's words.
            Own,
            /// Either, by what can be read.
            Either,
        }
        let stock = olo_theme::looks::palette("classic", Light);
        let side = ground_rgba(&stock);
        let stock_rows = (style::selection_ground(&stock, side, false), style::selection_ground(&stock, side, true));
        let as_its_sidebar = format!("#{:02x}{:02x}{:02x}", side[0], side[1], side[2]);
        let cases = [
            ("a highlight the colour of its sidebar", Light, vec![("highlight", as_its_sidebar.as_str())], Rows::TowardsInk),
            ("grey panels and a highlight as light", Light, vec![("panel", "#c8c8c8"), ("document", "#ffffff"), ("highlight", "#c0c0c0")], Rows::TowardsInk),
            ("grey panels and a highlight a shade darker", Light, vec![("panel", "#c8c8c8"), ("document", "#ffffff"), ("highlight", "#b6b6b6")], Rows::TowardsInk),
            ("a highlight paler than its panels", Light, vec![("panel", "#dcdcdc"), ("highlight", "#fff2a8")], Rows::Highlight),
            ("grey panels, a highlight as light and a grey ink", Light, vec![("panel", "#c8c8c8"), ("document", "#ffffff"), ("highlight", "#c0c0c0"), ("ink", "#4b4b4b")], Rows::AwayFromInk),
            ("documents and a highlight of different hues", Light, vec![("panel", "#d5d5d5"), ("document", "#9ac5e2"), ("highlight", "#ff6600")], Rows::Highlight),
            ("a dark look in one grey", Dark, vec![("panel", "#282828"), ("document", "#242424"), ("highlight", "#272727")], Rows::TowardsInk),
            ("a dark look whose highlight is darker than its panels", Dark, vec![("panel", "#282828"), ("document", "#242424"), ("highlight", "#101010")], Rows::Highlight),
            ("an ink only just read on white", Light, vec![("ink", "#767676")], Rows::Own),
            ("yellow panels, a paler highlight and a grey ink", Light, vec![("panel", "#ffff00"), ("highlight", "#ffff80"), ("ink", "#707070")], Rows::Either),
            ("grey panels, a highlight their colour and a blue ink", Light, vec![("panel", "#dcdcdc"), ("highlight", "#dcdcdc"), ("ink", "#0000ff")], Rows::Either),
            ("a light look with dark panels and light ink", Light, vec![("panel", "#303030"), ("document", "#202020"), ("ink", "#e8e8e8")], Rows::Either),
            ("a dark look with light panels and dark ink", Dark, vec![("panel", "#d8d8d8"), ("document", "#ffffff"), ("ink", "#202020")], Rows::Either),
        ];
        let of = |c: olo_theme::Rgba| lab(style::c(c));
        let mut faults = Vec::new();
        for (case, mode, colours, rows) in cases {
            let mut custom = olo_theme::looks::Custom::default();
            for (role, colour) in colours {
                custom.colors_mut(mode).insert(role.into(), colour.into());
            }
            let p = olo_theme::looks::customized("classic", &custom, mode);
            for (list, ground) in [("a sidebar", ground_rgba(&p)), ("a panel", p.panel_background), ("a list", p.list_background)] {
                let (without, with) = (style::selection_ground(&p, ground, false), style::selection_ground(&p, ground, true));
                let which = format!("{case}, {list}");
                // (How far each stands from the ground, in CIE L*a*b*.)
                let from = of(ground);
                let off = |c: olo_theme::Rgba| [of(c)[0] - from[0], of(c)[1] - from[1], of(c)[2] - from[2]];
                let far = |c: olo_theme::Rgba| off(c).iter().map(|v| v * v).sum::<f32>().sqrt();
                let under = style::hovered_ground(&p, ground);
                let (chosen, typed, lit) = (far(without), far(with), far(under));
                if chosen < 5.5 {
                    faults.push(format!("{which}: the row without the keyboard is {chosen:.1} from the ground"));
                }
                let same_way = off(without).iter().zip(off(with)).map(|(a, b)| a * b).sum::<f32>() > 0.0;
                if typed < chosen + 2.5 || !same_way {
                    faults.push(format!("{which}: the row with the keyboard is {typed:.1} from the ground, the row without it {chosen:.1} (the same way: {same_way})"));
                }
                if lit < 1.5 || lit > 0.7 * chosen {
                    faults.push(format!("{which}: the row under the pointer is {lit:.1} from the ground, the row chosen without the keyboard {chosen:.1}"));
                }
                // (It goes the chosen row's way, where that row is the
                // pointer's least step from the ground in lightness.)
                let (lighter, chosen_lighter) = (off(under)[0], off(without)[0]);
                if chosen_lighter.abs() >= 2.0 && lighter * chosen_lighter <= 0.0 {
                    faults.push(format!("{which}: the row under the pointer is {lighter:+.1} in lightness from the ground, the chosen row {chosen_lighter:+.1}"));
                }
                // (Where they can be read on the ground itself. A dark look
                // makes its selection's words towards white whatever its
                // ink, so on light panels they can't be read there either.)
                let (reads, on_ground) = (olo_theme::contrast(p.list_selected_item_text, with), olo_theme::contrast(p.list_selected_item_text, ground));
                if rows != Rows::Own && on_ground >= 4.5 && reads < 4.5 {
                    faults.push(format!("{which}: the selection's words are {reads:.1}:1 on the row with the keyboard, {on_ground:.1}:1 on the ground"));
                }
                // (And a row's own words on the row without it and on the
                // row under the pointer.)
                for (row, on) in [("the row without the keyboard", without), ("the row under the pointer", under)] {
                    let (own, on_ground) = (olo_theme::contrast(p.panel_text, on), olo_theme::contrast(p.panel_text, ground));
                    if rows != Rows::Own && on_ground >= 4.5 && own < 4.5 {
                        faults.push(format!("{which}: a row's own words are {own:.1}:1 on {row}, {on_ground:.1}:1 on the ground"));
                    }
                }
                let stock_here = (style::selection_ground(&stock, ground, false), style::selection_ground(&stock, ground, true));
                if rows == Rows::Own && (without, with) != stock_here {
                    faults.push(format!("{which}: its rows are {:?}, the stock look's {stock_here:?}", (without, with)));
                }
                if rows != Rows::Own && ground == side && (without, with) == stock_rows {
                    faults.push(format!("{which}: its rows are the stock look's, {stock_rows:?}"));
                }
                if list == "a list" {
                    continue;
                }
                // (Which way its rows go, in lightness towards the ink.)
                let to_ink = (of(p.panel_text)[0] - from[0]).signum();
                let (down, further) = (off(without)[0] * to_ink, off(with)[0] * to_ink);
                if rows == Rows::TowardsInk && (down < 5.5 || further < down + 2.5) {
                    faults.push(format!("{which}: its rows are {down:+.1} and {further:+.1} in lightness towards the ink"));
                }
                if rows == Rows::AwayFromInk && (down > -5.5 || further > down - 2.5) {
                    faults.push(format!("{which}: its rows are {down:+.1} and {further:+.1} in lightness towards the ink, where its words can't be read"));
                }
                if rows == Rows::Highlight && with != p.menu_selected_background {
                    faults.push(format!("{which}: the row with the keyboard is {with:?}, the look's highlight {:?}", p.menu_selected_background));
                }
            }
        }
        assert!(faults.is_empty(), "{}", faults.join("\n"));
    }

    /// A sidebar whose rows are `rows`, 200 points wide.
    struct Listed {
        rows: Vec<Row>,
    }

    impl View for Listed {
        type Message = ();

        fn body(&mut self, cx: &mut Cx<Self>) -> Element {
            let list = Sidebar::new("listed", self.rows.clone(), 1).build(cx);
            div().size_full().flex().flex_row().child(div().w(px(200.0)).h_full().flex_shrink_0().child(list)).child(div().flex_1()).into_element()
        }
    }

    /// A sidebar of names alone (a window's sections) starts them at its
    /// inset, where its headings start, and is measured without an icon's
    /// place. One with an icon or a dot on any row keeps the place on
    /// every row, so its names line up. (Every sidebar kept the place:
    /// the five sections of Armada's Advanced window stood 22 points in
    /// from the inset and looked like missing icons.) The test reads
    /// each name from its row, because `Row::new` puts it in the language
    /// the run is in.
    #[test]
    fn names_start_at_the_inset_where_no_row_has_an_icon() {
        let _lint = crate::lint::Lint::new();
        let names = || vec![Row::heading("Agent"), Row::new("", "Reminders"), Row::new("", "Keep It Going")];
        let mut dotted = names();
        dotted.push(Row::new("", "Conversation").dot(olo_theme::Hue::Blue));
        let mut pictured = names();
        pictured.push(Row::new("application", "Conversation"));
        let place = 16.0 + m::TIGHT;
        for (which, rows, inset) in [("names alone", names(), m::WINDOW_INSET), ("one row with a dot", dotted, m::WINDOW_INSET + place), ("one row with an icon", pictured, m::WINDOW_INSET + place)] {
            let measured = width(&rows);
            let heading = rows[0].label.to_uppercase();
            let labels: Vec<SharedString> = rows[1..].iter().map(|row| row.label.clone()).collect();
            let window = crate::open_window(crate::WindowOptions::new("Listed", 320.0, 160.0), move |_| Listed { rows });
            let parts = crate::lint::drawn(&window, crate::review::drawn_parts);
            let left = |label: &str| parts.texts.iter().find(|t| t.label == label).unwrap_or_else(|| panic!("{which}: “{label}” isn't drawn: {:?}", parts.texts)).rect.left();
            assert!((left(&heading) - m::WINDOW_INSET).abs() <= 0.5, "{which}: the heading starts at {}", left(&heading));
            for name in &labels {
                assert!((left(name) - inset).abs() <= 0.5, "{which}: “{name}” starts at {}, not {inset}", left(name));
            }
            let longest = labels.iter().map(|name| f32::from(style::text_width(name.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL)))).fold(0.0, f32::max);
            assert_eq!(measured, (inset + longest + m::WINDOW_INSET + 1.0).ceil(), "{which}: the width its rows need");
            window.close();
        }
    }

    /// A sidebar `wide` points wide whose heading has a value.
    struct Narrow {
        wide: f32,
        rows: Vec<Row>,
    }

    fn counted() -> Vec<Row> {
        vec![Row::heading("Agents").value("14 of 39 running"), Row::new("", "One")]
    }

    impl View for Narrow {
        type Message = ();

        fn body(&mut self, cx: &mut Cx<Self>) -> Element {
            let list = Sidebar::new("narrow", self.rows.clone(), 1).sections().build(cx);
            div().size_full().flex().flex_row().child(div().w(px(self.wide)).h_full().flex_shrink_0().child(list)).child(div().flex_1()).into_element()
        }
    }

    /// A heading's value is drawn whole at the heading's right while the
    /// sidebar has room for both, and not at all once it hasn't: never
    /// over the heading's words and never cut short. Agents read it
    /// either way. (How many agents are running is said beside “Agents”,
    /// and in a language of longer words it must not land on the
    /// heading.)
    #[test]
    fn a_heading_s_value_gives_way_whole_to_the_heading() {
        let _lint = crate::lint::Lint::new();
        let room = width(&counted());
        for (wide, there) in [(room, true), (room - 4.0, false)] {
            let window = crate::open_window(crate::WindowOptions::new("Narrow", wide + 100.0, 120.0), move |_| Narrow { wide, rows: counted() });
            let nodes = read(&window);
            assert!(nodes.iter().any(|n| n.role == "Tab" && n.name.as_deref() == Some("One") && n.selected == Some(true) && n.row == Some(0) && n.rows == Some(1)));
            let said = nodes.iter().find(|n| n.role == "Heading").and_then(|n| n.value.clone());
            assert_eq!(said.as_deref(), Some("14 of 39 running"), "{wide}: what agents read of the heading");
            let parts = crate::lint::drawn(&window, crate::review::drawn_parts);
            let heading = parts.texts.iter().find(|t| t.label == "AGENTS").unwrap_or_else(|| panic!("{wide}: the heading is cut or not drawn: {:?}", parts.texts));
            let value = parts.texts.iter().find(|t| t.label.contains("running"));
            assert_eq!(value.map(|t| t.label.as_str()), there.then_some("14 of 39 running"), "{wide}: the value, whole or not at all");
            if let Some(value) = value {
                assert!(value.rect.left() >= heading.rect.right() + m::SPACING - 0.5, "{wide}: the value at {:?} is on the heading at {:?}", value.rect, heading.rect);
                assert!(value.rect.right() <= wide - m::WINDOW_INSET + 0.5, "{wide}: the value at {:?} runs past the rows' inset", value.rect);
            }
            window.close();
        }
    }

    #[test]
    fn a_host_heading_keeps_both_ends_of_a_long_identifier() {
        let _lint = crate::lint::Lint::new();
        let host = "builder.example.internal-09";
        let window = crate::open_window(crate::WindowOptions::new("Host", 300., 120.), move |_| Narrow { wide: 174., rows: vec![Row::heading("Host").identifier(host), Row::new("", "Status")] });
        let nodes = read(&window);
        assert!(nodes.iter().any(|n| n.role == "Heading" && n.value.as_deref() == Some(host)));
        let ink = crate::lint::drawn(&window, crate::review::drawn_text);
        assert!(ink.iter().any(|t| t.label.starts_with('b') && t.label.contains('…') && t.label.ends_with("09")), "{ink:?}");
        window.close();
    }

    /// A sidebar of pages and a bare list of agents under it are one
    /// list to the keyboard and to agents: a row's count and a heading's
    /// value are read, one row of the two is selected and never one of
    /// each, and ↓ and ↑ go from the pages into the agents and back
    /// without a stop. (Agent Armada's pages and its agents were two
    /// lists with a selection each, and the arrow keys stopped at the
    /// last page.)
    #[test]
    fn a_sidebar_and_the_list_under_it_share_one_selection_and_the_arrow_keys() {
        let _lint = crate::lint::Lint::new();
        let window = two();
        at_scale(&window, 1.0);
        let nodes = read(&window);
        assert_eq!(selected(&nodes), ["Status"]);
        // What agents read: a count's tip as its row's value, a value and
        // then the figures of a count with no tip, a plain value, and a
        // heading's value.
        let said = |role: &str, name: &str| nodes.iter().find(|n| n.role == role && n.name.as_deref() == Some(name)).unwrap_or_else(|| panic!("no {role} named {name}")).value.clone();
        assert_eq!(said("ListItem", "Status").as_deref(), Some("2 agents need you"));
        assert_eq!(said("ListItem", "Providers").as_deref(), Some("3 hosts · 18"));
        assert_eq!(said("ListItem", "Activity").as_deref(), Some("1,428"));
        assert_eq!(said("Heading", "Agents").as_deref(), Some("2 of 3 running"));
        assert_eq!(said("Heading", "Host").as_deref(), Some("harbor"));

        // A click gives the pages the keyboard. ↓ steps over the heading,
        // and from the last page goes on to the first agent: no page is
        // selected then.
        point_at(&window, row(&nodes, "Activity").center(), true);
        assert_eq!(selects(&window), ["Activity"]);
        key(&window, "down");
        assert_eq!(selects(&window), ["Providers"]);
        key(&window, "down");
        assert_eq!(selects(&window), ["lead"], "↓ on the last page goes to the first agent");
        // (The agents have the keyboard now: the next ↓ is theirs.)
        key(&window, "down");
        assert_eq!(selects(&window), ["builder"]);
        // ↑ from the first agent goes back to the last page, which has
        // the keyboard again.
        key(&window, "up");
        assert_eq!(selects(&window), ["lead"]);
        key(&window, "up");
        assert_eq!(selects(&window), ["Providers"], "↑ on the first agent goes to the last page");
        key(&window, "up");
        assert_eq!(selects(&window), ["Activity"]);

        // Past the first page and past the last agent there is nothing:
        // the app hears, and the selection stays.
        key(&window, "up");
        assert_eq!(selects(&window), ["Status"]);
        key(&window, "up");
        let agents = read(&window);
        assert_eq!(selected(&agents), ["Status"]);
        point_at(&window, row(&agents, "reviewer").center(), true);
        assert_eq!(selects(&window), ["reviewer"], "a click on an agent takes the selection from the page");
        key(&window, "down");
        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |two, _| {
            let _ = tx.send(two.stopped.clone());
        });
        assert_eq!(rx.recv_timeout(HANG_GUARD).expect("the window answers"), [(true, false), (false, true)], "the ends with nothing past them");
        assert_eq!(selects(&window), ["reviewer"]);
        window.close();
    }

    /// Tab lands on the chosen row, whichever of the two lists has it.
    /// (With an agent chosen, Tab stopped at the pages first, where no
    /// row was chosen and nothing showed the keyboard; with a page
    /// chosen, a second Tab went into the agents with no agent chosen.)
    #[test]
    fn tab_stops_once_at_a_sidebar_and_its_list_on_the_chosen_row() {
        let _lint = crate::lint::Lint::new();
        let window = two();
        at_scale(&window, 1.0);
        // A page is chosen and nothing has the keyboard. Tab gives it to
        // the pages, and a second Tab leaves it there: ↓ moves the page.
        assert_eq!(selects(&window), ["Status"]);
        key(&window, "tab");
        key(&window, "tab");
        key(&window, "down");
        assert_eq!(selects(&window), ["Activity"], "Tab stays with the pages while a page is chosen");
        let focused = || read(&window).into_iter().filter(|n| n.role == "ListItem" && n.focused).filter_map(|n| n.name).collect::<Vec<_>>();
        assert_eq!(focused(), ["Activity"]);
        // An agent is chosen, and the keyboard is taken away. Tab gives
        // it to the agents: ↓ moves the agent, and no page is chosen.
        point_at(&window, row(&read(&window), "builder").center(), true);
        assert_eq!(selects(&window), ["builder"]);
        assert!(focused().is_empty());
        crate::lint::on(&window, |cx| cx.blur()).expect("the window answers");
        key(&window, "tab");
        key(&window, "down");
        assert_eq!(selects(&window), ["reviewer"], "Tab goes to the agents while an agent is chosen");
        window.close();
    }

    /// A bare list's rows are selected and lit under the pointer as the
    /// sidebar's rows over it are: the band in the same colour, from the
    /// same left edge to the same right edge, as tall as its row, at 1×
    /// and at 2×. The row lit is the one under the pointer after the
    /// view is made again and the wheel turns the rows under it, and a
    /// list scrolled off its top has the sidebar's edge line across it.
    /// (A list in its well under a sidebar's rows was a second kind of
    /// list: its band was another blue, stopped inside a frame, and
    /// nothing lit under the pointer.)
    #[test]
    fn a_bare_list_s_rows_are_banded_and_lit_as_the_sidebar_s() {
        let _lint = crate::lint::Lint::new();
        let window = two();
        let mut faults = Vec::new();
        for scale in [1.0f32, 2.0] {
            at_scale(&window, scale);
            // (Two bands from the same edge to the same edge; `alike`, in
            // one colour too.)
            let same = |what: &str, a: Option<Fill>, b: Option<Fill>, alike: bool, faults: &mut Vec<String>| match (a, b) {
                (Some(a), Some(b)) if (a.rect.left() - b.rect.left()).abs() < 0.01 && (a.rect.right() - b.rect.right()).abs() < 0.01 && (!alike || a.color == b.color) => {}
                (a, b) => faults.push(format!("{scale}×: {what}: a page's is {a:?}, an agent's {b:?}")),
            };
            // Selected: a page, then an agent.
            let nodes = read(&window);
            let (page, other, agent, next) = (row(&nodes, "Status"), row(&nodes, "Activity"), row(&nodes, "lead"), row(&nodes, "builder"));
            point_at(&window, page.center(), true);
            assert_eq!(selects(&window), ["Status"]);
            let chosen_page = band(&window, page);
            // Lit under the pointer: a page not chosen, then an agent not
            // chosen, and no longer once the pointer has left it.
            point_at(&window, other.center(), false);
            let lit_page = band(&window, other);
            point_at(&window, next.center(), false);
            let lit_agent = band(&window, next);
            if band(&window, other).is_some() {
                faults.push(format!("{scale}×: the page the pointer left is still lit"));
            }
            point_at(&window, olo_kit_base::layout_review::pos2(WIDE + 80.0, 40.0), false);
            if band(&window, next).is_some() {
                faults.push(format!("{scale}×: the agent the pointer left is still lit"));
            }
            point_at(&window, agent.center(), true);
            assert_eq!(selects(&window), ["lead"]);
            let chosen_agent = band(&window, agent);
            if band(&window, page).is_some() {
                faults.push(format!("{scale}×: the page is still banded with an agent chosen"));
            }
            same("the selection", chosen_page, chosen_agent, true, &mut faults);
            same("the light under the pointer", lit_page, lit_agent, true, &mut faults);
            same("a row lit and a row selected", lit_page, chosen_page, false, &mut faults);
            if let (Some(lit), Some(chosen)) = (lit_page, chosen_page)
                && lit.color == chosen.color
            {
                faults.push(format!("{scale}×: a lit row and a chosen one are filled alike: {:?}", lit.color));
            }
        }

        // More agents than fit, the pointer resting on the second. The
        // wheel turns the rows part of a row up under the still pointer:
        // the next row is under it now and is lit from its own top to
        // its own foot, it alone, and the list has the sidebar's edge
        // line across its top, where it had none at rest.
        let edge = edge(&theme::palette());
        let lines = |fills: &[Fill], top: f32| fills.iter().filter(|f| f.color == [edge.h, edge.s, edge.l, edge.a] && (f.rect.top() - top).abs() < 0.6 && f.rect.height() < 1.6 && f.rect.width() > WIDE / 2.0).count();
        window.update(|two, cx| {
            two.listed = AGENTS.len();
            two.agents.state_mut().selected.clear();
            cx.invalidate();
        });
        let nodes = read(&window);
        let (first, second) = (row(&nodes, "lead"), row(&nodes, "builder"));
        let pointer = second.center();
        point_at(&window, pointer, false);
        let at_rest = fills(&window);
        let light = at_rest.iter().find(|f| f.rect.contains(pointer) && (f.rect.height() - second.height()).abs() < 0.6).expect("the agent under the pointer is lit").color;
        assert_eq!(lines(&at_rest, first.top()), 0, "a line across the top of a list at rest");
        // (The row under the pointer, and of some fills those in the light's colour.)
        let under = |window: &WindowHandle<Two>| {
            let nodes = read(window);
            let row = nodes.iter().filter(|n| n.role == "Row").find(|n| n.y <= pointer.y && pointer.y < n.y + n.height).expect("a row under the pointer");
            (row.name.clone().unwrap_or_default(), (row.y, row.height))
        };
        let lights = |fills: &[Fill]| fills.iter().filter(|f| f.color == light && f.rect.height() > 2.0 && f.rect.width() > WIDE / 2.0).map(|f| (f.rect.top(), f.rect.height())).collect::<Vec<_>>();
        let close = |band: (f32, f32), row: (f32, f32)| (band.0 - row.0).abs() < 0.6 && (band.1 - row.1).abs() < 0.6;
        let drawn = lights(&drawn_for_wheel(&window, pointer, 0.6 * TWO_LINE_ROW));
        let (name, turned) = under(&window);
        assert_eq!(name, "reviewer", "the wheel turned the next row under the pointer");
        assert!(drawn.len() == 1 && close(drawn[0], turned), "for the wheel the row at {turned:?} alone is lit: {drawn:?}");
        assert_eq!(lines(&fills(&window), first.top()), 1, "the sidebar's edge line across the top of a list scrolled off it");
        // The view is made again and its list is a new element where the
        // old one was, as when an app lays its sidebar out another way.
        // The pointer is still, and the wheel turns a little more: the
        // same row is under the pointer, higher, and its light is drawn
        // again where it now is. (The light is drawn by the list's own
        // element, which the list has from the pointer's last move over
        // it. A new element under a still pointer is told the pointer
        // came, so it is the one drawn again. With the old one kept
        // nothing would be drawn, and the light would stand across two
        // rows until the pointer moved.)
        window.update(|two, cx| {
            two.made += 1;
            cx.invalidate();
        });
        // (Drawn, so the display knows the new list scrolls, before the wheel.)
        read(&window);
        let drawn = lights(&drawn_for_wheel(&window, pointer, 0.2 * TWO_LINE_ROW));
        let (name, again) = under(&window);
        assert_eq!(name, "reviewer", "the same row is under the pointer");
        assert!(again.0 < turned.0 - 1.0, "the second turn of the wheel moved the rows: {turned:?} then {again:?}");
        assert!(drawn.len() == 1 && close(drawn[0], again), "for the wheel after the list is made again, the row at {again:?} is lit where it now is: {drawn:?}");
        window.close();
        assert!(faults.is_empty(), "{}", faults.join("\n"));
    }

    #[test]
    fn steps_over_headings() {
        let rows = [Row::heading("A"), Row::new("", "one"), Row::heading("B"), Row::new("", "two")];
        assert_eq!(stepped(&rows, Some(1), 1), Some(3));
        assert_eq!(stepped(&rows, Some(3), -1), Some(1));
        assert_eq!(stepped(&rows, Some(1), -1), None);
        // (The second heading has air over it; the first none.)
        assert_eq!(height(&rows), m::TIGHT + 2.0 * HEADING + HEADING_OVER + 2.0 * ROW);
        assert_eq!((tall_at(&rows, 0), tall_at(&rows, 2), tall_at(&rows, 1)), (HEADING, HEADING + HEADING_OVER, ROW));
    }

    /// A row dragged goes among its section's rows: before the one whose
    /// middle the pointer is above, after the last past them all, never
    /// into another section.
    #[test]
    fn a_dragged_row_stays_in_its_section() {
        let rows = [Row::heading("Places"), Row::new("", "a"), Row::new("", "b"), Row::new("", "c"), Row::heading("Other"), Row::new("", "x")];
        assert_eq!(section(&rows, 2), 1..4);
        assert_eq!(section(&rows, 5), 5..6);
        // Rows' tops: a at TIGHT + HEADING, then each ROW on.
        let a = m::TIGHT + HEADING;
        assert_eq!(drop_slot(&rows, 3, a + 2.0), 1, "over a's top half: before a");
        assert_eq!(drop_slot(&rows, 1, a + ROW + ROW * 0.6), 3, "past b's middle: before c");
        assert_eq!(drop_slot(&rows, 1, 1000.0), 4, "far below: after c, not into Other");
        assert_eq!(drop_slot(&rows, 2, -50.0), 1, "far above: first");
        assert_eq!((moved_to(1, 3), moved_to(3, 1), moved_to(2, 2), moved_to(2, 3)), (2, 1, 2, 2));
    }
}
