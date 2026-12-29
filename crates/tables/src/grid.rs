//! One scroller drives both pinned axes and the visible cells.

use olo_kit::{
    Bounds, ContentMask, Cx, Element, FontWeight, InteractiveElement as _, Menu, MouseButton, MouseDownEvent, MouseMoveEvent, Painter, ParentElement as _, Pixels, Point, Styled as _, WindowCx, agent,
    div, menu, metrics as m, palette, point, px, review, size,
    style::{self, Align},
    theme,
    widgets::{SCROLL_BAR, ScrollBar},
};

use crate::{
    Workspace, completion, data, format,
    formula::Value,
    references,
    sheet::{Cell, Selection, column},
    structure::Axis,
    workbook::RuleKind,
};

#[derive(Clone, Copy)]
pub(super) enum Drag {
    Select,
    Fill(Cell),
    Resize { axis: Axis, index: usize, start: f32, extent: f32, value: f32 },
}
struct Hit {
    at: Cell,
    left: bool,
    top: bool,
    right: f32,
    bottom: f32,
}

pub(super) const HEIGHT: f32 = m::CONTROL_HEIGHT;
const LEFT: f32 = 48.;
const TOP: f32 = m::LIST_ROW;

impl Workspace {
    pub(super) fn grid(&self, cx: &mut Cx<Self>) -> Element {
        // The sunken frame paints two hairlines on each edge. Keep the
        // scrollbars and the canvas on that same device pixel grid.
        let scale = cx.scale_factor();
        let rim = 2. * style::line_pixels(scale) / scale;
        let bar = (SCROLL_BAR * scale).round() / scale;
        let edge = rim + bar;
        self.scroll.wheel_row_pitch((HEIGHT * scale).round() as i32);
        let viewport = div()
            .absolute()
            .top(px(TOP))
            .bottom(px(0.))
            .left(px(LEFT))
            .right(px(0.))
            .on_bounds_changed(cx.listener(|v, b: &Bounds<Pixels>, cx| {
                // During a resize the toolbar can take the entire grid for
                // one layout pass. Preserve the last real viewport.
                if b.size.width <= px(0.) || b.size.height <= px(0.) {
                    return;
                }
                let old = std::mem::replace(&mut v.grid_room, b.size);
                if b.size.width >= old.width && b.size.height >= old.height {
                    return;
                }
                let (x, y) = v.offset(cx.scale_factor());
                let at = v.selection.cursor;
                // Leave deliberate scrolling alone. If the cursor was in
                // view, keep it there as a tile or inspector takes room.
                if v.geometry.cols.on_screen(at.col, f32::from(old.width), x) && v.geometry.rows.on_screen(at.row, f32::from(old.height), y) {
                    v.reveal(cx);
                }
            }))
            .track_scroll(&self.scroll)
            .overflow_scroll()
            .child(div().flex_shrink_0().w(px(self.geometry.cols.total())).h(px(self.geometry.rows.total())));
        let draft = self.draft(cx).then(|| self.editor.read(cx).text().to_owned());
        let key = style::key((self.scroll.id(), scale.to_bits(), self.generation, self.selection, self.formulas, self.locked(), &draft));
        let cells = cx
            .canvas(move |view, g, b| view.paint(g, b, draft.as_deref()))
            .paint_key(key)
            .id("tables-grid")
            .agent("Table", "Cells")
            .absolute()
            .top(px(rim))
            .left(px(rim))
            .bottom(px(edge))
            .right(px(edge))
            .watch_scroll(&self.scroll)
            .track_focus(&self.focus)
            .tab_stop()
            .keeps_focus()
            .on_text_input(cx.text_input())
            .on_mouse_down(MouseButton::Left, cx.listener(Self::press))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::context))
            .on_mouse_move(cx.listener(Self::drag))
            .on_mouse_up(MouseButton::Left, cx.listener(|view, _, cx| view.release(cx)))
            .on_mouse_up_out(MouseButton::Left, cx.listener(|view, _, cx| view.release(cx)))
            .child(viewport);
        let frame = olo_kit::canvas(|g, b| {
            review::frame(g, b);
            style::sunken(g, b, &theme::palette(), false);
        })
        .paint_key(0)
        .absolute()
        .inset_0();
        let right = div().absolute().top(px(rim + TOP)).bottom(px(edge)).right(px(rim)).w(px(bar)).child(ScrollBar::vertical(&self.scroll));
        let bottom = div().absolute().left(px(rim + LEFT)).right(px(edge)).bottom(px(rim)).h(px(bar)).child(ScrollBar::horizontal(&self.scroll));
        div().relative().flex_1().min_h_0().overflow_hidden().child(frame).child(cells).child(right).child(bottom)
    }

    pub(super) fn reveal(&self, cx: &mut WindowCx) {
        let at = self.selection.cursor;
        let bounds = self.scroll.bounds();
        if let Some((top, bottom)) = self.geometry.rows.reveal(at.row, f32::from(bounds.size.height)) {
            self.scroll.reveal(cx, px(top), px(bottom));
        }
        if let Some((left, right)) = self.geometry.cols.reveal(at.col, f32::from(bounds.size.width)) {
            self.scroll.reveal_across(cx, px(left), px(right));
        }
    }

    fn offset(&self, scale: f32) -> (f32, f32) {
        let offset = self.scroll.visual_offset();
        let distance = |v: Pixels| (-f32::from(v) * scale).round() / scale;
        (distance(offset.x), distance(offset.y))
    }

    fn hit(&self, at: Point<Pixels>, cx: &WindowCx) -> Hit {
        let bounds = cx.listener_bounds();
        let (dx, dy) = self.offset(cx.scale_factor());
        let x = f32::from(at.x - bounds.left()) - LEFT;
        let y = f32::from(at.y - bounds.top()) - TOP;
        let (col, right) = self.geometry.cols.locate(x, f32::from(bounds.size.width) - LEFT, dx);
        let (row, bottom) = self.geometry.rows.locate(y, f32::from(bounds.size.height) - TOP, dy);
        Hit { at: Cell { row, col }, left: x < 0., top: y < 0., right, bottom }
    }

    fn press(&mut self, event: &MouseDownEvent, cx: &mut Cx<Self>) {
        if !self.commit(cx) {
            return;
        }
        let Hit { at, left, top, right, bottom } = self.hit(event.position, cx);
        let mut drag = None;
        let last = self.document.sheet().last;
        let selection = match (left, top) {
            (true, true) => Selection { anchor: last, cursor: Cell::default() },
            (true, false) if bottom <= 4. => {
                let extent = self.geometry.rows.extent(at.row);
                drag = Some(Drag::Resize { axis: Axis::Row, index: at.row, start: f32::from(event.position.y), extent, value: extent });
                self.selection
            }
            (false, true) if right <= 4. => {
                let extent = self.geometry.cols.extent(at.col);
                drag = Some(Drag::Resize { axis: Axis::Column, index: at.col, start: f32::from(event.position.x), extent, value: extent });
                self.selection
            }
            (true, false) => Selection { anchor: Cell { col: last.col, ..at }, cursor: Cell { col: 0, ..at } },
            (false, true) => Selection { anchor: Cell { row: last.row, ..at }, cursor: Cell { row: 0, ..at } },
            _ if at == self.selection.corners().1 && right <= 8. && bottom <= 8. => {
                drag = Some(Drag::Fill(at));
                self.selection
            }
            _ if event.modifiers.shift => Selection { cursor: at, ..self.selection },
            _ => Selection::single(at),
        };
        if drag.is_none() {
            self.select(selection, cx);
            if !top && !left && !event.modifiers.shift {
                match self.document.sheet().validation(at) {
                    Some(RuleKind::Checkbox) => {
                        self.toggle_check(cx);
                    }
                    Some(RuleKind::List(_)) if right <= 20. => self.list_popup(event.position, cx),
                    _ if event.click_count >= 2 => self.focus_editor(cx),
                    _ => drag = Some(Drag::Select),
                }
            }
        }
        self.dragging = drag;
        cx.stop_propagation();
    }

    fn drag(&mut self, event: &MouseMoveEvent, cx: &mut Cx<Self>) {
        if !event.dragging() || self.locked() || self.dragging.is_none() {
            return;
        }
        let hit = self.hit(event.position, cx);
        match &mut self.dragging {
            Some(Drag::Select) => {
                if hit.at != self.selection.cursor {
                    self.set_selection(Selection { cursor: hit.at, ..self.selection }, cx);
                }
                return;
            }
            Some(Drag::Fill(to)) => {
                if *to == hit.at {
                    return;
                }
                *to = hit.at;
            }
            Some(Drag::Resize { axis, start, extent, value, .. }) => {
                let (pos, min, max) = match axis {
                    Axis::Column => (f32::from(event.position.x), 16., 2048.),
                    Axis::Row => (f32::from(event.position.y), 12., 1024.),
                };
                *value = (*extent + pos - *start).round().clamp(min, max);
            }
            None => return,
        }
        self.generation += 1;
        cx.invalidate();
    }

    fn release(&mut self, cx: &mut Cx<Self>) {
        let drag = self.dragging.take();
        if self.locked() {
            return;
        }
        match drag {
            Some(Drag::Fill(to)) if !self.selection.contains(to) => {
                self.edit_book("Fill Series", cx, move |book, source, progress| data::series(book.sheet_mut(), source, to, &mut |n| progress.tick(n)));
            }
            Some(Drag::Resize { axis, index, extent, value, .. }) if extent != value => {
                self.edit_book("Resize Cells", cx, move |book, selection, _| {
                    let layout = &mut book.sheet_mut().layout;
                    match axis {
                        Axis::Row => layout.heights.insert(index, value as u16),
                        Axis::Column => layout.widths.insert(index, value as u16),
                    };
                    Ok(selection)
                });
            }
            _ => {}
        }
        self.generation += 1;
        cx.invalidate();
    }

    fn context(&mut self, event: &MouseDownEvent, cx: &mut Cx<Self>) {
        if !self.commit(cx) {
            return;
        }
        let hit = self.hit(event.position, cx);
        if !self.selection.contains(hit.at) {
            self.select(Selection::single(hit.at), cx);
        }
        let mut menu = if hit.top {
            Menu::new("Column")
                .item("Insert Columns", "insert-columns")
                .item("Delete Columns", "delete-columns")
                .item("Hide Columns", "hide-columns")
                .item("Show All Columns", "show-columns")
                .item("Move Left", "column-left")
                .item("Move Right", "column-right")
        } else if hit.left {
            Menu::new("Row")
                .item("Insert Rows", "insert-rows")
                .item("Delete Rows", "delete-rows")
                .item("Hide Rows", "hide-rows")
                .item("Show All Rows", "show-rows")
                .item("Move Up", "row-up")
                .item("Move Down", "row-down")
        } else {
            Menu::new("Cells")
                .item("Cut", "cut")
                .item("Copy", "copy")
                .item("Paste", "paste")
                .enabled(olo_kit::clipboard::has_text())
                .item("Clear", "clear")
                .separator()
                .item("Format Cells…", "format")
                .item("Validation…", "rules")
                .item("Define Name…", "sheet-options")
                .separator()
                .item("Sort and Filter…", "data")
                .item("Create Chart…", "charts")
                .item("Pivot Table…", "pivot")
        };
        self.available_items(&mut menu);
        let choose = cx.listener(|view, command: &str, cx| {
            view.perform(command, cx);
        });
        menu::context_menu(cx, menu, event.position, choose);
        cx.stop_propagation();
    }

    fn enter_choice(&mut self, text: &str, cx: &mut Cx<Self>) {
        if !self.commit(cx) {
            return;
        }
        let mut sheet = self.document.sheet().clone();
        if let Err(reason) = sheet.edit(self.selection.cursor, text).and_then(|_| self.document.book.fits(&sheet)) {
            self.problem(&reason, cx);
            return;
        }
        self.document.changed(sheet, self.selection, "Set Cell", Selection::single(self.selection.cursor));
        self.set_selection(self.selection, cx);
        self.recalculate(cx);
        self.focus.focus(cx);
    }

    pub(super) fn toggle_check(&mut self, cx: &mut Cx<Self>) -> bool {
        let at = self.selection.cursor;
        let sheet = self.document.sheet();
        if !matches!(sheet.validation(at), Some(RuleKind::Checkbox)) {
            return false;
        }
        let on = checked(sheet.text(at));
        self.enter_choice(if on { "FALSE" } else { "TRUE" }, cx);
        true
    }

    pub(super) fn list_popup(&mut self, pos: Point<Pixels>, cx: &mut Cx<Self>) {
        let at = self.selection.cursor;
        let sheet = self.document.sheet();
        let Some(RuleKind::List(items)) = sheet.validation(at) else {
            return;
        };
        let mut popup = Menu::new("Choose a Value");
        for (index, item) in items.iter().enumerate() {
            popup = popup.item(item.clone(), index.to_string()).checked(sheet.text(at) == item);
        }
        let items = items.clone();
        let choose = cx.listener(move |view, command: &str, cx| {
            if at == view.selection.cursor
                && let Some(item) = command.parse::<usize>().ok().and_then(|i| items.get(i))
            {
                view.enter_choice(item, cx);
            }
        });
        menu::context_menu(cx, popup, pos, choose);
    }

    fn paint(&self, g: &mut Painter, bounds: Bounds<Pixels>, draft: Option<&str>) {
        let width = f32::from(bounds.size.width) - LEFT;
        let height = f32::from(bounds.size.height) - TOP;
        if width <= 0. || height <= 0. {
            return;
        }
        review::own_grid(g, bounds);
        let p = theme::palette();
        let panel = style::c(p.panel_background);
        let header_line = style::shade(&p, p.panel_background, 1.23);
        let rule = style::shade(&p, p.document_background, 1.13);
        let pad = px(m::CELL_INSET);
        let (x, y) = self.offset(g.scale_factor());
        let columns = self.geometry.cols.visible(width, x);
        let rows = self.geometry.rows.visible(height, y);
        let rect = |left, top, w, h| Bounds { origin: point(bounds.left() + px(left), bounds.top() + px(top)), size: size(px(w), px(h)) };
        let body = rect(LEFT, TOP, width, height);
        let (a, b) = self.selection.corners();
        let sheet = self.document.sheet();
        let selection = if let Some(Drag::Fill(to)) = self.dragging { data::extend(self.selection, to).0 } else { self.selection };
        let mut refs = Vec::new();
        if let Some(text) = draft.filter(|s| self.option("SheetGrid", "references") && s.starts_with('=')) {
            references::visit(text, |_, r| {
                let visible = r.sheet.as_ref().is_none_or(|s| s.eq_ignore_ascii_case(&sheet.name));
                refs.push((visible.then(|| r.selection()), completion::color(refs.len(), &p)));
            });
        }
        style::fill_rect(g, bounds, panel);
        style::fill_rect(g, body, style::c(p.document_background));
        style::vline_left_of(g, body.left(), bounds.top(), bounds.bottom(), header_line);
        style::hline_above(g, bounds.left(), bounds.right(), body.top(), header_line);
        let header = |g: &mut Painter, r: Bounds<Pixels>, label: String, selected: bool, role, baseline: Pixels| {
            let ink = if selected {
                style::fill_rect(g, r, style::c(p.list_selected_background));
                style::c(p.list_selected_item_text)
            } else {
                style::c(p.panel_text)
            };
            let weight = if selected { FontWeight::BOLD } else { FontWeight::NORMAL };
            style::label_on_baseline_fit(g, r.center().x, baseline, Align::Center, label.clone(), style::PLAIN_SIZE, style::ui_font(weight), ink, r.size.width - px(4.));
            style::vline_left_of(g, r.right(), r.top(), r.bottom(), header_line);
            style::hline_above(g, r.left(), r.right(), r.bottom(), header_line);
            g.agent(agent::Node { role, name: Some(label.into()), enabled: !self.locked(), selected: Some(selected), clickable: true, bounds: r, ..Default::default() });
        };
        let headings = rect(LEFT, 0., width, TOP);
        let labels = rect(0., TOP, LEFT, height);
        review::scroll_area(g, headings);
        review::scroll_area(g, labels);
        for c in &columns {
            let r = rect(LEFT + c.start, 0., c.extent, TOP);
            let clip = rect(LEFT + c.clip, 0., width - c.clip, TOP);
            g.with_content_mask(Some(ContentMask { bounds: clip }), |g| {
                let baseline = style::baseline_at(g, r.center().y, style::PLAIN_SIZE);
                header(g, r, column(c.index), (a.col..=b.col).contains(&c.index), "ColumnHeader", baseline);
            });
        }
        review::scroll_area(g, body);
        for r in &rows {
            let cell = rect(0., TOP + r.start, LEFT, r.extent);
            let clip = rect(0., TOP + r.clip, LEFT, height - r.clip);
            // Center the row's type sizes on one baseline, including its
            // number. Use the whole row so scrolling across it cannot
            // shift the text up or down.
            let (mut small, mut large) = (style::PLAIN_SIZE, style::PLAIN_SIZE);
            let first = Cell { row: r.index, col: 0 };
            let last = Cell { row: r.index, col: crate::sheet::COLS - 1 };
            if sheet.has_formats() {
                for (at, format) in sheet.styles.range(first..=last) {
                    if sheet.layout.hidden_cols.contains(&at.col) {
                        continue;
                    }
                    let size = f32::from(format.size);
                    small = small.min(size);
                    large = large.max(size);
                }
            }
            let baseline = style::baseline_at(g, cell.center().y, (small + large) / 2.);
            g.with_content_mask(Some(ContentMask { bounds: clip }), |g| {
                header(g, cell, (r.index + 1).to_string(), (a.row..=b.row).contains(&r.index), "RowHeader", baseline);
            });
            for c in &columns {
                let at = Cell { row: r.index, col: c.index };
                let cell = rect(LEFT + c.start, TOP + r.start, c.extent, r.extent);
                let l = c.start.max(c.clip);
                let t = r.start.max(r.clip);
                let clip = rect(LEFT + l, TOP + t, (c.start + c.extent).min(width) - l, (r.start + r.extent).min(height) - t);
                if clip.size.width <= px(0.) || clip.size.height <= px(0.) {
                    continue;
                }
                let selected = selection.contains(at);
                let current = at == self.selection.cursor;
                let raw = sheet.text(at);
                let value = self.value(at);
                let style = data::visible_style(sheet, at, value.as_ref().unwrap_or(&Value::Empty));
                let entry = sheet.validation(at);
                let check = matches!(entry, Some(RuleKind::Checkbox)).then(|| checked(raw));
                let dropdown = matches!(entry, Some(RuleKind::List(_)));
                let (text, number, error) = if current && let Some(text) = draft {
                    (text.to_owned(), false, false)
                } else if self.formulas && raw.starts_with('=') {
                    (raw.to_owned(), false, false)
                } else {
                    match value {
                        Ok(value) => (style.display(&value), matches!(value, Value::Number(_)), false),
                        Err(reason) => (reason.to_owned(), false, true),
                    }
                };
                let background = if selected { p.list_selected_background } else { style.fill.map(rgba).unwrap_or(p.document_background) };
                let ink = style::c(if selected {
                    p.list_selected_item_text
                } else if error {
                    p.failure
                } else {
                    palette::readable(style.ink.map(rgba).unwrap_or(p.document_text), background, 4.5)
                });
                g.with_content_mask(Some(ContentMask { bounds: clip }), |g| {
                    if selected || style.fill.is_some() {
                        style::fill_rect(g, cell, style::c(background));
                    }
                    style::vline_left_of(g, cell.right(), cell.top(), cell.bottom(), rule);
                    style::hline_above(g, cell.left(), cell.right(), cell.bottom(), rule);
                    if style.border {
                        style::frame_rect(g, cell, ink);
                    }
                    if let Some(on) = check {
                        let side = (c.extent.min(r.extent) - 4.).clamp(4., 14.);
                        let square = style::snap_centred(g, cell.center(), side, side);
                        style::frame_rect(g, square, ink);
                        if on {
                            style::check_mark(g, square, ink);
                        }
                    } else {
                        let reserve = if dropdown { px(15.) } else { px(0.) };
                        if dropdown {
                            style::split_mark(g, point(cell.right() - px(9.), cell.center().y), true, ink);
                        }
                        if !text.is_empty() {
                            let align = if number && style.align == format::Align::Auto { format::Align::Right } else { style.align };
                            let (x, align) = match align {
                                format::Align::Right => (cell.right() - pad - reserve, Align::Right),
                                format::Align::Center => (cell.center().x - reserve * 0.5, Align::Center),
                                _ => (cell.left() + pad, Align::Left),
                            };
                            let line = style::one_line(&text);
                            let shown = if line.len() > 512 { format!("{}…", &line[..line.floor_char_boundary(512)]) } else { line.into_owned() };
                            let area = style::label_on_baseline_fit(g, x, baseline, align, shown, f32::from(style.size), style.font(), ink, cell.size.width - pad * 2. - reserve);
                            if style.underline {
                                style::hline_above(g, area.left(), area.right(), area.bottom(), ink);
                            }
                        }
                    }
                    if current {
                        style::frame_rect(g, cell, style::c(p.keyboard_navigation));
                    }
                    if let Some((_, color)) = refs.iter().find(|(range, _)| range.is_some_and(|s| s.contains(at))) {
                        style::frame_rect(g, cell, *color);
                    }
                    if at == b {
                        let grip = Bounds { origin: point(cell.right() - px(6.), cell.bottom() - px(6.)), size: size(px(6.), px(6.)) };
                        style::fill_rect(g, grip, style::c(p.keyboard_navigation));
                    }
                    g.agent(agent::Node {
                        role: "Cell",
                        name: Some(at.to_string().into()),
                        value: Some(text.into()),
                        bounds: cell,
                        row: Some(at.row),
                        selected: Some(selected),
                        checked: check,
                        enabled: !self.locked(),
                        clickable: true,
                        ..Default::default()
                    });
                });
            }
        }
        let freeze_x = self.geometry.cols.freeze(width);
        let freeze_y = self.geometry.rows.freeze(height);
        if freeze_x > 0. {
            style::vline_left_of(g, body.left() + px(freeze_x), bounds.top(), body.bottom(), header_line);
        }
        if freeze_y > 0. {
            style::hline_above(g, bounds.left(), body.right(), body.top() + px(freeze_y), header_line);
        }
        if let Some(Drag::Resize { axis, index, value, .. }) = self.dragging {
            let ink = style::c(p.keyboard_navigation);
            match axis {
                Axis::Column => {
                    if let Some(span) = columns.iter().find(|s| s.index == index) {
                        style::vline_left_of(g, body.left() + px(span.start + value), bounds.top(), body.bottom(), ink);
                    }
                }
                Axis::Row => {
                    if let Some(span) = rows.iter().find(|s| s.index == index) {
                        style::hline_above(g, bounds.left(), body.right(), body.top() + px(span.start + value), ink);
                    }
                }
            }
        }
    }
}

fn checked(raw: &str) -> bool {
    raw == "1" || raw.eq_ignore_ascii_case("TRUE")
}
fn rgba([r, g, b]: [u8; 3]) -> [u8; 4] {
    [r, g, b, 255]
}
