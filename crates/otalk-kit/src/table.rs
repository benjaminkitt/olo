//! Scroll geometry for Rows and Table. Only explicitly sized rows and
//! columns need offsets. A million equal rows use two numbers.

use std::{cell::Cell, ops::Range, rc::Rc};

use olo_kit::{
    Bounds, ClickEvent, Cx, Element, FontWeight, InteractiveElement as _, IntoElement as _, KeyDownEvent, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement as _,
    Pixels, Point, ScrollHandle, Styled as _, canvas, div, found, metrics,
    palette::{Palette, Rgba, readable},
    point, px, style, theme,
    widgets::{Button, SCROLL_BAR, ScrollView, StringView, WARNING_AMBER, list::sort_arrow},
};
use otalk_runtime::Node;
use serde_json::json;

use crate::{
    bridge::{
        Window,
        gestures::{Gestures, Guard},
    },
    controls::{Props as _, lists, title},
};

const DOT: f32 = metrics::TIGHT;
const DOT_ROOM: f32 = DOT + metrics::MARK_GAP;

struct Axis {
    ends: Vec<f32>,
    step: f32,
    count: usize,
}

impl Axis {
    fn new(n: &Node, count: &str, sizes: &str, step: f32) -> Self {
        let count = n.usize(count);
        let mut end = 0.0;
        let ends = n
            .props
            .get(sizes)
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .take(count)
            .map(|v| {
                end += v.as_f64().map_or(step, |x| x.clamp(1.0, 1_000_000.0) as f32);
                end
            })
            .collect();
        Self { ends, step: step.max(1.0), count }
    }

    fn columns(n: &Node) -> Self {
        if n.kind != "DataTable" {
            return Self::new(n, "columns", "widths", n.number("column_width").unwrap_or(90.0));
        }
        let mut result = Self { ends: Vec::new(), step: metrics::BUTTON_MIN_WIDTH, count: n.usize("columns").min(n.props.get("widest").and_then(|v| v.as_array()).map_or(0, Vec::len)) };
        let mut edge = 0.;
        let font = style::ui_font(FontWeight::BOLD);
        let average = f32::from(style::text_width("0", style::PLAIN_SIZE, font));
        let state_column = n.props.get("state_column").and_then(|value| value.as_u64());
        for column in 0..result.count {
            // Use counts from the whole result so scrolling does not
            // move a column. The worker sends only visible cell text.
            let count = n.props.get("widest").and_then(|w| w.get(column)).and_then(|c| c.as_u64()).unwrap_or(8).min(32);
            let text = (average * count as f32).ceil();
            let dot = if state_column == Some(column as u64) { DOT_ROOM } else { 0. };
            edge += (text + dot + metrics::SPACING + 2. * metrics::CELL_INSET).max(2. * metrics::CONTROL_HEIGHT);
            result.ends.push(edge);
        }
        result
    }

    // Share spare width among the columns that fit. At the initial
    // scroll position the last complete heading meets the scrollbar.
    fn fit(&mut self, room: f32) {
        let shown = self.ends.partition_point(|&edge| edge <= room);
        if shown == 0 {
            return;
        }
        let extra = room - self.ends[shown - 1];
        for (i, end) in self.ends.iter_mut().enumerate() {
            *end += if i + 1 < shown { (extra * (i + 1) as f32 / shown as f32).round() } else { extra };
        }
    }

    fn at(&self, n: usize) -> f32 {
        if n == 0 {
            return 0.0;
        }
        self.ends.get(n - 1).copied().unwrap_or_else(|| self.ends.last().copied().unwrap_or_default() + (n - self.ends.len()) as f32 * self.step)
    }

    fn extent(&self) -> f32 {
        self.at(self.count)
    }

    fn width(&self, n: usize) -> f32 {
        self.at(n.saturating_add(1)) - self.at(n)
    }

    fn index(&self, offset: f32) -> usize {
        let last = self.ends.last().copied().unwrap_or_default();
        if offset < last { self.ends.partition_point(|end| *end <= offset) } else { self.ends.len().saturating_add(((offset - last) / self.step).max(0.0) as usize) }
    }

    fn visible(&self, offset: f32, room: f32) -> Range<usize> {
        // Advance in blocks. Scrolling across a row inside the current
        // block never runs a view callback.
        let start = self.index(offset).saturating_sub(4) / 8 * 8;
        let end = self.index(offset + room).saturating_add(12) / 8 * 8;
        // The VM clamps this range to the current row count. Keeping
        // the spare space here lets newly appended rows appear without
        // requiring a resize or a scroll first.
        start..end
    }

    fn brought(&self, node: &Node, property: &str, leading: f32) -> Option<(Pixels, Pixels)> {
        let i = node.props.get(property)?.as_u64()? as usize;
        (i < self.count).then(|| (px(leading + self.at(i)), px(leading + self.at(i + 1))))
    }
}

