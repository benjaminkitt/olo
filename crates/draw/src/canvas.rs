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
    document::{Frame, GRID, Guide, Kind, MAX_NODES, Object, Pt, arrowhead},
    gestures::{Mark, Snap},
    paths::{Contour, Knot, midpoint},
};

struct Sheet {
    bounds: Bounds<Pixels>,
    scale: f32,
    size: Pt,
}

fn ink([r, g, b]: [u8; 3]) -> Hsla {
    style::c([r, g, b, 255])
}

impl Sheet {
    fn new(space: Bounds<Pixels>, zoom: u16, size: Pt, rulers: bool) -> Self {
        let space = if rulers && space.size.height > px(120.) { Bounds::from_corners(space.origin + point(px(36.), px(22.)), space.bottom_right()) } else { space };
        let room = space.inset(px(if space.size.height < px(160.) { m::TIGHT } else { m::SPACING }));
        let scale = if zoom == 0 { (f32::from(room.size.width) / size.x).min(f32::from(room.size.height) / size.y).max(0.001) } else { f32::from(zoom) / 100. };
        let half = point(px(size.x * scale * 0.5), px(size.y * scale * 0.5));
        Self { bounds: Bounds::from_corners(space.center() - half, space.center() + half), scale, size }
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
                value: Some(format!("{} × {}", self.size.x, self.size.y).into()),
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
        let size = self.size;
        let minimum = m::TIGHT + 2. * f32::from(style::hairline(g));
        let Some(stride) = [1usize, 2, 5, 10].into_iter().find(|&step| step as f32 * GRID * self.scale >= minimum) else { return };
        let rule = |n: usize| style::c(palette::mix(palette::WHITE, palette::BLACK, if n.is_multiple_of(5 * stride) { 0.105 } else { 0.045 }));
        for x in (stride..(size.x / GRID) as usize).step_by(stride) {
            style::vline(g, self.bounds.left() + px(x as f32 * GRID * self.scale), inside.top(), inside.bottom(), rule(x));
        }
        for y in (stride..(size.y / GRID) as usize).step_by(stride) {
            style::hline(g, inside.left(), inside.right(), self.bounds.top() + px(y as f32 * GRID * self.scale), rule(y));
        }
    }

