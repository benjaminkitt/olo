//! Canvas bounds and pointer coordinates use the same device-pixel
//! edges. Zoom changes the view and never rewrites a layer.

use std::sync::{Arc, OnceLock};

use olo_kit::{
    Bounds, ContentMask, CursorStyle, Cx, Element, InteractiveElement as _, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Painter, Pixels, Point, RenderImage,
    ScrollWheelEvent, Styled as _, View as _, WindowCx, agent, metrics as m, pictures, point, px, size, style, theme,
};

use super::{Area, Dot, Drag, Nib, Selection, Tool, Workspace, ZOOMS, bitmap::SIDE, transform::Transform};

fn checker(g: &mut Painter, visible: Bounds<Pixels>) {
    // Keep the same paper under transparent pixels in every theme.
    static IMAGE: OnceLock<Arc<RenderImage>> = OnceLock::new();
    let image = IMAGE.get_or_init(|| {
        let mut grid = Vec::with_capacity(32 * 32 * 4);
        for y in 0..32 {
            for x in 0..32 {
                let c = if (x + y) % 2 == 0 { 255 } else { 232 };
                grid.extend_from_slice(&[c, c, c, 255]);
            }
        }
        pictures::from_bgra(32, 32, grid).unwrap()
    });
    let scale = g.scale_factor();
    let span = px(32. * (8. * scale).round().max(1.) / scale);
    let mut y = visible.top();
    while y < visible.bottom() {
        let mut x = visible.left();
        while x < visible.right() {
            let _ = g.paint_image_nearest(Bounds::new(point(x, y), size(span, span)), image.clone());
            x += span;
        }
        y += span;
    }
}

// A selection one pixel high must still show its paint. Stroke the
// outside edge in alternating ink and paper, one device pixel wide.
// At high zoom generate only the dashes inside the canvas well.
fn marquee(g: &mut Painter, rect: Bounds<Pixels>, room: Bounds<Pixels>) {
    let scale = g.scale_factor();
    let pixel = px(1. / scale);
    let half = pixel * 0.5;
    let dash = px((4. * scale).round().max(1.) / scale);
    let mut white = Vec::new();
    for vertical in [false, true] {
        let (from, to, start, end, near, far, edges) = if vertical {
            (rect.top(), rect.bottom(), room.top(), room.bottom(), room.left(), room.right(), [rect.left() - half, rect.right() + half])
        } else {
            (rect.left(), rect.right(), room.left(), room.right(), room.top(), room.bottom(), [rect.top() - half, rect.bottom() + half])
        };
        let first = (from - pixel).max(start);
        let last = (to + pixel).min(end);
        if first >= last {
            continue;
        }
        for edge in edges {
            if edge < near || edge >= far {
                continue;
            }
            let at = |v| if vertical { point(edge, v) } else { point(v, edge) };
            g.paint_segment(at(first), at(last), pixel, false, style::c([24, 24, 24, 255]));
            let period = dash * 2.;
            let mut a = first - px(f32::from(first - from).rem_euclid(f32::from(period)));
            while a < last {
                let b = (a + dash).min(last);
                if b > first {
                    white.push((at(a.max(first)), at(b)));
                }
                a += period;
            }
        }
    }
    g.paint_segments(&white, pixel, false, style::c([255; 4]));
}

fn clamp_pan(offset: Point<Pixels>, image: Bounds<Pixels>, room: Bounds<Pixels>) -> Point<Pixels> {
    let dx = ((image.size.width - room.size.width) * 0.5).max(px(0.));
    let dy = ((image.size.height - room.size.height) * 0.5).max(px(0.));
    point(offset.x.max(-dx).min(dx), offset.y.max(-dy).min(dy))
}

impl Workspace {
    pub(super) fn set_zoom(&mut self, index: usize) {
        self.zoom = index.min(ZOOMS.len() - 1);
        self.pan = Point::default();
        self.picture.set(None);
    }

