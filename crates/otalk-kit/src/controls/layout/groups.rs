//! Fit complete rows in a compact list. When a list fits only one
//! line, put the current group beside its item.

use super::*;
use olo_kit::widgets::SCROLL_BAR;

fn plain(n: &Node) -> bool {
    automatic(n)
        && !n.props.keys().any(|k| {
            k.starts_with("pad") || k.starts_with("margin") || k.ends_with("width") || k.ends_with("height") || matches!(k.as_str(), "gap" | "justify" | "border") || (k == "align" && n.kind != "Text")
        })
}

pub(super) fn text(n: &Node) -> bool {
    n.kind == "Text" && n.usize("lines") <= 1 && !n.flag("wrap") && n.callbacks.is_empty() && !gestures::enabled(n) && plain(n)
}

// A compact list can be a few pixels short of a complete row. Share
// the gaps between rows before making the user scroll. Keep every
// control at its natural height, including its highlight and hit area.
#[derive(Clone, Copy)]
pub(super) struct Page {
    pub(super) pitch: i32,
    pub(super) margin: (f32, f32),
    padding: (f32, f32),
}

impl Page {
    pub(super) fn fit(list: &Node, controls: &Controls, plain_list: bool, count: usize, height: f32, edge: f32, scale: f32) -> Option<Self> {
        let pixels = |v: f32| (v * scale).round() as i32;
        let room = pixels(height);
        let h = pixels(m::CONTROL_HEIGHT);
        let normal = h + pixels(m::TIGHT);
        let natural = count as f32 * m::CONTROL_HEIGHT + count.saturating_sub(1) as f32 * m::TIGHT + 2. * edge;
        if count < 2 || room < 2 * h || pixels(natural) <= room || !plain(list) {
            return None;
        }
        let mut active = false;
        for row in children(list) {
            if text(row) && font_size(row) <= style::PLAIN_SIZE && row.string("subject").is_empty() {
                continue;
            }
            // Plain actionable rows include their own padding. Custom
            // rows and captions also have their own vertical rhythm.
            if row.kind != "ListItem" || !plain(row) || (plain_list && item_lines(row).is_some()) {
                return None;
            }
            if can_wrap(row) && pixels(controls.rooms.get(&row.key)?.height?) != h {
                return None;
            }
            let mut line = false;
            active |= !row.callbacks.is_empty() || row.flag("inactive_row");
            for cell in children(row) {
                if !plain(cell) {
                    return None;
                }
                match cell.kind.as_str() {
                    "Text" if font_size(cell) <= style::PLAIN_SIZE => line = true,
                    "Check" | "Switch" | "Stepper" => {
                        active = true;
                        line = true;
                    }
                    "DayTrack" if cell.callbacks.is_empty() && !gestures::enabled(cell) => {}
                    _ => return None,
                }
            }
            if !line {
                return None;
            }
        }
        // A page and the scroll range must both be exact multiples of
        // the pitch. Split odd pixels above and below the controls.
        let gap = if active { m::TIGHT / 2. } else { m::SELECTION_PAD / 2. };
        let capacity = room / (h + (gap * scale).ceil() as i32);
        let count = count as i32;
        let rows = if count <= capacity { count } else { ((room + normal - 1) / normal).min(capacity) };
        if rows < 2 {
            return None;
        }
        let pitch = (room / rows).min(normal);
        let split = |n: i32| ((n / 2) as f32 / scale, (n - n / 2) as f32 / scale);
        Some(Self { pitch, margin: split(room - rows * pitch), padding: split(pitch - h) })
    }

    // A bottom reveal can leave the top edge one pixel into the gap
    // when the well and its margins round separately. Keep the first
    // whole row. A thumb dragged into the row itself stays where it was.
    pub(super) fn keep_edge(self, handle: &ScrollHandle, before: f32, scale: f32, cx: &mut Cx<Window>) {
        let at = handle.offset();
        if at.y >= px(0.) || at.y != handle.visual_offset().y {
            return;
        }
        let offset = -f32::from(at.y);
        let first = (offset / before).round();
        let padding = (before - m::CONTROL_HEIGHT) * 0.5;
        if (offset - first * before).abs() <= padding {
            let y = -(first * self.pitch as f32) / scale;
            handle.set_offset_once_laid_out(cx, point(at.x, px(y)));
        }
    }