// Keep the selected cell in view only if it was fully visible before
// the resize. Scrolling away from it leaves that axis where the user put it.
fn on_shrink(span: Option<(Pixels, Pixels)>, at: Pixels, before: Pixels, room: Pixels, scale: f32) -> Pixels {
    let Some((start, end)) = span else { return at };
    if room >= before || room <= px(0.) {
        return at;
    }
    // Layout snaps to a device pixel and rounds scroll limits to a
    // hundredth of a point.
    let slack = px(0.5 / scale + 0.01);
    if start + at < -slack || end + at > before + slack || end + at <= room + slack {
        return at;
    }
    let origin = (end - room).min(start);
    px(-(f32::from(origin) * scale).round() / scale)
}

#[derive(Clone, Copy)]
struct Pick {
    from: (i64, i64),
    last: (i64, i64),
    modifiers: Modifiers,
    button: MouseButton,
    order: Option<u64>,
    twice: bool,
}

impl Pick {
    fn send(self, target: &str, phase: &str, w: &mut Window, cx: &mut Cx<Window>) {
        // Only Table exposes drag phases. DataTable commits a left click
        // against the order the user saw when pressing the button.
        if self.order.is_some() && phase != "end" {
            return;
        }
        let (row, col) = self.last;
        let value = json!({"phase":phase,"row":row,"column":col,"from_row":self.from.0,"from_column":self.from.1,
            "shift":self.modifiers.shift,"ctrl":self.modifiers.control,"right":self.button == MouseButton::Right,"twice":self.twice});
        if let Some(order) = self.order {
            w.invoke_guarded(target, "pick", vec![value], Guard::Table(order), cx);
        } else {
            w.invoke(target, "pick", vec![value], cx);
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Selection {
    drag: Rc<Cell<Option<Pick>>>,
    cursor: Rc<Cell<Option<(usize, usize)>>>,
    focused: Rc<Cell<bool>>,
}

impl Selection {
    pub(crate) fn dragging(&self) -> bool {
        self.drag.get().is_some()
    }
    pub(crate) fn release(&self) {
        self.drag.set(None);
    }

    fn cursor(&self, row: i64, column: i64) {
        if let (Ok(r), Ok(c)) = (usize::try_from(row), usize::try_from(column)) {
            self.cursor.set(Some((r, c)));
        }
    }
}

struct Grid {
    key: String,
    order: Option<u64>,
    published: Option<(Range<usize>, Range<usize>)>,
    rows: Axis,
    cols: Axis,
    handle: ScrollHandle,
    selection: Selection,
    side: f32,
    heading_height: f32,
}

impl Grid {
    fn keyboard(self: &Rc<Self>, root: Element, cx: &mut Cx<Window>) -> Element {
        let focus = self.selection.focused.clone();
        let grid = self.clone();
        root.tab_stop()
            .focusable()
            .on_focus_changed(move |active, cx| {
                focus.set(*active);
                cx.invalidate_owner();
            })
            .on_key_down(cx.listener(move |w: &mut Window, e: &KeyDownEvent, cx| {
                let key = &e.keystroke;
                if !grid.selection.focused.get() || key.composing || key.modifiers.platform || key.modifiers.alt {
                    return;
                }
                let (last_row, last_col) = (grid.rows.count.saturating_sub(1), grid.cols.count.saturating_sub(1));
                let cursor = grid.selection.cursor.get();
                let (r, c) = cursor.unwrap_or_default();
                let (r, c) = (r.min(last_row), c.min(last_col));
                let advance = |by: isize| match cursor {
                    None if grid.order.is_some() && by < 0 => last_row,
                    None if grid.order.is_some() => 0,
                    _ => r.saturating_add_signed(by).min(last_row),
                };
                let (y, x) = match key.key.as_str() {
                    "left" => (r, c.saturating_sub(1)),
                    "right" => (r, (c + 1).min(last_col)),
                    "down" => (advance(1), c),
                    "up" => (advance(-1), c),
                    "pageup" | "pagedown" if grid.order.is_some() && !key.modifiers.control => {
                        // Keep one row in common when two or more fit.
                        let rows = (f32::from(grid.handle.bounds().size.height) / grid.rows.step) as isize;
                        let page = (rows - 1).max(1);
                        (advance(if key.key == "pagedown" { page } else { -page }), c)
                    }
                    "home" => (if key.modifiers.control { 0 } else { r }, 0),
                    "end" => (if key.modifiers.control { last_row } else { r }, last_col),
                    "space" | "enter" => (r, c),
                    _ => return,
                };
                cx.stop_propagation();
                grid.selection.cursor.set(Some((y, x)));
                grid.handle.reveal(cx, px(grid.rows.at(y)), px(grid.rows.at(y + 1)));
                grid.handle.reveal_across(cx, px(grid.side + grid.cols.at(x)), px(grid.side + grid.cols.at(x + 1)));
                let last = (y as i64, x as i64);
                let from = if key.modifiers.shift { (r as i64, c as i64) } else { last };
                let pick = Pick { from, last, modifiers: key.modifiers, button: MouseButton::Left, order: grid.order, twice: key.key == "enter" };
                pick.send(&grid.key, "start", w, cx);
                pick.send(&grid.key, "end", w, cx);
                cx.invalidate();
            }))
    }

    fn visible(&self, room: olo_kit::Size<Pixels>, w: &mut Window, cx: &mut Cx<Window>) {
        let at = self.handle.offset();
        let yr = self.rows.visible(-f32::from(at.y), f32::from(room.height));
        let xr = self.cols.visible(-f32::from(at.x), f32::from(room.width));
        w.visible(&self.key, yr, xr, cx);
    }

    fn cell(&self, point: Point<Pixels>) -> Option<(i64, i64)> {
        let bounds = self.handle.bounds();
        let header = point.y < bounds.top();
        let offset = if self.order.is_some() && !header { self.handle.visual_offset() } else { self.handle.offset() };
        let x = f32::from(point.x - bounds.left() - offset.x) - self.side;
        let y = f32::from(point.y - bounds.top() - offset.y);
        // Table extends a dragged rectangle to its edge. A DataTable
        // click needs a visible cell or heading under the pointer.
        if self.order.is_some() {
            let inside = (bounds.left()..bounds.right()).contains(&point.x) && (bounds.top() - px(self.heading_height)..bounds.bottom()).contains(&point.y);
            if !inside || !(0.0..self.cols.extent()).contains(&x) || (!header && !(0.0..self.rows.extent()).contains(&y)) {
                return None;
            }
        }
        let col = if x < 0.0 { -1 } else { self.cols.index(x).min(self.cols.count.saturating_sub(1)) as i64 };
        let row = if header { -1 } else { self.rows.index(y).min(self.rows.count.saturating_sub(1)) as i64 };
        if let Some((rows, columns)) = &self.published
            && (!columns.contains(&(col as usize)) || (!header && !rows.contains(&(row as usize))))
        {
            return None;
        }
        Some((row, col))
    }

    fn picks(self: &Rc<Self>, area: Element, cx: &mut Cx<Window>) -> Element {
        let (start, moving, end) = (self.clone(), self.clone(), self.clone());
        area.on_any_mouse_down(cx.listener(move |w: &mut Window, e: &MouseDownEvent, cx| {
            if start.order.is_some() && e.button != MouseButton::Left {
                return;
            }
            let Some(from) = start.cell(e.position) else { return };
            let pick = Pick { from, last: from, modifiers: e.modifiers, button: e.button, order: start.order, twice: e.click_count == 2 };
            start.selection.drag.set(Some(pick));
            if pick.order.is_none() {
                start.selection.cursor(from.0, from.1);
                pick.send(&start.key, "start", w, cx);
            }
        }))
        .on_drag_move(cx.listener(move |w: &mut Window, e: &MouseMoveEvent, cx| {
            if let Some(mut pick) = moving.selection.drag.get()
                && pick.order.is_none()
                && let Some(cell) = moving.cell(e.position)
                && pick.last != cell
            {
                pick.last = cell;
                moving.selection.drag.set(Some(pick));
                moving.selection.cursor(cell.0, cell.1);
                pick.send(&moving.key, "move", w, cx);
            }
        }))
        .on_window_mouse_up(cx.listener(move |w: &mut Window, e: &MouseUpEvent, cx| {
            if let Some(mut pick) = end.selection.drag.get().filter(|p| p.button == e.button) {
                end.selection.release();
                if pick.order != end.order {
                    return;
                }
                let Some(last) = end.cell(e.position) else { return };
                if pick.order.is_some() && (pick.from.0 < 0 || last.0 < 0) && pick.from != last {
                    return;
                }
                pick.last = last;
                end.selection.cursor(last.0, last.1);
                pick.send(&end.key, "end", w, cx);
            }
        }))
    }
}

pub(crate) fn row_range(step: f32, offset: f32, room: f32) -> Range<usize> {
    Axis { ends: Vec::new(), step, count: 0 }.visible(offset, room)
}

pub(crate) fn height(n: &Node) -> f32 {
    n.number(if n.kind != "Rows" { "row_height" } else { "height" }).unwrap_or(metrics::CONTROL_HEIGHT).max(1.0)
}

pub(crate) fn reveal(n: &Node, handle: &ScrollHandle, row: Option<usize>, column: Option<usize>, cx: &mut Cx<Window>) {
    if let Some(i) = row {
        let rows = Axis::new(n, if n.kind != "Rows" { "rows" } else { "count" }, "heights", height(n));
        handle.reveal(cx, px(rows.at(i)), px(rows.at(i.saturating_add(1))));
    }
    if let Some(i) = column {
        let columns = Axis::columns(n);
        let side = n.number("side_width").unwrap_or_default();
        handle.reveal_across(cx, px(side + columns.at(i)), px(side + columns.at(i.saturating_add(1))));
    }
}

fn inset(cell: &Node, width: f32) -> Pixels {
    if cell.children.iter().any(|n| n.props.keys().any(|key| key == "pad" || key.starts_with("pad_"))) {
        return px(0.);
    }
    px(metrics::CELL_INSET.min(width * 0.5))
}

fn column_in(n: &Node, property: &str, column: usize) -> bool {
    n.props.get(property).and_then(|v| v.as_array()).is_some_and(|cols| cols.iter().any(|c| c.as_u64() == Some(column as u64)))
}

fn colors(p: &Palette, state: &str, selected: bool, focused: bool) -> (Rgba, Option<Rgba>) {
    let (text, dot) = match state {
        "warning" => (p.warning, Some(WARNING_AMBER)),
        "error" => (p.failure, Some(p.failure)),
        "complete" => (p.success, Some(p.success)),
        _ => (p.list_item_text, None),
    };
    let ink = if selected {
        style::selection_text(p, p.list_item_text, focused)
    } else if dot.is_some() {
        readable(text, p.list_background, 4.5)
    } else {
        text
    };
    (ink, dot)
}

fn data_cell(cell: &Node, label: String, numeric: bool, selected: bool, focused: bool) -> Element {
    let text = cell.children.first();
    let primary = text.is_some_and(|t| t.flag("emphasis"));
    let state = text.map_or("", |t| t.string("state"));
    let (ink, dot) = colors(&theme::palette(), state, selected, focused);
    if !primary && state.is_empty() {
        return StringView::new(label).color(style::c(ink)).unlabelled().cut(true).mono(numeric).right(numeric).into_element();
    }
    let weight = if primary { FontWeight::SEMIBOLD } else { FontWeight::NORMAL };
    let font = if numeric { style::mono_font(weight) } else { style::ui_font(weight) };
    let label = olo_kit::words::of(style::one_line(&label).into_owned());
    let found = found::now();
    // Leave the same gutter beside an ordinary status. A delay or a
    // cancellation should never move the beginning of the status text.
    let gutter = !state.is_empty();
    let key = style::key((&label, ink, dot, numeric, primary, gutter, &found));
    canvas(move |g, b| {
        let space = if gutter { px(DOT_ROOM) } else { px(0.) };
        let (x, align) = if numeric { (b.right(), style::Align::Right) } else { (b.left() + space, style::Align::Left) };
        let text = found::marking(found.clone(), || style::label_fit(g, x, b.center().y, align, label.clone(), style::PLAIN_SIZE, font.clone(), style::c(ink), b.size.width - space));
        if let Some(color) = dot {
            style::dot(g, point(text.left() - px(metrics::MARK_GAP + DOT / 2.), b.center().y), DOT, style::c(color));
        }
    })
    .paint_key(key)
}

fn heading(n: &Node, child: &Node, can_pick: bool, first_inset: f32) -> Element {
    let column = child.usize("column");
    let label = title(child);
    let sorted = n.props.get("sorted_column").and_then(|i| i.as_u64()) == Some(column as u64);
    let enabled = can_pick && !column_in(n, "unsortable", column);
    let ascending = !n.flag("descending");
    let mut cell = div().relative().flex().items_center().overflow_hidden().agent("ColumnHeader", label.clone()).agent_clickable(enabled).agent_selected(Some(sorted));
    if sorted {
        cell = cell.agent_value(if ascending { "ascending" } else { "descending" });
    }
    let decoration = canvas(move |g, b| {
        let p = theme::palette();
        style::vline_left_of(g, b.right(), b.top() + px(2.), b.bottom() - px(2.), style::c(p.column_heading().divider));
        if sorted {
            let center = style::snap_coord(g, b.center().y);
            sort_arrow(g, b.right() - px(metrics::STACK), center, ascending, style::c(p.panel_text));
        }
    })
    .paint_key(style::key((sorted, ascending)));
    let numeric = column_in(n, "numeric_columns", column);
    let mut left = if column == 0 { first_inset } else { metrics::CELL_INSET };
    if !numeric && n.flag("has_states") && n.usize("state_column") == column {
        left += DOT_ROOM;
    }
    let caption = StringView::new(label).unlabelled().cut(true).bold(sorted).right(numeric);
    cell.child(decoration.absolute().inset_0()).child(div().flex_1().min_w_0().pl(px(left)).pr(px(metrics::CELL_INSET + if sorted { metrics::SPACING } else { 0. })).child(caption))
}

fn footer(n: &Node, row: Option<usize>, count: usize, cx: &mut Cx<Window>) -> Element {
    let order = n.props.get("order_revision").and_then(|v| v.as_u64());
    let jump = |label: &'static str, last: bool| {
        let key = n.key.clone();
        let target = if last { count - 1 } else { 0 };
        let caption = if last { olo_kit::words::tr_keyed("Last row", label) } else { olo_kit::words::tr_keyed("First row", label) };
        let enabled = row != Some(target) && n.callbacks.contains_key("pick");
        Button::new(olo_kit::SharedString::new(caption)).id(format!("{key}/{label}")).enabled(enabled).on_click(cx.listener(move |w: &mut Window, e: &ClickEvent, cx| {
            if !e.standard_click() {
                return;
            }
            let Some(node) = w.component_node(&key).filter(|node| node.kind == "DataTable" && node.usize("rows") > 0) else { return };
            let r = if last { node.usize("rows") - 1 } else { 0 };
            let at = (r as i64, 0);
            Pick { from: at, last: at, modifiers: Modifiers::default(), button: MouseButton::Left, order, twice: false }.send(&key, "end", w, cx);
        }))
    };
    let place = olo_kit::tr!("{} of {}", row.map_or(0, |r| r + 1), count);
    div()
        .flex()
        .items_center()
        .gap(px(metrics::SPACING))
        .flex_shrink_0()
        .child(jump("First", false))
        .child(div().flex_1().min_w_0().child(StringView::new(place).centred(true).cut(true)))
        .child(jump("Last", true))
}

pub(crate) fn list(
    n: &Node,
    handle: &ScrollHandle,
    selection: &Selection,
    list: Option<(&lists::Navigation, &Gestures)>,
    width: f32,
    cx: &mut Cx<Window>,
    render: impl Fn(&Node, &mut Cx<Window>) -> Element,
) -> Element {
    let data = n.kind == "DataTable";
    let table = n.kind != "Rows";
    let frame = style::line_pixels(cx.scale_factor()) * 2. / cx.scale_factor();
    let first_inset = (metrics::TEXT_INSET - frame).max(0.);
    let viewport = (width - 2. * frame - SCROLL_BAR).max(1.);
    let mut cols = Axis::columns(n);
    if data {
        cols.fit(viewport);
    }
    let scroll_x = table && (!data || cols.extent() > viewport + 0.5);
    let grid = Rc::new(Grid {
        key: n.key.clone(),
        order: n.props.get("order_revision").and_then(|v| v.as_u64()),
        // The thumb can move before the worker sends the next slice.
        // Each DataTable frame has consecutive headings, then rows with
        // exactly those columns. Only that rectangle accepts pointer picks.
        published: data.then(|| {
            let (headings, rows) = n.children.split_at(n.children.partition_point(|child| child.kind == "Column"));
            let span = |items: &[Node], property: &str| {
                let start = items.first().map_or(0, |node| node.usize(property));
                start..start.saturating_add(items.len())
            };
            (span(rows, "row"), span(headings, "column"))
        }),
        rows: Axis::new(n, if table { "rows" } else { "count" }, "heights", height(n)),
        cols,
        handle: handle.clone(),
        selection: selection.clone(),
        side: n.number("side_width").unwrap_or_default(),
        heading_height: n.number("heading_height").unwrap_or(metrics::CONTROL_HEIGHT),
    });
    let mut content = div().relative().flex_shrink_0().h(px(grid.rows.extent()));
    let picking = table && n.callbacks.contains_key("pick");
    let cells = picking && grid.rows.count > 0 && grid.cols.count > 0;
    let selected_row = n.props.get("selected_row").and_then(|v| v.as_u64()).map(|r| r as usize).filter(|r| *r < grid.rows.count);
    if data {
        let column = selection.cursor.get().unwrap_or_default().1.min(grid.cols.count.saturating_sub(1));
        selection.cursor.set(selected_row.map(|r| (r, column)));
    }
    let selected = selection.cursor.get();
    content = if table { content.w(px(grid.cols.extent() + grid.side)) } else { content.w_full() };
    let mut headings = div().relative().size_full();
    let mut header = false;
    for child in &n.children {
        if child.props.contains_key("row") {
            let index = child.usize("row");
            let h = grid.rows.width(index);
            let mut line = div().id(child.key.clone()).absolute().top(px(grid.rows.at(index))).left(px(0.0)).right(px(0.0)).h(px(h)).flex().items_center().overflow_hidden();
            if table {
                line = line.agent("Row", format!("Row {}", index + 1));
            }
            let chosen = data && Some(index) == selected_row;
            if data {
                line = line.agent_selected(Some(chosen));
                if chosen {
                    line = line.bg(style::selection_behind(&theme::palette(), selection.focused.get()));
                }
            }
            for cell in &child.children {
                // A missing value is an empty cell. The generic accessible
                // name would otherwise expose the container kind, “Column”.
                let label = if data { cell.children.first().map_or("", Node::text).to_owned() } else { title(cell) };
                let element = if data {
                    let numeric = column_in(n, "numeric_columns", cell.usize("column"));
                    data_cell(cell, label.clone(), numeric, chosen, selection.focused.get())
                } else {
                    render(cell, cx)
                };
                if table {
                    let (x, w, cell_role, active) = if cell.props.contains_key("column") {
                        let i = cell.usize("column");
                        (grid.cols.at(i) + grid.side, grid.cols.width(i), "Cell", selected.unwrap_or_default() == (index, i))
                    } else {
                        (0.0, grid.side, "RowHeader", false)
                    };
                    let mut cell = div()
                        .absolute()
                        .left(px(x))
                        .w(px(w))
                        .px(inset(cell, w))
                        .pl(if data && x == 0. { px(first_inset) } else { inset(cell, w) })
                        .h(px(h))
                        .overflow_hidden()
                        .agent(cell_role, label)
                        .agent_clickable(cells)
                        .agent_selected(cells.then_some(selected.is_some() && active))
                        .child(element.size_full());
                    if cells && active && selection.focused.get() {
                        cell = cell.child(div().absolute().inset_0().border(px(1.)).border_color(style::c(theme::palette().keyboard_navigation)));
                    }
                    line = line.child(cell);
                } else {
                    line = line.child(element.flex_1());
                }
            }
            if !table && let [item] = child.children.as_slice() {
                // Keep the same inset when an editor enters the page.
                if item.kind == "ListItem" || lists::heading(item) {
                    line = line.pl(px(lists::ROW_INSET)).pr(px(metrics::CELL_INSET));
                } else if list.is_some() {
                    line = line.px(px(metrics::CELL_INSET));
                }
                if let Some((nav, gestures)) = list {
                    line = nav.row(line, &n.key, index, item, gestures, cx);
                }
            }
            content = content.child(line);
        } else {
            header = true;
            let column = child.usize("column");
            let x = handle.offset().x + px(grid.cols.at(column) + grid.side);
            let width = grid.cols.width(column);
            let caption =
                if data { heading(n, child, picking, first_inset) } else { render(child, cx).px(inset(child, width)).overflow_hidden().agent("ColumnHeader", title(child)).agent_clickable(picking) };
            headings = headings.child(caption.absolute().left(x).w(px(width)).h_full());
        }
    }
    if cells {
        content = grid.picks(content, cx);
    } else if list.is_some() {
        content = lists::placeholders(content, &n.key, cx);
    }
    let scrolled = grid.clone();
    let horizontal = handle.offset().x;
    let heading_height = if header { grid.heading_height } else { 0.0 };
    let scroller = ScrollView::new(handle)
        .focused(list.is_some_and(|(nav, _)| nav.focused(cx)))
        .horizontal(scroll_x)
        .margin(heading_height, 0.)
        .background(theme::palette().list_background)
        .on_scroll(cx.listener(move |w: &mut Window, at: &Point<Pixels>, cx| {
            if header && horizontal != at.x {
                cx.invalidate();
            }
            if !table {
                w.controls.list_scrolled(&scrolled.key, at.y, cx);
            }
            scrolled.visible(scrolled.handle.bounds().size, w, cx);
        }))
        .child(content);
    let laid_out = grid.clone();
    let row = list.and_then(|(nav, _)| nav.span(handle)).or_else(|| grid.rows.brought(n, "bring_row", 0.));
    let column = grid.cols.brought(n, "bring_column", grid.side);
    let previous = Cell::new(handle.bounds().size);
    let mut result = div().relative().flex().flex_col().min_h_0().child(div().flex_1().min_h_0().child(scroller).on_bounds_changed(cx.listener(move |w: &mut Window, b: &Bounds<Pixels>, cx| {
        if row.is_some() || column.is_some() {
            // The handle excludes the headings, frame and scroll bars.
            // Adjust it now so a pending restore still wins after layout.
            let handle = &laid_out.handle;
            let room = handle.bounds().size;
            let before = previous.replace(room);
            let at = handle.offset();
            let scale = cx.scale_factor();
            let x = on_shrink(column, at.x, before.width, room.width, scale);
            let y = on_shrink(row, at.y, before.height, room.height, scale);
            if x != at.x || y != at.y {
                handle.set_offset(cx, olo_kit::point(x, y));
            }
            laid_out.visible(room, w, cx);
        } else {
            laid_out.visible(b.size, w, cx);
        }
    })));
    if cells {
        result = grid.keyboard(result, cx);
    }
    if header {
        // Use the same inset and heading colours as a native column
        // list. Only the rows scroll vertically inside the well.
        let base = canvas(|g, b| {
            let colors = theme::palette().column_heading();
            style::vgradient(g, b, style::c(colors.gradient.0), style::c(colors.gradient.1));
            style::hline_above(g, b.left(), b.right(), b.bottom(), style::c(colors.rule));
            olo_kit::review::scroll_area(g, b);
            // Rows can scroll by a fraction of a line past the fixed header.
            olo_kit::review::own_grid(g, b);
        });
        let header = div().absolute().top(px(frame)).left(px(frame)).right(px(frame + SCROLL_BAR)).h(px(heading_height)).overflow_hidden().child(base.absolute().inset_0()).child(headings);
        result = result.child(if picking { grid.picks(header, cx) } else { header });
    }
    if data && grid.rows.count == 0 {
        let message = if n.string("empty").is_empty() { olo_kit::words::tr("No matches") } else { n.string("empty") };
        let empty = StringView::new(message.to_owned()).centred(true).bold(true).lines(2);
        result = result.child(div().absolute().top(px(heading_height + metrics::STACK)).left(px(metrics::SPACING)).right(px(metrics::SPACING)).child(empty));
    }
    if data && grid.rows.count > 12 {
        let gap = if f32::from(cx.viewport_size().height) < 340. { metrics::TIGHT } else { metrics::SPACING };
        // The footer centers the row count in the window. Its edges do
        // not move with the horizontally scrolling columns above it.
        result = result.child(canvas(olo_kit::review::own_grid).paint_key(0).absolute().inset_0());
        return div().flex().flex_col().gap(px(gap)).min_h_0().min_w_0().child(result.flex_1()).child(footer(n, selected_row, grid.rows.count, cx));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_text_is_readable_and_selection_keeps_its_own_ink() {
        for p in [Palette::light(), Palette::dark()] {
            assert_eq!(colors(&p, "normal", false, false), (p.list_item_text, None));
            assert_eq!(colors(&p, "", false, false), (p.list_item_text, None));
            for (state, dot, text) in [("warning", WARNING_AMBER, p.warning), ("error", p.failure, p.failure), ("complete", p.success, p.success)] {
                let (ink, mark) = colors(&p, state, false, true);
                assert_eq!(mark, Some(dot));
                assert_eq!(ink, readable(text, p.list_background, 4.5));
                assert!(olo_kit::palette::contrast(ink, p.list_background) >= 4.5);
                assert_eq!(colors(&p, state, true, false), (p.list_item_text, mark));
                assert_eq!(colors(&p, state, true, true), (p.list_selected_item_text, mark));
            }
        }
    }

    #[test]
    fn status_marks_leave_the_original_cell_labels_and_number_edges_intact() {
        use crate::{Desktop, Hub};
        use olo_kit::{Proxy, lint, review};
        use std::sync::Arc;

        let _lint = lint::Lint::new();
        let app = r#"app Inventory {
            view {
                Panel {
                    DataTable(["Qty", "Report"], [["7", "Normal"], ["109", "Prüfen"], ["4", "Arrêt"], ["23", "Ready"]],
                        id: "items", primary_column: 0, state_column: 1, states: [.normal, .warning, .error, .complete])
                }
            }
        }"#;
        let desktop = Desktop::new("olo.otalk-stock", "Inventory", move || {
            let program = otalk_lang::compile(otalk_lang::Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
            Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
        })
        .size(330., 207.);
        let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
        hub.open(None);
        let window = &hub.windows[&1];
        for scale in [1., 1.25, 1.5, 1.75, 2.] {
            lint::drawn(window, move |cx| cx.set_headless_scale(scale));
            lint::until_drawn(window, "the last status", move |_, cx| {
                cx.scale_factor() == scale && olo_kit::agent::tree(cx).nodes.iter().any(|n| n.role == "Cell" && n.name.as_deref() == Some("Ready") && !n.offscreen)
            });
            let nodes = lint::nodes(window);
            let ink = lint::drawn(window, review::drawn_text);
            let line = |s: &str| ink.iter().find(|t| t.label == s).unwrap_or_else(|| panic!("Missing {s} at {scale}×"));
            let cell = |s: &str| nodes.iter().find(|n| n.role == "Cell" && !n.offscreen && n.name.as_deref() == Some(s)).unwrap();
            for status in ["Prüfen", "Arrêt", "Ready"] {
                assert_eq!(cell(status).x, cell("Normal").x);
                assert!((line(status).left - line("Normal").left).abs() <= 1.);
                assert!((line(status).left - line("Report").left).abs() <= 1.);
                assert!(line(status).rect.right() <= cell(status).x + cell(status).width);
            }
            for qty in ["109", "4", "23"] {
                assert!((line(qty).rect.right() - line("7").rect.right()).abs() <= 1.);
                assert!(line(qty).rect.right() > cell(qty).x + cell(qty).width / 2.);
            }
        }
        window.close();
    }

    #[test]
    fn a_variable_prefix_keeps_visible_rows_and_picks_aligned() {
        let mut n = Node::default();
        n.props.insert("rows".into(), json!(1_000_000));
        n.props.insert("heights".into(), json!([24, 19, 32]));
        let rows = Axis::new(&n, "rows", "heights", 20.);
        assert_eq!(rows.ends.len(), 3);
        for i in [0, 1, 2, 3, 20, 500_000] {
            let start = rows.at(i);
            assert_eq!(rows.index(start), i);
            assert_eq!(rows.index(start + rows.width(i) / 2.), i);
            let range = rows.visible(start, 310.);
            assert!(range.contains(&i) && range.len() <= 40);
            assert_eq!(range, rows.visible(start + 1., 310.));
        }
        let empty = Axis::new(&Node::default(), "count", "heights", 20.);
        assert!(empty.visible(0., 310.).contains(&12));
    }

    #[test]
    fn shrinking_keeps_only_a_previously_visible_target() {
        let n = Node { props: [("columns".into(), json!(3)), ("widths".into(), json!([70, 95])), ("bring_column".into(), json!(2))].into(), ..Default::default() };
        let columns = Axis::new(&n, "columns", "widths", 90.);
        let span = columns.brought(&n, "bring_column", 35.);
        assert_eq!(span, Some((px(200.), px(290.))));
        let shrink = |at, old, new| on_shrink(span, px(at), px(old), px(new), 1.5);
        assert_eq!(shrink(-90., 200., 120.), px(-170.));
        assert_eq!(shrink(-90., 200., 60.), px(-200.));
        assert_eq!(shrink(-90., 220., 200.), px(-90.));
        assert_eq!(shrink(-80., 200., 120.), px(-80.));
        assert_eq!(shrink(-210., 200., 120.), px(-210.));
        assert_eq!(shrink(-90., 120., 120.), px(-90.));
        assert_eq!(shrink(-90., 120., 200.), px(-90.));
        assert_eq!(shrink(-90., 0., 120.), px(-90.));
        assert_eq!(columns.brought(&n, "bring_row", 0.), None);
    }

    #[test]
    fn the_last_cell_stays_in_view_when_the_window_is_tiled() {
        use crate::{Desktop, Hub};
        use olo_kit::{Proxy, lint, point, size};
        use otalk_lang::{Inputs, compile};
        use std::sync::Arc;

        let _lint = lint::Lint::new();
        let app = r#"app Board {
            view {
                Panel() {
                    Table(id: "board", name: "Departures", rows: 216, columns: 8,
                        heading: c => Text("Track {c}"), cell: (r, c) => Text("{r} {c}"),
                        bring_row: 215, bring_column: 7)
                }
            }
        }"#;
        let desktop = Desktop::new("olo.otalk-board", "Board", move || {
            let program = compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
            Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
        })
        .size(840., 560.);
        let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
        hub.open(None);
        let window = &hub.windows[&1];
        let offsets = || lint::drawn(window, |cx| cx.update_main_view(|w: &mut Window, _| w.controls.offsets()["board"]).unwrap());
        let resize = |width, height| {
            let room = size(px(width), px(height));
            lint::drawn(window, move |cx| cx.resize_window(room));
            lint::until_drawn(window, "the new table size", move |_, cx| !cx.resize_pending() && cx.viewport_size() == room);
        };
        lint::until_drawn(window, "the last departure", |w, _| w.controls.offsets().get("board").is_some_and(|&(_, y)| y < -4000.));
        let original = offsets();
        resize(408., 204.);
        let small = offsets();
        assert!(small.0 < original.0 && small.1 < original.1);
        lint::until_drawn(window, "the whole last cell", |_, cx| {
            olo_kit::agent::tree(cx).nodes.iter().any(|n| n.role == "Cell" && n.name.as_deref() == Some("215 7") && !n.offscreen && n.width >= 89.5 && n.height >= 23.5)
        });

        let sent = lint::drawn(window, |cx| cx.headless_wheel(point(px(150.), px(100.)), point(px(0.), px(-120.))));
        sent.recv_timeout(lint::DRAWN_GUARD).unwrap();
        let away = offsets();
        assert!(away.1 > small.1);
        resize(330., 184.);
        let narrow = offsets();
        assert!(narrow.0 < away.0);
        assert_eq!(narrow.1, away.1);
        window.close();
    }
}
