//! A table of checkboxes. The app owns the values. The matrix keeps the
//! keyboard cursor, the scroll position and the current heading widths.

use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    rc::Rc,
};

use olo_interface::{
    Bounds, ClickEvent, ContentMask, Element, FocusHandle, FontWeight, InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton, Painter, ParentElement as _, Pixels, Point, ScrollHandle,
    SharedString, Size, Styled as _, WindowCx, agent, canvas, control_canvas, div, point, px, size,
};

use super::{SCROLL_BAR, ScrollBar, scroll::corner_tile};
use crate::{metrics as m, review, style, theme};

/// A stable key and a full name. Supply a short name if space is tight.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToggleHeading {
    key: SharedString,
    name: SharedString,
    short: Option<SharedString>,
}

impl ToggleHeading {
    pub fn new(key: impl Into<SharedString>, name: impl Into<SharedString>) -> Self {
        Self { key: key.into(), name: name.into(), short: None }
    }

    pub fn short(mut self, name: impl Into<SharedString>) -> Self {
        self.short = Some(name.into());
        self
    }

    fn label(&self, short: bool) -> &SharedString {
        if short { self.short.as_ref().unwrap_or(&self.name) } else { &self.name }
    }
}

/// The identity and position of the checkbox, and its requested value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToggleChange {
    pub row: usize,
    pub column: usize,
    pub row_key: SharedString,
    pub column_key: SharedString,
    pub on: bool,
}

/// Keep one per live matrix in the view.
#[derive(Clone, Default)]
pub struct ToggleMatrixState(Rc<Local>);

impl ToggleMatrixState {
    /// Keep the cursor and scroll position, but discard a press belonging
    /// to the previous document or window activation.
    pub fn cancel_press(&self) {
        self.0.held.set(None);
    }
}

#[derive(Default)]
struct Local {
    scroll: ScrollHandle,
    focus: FocusHandle,
    room: Cell<Size<Pixels>>,
    cursor: Cell<(usize, usize)>,
    row_pitch: Cell<Option<Pixels>>,
    held: Cell<Option<Press>>,
    frame: RefCell<Option<Rc<Frame>>>,
}

#[derive(PartialEq)]
struct Sheet {
    rows: Vec<ToggleHeading>,
    columns: Vec<ToggleHeading>,
    values: Vec<Vec<bool>>,
}

struct Frame {
    sheet: Sheet,
    scale: f32,
    widths: Widths,
    editable: bool,
    generation: u64,
    headings: u64,
}

type Change = Rc<dyn Fn(&ToggleChange, &mut WindowCx)>;

/// A grid with pinned headings and one tab stop. A moving column marker
/// leaves both the keyboard cursor and the checkbox values alone.
pub struct ToggleMatrix {
    id: SharedString,
    name: SharedString,
    state: ToggleMatrixState,
    sheet: Sheet,
    current: Option<usize>,
    enabled: bool,
    change: Option<Change>,
}

impl ToggleMatrix {
    /// Give each axis unique keys. Supply one value for each column in
    /// every row, up to 128 rows, 128 columns and 4,096 checkboxes.
    pub fn new(id: impl Into<SharedString>, state: &ToggleMatrixState, rows: Vec<ToggleHeading>, columns: Vec<ToggleHeading>, values: Vec<Vec<bool>>) -> Self {
        let id = id.into();
        Self { name: id.clone(), id, state: state.clone(), sheet: Sheet { rows, columns, values }, current: None, enabled: true, change: None }
    }

    /// The accessible name, including dimensions when useful.
    pub fn name(mut self, name: impl Into<SharedString>) -> Self {
        self.name = name.into();
        self
    }

    /// A clock or playhead can mark one zero-based column.
    pub fn current(mut self, column: Option<usize>) -> Self {
        self.current = column;
        self
    }

    /// A disabled grid skips Tab and ignores cell input. A read-only
    /// grid keeps the keyboard so the user can inspect each cell.
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// Omit the handler to leave the checkboxes readable and focusable.
    pub fn on_change(mut self, f: impl Fn(&ToggleChange, &mut WindowCx) + 'static) -> Self {
        self.change = Some(Rc::new(f));
        self
    }
}

// The grid uses integer device pixels. Divide the available span once,
// then take each edge from its index so rounding never accumulates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Axis {
    count: usize,
    gap: i32,
    extent: i32,
    viewport: i32,
}

impl Axis {
    fn new(count: usize, viewport: i32, gap: i32, minimum: i32, maximum: i32) -> Self {
        let n = count as i32;
        let extent = viewport.clamp(n * (minimum + gap), n * (maximum + gap));
        Self { count, gap, extent, viewport }
    }

