//! The sheet keeps its aspect ratio. Pointer positions and paths share
//! the same page transform, including when a zoomed page scrolls.

use olo_kit::{
    Bounds, ContentMask, CursorStyle, Cx, Element, FontWeight, Hsla, InteractiveElement as _, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Painter, ParentElement as _, PathBuilder,
    Pixels, Point, Styled as _, TextAlign, agent, div, icons, menu, metrics as m, palette,
    para::Para,
    point, px, style, theme,
    widgets::{SCROLL_BAR, ScrollView},
    words,
};

use super::{
    Workspace,
    document::{Drawing, GRID, HEIGHT, Kind, MAX_OBJECTS, Object, Pt, WIDTH, arrowhead},
};

struct Sheet {
    bounds: Bounds<Pixels>,
    scale: f32,
}

fn ink([r, g, b]: [u8; 3]) -> Hsla {
    style::c([r, g, b, 255])
}

impl Sheet {
    fn new(space: Bounds<Pixels>, zoom: u16) -> Self {
        let room = space.inset(px(if space.size.height < px(160.) { m::TIGHT } else { m::SPACING }));
        let scale = if zoom == 0 { (f32::from(room.size.width) / WIDTH).min(f32::from(room.size.height) / HEIGHT).max(0.001) } else { f32::from(zoom) / 100. };
        let half = point(px(WIDTH * scale * 0.5), px(HEIGHT * scale * 0.5));
        Self { bounds: Bounds::from_corners(space.center() - half, space.center() + half), scale }
    }

    fn point(&self, p: Pt) -> Point<Pixels> {
        self.bounds.origin + point(px(p.x * self.scale), px(p.y * self.scale))
    }

    fn page(&self, point: Point<Pixels>) -> Pt {
        let v = point - self.bounds.origin;
        Pt::new(f32::from(v.x) / self.scale, f32::from(v.y) / self.scale)
    }

    fn tolerance(&self) -> f32 {
        (5. / self.scale).min(16.)
    }

    fn background(&self, g: &mut Painter, grid: bool, enabled: bool, cursor: CursorStyle) {
        let p = theme::palette();
        let page = style::snap(g, self.bounds);
        style::soft_shadow(g, page, &p);
        style::fill_rect(g, page, style::c(palette::WHITE));
        style::frame_rect(g, page, style::shade(&p, p.panel_background, 1.25));
        if enabled {
            g.set_cursor_style(cursor, page);
        }
        agent::record(
            g,
            agent::Node {
                role: "Image",
                name: Some(words::tr_keyed("Draw Document", "Drawing").into()),
                value: Some("960 × 600".into()),
                bounds: page,
                enabled,
                clickable: true,
                ..Default::default()
            },
        );
        if !grid {
            return;
        }
        let inside = style::inset(g, page, 1.);
        // Each stride divides both the 80 columns and the 50 rows. The
        // last grid cell stays as wide and tall as the first at any zoom.
        let minimum = m::TIGHT + 2. * f32::from(style::hairline(g));
        let Some(stride) = [1usize, 2, 5, 10].into_iter().find(|&step| step as f32 * GRID * self.scale >= minimum) else { return };
        let rule = |n: usize| style::c(palette::mix(palette::WHITE, palette::BLACK, if n.is_multiple_of(5 * stride) { 0.105 } else { 0.045 }));
        for x in (stride..(WIDTH / GRID) as usize).step_by(stride) {
            style::vline(g, self.bounds.left() + px(x as f32 * GRID * self.scale), inside.top(), inside.bottom(), rule(x));
        }
        for y in (stride..(HEIGHT / GRID) as usize).step_by(stride) {
            style::hline(g, inside.left(), inside.right(), self.bounds.top() + px(y as f32 * GRID * self.scale), rule(y));
        }
    }

    fn path(&self, builder: &mut PathBuilder, o: &Object) {
        if o.kind == Kind::Ellipse {
            let c = o.center();
            let r = o.radius();
            let left = self.point(Pt::new(c.x - r.x, c.y));
            let right = self.point(Pt::new(c.x + r.x, c.y));
            let radius = point(px(r.x * self.scale), px(r.y * self.scale));
            builder.move_to(left);
            builder.arc_to(radius, px(0.), false, true, right);
            builder.arc_to(radius, px(0.), false, true, left);
            builder.close();
        } else {
            builder.add_polygon(&o.outline().map(|pt| self.point(pt)), true);
        }
    }