    pub(super) fn zoom_step(&mut self, larger: bool, cx: &WindowCx) {
        let old = if self.zoom == 0 { self.picture.get().map(|b| f32::from(b.size.width) * cx.scale_factor() / self.doc.width as f32).unwrap_or(1.) } else { ZOOMS[self.zoom] };
        let next = if larger { ZOOMS.iter().position(|&z| z > old + 0.001).unwrap_or(ZOOMS.len() - 1) } else { ZOOMS.iter().rposition(|&z| z < old - 0.001).unwrap_or(0) };
        let pan = self.pan;
        self.set_zoom(next);
        if next > 0 && old > 0. {
            self.pan = pan * (ZOOMS[next] / old);
        }
    }

    pub(super) fn paint_stack(&self, g: &mut Painter, pic: Bounds<Pixels>, visible: Bounds<Pixels>) {
        let pending = self.rendering.is_some();
        let previous = self.presented.as_ref().filter(|d| pending && (d.width, d.height) == (self.doc.width, self.doc.height));
        let doc = previous.unwrap_or(&self.doc);
        let step = (f32::from(pic.size.width) / doc.width as f32, f32::from(pic.size.height) / doc.height as f32);
        let point_at = |x: usize, y: usize| point(pic.left() + px(x as f32 * step.0), pic.top() + px(y as f32 * step.1));
        let cols = doc.cols();
        for id in 0..doc.current().tiles.len() {
            let (x, y) = (id % cols * SIDE, id / cols * SIDE);
            let rect = style::snap(g, Bounds::from_corners(point_at(x, y), point_at(x + SIDE, y + SIDE)));
            if rect.intersect(&visible).is_empty() {
                continue;
            }
            if doc.composite_needed(id) {
                // Panning can reveal a stroke that was offscreen when
                // the previous picture was drawn. Refresh that tile too.
                let image = if pending && previous.is_none() { doc.cached_tile(id) } else { doc.composite_tile(id) };
                if let Some(image) = image {
                    let _ = g.paint_image_nearest(rect, image);
                }
            } else {
                for layer in doc.layers.iter().filter(|l| l.visible && l.opacity > 0) {
                    if let Some(image) = layer.tiles[id].image() {
                        let alpha = layer.effective_alpha(255, 255);
                        g.with_element_opacity(Some(f32::from(alpha) / 255.), |g| {
                            let _ = g.paint_image_nearest(rect, image.clone());
                        });
                    }
                }
            }
        }
    }