    // When rows scroll, fit as many whole rows as the minimum allows.
    // Give them one pitch in device pixels so the bottom of the last
    // page lines up as precisely as the first. Keep room for focus.
    fn rows(count: usize, viewport: i32, gap: i32, normal: i32, minimum: i32, maximum: i32) -> Self {
        let visible = viewport / (minimum + gap);
        if visible == 0 || visible >= count as i32 {
            return Self::new(count, viewport, gap, minimum, maximum);
        }
        let pitch = (viewport / visible).min(maximum + normal);
        let gap = normal.min(pitch - minimum);
        Self { count, gap, extent: count as i32 * pitch, viewport: visible * pitch }
    }

    fn edge(self, i: usize) -> i32 {
        (self.extent * i as i32 + self.count as i32 / 2) / self.count as i32
    }

    fn cell(self, i: usize) -> (i32, i32) {
        let start = self.edge(i) + self.gap / 2;
        (start, self.edge(i + 1) - self.edge(i) - self.gap)
    }

    fn index(self, x: i32) -> usize {
        ((x.clamp(0, self.extent) * self.count as i32) / self.extent) as usize
    }

    fn hit(self, position: i32, offset: i32) -> Option<usize> {
        if !(0..self.viewport).contains(&position) {
            return None;
        }
        let at = position + offset;
        let i = self.index(at);
        if i >= self.count {
            return None;
        }
        let (x, width) = self.cell(i);
        (x..x + width).contains(&at).then_some(i)
    }

    fn visible(self, offset: i32) -> std::ops::Range<usize> {
        if self.viewport == 0 {
            return 0..0;
        }
        let mut start = self.index(offset);
        let mut end = (self.index(offset + self.viewport) + 1).min(self.count);
        if start < end {
            let (x, len) = self.cell(start);
            if x + len <= offset {
                start += 1;
            }
        }
        if start < end && self.cell(end - 1).0 >= offset + self.viewport {
            end -= 1;
        }
        start..end
    }

    fn overflow(self) -> bool {
        self.extent > self.viewport
    }
}

#[derive(Clone, Copy, Default, Debug)]
struct Widths {
    row: i32,
    short_row: i32,
    column: i32,
}

#[derive(Clone, Copy, Debug)]
struct Grid {
    columns: Axis,
    rows: Axis,
    left: i32,
    top: i32,
    label: i32,
    short_rows: bool,
    short_columns: bool,
}

impl Grid {
    // The row height also depends on the column width. Measure without a
    // height limit so a short window can grow back to its natural height.
    fn natural_height(width: i32, rows: usize, columns: usize, labels: Widths, scale: f32) -> i32 {
        let grid = Self::new(width, i32::MAX, rows, columns, labels, scale);
        let bar = if grid.columns.overflow() { (SCROLL_BAR * scale).round() as i32 } else { 0 };
        grid.top + grid.rows.extent + bar
    }

    fn new(width: i32, height: i32, rows: usize, columns: usize, labels: Widths, scale: f32) -> Self {
        let pixels = |v: f32| (scale * v).round() as i32;
        let minimum = pixels(m::SMALL_BUTTON_HEIGHT);
        let normal = pixels(m::TIGHT);
        let tight = pixels(m::SELECTION_PAD);
        let bar = pixels(SCROLL_BAR);
        let top = pixels(m::LABEL_ROW).min(height);
        let indent = pixels(m::STACK);
        let cap = width / 3;
        let reserve = if rows as i32 * (minimum + tight) > height - top { bar } else { 0 };
        let short_rows = labels.row > cap || labels.row + indent + columns as i32 * (minimum + tight) > width - reserve;
        let label = if short_rows { labels.short_row } else { labels.row }.min(cap);
        let left = (label + indent).min(width);
        let (w, h) = (width - left, height - top);
        let fits = columns as i32 * (minimum + normal) <= w && rows as i32 * (minimum + normal) <= h;
        let gap = if fits { normal } else { tight };
        let (need_w, need_h) = (columns as i32 * (minimum + gap), rows as i32 * (minimum + gap));
        // A bar on one axis can take the room the other axis needed.
        let across = need_w > w || (need_h > h && need_w > w - bar);
        let down = need_h > h || (across && need_h > h - bar);
        let w = (w - if down { bar } else { 0 }).max(0);
        let h = (h - if across { bar } else { 0 }).max(0);
        let columns = Axis::new(columns, w, gap, minimum, pixels(4. * m::CONTROL_HEIGHT));
        let cell = columns.extent / columns.count as i32 - gap;
        let rows = Axis::rows(rows, h, gap, normal, minimum, cell.min(pixels(3. * m::CONTROL_HEIGHT)));
        Self { columns, rows, left, top, label, short_rows, short_columns: labels.column > cell }
    }

    fn hit(self, x: i32, y: i32, offset: (i32, i32)) -> Option<(usize, usize)> {
        Some((self.rows.hit(y - self.top, offset.1)?, self.columns.hit(x - self.left, offset.0)?))
    }
}

impl Sheet {
    fn axes(&self) -> (usize, usize) {
        (self.rows.len(), self.columns.len())
    }