    pub(super) fn slot(self, row: Element) -> Element {
        div().flex().flex_col().min_w_0().flex_shrink_0().pt(px(self.padding.0)).pb(px(self.padding.1)).child(row)
    }
}

// The checkbox beside a stepper can wrap, as can a multi-line value.
fn can_wrap(row: &Node) -> bool {
    children(row).any(|c| c.kind == "Stepper" || (c.kind == "Text" && c.usize("lines") > 1))
}

// Measure the item without its gap. Changing the gap cannot affect
// this measurement, and a wrapped item keeps its full natural height.
pub(super) fn measure_wrapping(item: Element, row: &Node, list: &str, keep: Option<ListPosition>, cx: &mut Cx<Window>) -> Element {
    if row.kind != "ListItem" || !can_wrap(row) {
        return item;
    }
    let key = row.key.clone();
    let keep = keep.map(|at| (list.to_owned(), at));
    item.on_layout_bounds_changed(cx.listener(move |w: &mut Window, b: &Bounds<Pixels>, cx| {
        let room = Room { width: b.size.width.into(), height: Some(b.size.height.into()) };
        let previous = w.controls.rooms.insert(key.clone(), room);
        if previous != Some(room) {
            // A taller label can change the pitch of every row without
            // moving the well. Reveal again with the new measurements.
            if previous.and_then(|r| r.height) != room.height
                && let Some((list, at)) = &keep
                && let Some(scroll) = w.controls.scroll.get(list)
                && scroll.pending.get().is_none()
            {
                scroll.pending.set(Some(*at));
            }
            cx.invalidate();
        }
    }))
}