    fn frame(&self, frame: Frame) -> Bounds<Pixels> {
        Bounds::from_corners(self.point(frame.0), self.point(frame.1))
    }
    fn guide(&self, g: &mut Painter, guide: Guide, color: Hsla) {
        if guide.horizontal {
            let y = self.point(Pt::new(0., guide.at)).y;
            style::hline(g, self.bounds.left(), self.bounds.right(), y, color);
        } else {
            let x = self.point(Pt::new(guide.at, 0.)).x;
            style::vline(g, x, self.bounds.top(), self.bounds.bottom(), color);
        }
    }
    fn rulers(&self, g: &mut Painter, bounds: Bounds<Pixels>) {
        let p = theme::palette();
        let ink = style::c(p.panel_text);
        let face = style::c(p.panel_background);
        let top = Bounds::from_corners(bounds.origin, point(bounds.right(), bounds.top() + px(21.)));
        let side = Bounds::from_corners(bounds.origin, point(bounds.left() + px(35.), bounds.bottom()));
        style::fill_rect(g, top, face);
        style::fill_rect(g, side, face);
        olo_kit::review::own_grid(g, top);
        olo_kit::review::own_grid(g, side);
        let step = [10., 20., 50., 100., 200., 500., 1000., 2000., 5000., 10000.].into_iter().find(|n| n * self.scale > 54.).unwrap_or(20000.);
        for horizontal in [false, true] {
            for i in 0..=(self.size.axis(horizontal) / step) as usize {
                let n = i as f32 * step;
                let at = self.point(Pt::new(n, n));
                let (x, y) = if horizontal {
                    style::hline(g, side.right() - px(4.), side.right(), at.y, ink);
                    (side.center().x - px(2.), at.y)
                } else {
                    style::vline(g, at.x, top.bottom() - px(4.), top.bottom(), ink);
                    (at.x, top.center().y)
                };
                style::label_fit(g, x, y, style::Align::Center, n.to_string(), 10., style::ui_font(FontWeight::NORMAL), ink, px(30.));
            }
        }
    }
    fn contour(&self, builder: &mut PathBuilder, contour: &Contour, offset: Pt) {
        let point = |p: Pt| self.point(p + offset);
        let Some(first) = contour.nodes.first() else { return };
        builder.move_to(point(first.p));
        for (a, b) in contour.edges() {
            if a.outgoing == a.p && b.incoming == b.p {
                builder.line_to(point(b.p));
            } else {
                builder.cubic_bezier_to(point(b.p), point(a.outgoing), point(b.incoming));
            }
        }
        if contour.closed {
            builder.close();
        }
    }
    fn segment(&self, g: &mut Painter, a: Pt, b: Pt, color: Hsla) {
        let mut edge = PathBuilder::stroke(px(1.));
        edge.move_to(self.point(a));
        edge.line_to(self.point(b));
        if let Ok(path) = edge.build_for_frame() {
            g.paint_path(path, color);
        }
    }
    fn knots(&self, g: &mut Painter, c: &Contour, color: Hsla) {
        for k in &c.nodes {
            for h in [k.incoming, k.outgoing] {
                if h != k.p {
                    self.segment(g, k.p, h, color);
                    style::dot(g, self.point(h), 6., color);
                }
            }
            let handle = style::snap_centred(g, self.point(k.p), 7., 7.);
            style::fill_rect(g, handle, style::c(palette::WHITE));
            style::frame_rect(g, handle, color);
        }
    }
    fn object(&self, g: &mut Painter, obj: &Object, route: &[Pt], moving: bool, outlines: Option<&Vec<Contour>>) {
        if !obj.large_enough() {
            return;
        }
        let draw = |g: &mut Painter, builder: PathBuilder, color: olo_kit::Background| {
            if let Ok(path) = if moving { builder.build_for_frame() } else { builder.build() } {
                g.paint_path(path, color);
            }
        };
        let curves = if obj.kind.line() { vec![Contour::poly(route.iter().copied(), false)] } else { obj.contours() };
        let make = |mut builder: PathBuilder, offset: Pt| {
            for contour in &curves {
                self.contour(&mut builder, contour, offset);
            }
            builder
        };
        let fill_path = || {
            let options = if obj.ink.nonzero { olo_kit::FillOptions::non_zero() } else { olo_kit::FillOptions::even_odd() };
            PathBuilder::fill().with_style(olo_kit::PathStyle::Fill(options))
        };
        let w = f32::from(obj.ink.width) * self.scale;
        let stroke = ink(obj.ink.stroke());
        if obj.ink.shadow && obj.kind != Kind::Text {
            let shade = style::c([0, 0, 0, 55]);
            let builder = if obj.kind.line() || obj.ink.fill().is_none() && obj.kind != Kind::Image { PathBuilder::stroke(px(w.max(0.1))) } else { fill_path() };
            draw(g, make(builder, Pt::new(4., 5.)), shade.into());
        }
        if let Some(pic) = obj.image.as_ref().and_then(|im| im.render.get()) {
            let [a, b, c, d] = obj.frame().corners().map(|p| self.point(obj.rotate(p)));
            let tex = [(a, point(0., 0.)), (b, point(1., 0.)), (c, point(1., 1.)), (d, point(0., 1.))];
            let _ = g.paint_image_triangles(pic.clone(), &[[tex[0], tex[1], tex[2]], [tex[0], tex[2], tex[3]]], style::c(palette::WHITE));
        }
        if !matches!(obj.kind, Kind::Text | Kind::Image) {
            if !obj.kind.line()
                && let Some(fill) = obj.ink.fill()
            {
                let face = if let Some(end) = obj.ink.gradient {
                    olo_kit::linear_gradient(180., olo_kit::linear_color_stop(ink(fill), 0.), olo_kit::linear_color_stop(ink(end), 1.))
                } else {
                    ink(fill).into()
                };
                draw(g, make(fill_path(), Pt::default()), face);
            }
            if w > 0. {
                let mut line = PathBuilder::stroke(px(w));
                if obj.ink.dashed {
                    line = line.dash_array(&[px(w * 3.), px(w * 2.)]);
                }
                draw(g, make(line, Pt::default()), stroke.into());
                if obj.kind.connector()
                    && let [.., a, b] = route
                {
                    let mut head = PathBuilder::fill();
                    head.add_polygon(&arrowhead(*a, *b, obj.ink.width).map(|pt| self.point(pt)), true);
                    draw(g, head, stroke.into());
                }
            }
        }
        let size = obj.label_size() * self.scale;
        if !obj.label.is_empty() && size >= 1. {
            let center = self.point(if obj.kind.line() { midpoint(route) } else { obj.center() });
            let width = px(obj.label_room().x * self.scale);
            let (x, align) = match if obj.kind.line() { 0 } else { obj.text.align } {
                -1 => (center.x - width * 0.5, style::Align::Left),
                1 => (center.x + width * 0.5, style::Align::Right),
                _ => (center.x, style::Align::Center),
            };
            if obj.kind.line() {
                style::fill_rect(g, self.frame(obj.caption(midpoint(route), self.scale)), style::c(palette::WHITE));
            }
            let color = ink(obj.ink.text(obj.kind));
            // Hinting at the fitted zoom can make a label wider than
            // its page measurement. Keep all its letters on the canvas.
            let measured = style::text_width(obj.label.clone(), size, obj.text.font());
            let size = size * (f32::from(width) / f32::from(measured).max(1.)).min(1.);
            if let Some(curves) = outlines.filter(|c| !c.is_empty()) {
                let text_width = measured.min(width);
                let center_x = match obj.text.align {
                    -1 => x + text_width * 0.5,
                    1 => x - text_width * 0.5,
                    _ => x,
                };
                let origin = self.page(point(center_x, center.y));
                let mut face = PathBuilder::fill();
                for c in curves {
                    let curve = c.map(|p| obj.rotate(origin + p * (size / self.scale)));
                    self.contour(&mut face, &curve, Pt::default());
                }
                draw(g, face, color.into());
            } else {
                style::label(g, x, center.y, align, obj.label.clone(), size, obj.text.font(), color);
            }
        }
    }
}