    fn valid(&self) -> bool {
        let (r, c) = self.axes();
        (1..=128).contains(&r) && (1..=128).contains(&c) && r * c <= 4096 && self.values.len() == r && self.values.iter().all(|v| v.len() == c)
    }

    fn change(&self, (row, column): (usize, usize)) -> ToggleChange {
        ToggleChange { row, column, row_key: self.rows[row].key.clone(), column_key: self.columns[column].key.clone(), on: !self.values[row][column] }
    }
}

fn unique(axis: &[ToggleHeading]) -> bool {
    let mut seen = HashSet::with_capacity(axis.len());
    axis.iter().all(|h| !h.key.trim().is_empty() && !h.name.trim().is_empty() && seen.insert(&h.key))
}

fn follow(was: &[ToggleHeading], now: &[ToggleHeading], index: usize) -> usize {
    was.get(index).and_then(|old| now.iter().position(|h| h.key == old.key)).unwrap_or(index.min(now.len() - 1))
}

fn measure(sheet: &Sheet, scale: f32) -> Widths {
    let widest = |headings: &[ToggleHeading], short, size| {
        headings
            .iter()
            .map(|heading| {
                let width = style::text_width(heading.label(short).clone(), size, style::ui_font(FontWeight::NORMAL));
                (f32::from(width) * scale).ceil() as i32
            })
            .max()
            .unwrap_or_default()
    };
    Widths {
        row: widest(&sheet.rows, false, style::PLAIN_SIZE),
        short_row: widest(&sheet.rows, true, style::PLAIN_SIZE),
        column: widest(&sheet.columns, false, style::SMALL_SIZE) + 2 * style::line_pixels(scale) as i32,
    }
}

impl Local {
    fn update(&self, sheet: Sheet, scale: f32, editable: bool, measure: impl FnOnce(&Sheet, f32) -> Widths) -> Option<Rc<Frame>> {
        let mut saved = self.frame.borrow_mut();
        let prior = saved.as_deref();
        let same = prior.filter(|f| f.sheet.rows == sheet.rows && f.sheet.columns == sheet.columns);
        if let Some(last) = same
            && last.editable == editable
            && last.sheet.values == sheet.values
            && last.scale == scale
        {
            return saved.clone();
        }
        if !sheet.valid() || same.is_none() && (!unique(&sheet.rows) || !unique(&sheet.columns)) {
            *saved = None;
            return None;
        }
        let generation = prior.map_or(1, |old| old.generation.wrapping_add(1));
        if same.is_none() {
            let cursor = prior.map_or((0, 0), |old| {
                let (row, column) = self.cursor.get();
                (follow(&old.sheet.rows, &sheet.rows, row), follow(&old.sheet.columns, &sheet.columns, column))
            });
            self.cursor.set(cursor);
        }
        let measured = same.filter(|f| f.scale == scale);
        let widths = measured.map_or_else(|| measure(&sheet, scale), |f| f.widths);
        let headings = measured.map_or(generation, |f| f.headings);
        let frame = Rc::new(Frame { sheet, scale, widths, editable, generation, headings });
        *saved = Some(frame.clone());
        Some(frame)
    }
}

#[derive(Clone, Copy)]
struct Press {
    cell: (usize, usize),
    generation: u64,
}

impl Press {
    fn released(self, over: Option<(usize, usize)>, generation: u64) -> bool {
        self.generation == generation && over == Some(self.cell)
    }
}

fn destination((row, column): (usize, usize), (rows, columns): (usize, usize), key: &str, command: bool) -> Option<(usize, usize)> {
    match key {
        "home" => Some((if command { 0 } else { row }, 0)),
        "end" => Some((if command { rows - 1 } else { row }, columns - 1)),
        "left" if !command => Some((row, column.saturating_sub(1))),
        "right" if !command => Some((row, (column + 1).min(columns - 1))),
        "up" if !command => Some((row.saturating_sub(1), column)),
        "down" if !command => Some(((row + 1).min(rows - 1), column)),
        _ => None,
    }
}

#[derive(Clone)]
struct Board {
    state: Rc<Local>,
    frame: Rc<Frame>,
    grid: Grid,
}

impl Board {
    fn points(&self, pixels: i32) -> Pixels {
        px(pixels as f32 / self.frame.scale)
    }

    fn offset(&self) -> (i32, i32) {
        let at = self.state.scroll.visual_offset();
        let pixels = |n: Pixels| (-f32::from(n) * self.frame.scale).round() as i32;
        (pixels(at.x), pixels(at.y))
    }

    fn hit(&self, bounds: Bounds<Pixels>, at: Point<Pixels>) -> Option<(usize, usize)> {
        let pixels = |n: Pixels| (f32::from(n) * self.frame.scale).floor() as i32;
        self.grid.hit(pixels(at.x - bounds.left()), pixels(at.y - bounds.top()), self.offset())
    }