    fn paint(&self, g: &mut Painter, bounds: Bounds<Pixels>, focused: bool) {
        let p = theme::palette();
        let well = style::snap(g, bounds);
        let room = style::inset(g, well, 2.);
        if room.is_empty() {
            self.picture.set(None);
            return;
        }
        style::fill_rect(g, well, style::shade(&p, p.panel_background, 1.22));
        style::sunken(g, well, &p, focused);
        let scale = g.scale_factor();
        let (w, h) = (self.doc.width, self.doc.height);
        let zoom = if self.zoom == 0 {
            let fit = ((f32::from(room.size.width) - 2. * m::SPACING) / w as f32).min((f32::from(room.size.height) - 2. * m::SPACING) / h as f32);
            (fit * scale).clamp(0.001, 32.)
        } else {
            ZOOMS[self.zoom]
        };
        let mut pic = style::snap_centred(g, room.center(), (w as f32 * zoom).round().max(1.) / scale, (h as f32 * zoom).round().max(1.) / scale);
        let pan = clamp_pan(self.pan, pic, room);
        pic.origin.x = style::snap_coord(g, pic.origin.x + pan.x);
        pic.origin.y = style::snap_coord(g, pic.origin.y + pan.y);
        self.picture.set(Some(Bounds::new(pic.origin - bounds.origin, pic.size)));
        self.canvas_size.set(room.size);
        let visible = room.intersect(&pic);
        let step = (f32::from(pic.size.width) / w as f32, f32::from(pic.size.height) / h as f32);
        let point_at = |x: usize, y: usize| point(pic.left() + px(x as f32 * step.0), pic.top() + px(y as f32 * step.1));
        g.with_content_mask(Some(ContentMask { bounds: room }), |g| {
            let frame = style::inset(g, pic, -1.);
            style::frame_rect(g, frame, style::shade(&p, p.panel_background, 1.45));
        });
        let mut selection_frame = None;
        g.with_content_mask(Some(ContentMask { bounds: visible }), |g| {
            checker(g, visible);
            self.paint_stack(g, pic, visible);
            if self.grid && zoom >= 8. {
                // A pixel boundary belongs to the painting. Keep the
                // overlay one device pixel wide at every display scale.
                let line = px(1. / scale);
                let grid = style::c(p.panel_text).opacity(0.18);
                let range = |from: Pixels, to: Pixels, start: Pixels, step: f32, n: usize| {
                    let first = (f32::from(from - start) / step).floor() as usize;
                    let end = (f32::from(to - start) / step).ceil() as usize;
                    first.max(1)..end.min(n)
                };
                for x in range(visible.left(), visible.right(), pic.left(), step.0, w) {
                    let at = style::snap_coord(g, point_at(x, 0).x) + line * 0.5;
                    g.paint_segment(point(at, visible.top()), point(at, visible.bottom()), line, false, grid);
                }
                for y in range(visible.top(), visible.bottom(), pic.top(), step.1, h) {
                    let at = style::snap_coord(g, point_at(0, y).y) + line * 0.5;
                    g.paint_segment(point(visible.left(), at), point(visible.right(), at), line, false, grid);
                }
            }
            let drag = self.drag.as_ref();
            let mut offset = Point::default();
            if let Some(drag) = drag
                && drag.nib.tool == Tool::Move
            {
                offset = point_at(drag.last.0, drag.last.1) - point_at(drag.start.0, drag.start.1);
            }
            let line = |g: &mut Painter, a, b| {
                g.paint_segment(a, b, px(2.), false, style::c([24, 24, 24, 255]));
                g.paint_segment(a, b, px(1.), false, style::c([255; 4]));
            };
            let mark = |d: Dot| point_at(d.0, d.1) + offset;
            if let Some(drag) = drag
                && matches!(drag.nib.tool, Tool::Lasso | Tool::Gradient | Tool::Ellipse)
            {
                match drag.nib.tool {
                    Tool::Lasso => {
                        for pair in drag.path.windows(2) {
                            line(g, mark(pair[0]), mark(pair[1]));
                        }
                        line(g, mark(drag.last), mark(drag.start));
                    }
                    Tool::Ellipse => {
                        let area = Area::between(drag.start, drag.last);
                        let rect = Bounds::from_corners(mark(area.first), mark(Dot(area.last.0 + 1, area.last.1 + 1)));
                        let at = |i: f32| {
                            let angle = i * std::f32::consts::TAU / 96.;
                            rect.center() + point(rect.size.width * (angle.cos() * 0.5), rect.size.height * (angle.sin() * 0.5))
                        };
                        for i in 0..96 {
                            line(g, at(i as f32), at((i + 1) as f32));
                        }
                    }
                    _ => line(g, mark(drag.start), mark(drag.last)),
                }
            } else if self.doc.selection.is_some() || drag.is_some_and(|d| d.nib.tool == Tool::Move) {
                let edges = self.doc.selection.as_ref().map_or(&[][..], Selection::edges);
                if edges.is_empty() {
                    let area = self.doc.bounds();
                    let frame = style::snap(g, Bounds::from_corners(mark(area.first), mark(Dot(area.last.0 + 1, area.last.1 + 1))));
                    selection_frame = Some(frame);
                } else {
                    for &(a, b) in edges {
                        line(g, mark(a), mark(b));
                    }
                }
            }
            if self.tool == Tool::Clone
                && let Some(at) = self.clone_source
            {
                let at = mark(at);
                line(g, at - point(px(5.), px(0.)), at + point(px(5.), px(0.)));
                line(g, at - point(px(0.), px(5.)), at + point(px(0.), px(5.)));
            }
        });
        if let Some(frame) = selection_frame {
            g.with_content_mask(Some(ContentMask { bounds: room }), |g| marquee(g, frame, room));
        }
        if self.ready() {
            let cursor = if self.panning.is_some() {
                CursorStyle::ClosedHand
            } else if self.tool == Tool::Erase && !self.doc.current().erasable() {
                CursorStyle::OperationNotAllowed
            } else {
                CursorStyle::Crosshair
            };
            g.set_cursor_style(cursor, visible);
        }
        let layer = self.doc.current();
        let selection = self.doc.selection.as_ref().map(|s| s.area).map(|area| format!(" · {},{} to {},{}", area.first.0, area.first.1, area.last.0, area.last.1)).unwrap_or_default();
        agent::record(
            g,
            agent::Node {
                role: "Image",
                name: Some("Painting".into()),
                value: Some(format!("{w} × {h} · {} · {}%{} · {:.0}%", layer.name(), layer.opacity, selection, zoom * 100.).into()),
                bounds: visible,
                clickable: true,
                enabled: self.ready(),
                focused,
                ..Default::default()
            },
        );
    }