    fn object(&self, g: &mut Painter, page: &Drawing, obj: &Object, moving: bool) -> Bounds<Pixels> {
        let draw = |g: &mut Painter, builder: PathBuilder, color| {
            if let Ok(path) = if moving { builder.build_for_frame() } else { builder.build() } {
                g.paint_path(path, color);
            }
        };
        let mut edge = PathBuilder::stroke(px(self.scale * f32::from(obj.ink.width)));
        let stroke = ink(obj.ink.stroke());
        if obj.kind.line() {
            let [a, b] = page.ends(obj);
            if (b - a).length() > 0. {
                edge.move_to(self.point(a));
                edge.line_to(self.point(b));
                draw(g, edge, stroke);
                if obj.kind == Kind::Arrow {
                    let mut head = PathBuilder::fill();
                    head.add_polygon(&arrowhead(a, b, obj.ink.width).map(|pt| self.point(pt)), true);
                    draw(g, head, stroke);
                }
            }
            return Bounds::from_corners(self.point(Pt::new(a.x.min(b.x), a.y.min(b.y))), self.point(Pt::new(a.x.max(b.x), a.y.max(b.y)))).dilate(px(3.));
        }
        let [a, b] = obj.bounds();
        let area = Bounds::from_corners(self.point(a), self.point(b));
        if !obj.large_enough() {
            return area;
        }
        if obj.kind != Kind::Text {
            if let Some(fill) = obj.ink.fill() {
                let mut face = PathBuilder::fill();
                self.path(&mut face, obj);
                draw(g, face, ink(fill));
            }
            self.path(&mut edge, obj);
            draw(g, edge, stroke);
        }
        let size = obj.label_size() * self.scale;
        if !obj.label.is_empty() && size >= 1. {
            // The label follows this shape as the person moves it.
            olo_kit::review::own_grid(g, area);
            let center = area.center();
            style::label_fit(g, center.x, center.y, style::Align::Center, obj.label.clone(), size, style::ui_font(FontWeight::NORMAL), ink(obj.ink.text(obj.kind)), area.size.width);
        }
        area
    }
}