    fn reveal(&self, cx: &mut WindowCx) {
        let (row, column) = self.state.cursor.get();
        let grid = self.grid;
        self.state.scroll.reveal(cx, self.points(grid.rows.edge(row)), self.points(grid.rows.edge(row + 1)));
        self.state.scroll.reveal_across(cx, self.points(grid.columns.edge(column)), self.points(grid.columns.edge(column + 1)));
    }

    fn paint(&self, g: &mut Painter, b: Bounds<Pixels>, current: Option<usize>, state: olo_interface::ControlState) {
        let grid = self.grid;
        let (x, y) = self.offset();
        let sheet = &self.frame.sheet;
        let editable = self.frame.editable && state.enabled;
        let focused = state.enabled && state.focused;
        let p = theme::palette();
        let rect = |left, top, width, height| Bounds { origin: point(b.left() + self.points(left), b.top() + self.points(top)), size: size(self.points(width), self.points(height)) };
        let width = grid.columns.viewport;
        let height = grid.rows.viewport;
        if width <= 0 || height <= 0 {
            return;
        }
        let columns = grid.columns.visible(x);
        let rows = grid.rows.visible(y);
        let mask = |bounds| Some(ContentMask { bounds });
        review::own_grid(g, b);
        // A disabled cell must stay opaque over the current column.
        // Tint each part separately so the inverted heading stays legible.
        let panel = p.panel_background;
        let dim = |ink| if state.enabled { ink } else { olo_theme::mix(panel, ink, olo_interface::DISABLED_OPACITY) };
        let foreground = style::c(dim(p.panel_text));
        let accent = style::c(if state.enabled { p.control_highlight } else { olo_theme::mix(panel, p.control_highlight, 0.7) });
        let plate = if editable { p.document_background } else { olo_theme::mix(panel, p.panel_text, if state.enabled { 0.12 } else { 0.08 }) };
        let inset = if editable { 3. } else { (3. * self.frame.scale).round() / style::line_pixels(self.frame.scale) };
        let font = style::ui_font(FontWeight::NORMAL);
        let headings = rect(grid.left, 0, width, grid.top);
        g.with_content_mask(mask(headings), |g| {
            review::scroll_area(g, headings);
            for column in columns.clone() {
                let (start, cell) = grid.columns.cell(column);
                let heading = &sheet.columns[column];
                let bounds = rect(grid.left + start - x, 0, cell, grid.top);
                let active = current == Some(column);
                let text = if active {
                    style::fill_rect(g, bounds, foreground);
                    style::c(p.panel_background)
                } else {
                    foreground
                };
                style::label_fit(g, bounds.center().x, bounds.center().y, style::Align::Center, heading.label(grid.short_columns).clone(), style::SMALL_SIZE, font.clone(), text, bounds.size.width);
                g.agent(agent::Node { role: "ColumnHeader", name: Some(heading.name.clone()), selected: Some(active), enabled: true, bounds, ..Default::default() });
            }
        });
        let labels = rect(0, grid.top, grid.label, height);
        g.with_content_mask(mask(labels), |g| {
            review::scroll_area(g, labels);
            for row in rows.clone() {
                let (start, cell) = grid.rows.cell(row);
                let heading = &sheet.rows[row];
                let bounds = rect(0, grid.top + start - y, grid.label, cell);
                style::label_fit(g, bounds.left(), bounds.center().y, style::Align::Left, heading.label(grid.short_rows).clone(), style::PLAIN_SIZE, font.clone(), foreground, bounds.size.width);
                g.agent(agent::Node { role: "RowHeader", name: Some(heading.name.clone()), enabled: true, bounds, ..Default::default() });
            }
        });
        let body = rect(grid.left, grid.top, width, height);
        g.with_content_mask(mask(body), |g| {
            review::scroll_area(g, body);
            if let Some(column) = current.filter(|c| columns.contains(c)) {
                let (start, cell) = grid.columns.cell(column);
                let band = rect(grid.left + start - x, grid.top - y, cell, grid.rows.extent);
                style::fill_rect(g, band, style::c(dim(p.list_selected_background)));
            }
            let cursor = self.state.cursor.get();
            let held = self.state.held.get();
            for row in rows {
                let (top, h) = grid.rows.cell(row);
                for column in columns.clone() {
                    let (left, w) = grid.columns.cell(column);
                    let bounds = rect(grid.left + left - x, grid.top + top - y, w, h);
                    let on = sheet.values[row][column];
                    let here = cursor == (row, column);
                    let down = editable && state.pressed && held.is_some_and(|press| press.released(Some((row, column)), self.frame.generation));
                    let ground = if down { p.shade(panel, 1.08) } else { plate };
                    style::fill_rect(g, bounds, style::c(ground));
                    if editable {
                        style::sunken(g, bounds, &p, false);
                    }
                    if on {
                        if !editable {
                            style::frame_rect(g, style::inset(g, bounds, inset - 1.), style::c(panel));
                        }
                        style::fill_rect(g, style::inset(g, bounds, inset), accent);
                    }
                    if focused && here {
                        style::frame_rect(g, style::inset(g, bounds, -1.), style::c(p.keyboard_navigation));
                    }
                    let label = format!("{}, {}", sheet.rows[row].name, sheet.columns[column].name);
                    g.agent(agent::Node {
                        role: "CheckBox",
                        name: Some(label.into()),
                        bounds,
                        enabled: editable,
                        clickable: editable,
                        checked: Some(on),
                        focused: focused && here,
                        ..Default::default()
                    });
                }
            }
        });
    }
}