    fn coordinates(&self, at: Point<Pixels>, drag: bool, cx: &WindowCx) -> Option<Dot> {
        let pic = self.picture.get()?;
        let offset = at - (cx.listener_bounds().origin + pic.origin);
        let axis = |p: Pixels, length: Pixels, count: usize| {
            let at = f32::from(p);
            let span = f32::from(length);
            if !drag && !(0. ..span).contains(&at) {
                return None;
            }
            Some(((at.max(0.) * count as f32 / span) as usize).min(count - 1))
        };
        Some(Dot(axis(offset.x, pic.size.width, self.doc.width)?, axis(offset.y, pic.size.height, self.doc.height)?))
    }

    fn press(&mut self, event: &MouseDownEvent, cx: &mut Cx<Self>) {
        if !self.ready() {
            return;
        }
        self.canvas_focus.focus(cx);
        self.finish_gesture();
        if event.button == MouseButton::Middle || (event.button == MouseButton::Left && self.tool == Tool::Pan) {
            self.panning = Some(event.position);
            cx.invalidate();
            return;
        }
        let Some(at) = self.coordinates(event.position, false, cx) else {
            return;
        };
        if event.button == MouseButton::Right && !event.modifiers.shift {
            self.context(event.position, false, cx);
            return;
        }
        if event.button == MouseButton::Right || self.tool == Tool::Pick || (event.modifiers.alt && self.tool != Tool::Clone) {
            let [r, g, b, a] = self.doc.sample(at);
            if a > 0 {
                self.rgb = [r, g, b];
                self.palette.remember(self.rgb);
                if self.tool == Tool::Pick {
                    self.tool_named("brush", cx);
                }
            }
            cx.invalidate();
            return;
        }
        if event.button != MouseButton::Left {
            return;
        }
        if self.tool == Tool::Text {
            self.start_text(Some(at), cx);
            return;
        }
        if self.tool == Tool::Clone && (self.clone_source.is_none() || event.modifiers.alt) {
            self.clone_source = Some(at);
            cx.invalidate();
            return;
        }
        if matches!(self.tool, Tool::Wand | Tool::Color) {
            let connected = self.tool == Tool::Wand;
            let tolerance = self.brush.tolerance;
            self.select_region(cx, move |doc, stop| Selection::color(doc, at, tolerance, connected, false, stop));
            return;
        }
        if !self.tool.selection() {
            let layer = self.doc.current();
            if !layer.visible || layer.opacity == 0 {
                self.error("Choose a visible layer with opacity above zero to paint.", cx);
                return;
            }
            if !layer.editable() && self.tool != Tool::Move {
                self.error("Edit or rasterize the text before painting on this layer.", cx);
                return;
            }
            if self.tool == Tool::Erase && !layer.erasable() {
                return;
            }
        }
        let [r, g, b] = self.rgb;
        let nib = Nib { tool: self.tool, width: self.width, ink: [r, g, b, 255], clip: self.doc.bounds() };
        if self.tool == Tool::Fill {
            self.change_pixels(Some((at, nib)), cx);
            return;
        }
        let mut drag = Drag { start: at, last: at, before: self.doc.clone(), nib, brush: self.brush, trail: Default::default(), clone_source: self.clone_source, path: vec![at] };
        match self.tool {
            Tool::Select => self.doc.selection = Some(Area::between(at, at).into()),
            Tool::Ellipse | Tool::Lasso | Tool::Move | Tool::Gradient => {}
            _ => drag.paint_to(&mut self.doc, at, cx.tablet_pressure(), false),
        }
        self.drag = Some(drag);
        if !self.check_stroke(cx) {
            return;
        }
        if self.tool == Tool::Airbrush {
            self.spray_id = self.spray_id.wrapping_add(1);
            self.spray_tick(self.spray_id, cx);
        }
        cx.prevent_default();
        cx.invalidate();
    }

