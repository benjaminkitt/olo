//! The plane shows HSL at half lightness. Its marker previews the
//! chosen color at the caller's lightness until the pointer is released.

use super::*;
use olo_kit::{Bounds, Hsla, MouseButton, MouseDownEvent, MouseUpEvent, Painter, Pixels, Point, RenderImage, Rgba, agent, control_canvas, size};
use std::{
    cell::RefCell,
    collections::VecDeque,
    f32::consts::TAU,
    rc::Rc,
    sync::{Arc, Weak},
};

#[cfg(test)]
#[path = "plane_tests.rs"]
mod tests;

type Rgba8 = [u8; 4];

fn visible(mut color: Hsla) -> Hsla {
    // Black and white have no chromatic colors at the same lightness.
    if color.s > 0. && (color.l <= 0. || color.l >= 1.) {
        color.l = 0.5;
    }
    color
}

fn bytes(color: Hsla, alpha: u8) -> Rgba8 {
    let rgb = Rgba::from(visible(color));
    let [r, g, b] = [rgb.r, rgb.g, rgb.b].map(|v| (v * 255.).round() as u8);
    [r, g, b, alpha]
}

fn turn(x: f32, y: f32) -> f32 {
    (y.atan2(x) / TAU).rem_euclid(1.)
}

fn stepped(mut color: Hsla, key: &str, large: bool) -> Option<Hsla> {
    let step = if large { 10. } else { 1. };
    match key {
        "left" => color.h = (color.h - step / 360.).rem_euclid(1.),
        "right" => color.h = (color.h + step / 360.).rem_euclid(1.),
        "up" => color.s = (color.s + step / 100.).min(1.),
        "down" => color.s = (color.s - step / 100.).max(0.),
        "home" => color.s = 0.,
        "end" => color.s = 1.,
        _ => return None,
    }
    Some(color)
}

struct Disc {
    bounds: Bounds<Pixels>,
    pixels: u32,
    scale: f32,
}

impl Disc {
    fn new(bounds: Bounds<Pixels>, scale: f32) -> Option<Self> {
        // Leave room for a marker at full saturation and a focus ring.
        // Even a very large authored frame gets a bounded image.
        let room = f32::from(bounds.size.width.min(bounds.size.height)) - 2. * m::TIGHT;
        let pixels = (room * scale).floor().min(384.) as u32;
        if pixels < 4 {
            return None;
        }
        let side = px(pixels as f32 / scale);
        let edge = |middle: Pixels| px((f32::from(middle) * scale - pixels as f32 / 2.).round() / scale);
        let at = point(edge(bounds.center().x), edge(bounds.center().y));
        Some(Self { bounds: Bounds::new(at, size(side, side)), pixels, scale })
    }

    fn radius(&self) -> f32 {
        (self.pixels - 1) as f32 / (2. * self.scale)
    }

    fn marker(&self, color: Hsla) -> Point<Pixels> {
        let (y, x) = (color.h * TAU).sin_cos();
        let distance = color.s * self.radius();
        let center = self.bounds.center();
        point(center.x + px(distance * x), center.y + px(distance * y))
    }

    fn pick(&self, point: Point<Pixels>, mut color: Hsla, held: bool) -> Option<Hsla> {
        let center = self.bounds.center();
        let (x, y) = (f32::from(point.x - center.x), f32::from(point.y - center.y));
        let distance = (x * x + y * y).sqrt();
        if !held && distance > self.radius() + 2. {
            return None;
        }
        if distance * self.scale <= 1. {
            color.s = 0.;
        } else {
            color.h = turn(x, y);
            color.s = (distance / self.radius()).min(1.);
        }
        Some(color)
    }