impl IntoElement for ToggleMatrix {
    fn into_element(self) -> Element {
        let Self { id, name, state: ToggleMatrixState(state), sheet, current, enabled, change } = self;
        let change = change.filter(|_| enabled);
        let toggle = change.clone();
        let scale = olo_interface::scale_factor();
        let Some(frame) = state.update(sheet, scale, change.is_some(), measure) else {
            return div().size_full();
        };
        let room = state.room.get();
        let pixels = |n: Pixels| (f32::from(n) * scale).round() as i32;
        let (rows, columns) = frame.sheet.axes();
        let grid = Grid::new(pixels(room.width), pixels(room.height), rows, columns, frame.widths, scale);
        let board = Board { state: state.clone(), frame: frame.clone(), grid };
        let points = |pixels| board.points(pixels);
        let (paint, press, release, keys, placed, focus) = (board.clone(), board.clone(), board.clone(), board.clone(), board.clone(), board.clone());
        let space = board.clone();
        let owner = state.clone();
        let look = style::key((state.scroll.id(), frame.generation, current, enabled, grid.left, grid.top, grid.columns.viewport, grid.rows.viewport, grid.rows.extent, grid.rows.gap));
        let body = control_canvas(move |g, b, s| paint.paint(g, b, current, s))
            .paint_key(look)
            .agent("Table", name)
            // Release focus on disable. The cursor and scroll position stay in the matrix state.
            .id(usize::from(enabled))
            .disabled(!enabled)
            .unfaded()
            .tab_stop()
            .keeps_focus()
            .track_focus(&state.focus)
            .watch_scroll(&state.scroll)
            .on_bounds_changed(move |bounds, cx| {
                if owner.room.replace(bounds.size) != bounds.size {
                    cx.invalidate_owner();
                }
            })
            .on_focus_changed(move |focused, cx| {
                if !*focused {
                    focus.state.held.set(None);
                } else if focus.state.held.get().is_none() {
                    focus.reveal(cx);
                }
            })
            .on_mouse_down(MouseButton::Left, move |e, cx| {
                let hit = press.hit(cx.listener_bounds(), e.position);
                press.state.held.set(hit.map(|cell| Press { cell, generation: press.frame.generation }));
                if let Some(cell) = hit {
                    press.state.cursor.set(cell);
                    press.state.focus.focus(cx);
                    cx.repaint();
                    cx.stop_propagation();
                }
            })
            .on_click(move |e, cx| {
                if !e.standard_click() {
                    return;
                }
                let cell = match e {
                    ClickEvent::Mouse(mouse) => {
                        // A cancelled cell edit must not open a containing row.
                        cx.stop_propagation();
                        let Some(held) = release.state.held.take() else { return };
                        if !held.released(release.hit(cx.listener_bounds(), mouse.up.position), release.frame.generation) {
                            return;
                        }
                        held.cell
                    }
                    ClickEvent::Keyboard(_) => {
                        release.reveal(cx);
                        release.state.cursor.get()
                    }
                };
                cx.stop_propagation();
                if let Some(f) = &change {
                    f(&release.frame.sheet.change(cell), cx);
                }
            })
            .capture_key_down(move |event: &KeyDownEvent, cx| {
                let key = &event.keystroke;
                // The first toggle can put focus in a text field. Keep
                // its repeats and release with the original cell.
                if key.key == "space" && !key.modifiers.modified() {
                    if event.is_held || key.composing {
                        cx.stop_propagation();
                        return;
                    }
                    cx.capture_press(event);
                    if let Some(toggle) = &toggle {
                        space.reveal(cx);
                        toggle(&space.frame.sheet.change(space.state.cursor.get()), cx);
                    }
                }
            })
            // Repaint belongs to the target, which is available only
            // when the key reaches the matrix on its way back up.
            .on_key_down(move |event: &KeyDownEvent, cx| {
                let key = &event.keystroke;
                if !enabled || key.composing || key.modifiers.alt || key.modifiers.shift {
                    return;
                }
                let at = keys.state.cursor.get();
                if let Some(next) = destination(at, (rows, columns), &key.key, key.modifiers.control || key.modifiers.platform) {
                    keys.state.cursor.set(next);
                    keys.reveal(cx);
                    if next != at {
                        cx.repaint();
                    }
                    cx.stop_propagation();
                }
            });
        // One spacer lets the native scroller handle the wheel, touchpad
        // and bars. The canvas draws only the visible cells and headings.
        // Layout can clamp the scroll offset before the bounds callback.
        // Remember which row was at the top, or whether we were at the end.
        let pitch = grid.rows.overflow().then(|| points(grid.rows.edge(1)));
        let step = pitch.map(pixels).unwrap_or_default();
        state.scroll.wheel_row_pitch(if step <= grid.rows.viewport { step } else { 0 });
        let restore = state.row_pitch.get().zip(pitch).and_then(|(before, after)| {
            let at = state.scroll.offset().y;
            let limit = state.scroll.max_offset().height;
            if limit > px(0.) && pixels(at) == pixels(-limit) {
                Some(-points(grid.rows.extent - grid.rows.viewport))
            } else if before != after {
                aligned_offset(at, before, after, scale)
            } else {
                None
            }
        });
        let extent = div().w(points(grid.columns.extent)).h(points(grid.rows.extent)).flex_shrink_0();
        let viewport = div()
            .id(frame.headings)
            .absolute()
            .left(points(grid.left))
            .top(points(grid.top))
            .w(points(grid.columns.viewport))
            .h(points(grid.rows.viewport))
            .track_scroll(&state.scroll)
            .overflow_scroll()
            .on_bounds_changed(move |_, cx| {
                placed.state.row_pitch.set(pitch);
                if let Some(y) = restore {
                    let scroll = &placed.state.scroll;
                    scroll.set_offset(cx, point(scroll.offset().x, y));
                }
                if placed.state.focus.is_focused(cx) {
                    placed.reveal(cx);
                }
            })
            .child(extent);
        let mut root = div().id(id).size_full().relative().overflow_hidden().child(body.absolute().inset_0().child(viewport));
        if room.width > px(0.) {
            root = root.max_h(points(Grid::natural_height(pixels(room.width), rows, columns, frame.widths, scale)));
        }
        if grid.columns.viewport == 0 || grid.rows.viewport == 0 {
            return root;
        }
        let bar_width = points((SCROLL_BAR * scale).round() as i32);
        if grid.rows.overflow() {
            let bar = ScrollBar::vertical(&state.scroll).row_height(points(grid.rows.edge(1)));
            root = root.child(div().absolute().top(points(grid.top)).right(px(0.)).w(bar_width).h(points(grid.rows.viewport)).child(bar));
        }
        if grid.columns.overflow() {
            let bar = ScrollBar::horizontal(&state.scroll);
            root = root.child(div().absolute().left(points(grid.left)).bottom(px(0.)).w(points(grid.columns.viewport)).h(bar_width).child(bar));
        }
        if grid.columns.overflow() && grid.rows.overflow() {
            root = root.child(canvas(|g, b| corner_tile(g, b, &theme::palette())).paint_key(0).absolute().right(px(0.)).bottom(px(0.)).size(bar_width));
        }
        root
    }
}