    // A press, move or spray can touch new tiles. Reject the whole gesture
    // before the next frame or upgrade can capture a partial stroke.
    fn check_stroke(&mut self, cx: &mut Cx<Self>) -> bool {
        if self.doc.fits_pixels() {
            return true;
        }
        self.cancel(cx);
        self.error(super::bitmap::TOO_LARGE, cx);
        false
    }

    fn spray_tick(&self, id: u64, cx: &mut Cx<Self>) {
        cx.after_do(std::time::Duration::from_millis(38), move |v, cx| {
            if id == v.spray_id
                && let Some(drag) = v.drag.as_mut()
                && drag.nib.tool == Tool::Airbrush
            {
                drag.spray(&mut v.doc);
                if v.check_stroke(cx) {
                    cx.invalidate_at_frame();
                    v.spray_tick(id, cx);
                }
            }
        });
    }

    fn moved(&mut self, at: Point<Pixels>, end: bool, cx: &mut Cx<Self>) {
        if let Some(prev) = self.panning {
            self.panning = Some(at);
            self.pan_by(at - prev, cx);
            return;
        }
        let Some(dot) = self.coordinates(at, true, cx) else {
            return;
        };
        let Some(drag) = self.drag.as_mut() else {
            return;
        };
        if drag.last == dot && !end && cx.tablet_pressure().is_none() {
            return;
        }
        match drag.nib.tool {
            Tool::Select => self.doc.selection = Some(Area::between(drag.start, dot).into()),
            Tool::Line | Tool::Box => drag.shape(&mut self.doc, dot),
            Tool::Lasso => {
                if drag.last != dot && drag.path.len() < 8192 {
                    drag.path.push(dot);
                }
            }
            Tool::Move | Tool::Ellipse | Tool::Gradient => {}
            _ => drag.paint_to(&mut self.doc, dot, cx.tablet_pressure(), end),
        }
        drag.last = dot;
        if self.check_stroke(cx) {
            cx.invalidate_at_frame();
        }
    }

    fn release_stroke(&mut self, cx: &mut Cx<Self>) {
        let Some(drag) = &self.drag else {
            self.finish_gesture();
            return;
        };
        let (start, last) = (drag.start, drag.last);
        match drag.nib.tool {
            Tool::Ellipse => {
                self.drag = None;
                self.select_region(cx, move |doc, stop| Selection::ellipse(doc, Area::between(start, last), stop));
            }
            Tool::Lasso => {
                let path = self.drag.take().unwrap().path;
                self.select_region(cx, move |doc, stop| Selection::lasso(doc, &path, stop));
            }
            Tool::Move => {
                self.drag = None;
                if start != last {
                    self.transform(Transform::Move(last.0 as i32 - start.0 as i32, last.1 as i32 - start.1 as i32), true, cx);
                }
            }
            Tool::Gradient => {
                let [r, g, b] = self.palette.secondary;
                let ink = drag.nib.ink;
                let opacity = drag.brush.opacity;
                self.drag = None;
                self.perform("Gradient", cx, move |doc, stop| doc.gradient(start, last, ink, [r, g, b, 255], opacity, stop));
            }
            _ => self.finish_gesture(),
        }
    }