impl Workspace {
    fn paint(&self, g: &mut Painter, bounds: Bounds<Pixels>) {
        let sheet = Sheet::new(bounds, self.zoom);
        let enabled = !self.pending.busy();
        let p = theme::palette();
        let cursor = match self.tool {
            Some(Kind::Text) => CursorStyle::IBeam,
            Some(_) => CursorStyle::Crosshair,
            None if self.editor.dragging() => CursorStyle::ClosedHand,
            None => CursorStyle::Arrow,
        };
        sheet.background(g, self.grid, enabled, cursor);
        let page = &self.editor.page;
        olo_kit::review::own_grid(g, sheet.bounds);
        g.with_content_mask(Some(ContentMask { bounds: sheet.bounds }), |g| {
            if page.drawing.objects.is_empty() && self.editing.is_none() && sheet.bounds.size.width >= px(240.) && sheet.bounds.size.height >= px(140.) && self.zoom == 0 {
                let at = point(sheet.bounds.center().x, sheet.bounds.top() + sheet.bounds.size.height * 0.38);
                let logo = style::snap_centred(g, at, 48., 48.);
                icons::paint(g, logo, "ruler");
                let title = if self.tool.is_none() { "Choose a drawing tool" } else { "New drawing" };
                let y = logo.bottom() + px(m::SPACING + m::LABEL_ROW * 0.5);
                let width = sheet.bounds.size.width - px(2. * m::SPACING);
                style::label_fit(g, at.x, y, style::Align::Center, words::tr(title), style::LEAD_SIZE, style::ui_font(FontWeight::BOLD), style::c(palette::BLACK), width);
                let hint = words::tr(self.hint());
                let mut lines = Para::plain(hint, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), ink([71, 88, 113]), f32::from(width), None);
                let top = y + px(m::LABEL_ROW);
                if top + px(lines.h + m::TIGHT) <= sheet.bounds.bottom() {
                    lines.align = TextAlign::Center;
                    let origin = point(at.x - px(lines.w * 0.5), top);
                    lines.paint(g, origin);
                    agent::record(g, agent::Node::label(hint, Bounds::from_corners(origin, origin + point(px(lines.w), px(lines.h)))));
                }
            }
            for (i, obj) in page.drawing.objects.iter().enumerate() {
                let moving = self.editor.dragging() && (page.selection == Some(i) || obj.links.contains(&page.selection));
                let bounds = sheet.object(g, &page.drawing, obj, moving);
                // A rectangle around a diagonal arrow can cover unrelated
                // objects. Give agents a point on the line to pick. A shape
                // tool draws on the page, so it exposes the existing
                // objects as content until a tool can act on them.
                let clickable = enabled && (self.tool.is_none() || matches!(self.tool, Some(Kind::Text | Kind::Arrow)) && !obj.kind.line());
                let bounds = if clickable && obj.kind.line() {
                    let side = (GRID * sheet.scale).clamp(1., 8.);
                    let half = point(px(side / 2.), px(side / 2.));
                    Bounds::from_corners(bounds.center() - half, bounds.center() + half)
                } else {
                    bounds
                };
                let value = if obj.label.is_empty() {
                    let [a, b] = page.drawing.ends(obj);
                    format!("{:.0}, {:.0} to {:.0}, {:.0}", a.x, a.y, b.x, b.y)
                } else {
                    obj.label.clone()
                };
                agent::record(
                    g,
                    agent::Node {
                        role: "Image",
                        name: Some(obj.kind.name().into()),
                        value: Some(value.into()),
                        bounds,
                        clickable,
                        enabled,
                        selected: Some(page.selection == Some(i)),
                        row: Some(i),
                        ..Default::default()
                    },
                );
            }
        });
        if let Some(o) = page.selected() {
            let edge = style::c(p.keyboard_navigation);
            if !o.kind.line() {
                let [a, b] = o.bounds();
                let bounds = Bounds::from_corners(sheet.point(a), sheet.point(b));
                // The selection halo follows the object across the grid.
                // It can touch a rule anywhere along a drag.
                olo_kit::review::unrecorded(g, |g| style::frame_rect(g, bounds.dilate(px(3.)), edge));
            }
            for point in page.handles() {
                let handle = style::snap_centred(g, sheet.point(point), 7., 7.);
                style::fill_rect(g, handle, style::c(palette::WHITE));
                style::frame_rect(g, handle, edge);
            }
        }
    }

    fn pointer_down(&mut self, event: &MouseDownEvent, cx: &mut Cx<Self>) {
        if self.pending.busy() || !self.apply_label(cx) {
            return;
        }
        self.focus.focus(cx);
        let sheet = Sheet::new(cx.listener_bounds(), self.zoom);
        if !sheet.bounds.contains(&event.position) {
            self.editor.page.selection = None;
            cx.invalidate();
            return;
        }
        let at = sheet.page(event.position).on_page();
        let tolerance = sheet.tolerance();
        if event.button == MouseButton::Right {
            self.editor.page.selection = self.editor.page.drawing.hit(at, tolerance, false);
            let choose = cx.listener(|v, name: &str, cx| {
                v.action(name, cx);
            });
            let actions = self.edit_menu(cx);
            menu::context_menu(cx, actions, event.position, choose);
        } else if self.tool == Some(Kind::Text) || (self.tool.is_none() && event.click_count == 2) {
            let add = self.tool == Some(Kind::Text);
            self.editor.page.selection = self.editor.page.drawing.hit(at, tolerance, add);
            if self.editor.page.selection.is_some() {
                self.edit_label(None, cx);
            } else if add && self.editor.page.drawing.objects.len() < MAX_OBJECTS {
                self.edit_label(Some(at.rounded(self.grid)), cx);
            }
        } else {
            self.editor.start(self.tool, self.default_ink, at, self.grid, tolerance);
        }
        cx.prevent_default();
        cx.stop_propagation();
        cx.invalidate();
    }

    fn pointer_drag(&mut self, position: Point<Pixels>, shift: bool, finish: bool, cx: &mut Cx<Self>) {
        if !self.editor.dragging() {
            return;
        }
        let sheet = Sheet::new(cx.listener_bounds(), self.zoom);
        self.editor.drag_to(sheet.page(position), self.grid, shift, sheet.tolerance());
        if finish {
            self.editor.finish();
            cx.invalidate();
        } else {
            cx.invalidate_at_frame();
        }
    }

    pub(super) fn canvas(&self, cx: &Cx<Self>) -> Element {
        let mut canvas = cx
            .canvas(Self::paint)
            .size_full()
            .flex_shrink_0()
            .on_mouse_down(MouseButton::Left, cx.listener(Self::pointer_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::pointer_down))
            .on_drag_move(cx.listener(|v, e: &MouseMoveEvent, cx| v.pointer_drag(e.position, e.modifiers.shift, false, cx)))
            .on_window_mouse_up(cx.listener(|v, e: &MouseUpEvent, cx| {
                if e.button == MouseButton::Left {
                    v.pointer_drag(e.position, e.modifiers.shift, true, cx);
                }
            }));
        let mut horizontal = false;
        let mut vertical = false;
        if self.zoom != 0 {
            let z = f32::from(self.zoom) / 100.;
            let (width, height) = (WIDTH * z + 2. * m::SPACING, HEIGHT * z + 2. * m::SPACING);
            canvas = canvas.min_w(px(width)).min_h(px(height));
            let border = 4. * style::line_pixels(cx.scale_factor()) / cx.scale_factor();
            let spare_x = f32::from(self.viewport.width) - border - width;
            let spare_y = f32::from(self.viewport.height) - border - height;
            horizontal = spare_x < 0. || spare_y < 0. && spare_x < SCROLL_BAR;
            vertical = spare_y < 0. || spare_x < 0. && spare_y < SCROLL_BAR;
        }
        let view = ScrollView::new(&self.scroll).desk().horizontal(horizontal).vertical(vertical).focused(self.focus.is_focused(cx) && cx.is_window_active()).child(canvas);
        div().w_full().flex_1().min_h_0().overflow_hidden().child(view).on_bounds_changed(cx.listener(|v, b: &Bounds<Pixels>, cx| {
            if v.viewport != b.size {
                v.viewport = b.size;
                if v.zoom != 0 {
                    cx.invalidate();
                }
            }
        }))
    }
}