    fn image(&self) -> Arc<RenderImage> {
        // The wheel does not depend on the picked hue or the desktop
        // palette. Reuse it while dragging and across adjacent controls.
        type Image = ((u32, u32), Arc<RenderImage>);
        thread_local! {
            static DISCS: RefCell<VecDeque<Image>> = const { RefCell::new(VecDeque::new()) };
        }
        DISCS.with(|cache| {
            let key = (self.pixels, self.scale.to_bits());
            let mut cache = cache.borrow_mut();
            if let Some((_, image)) = cache.iter().find(|(size, _)| *size == key) {
                return image.clone();
            }
            let pixels = self.pixels;
            let image = image::RgbaImage::from_fn(pixels, pixels, |x, y| {
                let radius = (pixels - 1) as f32 / 2.;
                let (x, y) = (x as f32 - radius, y as f32 - radius);
                let distance = (x * x + y * y).sqrt();
                let alpha = ((radius + 1. - distance).clamp(0., 1.) * 255.).round() as u8;
                if alpha == 0 {
                    return image::Rgba([0; 4]);
                }
                let color = Hsla { h: turn(x, y), s: (distance / radius).min(1.), l: 0.5, a: 1. };
                let [r, g, b, _] = bytes(color, alpha);
                image::Rgba([b, g, r, alpha])
            });
            let image = Arc::new(RenderImage::new([image::Frame::new(image)]));
            if cache.len() == 4 {
                cache.pop_front();
            }
            cache.push_back((key, image.clone()));
            image
        })
    }

    fn paint(&self, g: &mut Painter, color: Hsla, focused: bool, enabled: bool) {
        let p = theme::palette();
        let center = self.bounds.center();
        let diameter = f32::from(self.bounds.size.width);
        if focused && enabled {
            style::ring(g, center, diameter + m::TIGHT, style::c(p.keyboard_navigation));
        }
        g.with_element_opacity((!enabled).then_some(olo_kit::DISABLED_OPACITY), |g| {
            let _ = g.paint_image_nearest(self.bounds, self.image());
            let at = self.marker(color);
            style::dot(g, at, 10., style::c(p.panel_text));
            style::dot(g, at, 7., style::c(p.panel_background));
            style::dot(g, at, 4., style::c(bytes(color, 255)));
        });
    }
}

struct Drag {
    owner: Weak<()>,
    key: String,
    source: (u32, u32),
    start: Rgba8,
    current: Hsla,
}

// Only one pointer owns a draft. A new owner, another control at the
// same key, or an edit to the underlying color retires that draft.
#[derive(Default, Clone)]
pub(crate) struct Selection(Rc<RefCell<Option<Drag>>>);

impl Selection {
    pub(crate) fn dragging(&self) -> bool {
        self.0.borrow().is_some()
    }

    pub(crate) fn cancel(&self) {
        self.0.borrow_mut().take();
    }

    pub(crate) fn sync(&self, view: &View, owner: &Arc<()>) {
        let expired = self.0.borrow().as_ref().is_some_and(|d| {
            !d.owner.ptr_eq(&Arc::downgrade(owner))
                || !view.walk().any(|n| {
                    n.key == d.key
                        && n.kind == "ColorPicker"
                        && n.flag("plane")
                        && !n.flag("away")
                        && !n.flag("disabled")
                        && n.callbacks.contains_key("change")
                        && d.source == (n.start, n.end)
                        && rgba(n) == Some(d.start)
                })
        });
        if expired {
            self.cancel();
        }
    }

    fn draft(&self, key: &str) -> Option<Hsla> {
        self.0.borrow().as_ref().filter(|d| d.key == key).map(|d| d.current)
    }

    fn stop(&self, key: &str) -> Option<Drag> {
        self.0.borrow_mut().take_if(|d| d.key == key)
    }
}

// A degree at low saturation can round to the same RGB bytes. Remember
// fractional movement and the hue at the center while this node exists.
#[derive(Default)]
struct Cursor(Option<(Rgba8, Hsla)>);

impl Cursor {
    fn current(&self, model: Rgba8) -> Hsla {
        self.0.filter(|(rgb, _)| *rgb == model).map_or_else(|| style::c(model), |(_, color)| color)
    }
}

struct Face {
    key: String,
    source: (u32, u32),
    model: Rgba8,
    selection: Selection,
}

impl Face {
    fn choose(&self, color: Hsla, w: &mut Window, cx: &mut Cx<Window>) {
        let color = visible(color);
        let next = bytes(color, self.model[3]);
        cx.node_state::<Cursor>().0 = Some((next, color));
        if next != self.model {
            w.invoke_guarded(&self.key, "change", vec![hex(next).into()], gestures::Guard::Plane(self.source), cx);
        }
    }
}

