//! Canvas bounds and pointer coordinates use the same device-pixel
//! edges. Zoom changes the view and never rewrites a layer.

use std::sync::{Arc, OnceLock};

use olo_kit::{
    Bounds, ContentMask, CursorStyle, Cx, Element, InteractiveElement as _, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Painter, Pixels, Point, RenderImage,
    ScrollWheelEvent, Styled as _, View as _, WindowCx, agent, metrics as m, pictures, point, px, size, style, theme,
};

use super::{Area, Dot, Drag, Nib, Tool, Workspace, ZOOMS, bitmap::SIDE};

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
        let visible = room.intersect(&pic);
        let step = (f32::from(pic.size.width) / w as f32, f32::from(pic.size.height) / h as f32);
        let point_at = |x: usize, y: usize| point(pic.left() + px(x as f32 * step.0), pic.top() + px(y as f32 * step.1));
        g.with_content_mask(Some(ContentMask { bounds: room }), |g| {
            let frame = style::inset(g, pic, -1.);
            style::frame_rect(g, frame, style::shade(&p, p.panel_background, 1.45));
        });
        g.with_content_mask(Some(ContentMask { bounds: visible }), |g| {
            checker(g, visible);
            let cols = self.doc.cols();
            for layer in self.doc.layers.iter().filter(|l| l.visible && l.opacity > 0) {
                g.with_element_opacity(Some(f32::from(layer.opacity) / 100.), |g| {
                    for (id, tile) in layer.tiles.iter().enumerate() {
                        let (x, y) = (id % cols * SIDE, id / cols * SIDE);
                        let rect = style::snap(g, Bounds::from_corners(point_at(x, y), point_at(x + SIDE, y + SIDE)));
                        if !rect.intersect(&visible).is_empty()
                            && let Some(image) = tile.image()
                        {
                            let _ = g.paint_image_nearest(rect, image.clone());
                        }
                    }
                });
            }
            if step.0 >= 12. {
                let grid = style::c(p.panel_text).opacity(0.18);
                for x in 1..w {
                    let at = point_at(x, 0).x;
                    if at > visible.right() {
                        break;
                    }
                    if at >= visible.left() {
                        style::vline(g, at, visible.top(), visible.bottom(), grid);
                    }
                }
                for y in 1..h {
                    let at = point_at(0, y).y;
                    if at > visible.bottom() {
                        break;
                    }
                    if at >= visible.top() {
                        style::hline(g, visible.left(), visible.right(), at, grid);
                    }
                }
            }
            if let Some(Area { first: Dot(x, y), last: Dot(s, t) }) = self.selection {
                let area = style::snap(g, Bounds::from_corners(point_at(x, y), point_at(s + 1, t + 1)));
                style::frame_rect(g, area, style::c([24, 24, 24, 255]));
                let inner = style::inset(g, area, 1.);
                if !inner.is_empty() {
                    style::frame_rect(g, inner, style::c([255; 4]));
                }
            }
        });
        if self.ready() {
            g.set_cursor_style(if self.panning.is_some() { CursorStyle::ClosedHand } else { CursorStyle::Crosshair }, visible);
        }
        let layer = self.doc.current();
        let selection = self.selection.map(|area| format!(" · {},{} to {},{}", area.first.0, area.first.1, area.last.0, area.last.1)).unwrap_or_default();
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
        cx.focus();
        self.finish_gesture();
        if event.button == MouseButton::Middle {
            self.panning = Some(event.position);
            cx.invalidate();
            return;
        }
        let Some(at) = self.coordinates(event.position, false, cx) else { return };
        if event.button == MouseButton::Right || self.tool == Tool::Pick {
            let [r, g, b, a] = self.doc.sample(at);
            if a != 0 {
                self.rgb = [r, g, b];
                if self.tool == Tool::Pick {
                    self.tool = Tool::Brush;
                    cx.emit("brush".to_owned());
                }
            }
            cx.invalidate();
            return;
        }
        if event.button != MouseButton::Left {
            return;
        }
        if self.tool != Tool::Select && (!self.doc.current().visible || self.doc.current().opacity == 0) {
            self.error("Choose a visible layer with opacity above zero to paint.", cx);
            return;
        }
        let [r, g, b] = self.rgb;
        let nib = Nib { tool: self.tool, width: self.width, ink: [r, g, b, 255], clip: self.selection.unwrap_or_else(|| self.doc.area()) };
        if self.tool == Tool::Fill {
            self.change_pixels(Some((at, nib)), cx);
            return;
        }
        self.drag = Some(Drag { start: at, last: at, before: self.doc.clone(), selection: self.selection, nib });
        if self.tool == Tool::Select {
            self.selection = Some(Area::between(at, at));
        } else {
            self.doc.stroke(at, at, nib);
        }
        cx.prevent_default();
        cx.invalidate();
    }

    fn moved(&mut self, at: Point<Pixels>, cx: &mut Cx<Self>) {
        if let Some(prev) = self.panning {
            self.panning = Some(at);
            self.pan_by(at - prev, cx);
            return;
        }
        if self.drag.is_none() {
            return;
        }
        let Some(dot) = self.coordinates(at, true, cx) else { return };
        let drag = self.drag.as_mut().unwrap();
        if drag.last == dot {
            return;
        }
        match drag.nib.tool {
            Tool::Select => self.selection = Some(Area::between(drag.start, dot)),
            Tool::Line | Tool::Box => {
                self.doc = drag.before.clone();
                self.doc.stroke(drag.start, dot, drag.nib);
            }
            _ => self.doc.stroke(drag.last, dot, drag.nib),
        }
        drag.last = dot;
        cx.invalidate_at_frame();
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
        let focused = cx.is_focused() && cx.is_window_active();
        cx.canvas(move |v, g, b| v.paint(g, b, focused))
            .id("painting")
            .size_full()
            .focusable()
            .overflow_hidden()
            .on_focus_changed(|_, cx| cx.invalidate_owner())
            .on_any_mouse_down(cx.listener(Self::press))
            .moves_matter_while_pressed()
            .on_drag_move(cx.listener(|v, e: &MouseMoveEvent, cx| {
                if e.dragging() || v.panning.is_some() {
                    v.moved(e.position, cx);
                }
            }))
            .on_window_mouse_up(cx.listener(|v, e: &MouseUpEvent, cx| {
                if (e.button == MouseButton::Left && v.drag.is_some()) || (e.button == MouseButton::Middle && v.panning.is_some()) {
                    v.moved(e.position, cx);
                    v.finish_gesture();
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
                if !cx.is_focused() {
                    return;
                }
                let k = &e.keystroke;
                if k.modifiers.control || k.modifiers.alt || k.modifiers.platform {
                    return;
                }
                match k.key.as_str() {
                    "escape" => v.cancel(cx),
                    "delete" | "backspace" if v.selection.is_some() => {
                        v.command("paint-clear", cx);
                    }
                    _ => return,
                }
                cx.stop_propagation();
            }))
    }
}