    fn pan_by(&mut self, delta: Point<Pixels>, cx: &mut Cx<Self>) {
        if let Some(pic) = self.picture.get() {
            let mut room = cx.listener_bounds();
            let rim = px(4. * style::line_pixels(cx.scale_factor()) / cx.scale_factor());
            room.size.width -= rim;
            room.size.height -= rim;
            let next = clamp_pan(self.pan + delta, pic, room);
            if self.pan != next {
                self.pan = next;
                cx.invalidate_at_frame();
            }
        }
    }

    pub(super) fn canvas(&self, cx: &mut Cx<Self>) -> Element {
        let focused = self.canvas_focus.is_focused(cx) && cx.is_window_active();
        cx.canvas(move |v, g, b| v.paint(g, b, focused))
            .id("painting")
            .size_full()
            .track_focus(&self.canvas_focus)
            .tab_stop()
            .overflow_hidden()
            .on_focus_changed(|_, cx| cx.invalidate_owner())
            .on_any_mouse_down(cx.listener(Self::press))
            .moves_matter_while_pressed()
            .on_drag_move(cx.listener(|v, e: &MouseMoveEvent, cx| {
                if e.dragging() || v.panning.is_some() {
                    v.moved(e.position, false, cx);
                }
            }))
            .on_window_mouse_up(cx.listener(|v, e: &MouseUpEvent, cx| {
                if (e.button == MouseButton::Left && (v.drag.is_some() || v.panning.is_some())) || (e.button == MouseButton::Middle && v.panning.is_some()) {
                    v.moved(e.position, true, cx);
                    v.release_stroke(cx);
                    cx.invalidate();
                }
            }))
            .on_wheel_turn(cx.listener(|v, e: &ScrollWheelEvent, cx| {
                let delta = e.delta.pixel_delta(px(olo_kit::WHEEL_NOTCH / 3.));
                if e.modifiers.control && delta.y != px(0.) {
                    v.zoom_step(delta.y > px(0.), cx);
                    cx.invalidate();
                } else {
                    v.pan_by(delta, cx);
                }
                cx.stop_propagation();
            }))
            .on_key_down(cx.listener(|v, e: &KeyDownEvent, cx| {
                if !v.canvas_focus.is_focused(cx) {
                    return;
                }
                let k = &e.keystroke;
                if k.modifiers.control || k.modifiers.alt || k.modifiers.platform {
                    return;
                }
                match k.key.as_str() {
                    "escape" => v.cancel(cx),
                    "delete" | "backspace" if v.doc.selection.is_some() => {
                        v.command("paint-clear", cx);
                    }
                    "left" | "right" | "up" | "down" if v.ready() && (v.doc.selection.is_some() || v.tool == Tool::Move) => {
                        let n = if k.modifiers.shift { 10 } else { 1 };
                        let (dx, dy) = match k.key.as_str() {
                            "left" => (-n, 0),
                            "right" => (n, 0),
                            "up" => (0, -n),
                            _ => (0, n),
                        };
                        v.transform(Transform::Move(dx, dy), true, cx);
                    }
                    "x" => {
                        v.command("paint-swap", cx);
                    }
                    key => {
                        let Some((_, name, _, _)) = Tool::ALL.iter().find(|t| t.3 == key) else {
                            return;
                        };
                        v.tool_named(name, cx);
                    }
                }
                cx.stop_propagation();
            }))
    }
}