// Preserve the first complete row across resizes. A thumb drag that
// intentionally stopped partway through a row keeps its offset.
fn aligned_offset(offset: Pixels, before: Pixels, after: Pixels, scale: f32) -> Option<Pixels> {
    let row = (f32::from(offset) / f32::from(before)).round();
    // The window has already snapped the old position to the new scale.
    let snap = |v: Pixels| (f32::from(v) * scale).round();
    (snap(offset) == snap(before * row)).then(|| after * row)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCALES: [f32; 5] = [1., 1.25, 1.5, 1.75, 2.];

    fn grid(w: f32, h: f32, rows: usize, columns: usize, scale: f32) -> Grid {
        let pixels = |v: f32| (v * scale).round() as i32;
        let widths = Widths { row: pixels(42.), short_row: pixels(16.), column: pixels(38.) };
        Grid::new(pixels(w), pixels(h), rows, columns, widths, scale)
    }

    #[test]
    fn four_voices_fit_eight_steps_and_the_cells_stop_growing() {
        for s in SCALES {
            for (w, h) in [(298., 113.), (808., 113.), (808., 466.), (298., 720.), (1680., 960.)] {
                let g = grid(w, h, 4, 8, s);
                assert!(!g.columns.overflow() && !g.rows.overflow(), "{s}× {g:?}");
                assert!(!g.short_rows);
                assert_eq!(g.label, (42. * s).round() as i32);
                assert_eq!(g.short_columns, w < 300.);
                let mut narrowest = i32::MAX;
                for c in 0..8 {
                    let (left, width) = g.columns.cell(c);
                    narrowest = narrowest.min(width);
                    assert!((20. * s..=96. * s).contains(&(width as f32)));
                    assert!(left + width <= g.columns.viewport);
                    if w > 1000. {
                        assert_eq!(width as f32, 96. * s);
                    }
                    if c > 0 {
                        let (x, previous) = g.columns.cell(c - 1);
                        assert_eq!(left - x - previous, g.columns.gap);
                    }
                }
                for r in 0..4 {
                    let (top, height) = g.rows.cell(r);
                    assert!((20. * s..=72. * s).contains(&(height as f32)));
                    assert!(top + height <= g.rows.viewport && height <= narrowest);
                }
            }
        }
    }

    #[test]
    fn either_bar_can_force_the_other_and_neither_covers_a_heading() {
        for scale in SCALES {
            let pixels = |n: f32| (n * scale).round() as i32;
            let widths = Widths { row: pixels(40.), short_row: pixels(40.), column: pixels(12.) };
            let width = widths.row + pixels(m::STACK) + 4 * pixels(24.);
            let height = pixels(m::LABEL_ROW) + 3 * pixels(24.);
            let exact = Grid::new(width, height, 3, 4, widths, scale);
            assert!(!exact.rows.overflow() && !exact.columns.overflow(), "{exact:?}");
            for (w, h) in [(width - 1, height), (width, height - 1)] {
                let g = Grid::new(w, h, 3, 4, widths, scale);
                assert!(g.rows.overflow() && g.columns.overflow(), "{g:?}");
                assert_eq!(g.hit(g.left - 1, g.top + 5, (0, 0)), None);
                assert_eq!(g.hit(g.left + 5, g.top - 1, (0, 0)), None);
                assert_eq!(g.hit(g.left + g.columns.viewport, g.top + 5, (0, 0)), None);
                assert_eq!(g.hit(g.left + 5, g.top + g.rows.viewport, (0, 0)), None);
            }
        }
    }

    #[test]
    fn compact_rows_can_save_a_horizontal_bar_when_the_vertical_bar_appears() {
        for scale in SCALES {
            let tall = grid(150., 132., 4, 4, scale);
            assert!(!tall.short_rows && !tall.columns.overflow() && !tall.rows.overflow());
            let short = grid(150., 96., 4, 4, scale);
            assert!(short.short_rows && short.rows.overflow() && !short.columns.overflow(), "{short:?}");
        }
    }

    #[test]
    fn resize_keeps_an_aligned_first_row_and_leaves_a_partial_offset_alone() {
        for scale in SCALES {
            let pitch = |height| px(grid(298., height, 32, 3, scale).rows.edge(1) as f32 / scale);
            let (before, after) = (pitch(130.), pitch(136.));
            assert_eq!(aligned_offset(-before, before, after, scale), Some(-after));
            assert_eq!(aligned_offset(-before * 1.5, before, after, scale), None);
        }
    }

    #[test]
    fn a_short_view_shows_whole_rows_at_both_ends_of_the_scrollbar() {
        for scale in SCALES {
            let min = (m::SMALL_BUTTON_HEIGHT * scale).round() as i32;
            let gap = (m::SELECTION_PAD * scale).round() as i32;
            for columns in [3, 7, 32] {
                for h in 64..=293 {
                    let g = grid(298., h as f32, 32, columns, scale);
                    let axis = g.rows;
                    let step = axis.edge(1);
                    assert!(axis.overflow());
                    assert!(step - axis.gap >= min);
                    assert!(step - axis.gap <= g.columns.cell(0).1);
                    if axis.viewport < min + gap {
                        continue;
                    }
                    let count = (axis.viewport / step) as usize;
                    assert!(count >= 1);
                    assert_eq!(axis.viewport, axis.edge(count), "{g:?}");
                    for i in 0..=axis.count - count {
                        assert_eq!(axis.visible(axis.edge(i)), i..i + count);
                        assert_eq!(axis.edge(i + count) - axis.edge(i), axis.viewport);
                    }
                }
            }
        }
    }

    #[test]
    fn scrolled_hit_testing_and_painting_agree_at_every_device_pixel() {
        for scale in SCALES {
            let g = grid(243., 115., 32, 128, scale);
            assert!(g.short_rows && g.short_columns);
            for axis in [g.rows, g.columns] {
                for offset in [-3, 0, 1, 47, axis.extent - axis.viewport, axis.extent - axis.viewport + 2] {
                    let mut visible = Vec::new();
                    for i in 0..axis.count {
                        let (start, length) = axis.cell(i);
                        if start < offset + axis.viewport && start + length > offset {
                            visible.push(i);
                        }
                    }
                    assert_eq!(axis.visible(offset).collect::<Vec<_>>(), visible);
                    for p in 0..axis.viewport {
                        let expected = visible.iter().copied().find(|&i| {
                            let (at, length) = axis.cell(i);
                            (at..at + length).contains(&(p + offset))
                        });
                        assert_eq!(axis.hit(p, offset), expected);
                    }
                }
            }
        }
    }

    #[test]
    fn the_cursor_follows_keys_and_changes_report_both_keys() {
        let a = ToggleHeading::new("a", "First");
        let b = ToggleHeading::new("b", "Second").short("B");
        assert_eq!(b.label(true), &SharedString::from("B"));
        assert_eq!(a.label(true), &SharedString::from("First"));
        assert!(!unique(&[a.clone(), a.clone()]));
        let old = vec![a.clone(), b.clone()];
        let now = vec![b, a];
        assert_eq!(follow(&old, &now, 0), 1);
        assert_eq!(follow(&old, &now[..1], 1), 0);
        let sheet = Sheet { rows: now, columns: old, values: vec![vec![true, false], vec![false, false]] };
        assert!(sheet.valid());
        let change = sheet.change((0, 0));
        assert!(!change.on);
        assert_eq!(change.row_key, SharedString::from("b"));
        assert_eq!(change.column_key, SharedString::from("a"));
        assert_eq!(destination((0, 0), (2, 2), "left", false), Some((0, 0)));
        assert_eq!(destination((1, 1), (2, 2), "home", false), Some((1, 0)));
        assert_eq!(destination((1, 1), (2, 2), "home", true), Some((0, 0)));
        assert_eq!(destination((0, 0), (2, 2), "end", true), Some((1, 1)));
        assert_eq!(destination((1, 1), (2, 2), "enter", false), None);
    }

    #[test]
    fn the_playhead_keeps_a_press_but_reordering_locking_or_editing_cancels_it() {
        let state = Local::default();
        let sheet = |rows: [&'static str; 2], columns: [&'static str; 2], first| Sheet {
            rows: rows.into_iter().map(|key| ToggleHeading::new(key, "Row")).collect(),
            columns: columns.into_iter().map(|key| ToggleHeading::new(key, "Step")).collect(),
            values: vec![vec![first, false], vec![false, true]],
        };
        let measurements = Cell::new(0);
        let apply = |data, scale, editable| {
            state
                .update(data, scale, editable, |_, _| {
                    measurements.set(measurements.get() + 1);
                    Widths::default()
                })
                .unwrap()
        };
        let original = || sheet(["a", "b"], ["x", "y"], false);
        let before = apply(original(), 1., true);
        state.cursor.set((1, 0));
        let held = Press { cell: state.cursor.get(), generation: before.generation };
        let tick = apply(original(), 1., true);
        assert!(Rc::ptr_eq(&before, &tick));
        assert!(held.released(Some((1, 0)), tick.generation));
        let locked = apply(original(), 1., false);
        assert!(!held.released(Some((1, 0)), locked.generation));
        let edit = apply(sheet(["a", "b"], ["x", "y"], true), 1., false);
        assert_ne!(locked.generation, edit.generation);
        assert_eq!(edit.headings, before.headings);
        assert_eq!(measurements.get(), 1);
        let moved = apply(sheet(["b", "a"], ["y", "x"], true), 1., true);
        assert_eq!(state.cursor.get(), (0, 1));
        assert_ne!(edit.headings, moved.headings);
        assert_eq!(measurements.get(), 2);
        let restored = apply(original(), 1., true);
        assert_eq!(state.cursor.get(), (1, 0));
        assert!(!held.released(Some((1, 0)), restored.generation));
        let scaled = apply(original(), 1.5, true);
        assert_ne!(scaled.headings, restored.headings);
        assert_eq!(measurements.get(), 4);
    }

    #[test]
    fn a_matrix_needs_a_rectangle_of_distinct_keys_and_stays_bounded() {
        let state = Local::default();
        let axis = |len| (0..len).map(|i| ToggleHeading::new(i.to_string(), "Name")).collect();
        let table = |r, c| Sheet { rows: axis(r), columns: axis(c), values: vec![vec![true; c]; r] };
        let valid = |data| state.update(data, 1., true, |_, _| Widths::default()).is_some();
        assert!(valid(table(32, 128)));
        assert!(!valid(table(33, 128)));
        assert!(!valid(table(129, 1)));
        assert!(!valid(table(1, 129)));
        assert!(!valid(table(0, 1)));
        let mut ragged = table(2, 2);
        ragged.values[1].pop();
        assert!(!valid(ragged));
        let mut duplicates = table(2, 2);
        duplicates.rows[1] = duplicates.rows[0].clone();
        assert!(!valid(duplicates));
        let tiny = grid(3., 4., 2, 2, 1.);
        assert!(tiny.rows.visible(0).is_empty() && tiny.columns.visible(0).is_empty());
        assert_eq!(tiny.hit(2, 3, (0, 0)), None);
    }

    #[test]
    fn a_press_belongs_to_one_cell_and_one_version_of_the_data() {
        let press = Press { cell: (0, 1), generation: 5 };
        assert!(press.released(Some((0, 1)), 5));
        assert!(!press.released(Some((0, 0)), 5));
        assert!(!press.released(None, 5));
        assert!(!press.released(Some((0, 1)), 6));
    }
}