impl Controls {
    pub(super) fn grouped_list(&self, n: &Node, room: f32, mut flow: Flow<'_>, selected: bool, gestures: &gestures::Gestures, cx: &mut Cx<Window>) -> Option<ScrollView> {
        if !n.callbacks.is_empty() || !children(n).next().is_some_and(lists::heading) {
            return None;
        }
        let mut font = style::PLAIN_SIZE;
        let mut label = 0_f32;
        let mut empty = false;
        let mut rows = 0;
        let mut starts = Vec::new();
        for node in children(n) {
            if lists::heading(node) {
                if empty || !text(node) {
                    return None;
                }
                font = font.max(font_size(node));
                let heading = natural(node) + 1.;
                label = label.max(heading);
                starts.push((rows, heading));
                empty = true;
            } else {
                if node.kind != "ListItem" || !plain(node) || node.flag("lead") || !node.string("subject").is_empty() || gestures::enabled(node) || !(1..=2).contains(&children(node).count()) {
                    return None;
                }
                for cell in children(node) {
                    if !text(cell) {
                        return None;
                    }
                    font = font.max(font_size(cell));
                }
                rows += 1;
                empty = false;
            }
        }
        let line = style::line_row(font);
        let row = line + 2. * m::TIGHT;
        if empty || rows == 0 || room < line || room >= 2. * row {
            return None;
        }
        let scale = cx.scale_factor();
        let width = flow.width - SCROLL_BAR - 4. * style::line_pixels(scale) / scale;
        let label = label.min(0.4 * width);
        // Move both columns together. The heading stays outside the
        // hit area and the trailing value keeps its usual inset.
        let space = width - m::SPACING - 2. * m::CELL_INSET - lists::ROW_INSET;
        if space - label < m::TIGHT {
            return None;
        }
        // Share one label width until it would cut an item. Then
        // reclaim only the spare space under that group's heading.
        if starts.iter().any(|&(_, own)| own < label) {
            let mut parts = children(n).peekable();
            for (_, own) in &mut starts {
                parts.next();
                let mut column = label;
                while let Some(item) = parts.next_if(|child| child.kind == "ListItem") {
                    if column <= *own {
                        continue;
                    }
                    let gap = if flow.shallow() {
                        m::TIGHT
                    } else if flow.short() {
                        m::STACK
                    } else {
                        flow.density.for_node(item).gap()
                    };
                    let mark = if flow.columns.is_some_and(|c| c.marks) { 14. + gap } else { 0. };
                    let needed = children(item).map(|cell| natural(cell) + 1. + gap).sum::<f32>() - gap + mark;
                    column = column.min((space - needed).max(*own));
                }
                *own = column;
            }
        }
        let pitch = (room.min(row) * scale).round() / scale;
        let extra = (room - pitch).max(0.);
        let above = (extra * scale / 2.).floor() / scale;
        let scroller = &self.scroll[&n.key];
        let handle = &scroller.handle;
        handle.wheel_row_pitch((pitch * scale).round() as i32);
        let navigation = scroller.navigation();
        let index = move |y: f32| ((y / pitch).round() as usize).min(rows - 1);
        let offset = -f32::from(handle.visual_offset().y);
        let visible = index(offset);
        // Align each heading with the first item in its group, or
        // with the item in view if the first has scrolled away.
        let active = starts.partition_point(|&(first, _)| first <= visible) - 1;
        starts[active].0 = visible;
        let mut titles = starts.into_iter();
        let focused = navigation.is_some_and(|nav| nav.focused(cx));
        // The heading still occupies a row in the old layout. Carry
        // the selection across that change, even in a read-only list.
        // Afterward, let the user scroll away from the selection.
        let stacked = handle.bounds_for_item(0).is_some_and(|b| b.size.height > px(0.));
        let keep = if navigation.is_some() || stacked { scroller.item_to_keep(cx) } else { None };
        let scroll = ScrollView::new(handle).focused(focused).background(theme::palette().list_background).margin(above, extra - above);
        let scroll = scroll.on_scroll(move |offset, cx| {
            if index(-f32::from(offset.y)) != visible {
                cx.invalidate_owner();
            }
        });
        flow.line_height = Some(pitch);
        flow.item_font = Some(font);
        flow.grouped = true;
        let rtl = matches!(olo_kit::words::current().code, "ar" | "fa" | "he" | "ur");
        let mut inset = 0.;
        let mut position = 0;
        let items = children(n).enumerate().map(|(i, node)| {
            if lists::heading(node) {
                // Leave the heading before its items in reading order.
                // Its own scroll slot keeps the keyboard indices stable.
                let (at, own) = titles.next().unwrap();
                let label = own.min(label);
                flow.width = space - label;
                inset = m::CELL_INSET + label + m::SPACING;
                let top = (at - position) as f32 * pitch;
                let text = self.element(node, false, selected, gestures, Flow { width: label, right: rtl, ..flow }, cx);
                let mut title = div().absolute().top(px(top)).w(px(label)).h(px(pitch)).child(text);
                title = if rtl { title.right(px(m::CELL_INSET)) } else { title.left(px(lists::ROW_INSET)) };
                if let Some(nav) = navigation {
                    title = nav.row(title, &n.key, i, node, gestures, cx);
                }
                return div().relative().h(px(0.)).flex_shrink_0().child(title);
            }
            // Compacting the list or filtering out a heading can
            // move an item by a whole row without changing its index.
            if keep == Some(i) && (offset - position as f32 * pitch).abs() > 0.51 / scale {
                handle.scroll_to_item(cx, i);
            }
            position += 1;
            let child = self.element(node, false, selected, gestures, flow, cx);
            let mut item = div().relative().flex().min_w_0().h(px(pitch)).pl(px(lists::ROW_INSET)).pr(px(m::CELL_INSET)).child(child.w_full());
            if let Some(nav) = navigation {
                item = nav.row(item.id(node.key.clone()), &n.key, i, node, gestures, cx);
            }
            let row = div().flex().min_w_0().h(px(pitch)).flex_shrink_0();
            let row = if rtl { row.pr(px(inset)) } else { row.pl(px(inset)) };
            row.child(stretch(item, 1.))
        });
        Some(scroll.children(items))
    }
}
