//! One scroller drives both pinned axes and the visible cells.

use olo_kit::{
    Bounds, ContentMask, Cx, Element, FontWeight, InteractiveElement as _, MouseButton, MouseDownEvent, MouseMoveEvent, Painter, ParentElement as _, Pixels, Point, Styled as _, WindowCx, agent, div,
    metrics as m, point, px, review, size,
    style::{self, Align},
    theme,
    widgets::{SCROLL_BAR, ScrollBar},
};

use crate::{
    Workspace,
    formula::Value,
    sheet::{COLS, Cell, ROWS, Selection, column},
};

const WIDTH: f32 = 112.;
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
            .track_scroll(&self.scroll)
            .overflow_scroll()
            .child(div().flex_shrink_0().w(px(WIDTH * COLS as f32)).h(px(HEIGHT * ROWS as f32)));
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
            .on_mouse_move(cx.listener(Self::drag))
            .on_mouse_up(MouseButton::Left, cx.listener(|view, _, _| view.dragging = false))
            .on_mouse_up_out(MouseButton::Left, cx.listener(|view, _, _| view.dragging = false))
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
        let top = HEIGHT * at.row as f32;
        let left = WIDTH * at.col as f32;
        self.scroll.reveal(cx, px(top), px(top + HEIGHT));
        self.scroll.reveal_across(cx, px(left), px(left + WIDTH));
    }

    fn offset(&self, scale: f32) -> (f32, f32) {
        let offset = self.scroll.visual_offset();
        let distance = |v: Pixels| (-f32::from(v) * scale).round() / scale;
        (distance(offset.x), distance(offset.y))
    }

    fn hit(&self, at: Point<Pixels>, cx: &WindowCx) -> (Cell, bool, bool) {
        let bounds = cx.listener_bounds();
        let (dx, dy) = self.offset(cx.scale_factor());
        let x = f32::from(at.x - bounds.left()) - LEFT;
        let y = f32::from(at.y - bounds.top()) - TOP;
        let col = (((x + dx) / WIDTH) as usize).min(COLS - 1);
        let row = (((y + dy) / HEIGHT) as usize).min(ROWS - 1);
        (Cell { row, col }, x < 0., y < 0.)
    }

    fn press(&mut self, event: &MouseDownEvent, cx: &mut Cx<Self>) {
        if self.locked() {
            return;
        }
        let (at, left, top) = self.hit(event.position, cx);
        let last = self.document.sheet.last;
        let selection = match (left, top) {
            (true, true) => Selection { anchor: last, cursor: Cell::default() },
            (true, false) => Selection { anchor: Cell { col: last.col, ..at }, cursor: Cell { col: 0, ..at } },
            (false, true) => Selection { anchor: Cell { row: last.row, ..at }, cursor: Cell { row: 0, ..at } },
            _ if event.modifiers.shift => Selection { cursor: at, ..self.selection },
            _ => Selection::single(at),
        };
        self.select(selection, cx);
        self.dragging = !left && !top && event.click_count == 1;
        if !left && !top && event.click_count >= 2 {
            self.editor.focus(cx);
        }
        cx.stop_propagation();
    }

    fn drag(&mut self, event: &MouseMoveEvent, cx: &mut Cx<Self>) {
        if !event.dragging() || !self.dragging || self.locked() {
            return;
        }
        let (cursor, _, _) = self.hit(event.position, cx);
        if cursor != self.selection.cursor {
            self.set_selection(Selection { cursor, ..self.selection }, cx);
        }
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
        let columns = (x / WIDTH) as usize..(((x + width) / WIDTH).ceil() as usize).min(COLS);
        let rows = (y / HEIGHT) as usize..(((y + height) / HEIGHT).ceil() as usize).min(ROWS);
        let rect = |left, top, w, h| Bounds { origin: point(bounds.left() + px(left), bounds.top() + px(top)), size: size(px(w), px(h)) };
        let body = rect(LEFT, TOP, width, height);
        let (a, b) = self.selection.corners();
        style::fill_rect(g, bounds, panel);
        style::fill_rect(g, body, style::c(p.document_background));
        style::vline_left_of(g, body.left(), bounds.top(), bounds.bottom(), header_line);
        style::hline_above(g, bounds.left(), bounds.right(), body.top(), header_line);

        let header = |g: &mut Painter, r: Bounds<Pixels>, label: String, selected: bool, role| {
            let ink = if selected {
                style::fill_rect(g, r, style::c(p.list_selected_background));
                style::c(p.list_selected_item_text)
            } else {
                style::c(p.panel_text)
            };
            let weight = if selected { FontWeight::BOLD } else { FontWeight::NORMAL };
            style::label(g, r.center().x, r.center().y, Align::Center, label.clone(), style::DETAIL_SIZE, style::ui_font(weight), ink);
            style::vline_left_of(g, r.right(), r.top(), r.bottom(), header_line);
            style::hline_above(g, r.left(), r.right(), r.bottom(), header_line);
            g.agent(agent::Node { role, name: Some(label.into()), enabled: !self.locked(), selected: Some(selected), clickable: true, bounds: r, ..Default::default() });
        };
        let headings = rect(LEFT, 0., width, TOP);
        g.with_content_mask(Some(ContentMask { bounds: headings }), |g| {
            review::scroll_area(g, headings);
            for col in columns.clone() {
                let r = rect(LEFT + col as f32 * WIDTH - x, 0., WIDTH, TOP);
                header(g, r, column(col), (a.col..=b.col).contains(&col), "ColumnHeader");
            }
        });
        let labels = rect(0., TOP, LEFT, height);
        g.with_content_mask(Some(ContentMask { bounds: labels }), |g| {
            review::scroll_area(g, labels);
            for row in rows.clone() {
                let r = rect(0., TOP + row as f32 * HEIGHT - y, LEFT, HEIGHT);
                header(g, r, (row + 1).to_string(), (a.row..=b.row).contains(&row), "RowHeader");
            }
        });
        let font = style::ui_font(FontWeight::NORMAL);
        g.with_content_mask(Some(ContentMask { bounds: body }), |g| {
            review::scroll_area(g, body);
            for row in rows {
                for col in columns.clone() {
                    let at = Cell { row, col };
                    let cell = rect(LEFT + col as f32 * WIDTH - x, TOP + row as f32 * HEIGHT - y, WIDTH, HEIGHT);
                    let selected = self.selection.contains(at);
                    let current = at == self.selection.cursor;
                    if selected {
                        style::fill_rect(g, cell, style::c(p.list_selected_background));
                    }
                    style::vline_left_of(g, cell.right(), cell.top(), cell.bottom(), rule);
                    style::hline_above(g, cell.left(), cell.right(), cell.bottom(), rule);
                    if current {
                        style::frame_rect(g, cell, style::c(p.keyboard_navigation));
                    }
                    let raw = self.document.sheet.text(at);
                    let formula = raw.starts_with('=');
                    let (text, number, error) = if current && let Some(text) = draft {
                        (text.to_owned(), false, false)
                    } else if formula && !self.formulas {
                        match self.value(at) {
                            Ok(value) => (value.display(), matches!(value, Value::Number(_)), false),
                            Err(reason) => (reason.to_string(), false, true),
                        }
                    } else {
                        (raw.strip_prefix('\'').unwrap_or(raw).to_owned(), raw.trim().parse::<f64>().is_ok_and(f64::is_finite), false)
                    };
                    if !text.is_empty() {
                        let ink = if selected {
                            style::c(p.list_selected_item_text)
                        } else if error {
                            style::c(p.failure)
                        } else {
                            style::c(p.document_text)
                        };
                        let (x, align) = if number { (cell.right() - pad, Align::Right) } else { (cell.left() + pad, Align::Left) };
                        let line = style::one_line(&text);
                        let shown = if line.len() > 512 { format!("{}…", &line[..line.floor_char_boundary(512)]) } else { line.into_owned() };
                        style::label_fit(g, x, cell.center().y, align, shown, style::PLAIN_SIZE, font.clone(), ink, cell.size.width - pad * 2.);
                    }
                    g.agent(agent::Node {
                        role: "Cell",
                        name: Some(at.to_string().into()),
                        value: Some(text.into()),
                        bounds: cell,
                        row: Some(row),
                        selected: Some(selected),
                        enabled: !self.locked(),
                        clickable: true,
                        ..Default::default()
                    });
                }
            }
        });
    }
}