impl Workspace {
    fn sheet(&self, bounds: Bounds<Pixels>) -> Sheet {
        Sheet::new(bounds, self.zoom, self.editor.page.drawing.size(), self.rulers && !self.quiet)
    }
    fn paint(&self, g: &mut Painter, bounds: Bounds<Pixels>) {
        let sheet = self.sheet(bounds);
        let enabled = !self.pending.busy();
        let p = theme::palette();
        let cursor = match self.tool {
            None if self.mode == "pan" => {
                if self.pan.is_some() {
                    CursorStyle::ClosedHand
                } else {
                    CursorStyle::OpenHand
                }
            }
            None if matches!(self.mode.as_str(), "pen" | "guides" | "nodes") => CursorStyle::Crosshair,
            Some(Kind::Text) => CursorStyle::IBeam,
            Some(_) => CursorStyle::Crosshair,
            None if self.editor.dragging() => CursorStyle::ClosedHand,
            None => CursorStyle::Arrow,
        };
        if self.rulers && !self.quiet && bounds.size.height > px(120.) {
            sheet.rulers(g, bounds);
        }
        sheet.background(g, self.grid, enabled, cursor);
        let page = &self.editor.page;
        olo_kit::review::own_grid(g, sheet.bounds);
        g.with_content_mask(Some(ContentMask { bounds: sheet.bounds }), |g| {
            if page.drawing.objects.is_empty() && self.pen.nodes.is_empty() && self.editing.is_none() && sheet.bounds.size.width >= px(240.) && sheet.bounds.size.height >= px(140.) && self.zoom == 0 {
                let title = if self.mode == "select" { "Choose a drawing tool" } else { "New drawing" };
                let width = sheet.bounds.size.width - px(2. * m::SPACING);
                let hint = words::tr(self.hint());
                let mut lines = Para::plain(hint, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), ink([71, 88, 113]), f32::from(width), None);
                // Keep a wrapped tool hint on short sheets by using a smaller
                // icon. Centre the visible lines and icon as a group.
                let title_offset = m::SPACING + m::LABEL_ROW * 0.5;
                let with_hint = title_offset + m::LABEL_ROW + lines.h;
                let height = sheet.bounds.size.height;
                let compact = height < px(48. + with_hint + 4. * m::WINDOW_INSET);
                let side = if compact { 32. } else { 48. };
                let show_hint = height >= px(side + with_hint + 2. * m::SPACING);
                let caption = if show_hint { with_hint } else { title_offset + style::LEAD_SIZE * style::CAP_HEIGHT * 0.5 };
                let centered = sheet.bounds.center().y - px(caption * 0.5);
                let at = point(sheet.bounds.center().x, if compact { centered } else { centered.min(sheet.bounds.top() + height * 0.38) });
                let logo = style::snap_centred(g, at, side, side);
                icons::paint(g, logo, "ruler");
                let y = logo.bottom() + px(title_offset);
                style::label_fit(g, at.x, y, style::Align::Center, words::tr(title), style::LEAD_SIZE, style::ui_font(FontWeight::BOLD), style::c(palette::BLACK), width);
                if show_hint {
                    let top = y + px(m::LABEL_ROW);
                    lines.align = TextAlign::Center;
                    let origin = point(at.x - px(lines.w * 0.5), top);
                    lines.paint(g, origin);
                    agent::record(g, agent::Node::label(hint, Bounds::from_corners(origin, origin + point(px(lines.w), px(lines.h)))));
                }
            }
            for (i, obj) in page.drawing.objects.iter().enumerate() {
                if !page.drawing.visible(i) {
                    continue;
                }
                let moving = self.editor.dragging() && (page.selection.contains(&i) || obj.links.iter().flatten().any(|j| page.selection.contains(j)));
                let route = if obj.kind.line() { page.drawing.route_at(i) } else { &[] };
                let frame = Frame::enclosing(route.iter().copied()).unwrap_or_else(|| obj.rotated_frame());
                let bounds = if obj.kind.line() { sheet.frame(frame).dilate(px(3.)) } else { sheet.frame(frame) };
                if !bounds.intersects(&g.content_mask().bounds) {
                    continue;
                }
                olo_kit::review::own_grid(g, bounds);
                let outlines = if obj.angle != 0. && !obj.label.is_empty() { self.outlines.get(&super::formats::Label::for_object(obj)) } else { None };
                g.with_element_opacity(Some(f32::from(obj.ink.opacity) / 100.), |g| sheet.object(g, obj, route, moving, outlines));
                // A rectangle around a diagonal arrow can cover unrelated
                // objects. Give agents a point on the line to pick. A shape
                // tool draws on the page, so it exposes the existing
                // objects as content until a tool can act on them.
                let clickable =
                    enabled && page.drawing.editable(i) && (matches!(self.mode.as_str(), "select" | "nodes" | "text") || matches!(self.tool, Some(Kind::Elbow | Kind::Arrow)) && !obj.kind.line());
                let mut clickable = clickable;
                let covered = clickable && !obj.kind.line() && page.drawing.overlaps(i);
                let bounds = if clickable && obj.kind.line() && !obj.label.is_empty() {
                    sheet.frame(obj.caption(midpoint(route), sheet.scale))
                } else if covered && !obj.label.is_empty() && obj.angle == 0. {
                    sheet.frame(obj.caption(obj.center(), sheet.scale)).intersect(&bounds)
                } else if clickable && (obj.kind.line() || ((obj.kind == Kind::Path || covered) && obj.label.is_empty())) {
                    // Parallel strokes can be closer than the regular
                    // pick radius. Constrain each target to its painted
                    // width and height, including zero-width SVG paths.
                    let side = (GRID * sheet.scale).clamp(1., 8.);
                    let radius = |length: f32| px(((length + f32::from(obj.ink.width)) * sheet.scale).clamp(1., side) * 0.5);
                    let extent = frame.size();
                    let half = point(radius(extent.x), radius(extent.y));
                    let target = if obj.kind.line() {
                        Some(midpoint(route))
                    } else {
                        // Bounds of overlapping curves are poor click points.
                        // Use a spot that actually selects this visible path.
                        let frame = obj.frame();
                        let middle = obj.center();
                        let inside = [0.55, 0.78].into_iter().flat_map(|t| frame.corners().map(|p| obj.rotate(middle + (p - middle) * t)));
                        let points = std::iter::once(middle).chain(inside).chain(obj.path.iter().flat_map(|c| &c.nodes).take(40).map(|k| obj.rotate(frame.0 + k.p.scaled(frame.size()))));
                        points.into_iter().find(|&p| page.drawing.hit(p, sheet.tolerance(), false) == Some(i))
                    };
                    if let Some(target) = target {
                        let p = sheet.point(target);
                        Bounds::from_corners(p - half, p + half)
                    } else {
                        clickable = false;
                        bounds
                    }
                } else {
                    bounds
                };
                let bounds = bounds.intersect(&sheet.bounds);
                let value = if obj.label.is_empty() {
                    let [a, b] = match route {
                        [a, .., b] => [*a, *b],
                        _ => [obj.a, obj.b],
                    };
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
                        selected: Some(page.selection.contains(&i)),
                        row: Some(i),
                        ..Default::default()
                    },
                );
            }
        });
        let edge = style::c(p.keyboard_navigation);
        for &guide in &page.drawing.guides {
            sheet.guide(g, guide, ink([31, 160, 190]));
        }
        if let Some(drag) = &self.editor.drag {
            if let Some(frame) = drag.marquee {
                let rect = sheet.frame(frame);
                style::fill_rect(g, rect, style::c([50, 111, 210, 28]));
                style::frame_rect(g, rect, edge);
            }
            for &mark in &drag.marks {
                let color = ink([184, 44, 130]);
                match mark {
                    Mark::Alignment(guide) => sheet.guide(g, guide, color),
                    Mark::Gap { a, b } => {
                        sheet.segment(g, a, b, color);
                        let c = sheet.point((a + b) * 0.5);
                        if (b - a).length() * sheet.scale > 32. {
                            style::label(g, c.x, c.y - px(8.), style::Align::Center, format!("{:.0}", (b - a).length()), 10., style::ui_font(FontWeight::BOLD), color);
                        }
                    }
                }
            }
        }
        if self.mode == "pen" && !self.pen.nodes.is_empty() {
            let mut builder = PathBuilder::stroke(px(1.5));
            sheet.contour(&mut builder, &self.pen, Pt::default());
            if let Ok(path) = builder.build_for_frame() {
                g.paint_path(path, ink(self.default_ink.stroke()));
            }
            sheet.knots(g, &self.pen, edge);
        } else if self.mode == "nodes" {
            if let Some(o) = page.single().filter(|o| o.can_convert()) {
                for c in o.contours() {
                    sheet.knots(g, &c, edge);
                }
            }
        } else if !page.selection.is_empty() {
            let handles = page.handles();
            if handles.len() == 4 {
                for i in 0..4 {
                    sheet.segment(g, handles[i], handles[(i + 1) % 4], edge);
                }
                if let Some(p) = page.rotation_handle(sheet.tolerance() * 4.) {
                    sheet.segment(g, (handles[0] + handles[1]) * 0.5, p, edge);
                    style::dot(g, sheet.point(p), 8., edge);
                }
            }
            for point in handles {
                let handle = style::snap_centred(g, sheet.point(point), 7., 7.);
                style::fill_rect(g, handle, style::c(palette::WHITE));
                style::frame_rect(g, handle, edge);
            }
        }
    }

    fn pointer_down(&mut self, event: &MouseDownEvent, cx: &mut Cx<Self>) {
        if self.pending.busy() || !self.apply_fields(cx) || !self.apply_label(cx) {
            return;
        }
        self.focus.focus(cx);
        let sheet = self.sheet(cx.listener_bounds());
        let tolerance = sheet.tolerance();
        let at = sheet.page(event.position);
        let on_handle = self.mode == "select" && self.editor.page.rotation_handle(tolerance * 4.).is_some_and(|p| (p - at).length() <= tolerance);
        if !sheet.bounds.contains(&event.position) && !on_handle {
            self.editor.page.selection.clear();
            cx.invalidate();
            return;
        }
        let shift = event.modifiers.shift;
        let snap = Snap { grid: self.grid, smart: self.smart, direct: self.variant && self.mode == "select", tolerance };
        if event.button == MouseButton::Right {
            if let Some(i) = self.editor.page.drawing.hit(at, tolerance, false)
                && !self.editor.page.selection.contains(&i)
            {
                self.editor.page.pick(i, false);
            }
            let choose = cx.listener(|v, name: &str, cx| {
                v.action(name, cx);
            });
            let actions = self.edit_menu(cx).separator().submenu(self.arrange_menu()).submenu(self.path_menu());
            menu::context_menu(cx, actions, event.position, choose);
        } else if self.mode == "pan" {
            self.pan = Some((event.position, self.scroll.offset()));
        } else if self.mode == "guides" {
            self.editor.start_guide(at, self.variant != shift, tolerance, event.modifiers.alt);
        } else if self.mode == "pen" && self.editor.page.can_add() {
            let close = self.pen.nodes.len() >= 3 && (self.pen.nodes[0].p - at).length() <= tolerance;
            if close || event.click_count >= 2 {
                self.finish_pen(close, cx);
            } else if self.pen.nodes.len() < MAX_NODES {
                let at = self.editor.page.drawing.clamp(at.rounded(self.grid));
                self.pen.nodes.push(Knot::new(at));
                self.extending = true;
            }
        } else if self.mode == "nodes" {
            self.node = self.editor.start_node(at, tolerance, event.click_count == 2);
        } else if self.tool == Some(Kind::Text) || (self.mode == "select" && event.click_count == 2) {
            self.editor.page.selection = self.editor.page.drawing.hit(at, tolerance, false).into_iter().collect();
            if self.editor.page.primary().is_some() {
                self.edit_label(None, cx);
            } else if self.tool == Some(Kind::Text) && self.editor.page.can_add() {
                self.edit_label(Some(at.rounded(self.grid)), cx);
            }
        } else {
            self.editor.start(self.tool, self.default_ink, at, snap, shift);
        }
        cx.prevent_default();
        cx.stop_propagation();
        cx.invalidate();
    }

    fn pointer_drag(&mut self, position: Point<Pixels>, shift: bool, finish: bool, cx: &mut Cx<Self>) {
        let sheet = self.sheet(cx.listener_bounds());
        let at = sheet.page(position);
        if let Some((start, offset)) = self.pan {
            self.scroll.set_offset(cx, offset + (position - start));
            if finish {
                self.pan = None;
            }
        } else if self.extending
            && let Some(k) = self.pen.nodes.last_mut()
        {
            let handle = at.rounded(self.grid);
            k.outgoing = handle;
            k.incoming = k.p * 2. - handle;
            if finish {
                self.extending = false;
            }
        } else if self.editor.dragging() {
            let snap = Snap { grid: self.grid, smart: self.smart, direct: self.variant && self.mode == "select", tolerance: sheet.tolerance() };
            let constrain = shift || (self.variant && matches!(self.mode.as_str(), "line" | "rectangle" | "ellipse"));
            self.editor.drag_to(at, snap, constrain);
            if finish {
                self.editor.finish(constrain);
            }
        } else {
            return;
        }
        if finish {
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
            let size = self.editor.page.drawing.size();
            let extra = if self.rulers && !self.quiet { Pt::new(36., 22.) } else { Pt::default() };
            let (width, height) = (size.x * z + 2. * m::SPACING + extra.x, size.y * z + 2. * m::SPACING + extra.y);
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