pub(super) fn draw(n: &Node, model: Rgba8, selection: &Selection, side: f32, cx: &mut Cx<Window>) -> Element {
    let enabled = n.callbacks.contains_key("change") && !n.flag("disabled");
    let name = (!n.flag("hidden") && !n.flag("secret")).then(|| title(n));
    let face = Rc::new(Face { key: n.key.clone(), source: (n.start, n.end), model, selection: selection.clone() });
    let paint = face.clone();
    let look = style::key((&name, model, enabled, selection.draft(&n.key).is_some()));
    let wheel = control_canvas(move |g, bounds, state| {
        let Some(disc) = Disc::new(bounds, g.scale_factor()) else { return };
        let current = paint.selection.draft(&paint.key).unwrap_or_else(|| g.node_state::<Cursor>().current(model));
        disc.paint(g, current, state.focused, enabled);
        if let Some(name) = &name {
            g.agent(agent::Node {
                role: "ColorPicker",
                name: Some(name.clone().into()),
                value: Some(hex(bytes(current, model[3])).into()),
                bounds,
                enabled,
                clickable: enabled,
                focused: state.focused,
                ..Default::default()
            });
        }
    })
    .paint_key(look)
    .size(px(side))
    .flex_shrink_0();
    if !enabled {
        return wheel;
    }

    let (down, moved, up, blur) = (face.clone(), face.clone(), face.clone(), face.clone());
    wheel
        .focusable()
        .tab_stop()
        .on_focus_changed(move |focused, cx| {
            if !*focused && blur.selection.stop(&blur.key).is_some() {
                cx.repaint();
            }
        })
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |w: &mut Window, e: &MouseDownEvent, cx| {
                let Some(disc) = Disc::new(cx.listener_bounds(), cx.scale_factor()) else { return };
                let Some(owner) = w.component_owner() else { return };
                let Some(current) = disc.pick(e.position, cx.node_state::<Cursor>().current(model), false) else { return };
                *down.selection.0.borrow_mut() = Some(Drag { owner, key: down.key.clone(), source: down.source, start: model, current });
                cx.stop_propagation();
                cx.repaint();
            }),
        )
        .on_drag_move(move |e, cx| {
            if !e.dragging() {
                return;
            }
            if let Some(drag) = moved.selection.0.borrow_mut().as_mut().filter(|d| d.key == moved.key)
                && let Some(disc) = Disc::new(cx.listener_bounds(), cx.scale_factor())
                && let Some(current) = disc.pick(e.position, drag.current, true)
                && drag.current != current
            {
                drag.current = current;
                cx.repaint();
            }
        })
        .on_window_mouse_up(cx.listener(move |w: &mut Window, e: &MouseUpEvent, cx| {
            if e.button == MouseButton::Left
                && let Some(drag) = up.selection.stop(&up.key)
            {
                cx.repaint();
                if drag.source == up.source
                    && drag.start == up.model
                    && w.component_owner().is_some_and(|owner| owner.ptr_eq(&drag.owner))
                    && let Some(disc) = Disc::new(cx.listener_bounds(), cx.scale_factor())
                    && let Some(color) = disc.pick(e.position, drag.current, true)
                {
                    up.choose(color, w, cx);
                }
            }
        }))
        .on_key_down(cx.listener(move |w: &mut Window, e: &KeyDownEvent, cx| {
            let key = &e.keystroke;
            if key.composing || key.modifiers.control || key.modifiers.alt || key.modifiers.platform || key.modifiers.function {
                return;
            }
            if face.selection.dragging() {
                if key.key == "escape" && face.selection.stop(&face.key).is_some() {
                    cx.stop_propagation();
                    cx.repaint();
                }
                return;
            }
            let current = cx.node_state::<Cursor>().current(model);
            if let Some(color) = stepped(current, &key.key, key.modifiers.shift) {
                cx.stop_propagation();
                face.choose(color, w, cx);
            }
        }))
}
