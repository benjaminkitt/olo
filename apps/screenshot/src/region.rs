//! `--region` (⌘⇧4): the screen freezes, dims, and you drag out the part
//! you want; it is saved like a silent screenshot. Escape (or a click
//! without a drag) cancels. `--record --region` picks the part to record
//! the same way (`pick_region`).
//!
//! A bar at the top of each screen, as CleanShot X's: a shape the drag
//! keeps (Free, 16:9, 4:3, 1:1; keys 1 to 4; ⇧ makes a free drag
//! square), and sizes (1280 × 720, 1920 × 1080; keys 7 and 8) that place
//! a frame that many pixels big, which is dragged where it's wanted and
//! taken with Return or a click in it.
//!
//! Every output is captured first, then covered by an overlay showing its
//! picture one pixel to a device pixel, so what you select is exactly what
//! you saw.
//!
//! `--pick-color` (the Screenshot portal's PickColor) freezes the screens
//! the same way, undimmed, with a loupe beside the pointer: the pixels
//! around it magnified, the one under it outlined, its colour as a
//! swatch and in hex. A click picks it; Escape cancels.

use olo_sync::Mutex;
use std::{
    cell::Cell,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

use olo_kit::app_kit::Messenger;
use olo_kit::{
    Bounds, ClickEvent, Corners, CursorStyle, Cx, Element, Font, FontWeight, Hsla, InteractiveElement as _, KeyDownEvent, LayerKeyboard, LayerShellLayer, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Painter, ParentElement as _, Pixels, Point, RenderImage, Styled as _, View, WindowOptions, canvas, div, metrics as m, point, px, rgb, size, style, theme,
    widgets::{Button, SegmentedControl},
};

use crate::capture::{self, Settings, Shot};

const APP_ID: &str = "olo.screenshot";

/// A drag shorter than this (points) is a click: cancel.
const MIN_DRAG: f32 = 4.0;
/// The loupe: this many pixels a side, each this many points, this far
/// from the pointer.
const LOUPE_PIXELS: i64 = 9;
const LOUPE_CELL: f32 = 10.0;
const LOUPE_GAP: f32 = 20.0;

/// The shapes a drag may keep (width over height; None: any).
const SHAPES: [(&str, Option<f32>); 4] = [("Free", None), ("16:9", Some(16.0 / 9.0)), ("4:3", Some(4.0 / 3.0)), ("1:1", Some(1.0))];
/// Sizes a frame is placed at (pixels).
const SIZES: [(u32, u32); 2] = [(1280, 720), (1920, 1080)];

/// The corner `z` moved so the rectangle from `a` keeps `ratio` (the
/// longer way the pointer went sets the size).
fn keep_shape(a: Point<Pixels>, z: Point<Pixels>, ratio: f32, scale: f32) -> Point<Pixels> {
    let (dx, dy) = (f32::from(z.x - a.x), f32::from(z.y - a.y));
    let (w, h) = (dx.abs(), dy.abs());
    let (w, h) = if h == 0.0 || w / h > ratio { (h * ratio, h) } else { (w, w / ratio) };
    // Keep the one-point tolerance for an almost straight drag.
    let (w, h) = if w < scale && h < scale { (dx.abs().max(dy.abs() * ratio), dx.abs().max(dy.abs() * ratio) / ratio) } else { (w, h) };
    // Round the lengths before placing the corner so a square keeps equal sides.
    point(a.x.round() + px(w.round() * dx.signum()), a.y.round() + px(h.round() * dy.signum()))
}

/// What the app's looper is told: an output's picture (and it as it's
/// drawn), or None if it couldn't be taken.
struct Frozen((Option<String>, u64), Option<(image::RgbaImage, Arc<RenderImage>)>);

/// The output's picture, the selected rectangle in pixels, the name
/// of the output and the number of pixels per point when selected.
type Cut = (Arc<image::RgbaImage>, [u32; 4], Option<String>, f64);

/// A new selection supersedes any messages still queued for the old one.
#[derive(Default)]
struct Selection {
    id: u64,
    owner: Option<Messenger<Told>>,
    placed: bool,
}

/// What the overlays (one a screen, each on a looper of its own) share.
struct Shared {
    cut: std::sync::mpsc::SyncSender<Option<Cut>>,
    /// Picking a colour (`--pick-color`) rather than a region: the one
    /// picked.
    pick: Option<Arc<Mutex<Option<[u8; 3]>>>>,
    /// A different display can have the keyboard.
    selection: Mutex<Selection>,
    /// Every overlay, to tell what the others show too.
    overlays: Mutex<Vec<Messenger<Told>>>,
}

impl Shared {
    fn tell(&self, told: Told) {
        for o in self.overlays.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            o.send(told);
        }
    }

    /// The overlays go; the cut (if any) is saved once the app returns.
    fn finish(&self, cut: Option<Cut>) {
        let _ = self.cut.try_send(cut);
        olo_kit::quit();
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        // Every window closed or failed to open. The background picker
        // would otherwise keep waiting for input with no screen left.
        self.finish(None);
    }
}

/// What an overlay is told by another.
#[derive(Clone, Copy)]
enum Told {
    /// The shape drags keep (an index into `SHAPES`).
    Shape(usize),
    /// A different screen has the selection now.
    Clear(u64),
    /// Return on another display takes this particular frame.
    Take(u64),
}

/// One output's overlay.
struct Overlay {
    shared: Arc<Shared>,
    selection: u64,
    /// The output it is (None: the only one, unnamed).
    output: Option<String>,
    image: Arc<image::RgbaImage>,
    drawn: Arc<RenderImage>,
    /// The press and current pointer in the frozen image. Keep selection
    /// coordinates at 1× so a scale change leaves the same pixels selected.
    drag: Option<(Point<Pixels>, Point<Pixels>)>,
    /// The shape drags keep (an index into `SHAPES`).
    shape: usize,
    /// A preset frame in the frozen image.
    placed: Option<Bounds<Pixels>>,
    /// The initial press and its offset from the frame's top left.
    moving: Option<(Point<Pixels>, Point<Pixels>)>,
    /// Where the bar was drawn (presses there aren't drags).
    bar: Rc<Cell<Bounds<Pixels>>>,
    /// The pointer is on this screen, and where (the loupe's place).
    hovered: bool,
    pointer: Point<Pixels>,
}

/// `image` as it's drawn (BGRA), made on the worker that took it.
fn drawn(image: &image::RgbaImage) -> Option<Arc<RenderImage>> {
    let mut bgra = image.as_raw().clone();
    for p in bgra.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    let buffer = image::RgbaImage::from_raw(image.width(), image.height(), bgra)?;
    Some(Arc::new(RenderImage::new([image::Frame::new(buffer)])))
}

impl Overlay {
    fn new(shared: Arc<Shared>, output: Option<String>, image: image::RgbaImage, drawn: Arc<RenderImage>, cx: &mut Cx<Self>) -> Self {
        shared.overlays.lock().unwrap_or_else(|e| e.into_inner()).push(cx.messenger());
        Self { shared, selection: 0, output, image: Arc::new(image), drawn, drag: None, shape: 0, placed: None, moving: None, bar: Rc::default(), hovered: false, pointer: cx.mouse_position() }
    }

    fn choose(&mut self, cx: &Cx<Self>) {
        let mut previous = self.shared.selection.lock().unwrap_or_else(|e| e.into_inner());
        if previous.id != self.selection
            && let Some(overlay) = &previous.owner
        {
            overlay.send(Told::Clear(previous.id));
        }
        self.selection = previous.id.wrapping_add(1);
        *previous = Selection { id: self.selection, owner: Some(cx.messenger()), placed: self.placed.is_some() };
    }

    fn chosen(&self) -> bool {
        self.shared.selection.lock().unwrap_or_else(|e| e.into_inner()).id == self.selection
    }

    /// The screen in the window, from its top left: its picture's pixels
    /// at the window's scale, one to a device pixel. (Not the window's own
    /// size: at a fractional scale that's whole points, half a device
    /// pixel more or less than the screen, and a frame placed by a size
    /// came out a pixel too wide.)
    fn screen(&self, scale: f32) -> Bounds<Pixels> {
        Bounds::new(point(px(0.0), px(0.0)), size(px(self.image.width() as f32 / scale), px(self.image.height() as f32 / scale)))
    }

    fn bounds(&self, cx: &Cx<Self>) -> Bounds<Pixels> {
        self.screen(cx.scale_factor())
    }

    /// A frame `w` × `h` pixels placed in the middle of the screen, as
    /// large as fits.
    fn place(&mut self, (w, h): (u32, u32), cx: &mut Cx<Self>) {
        let bounds = self.screen(1.0);
        let (mut pw, mut ph) = (w as f32, h as f32);
        let fit = (f32::from(bounds.size.width) / pw).min(f32::from(bounds.size.height) / ph).min(1.0);
        (pw, ph) = (pw * fit, ph * fit);
        self.placed = Some(Bounds::centered_at(bounds.center(), size(px(pw), px(ph))));
        self.drag = None;
        self.moving = None;
        self.choose(cx);
        cx.invalidate();
    }

    /// The frame placed, taken.
    fn take_placed(&mut self, cx: &mut Cx<Self>) {
        let Some(r) = self.placed.take() else { return };
        let cut = self.cut(cx.scale_factor(), r.origin, r.bottom_right());
        self.shared.finish(cut);
    }

    /// When the layer rounds down to whole points, app_server sends its
    /// last Wayland coordinate for the remaining strip (LayerFrame::local).
    /// Let a drag reach the edge of the frozen picture there.
    fn drag_point(&self, p: Point<Pixels>, scale: f32) -> Point<Pixels> {
        let axis = |at: Pixels, pixels: u32| {
            let end = px(pixels as f32);
            let edge = end / scale;
            if edge.round() < edge && at >= edge.round() - px(1.0 / 256.0) { end } else { (at * scale).clamp(px(0.0), end) }
        };
        point(axis(p.x, self.image.width()), axis(p.y, self.image.height()))
    }

    /// Use the same pixel edges for the undimmed area, its caption
    /// and the saved picture. Rounding the width can add a column.
    fn selected_pixels(&self, a: Point<Pixels>, b: Point<Pixels>) -> Bounds<Pixels> {
        let a = a.map(|v| v.round());
        let b = b.map(|v| v.round());
        Bounds::from_corners(a.min(&b), a.max(&b)).intersect(&self.screen(1.0))
    }

    fn cut(&self, scale: f32, a: Point<Pixels>, b: Point<Pixels>) -> Option<Cut> {
        if (a.x - b.x).abs() < px(MIN_DRAG * scale) || (a.y - b.y).abs() < px(MIN_DRAG * scale) {
            return None;
        }
        let s = self.selected_pixels(a, b);
        let rect = [s.left(), s.top(), s.size.width, s.size.height].map(|p| f32::from(p) as u32);
        Some((self.image.clone(), rect, self.output.clone(), f64::from(scale)))
    }

    fn pressed(&mut self, e: &MouseDownEvent, cx: &mut Cx<Self>) {
        // The color picker samples on release. The bar has its own buttons.
        if self.shared.pick.is_some() || self.bar.get().contains(&e.position) {
            return;
        }
        let at = self.drag_point(e.position, cx.scale_factor());
        // Moving the preset frame. A click takes it.
        if let Some(r) = self.placed
            && r.contains(&at)
            && self.chosen()
        {
            self.moving = Some((at, at - r.origin));
            return;
        }
        self.placed = None;
        self.drag = Some((at, at));
        self.choose(cx);
        cx.invalidate();
    }

    fn moved(&mut self, e: &MouseMoveEvent, cx: &mut Cx<Self>) {
        let b = self.screen(1.0);
        self.pointer = e.position;
        let at = self.drag_point(e.position, cx.scale_factor());
        if let (Some((_, off)), Some(r)) = (self.moving, self.placed.as_mut()) {
            // Moved, kept on its screen.
            let o = at - off;
            let x = o.x.clamp(b.left(), (b.right() - r.size.width).max(b.left()));
            let y = o.y.clamp(b.top(), (b.bottom() - r.size.height).max(b.top()));
            r.origin = point(x, y);
        } else if let Some((a, end)) = &mut self.drag {
            // The shape chosen kept (⇧: square, if free).
            let ratio = SHAPES[self.shape].1.or(e.modifiers.shift.then_some(1.0));
            *end = match ratio {
                Some(r) => {
                    let z = keep_shape(*a, at, r, cx.scale_factor());
                    point(z.x.clamp(b.left(), b.right()), z.y.clamp(b.top(), b.bottom()))
                }
                None => at,
            };
        } else if self.shared.pick.is_none() {
            // (Nothing that's shown follows the pointer.)
            return;
        }
        cx.invalidate();
    }

    fn released(&mut self, e: &MouseUpEvent, cx: &mut Cx<Self>) {
        if let Some(pick) = self.shared.pick.clone() {
            let b = self.bounds(cx);
            if self.hovered && b.contains(&e.position) {
                let k = self.image.width() as f32 / f32::from(b.size.width);
                let (x, y) = ((f32::from(e.position.x - b.left()) * k).floor() as i64, (f32::from(e.position.y - b.top()) * k).floor() as i64);
                *pick.lock().unwrap_or_else(|e| e.into_inner()) = Some(pixel(&self.image, x, y));
            }
            return self.shared.finish(None);
        }
        // A preset on another display may have replaced this drag
        // before its Clear message arrived.
        if !self.chosen() {
            return;
        }
        // A frame placed: moved, or (a click in it) taken.
        if let Some((start, _)) = self.moving.take() {
            let d = e.position - start / cx.scale_factor();
            if f32::from(d.x).abs() < MIN_DRAG && f32::from(d.y).abs() < MIN_DRAG {
                self.take_placed(cx);
            }
            return;
        }
        let Some((a, z)) = self.drag.take() else { return };
        let cut = self.cut(cx.scale_factor(), a, z);
        self.shared.finish(cut);
    }

    fn key(&mut self, e: &KeyDownEvent, cx: &mut Cx<Self>) {
        let key = e.keystroke.key.as_str();
        let picking = self.shared.pick.is_some();
        match key {
            "escape" => self.shared.finish(None),
            "enter" if !picking => {
                // Handle a local frame before any later presets in this queue.
                let selected = self.shared.selection.lock().unwrap_or_else(|e| e.into_inner());
                if selected.placed
                    && let Some(owner) = &selected.owner
                {
                    if self.selection == selected.id {
                        drop(selected);
                        self.take_placed(cx);
                    } else {
                        owner.send(Told::Take(selected.id));
                    }
                }
            }
            "1" | "2" | "3" | "4" if !picking => self.shared.tell(Told::Shape(key.parse::<usize>().unwrap_or(1) - 1)),
            "7" | "8" if !picking => self.place(SIZES[if key == "7" { 0 } else { 1 }], cx),
            _ => {}
        }
    }

    /// The screen's picture, and over it the loupe (picking a colour) or
    /// everything dimmed but the selection.
    fn paint(&self, g: &mut Painter, _: Bounds<Pixels>) {
        let b = self.screen(g.scale_factor());
        let _ = g.paint_image(b, Corners::default(), self.drawn.clone(), 0, false);
        let p = theme::palette();
        if self.shared.pick.is_some() {
            if self.hovered && b.contains(&self.pointer) {
                loupe(g, b, &self.image, self.pointer, &p);
            }
            return;
        }
        // Dim everything but the selection (being dragged, or a frame
        // placed).
        let dim = style::c(p.scrim);
        let Some((a, z)) = self.drag.or_else(|| self.placed.map(|r| (r.origin, r.bottom_right()))) else { return style::fill_rect(g, b, dim) };
        let pixels = self.selected_pixels(a, z);
        let s = pixels / g.scale_factor();
        for r in [
            Bounds::from_corners(b.origin, point(b.right(), s.top())),
            Bounds::from_corners(point(b.left(), s.bottom()), b.bottom_right()),
            Bounds::from_corners(point(b.left(), s.top()), point(s.left(), s.bottom())),
            Bounds::from_corners(point(s.right(), s.top()), point(b.right(), s.bottom())),
        ] {
            style::fill_rect(g, r, dim);
        }
        // A line just outside it.
        let w = style::hairline(g);
        style::frame_rect(g, Bounds::from_corners(point(s.left() - w, s.top() - w), point(s.right() + w, s.bottom() + w)), style::c(p.desktop_text));
        // Its size in pixels, under the corner being dragged.
        let text = format!("{} × {}", f32::from(pixels.size.width), f32::from(pixels.size.height));
        let font = style::ui_font(FontWeight::NORMAL);
        let tw = style::text_width(text.clone(), style::PLAIN_SIZE, font.clone());
        let (lw, lh) = (tw + px(8.0), px(style::PLAIN_SIZE + 6.0));
        let mut at = point(s.right() + px(6.0), s.bottom() + px(6.0));
        at.x = at.x.min(b.right() - lw);
        at.y = at.y.min(b.bottom() - lh);
        let bg = style::snap(g, Bounds { origin: at, size: size(lw, lh) });
        g.paint_quad(olo_kit::fill(bg, style::c(p.tooltip_background)).corner_radii(px(3.0)));
        g.paint_quad(olo_kit::outline(bg, style::c(p.control_border), olo_kit::BorderStyle::Solid).corner_radii(px(3.0)));
        style::label(g, bg.left() + px(4.0), bg.center().y, style::Align::Left, text, style::PLAIN_SIZE, font, style::c(p.tooltip_text));
    }
}

/// The pixel of `image` at (x, y), clamped to it.
fn pixel(image: &image::RgbaImage, x: i64, y: i64) -> [u8; 3] {
    let (x, y) = (x.clamp(0, image.width() as i64 - 1) as u32, y.clamp(0, image.height() as i64 - 1) as u32);
    let p = image.get_pixel(x, y).0;
    [p[0], p[1], p[2]]
}

fn rgb_of([r, g, b]: [u8; 3]) -> Hsla {
    rgb((u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b)).into()
}

impl View for Overlay {
    type Message = Told;

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        // Cancel if the output with the selection went away.
        if self.selection != 0 && self.chosen() {
            self.shared.finish(None);
        }
    }

    fn message(&mut self, told: Told, cx: &mut Cx<Self>) {
        match told {
            Told::Shape(shape) => self.shape = shape,
            // A new choice can arrive before an earlier message is handled.
            Told::Take(id) if id == self.selection && self.chosen() => return self.take_placed(cx),
            Told::Clear(id) if id == self.selection => {
                self.placed = None;
                self.drag = None;
                self.moving = None;
            }
            Told::Clear(_) | Told::Take(_) => return,
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let screen = cx.canvas(|o: &Overlay, g, b| o.paint(g, b)).size_full();
        let root = div()
            .size_full()
            .relative()
            .cursor(CursorStyle::Crosshair)
            .child(screen)
            .on_hover(cx.listener(|o: &mut Overlay, hovered: &bool, cx| {
                o.hovered = *hovered;
                // (Where the pointer is, moved or not since the overlay
                // came: it may be there already.)
                o.pointer = cx.mouse_position();
                if o.shared.pick.is_some() {
                    cx.invalidate();
                }
            }))
            .on_mouse_down(MouseButton::Left, cx.listener(|o: &mut Overlay, e: &MouseDownEvent, cx| o.pressed(e, cx)))
            .on_window_mouse_move(cx.listener(|o: &mut Overlay, e: &MouseMoveEvent, cx| o.moved(e, cx)))
            .on_window_mouse_up(cx.listener(|o: &mut Overlay, e: &MouseUpEvent, cx| {
                if e.button == MouseButton::Left {
                    o.released(e, cx)
                }
            }))
            .on_window_key_down(cx.listener(|o: &mut Overlay, e: &KeyDownEvent, cx| o.key(e, cx)));
        if self.shared.pick.is_some() {
            return root;
        }
        // The bar: shapes and sizes.
        let mut bar = div().flex().items_center().gap(px(m::TIGHT)).p(px(m::TIGHT)).rounded(px(m::CARD_RADIUS)).bg(style::c(theme::palette().panel_background));
        // (Which shape the frame keeps: one of four, the kit's
        // segmented control.)
        bar = bar.child(SegmentedControl::new("shape", SHAPES.iter().map(|(name, _)| *name), self.shape).on_choose(cx.listener(|o: &mut Overlay, k: &usize, _| o.shared.tell(Told::Shape(*k)))));
        bar = bar.child(div().w(px(m::SPACING)));
        for (w, h) in SIZES {
            bar = bar.child(Button::new(format!("{w} × {h}")).on_click(cx.listener(move |o: &mut Overlay, _: &ClickEvent, cx| o.place((w, h), cx))));
        }
        // (Where it is: presses there aren't drags.)
        let at = self.bar.clone();
        let mark = canvas(move |_, b| at.set(b)).absolute().left(px(0.0)).top(px(0.0)).size_full();
        root.child(div().absolute().top(px(m::SPACING)).left(px(0.0)).right(px(0.0)).flex().justify_center().child(bar.relative().child(mark)))
    }
}

/// Picking a colour: the pixels round the pointer magnified below right of
/// it (above or left where they'd leave the screen), the one under it
/// outlined, and its swatch and hex under them, on device pixels.
fn loupe(g: &mut Painter, b: Bounds<Pixels>, image: &image::RgbaImage, p: Point<Pixels>, pal: &olo_kit::palette::Palette) {
    let k = image.width() as f32 / f32::from(b.size.width);
    let (cx_px, cy_px) = ((f32::from(p.x - b.left()) * k).floor() as i64, (f32::from(p.y - b.top()) * k).floor() as i64);
    let picked = pixel(image, cx_px, cy_px);
    let side = LOUPE_PIXELS as f32 * LOUPE_CELL;
    let label_h = 22.0;
    let mut origin = point(f32::from(p.x) + LOUPE_GAP, f32::from(p.y) + LOUPE_GAP);
    if origin.x + side > f32::from(b.right()) {
        origin.x = f32::from(p.x) - LOUPE_GAP - side;
    }
    if origin.y + side + label_h > f32::from(b.bottom()) {
        origin.y = f32::from(p.y) - LOUPE_GAP - side - label_h;
    }
    let origin = point(f32::from(style::snap_coord(g, px(origin.x))), f32::from(style::snap_coord(g, px(origin.y))));
    let frame = Bounds { origin: point(px(origin.x), px(origin.y)), size: size(px(side), px(side + label_h)) };
    let w = style::hairline(g);
    style::fill_rect(g, Bounds::from_corners(point(frame.left() - w, frame.top() - w), point(frame.right() + w, frame.bottom() + w)), style::c(pal.control_border));
    let half = LOUPE_PIXELS / 2;
    for j in 0..LOUPE_PIXELS {
        for i in 0..LOUPE_PIXELS {
            let cell = Bounds::from_corners(
                point(px(origin.x + i as f32 * LOUPE_CELL), px(origin.y + j as f32 * LOUPE_CELL)),
                point(px(origin.x + (i + 1) as f32 * LOUPE_CELL), px(origin.y + (j + 1) as f32 * LOUPE_CELL)),
            );
            style::fill_rect(g, cell, rgb_of(pixel(image, cx_px + i - half, cy_px + j - half)));
        }
    }
    // The pixel picked: outlined, light on dark and dark on light.
    let centre = Bounds { origin: point(px(origin.x + half as f32 * LOUPE_CELL), px(origin.y + half as f32 * LOUPE_CELL)), size: size(px(LOUPE_CELL), px(LOUPE_CELL)) };
    let luma = 0.299 * picked[0] as f32 + 0.587 * picked[1] as f32 + 0.114 * picked[2] as f32;
    style::frame_rect(g, centre, if luma > 128.0 { olo_kit::black() } else { olo_kit::white() });
    // Its swatch and hex, under the pixels.
    let bar = Bounds::from_corners(point(frame.left(), frame.top() + px(side)), frame.bottom_right());
    style::fill_rect(g, bar, style::c(pal.tooltip_background));
    let swatch = style::snap_centred(g, point(bar.left() + px(12.0), bar.center().y), 12.0, 12.0);
    style::fill_rect(g, swatch, rgb_of(picked));
    style::frame_rect(g, swatch, style::c(pal.control_border));
    let hex = format!("#{:02X}{:02X}{:02X}", picked[0], picked[1], picked[2]);
    let mono = Font { family: style::MONO_FONT.into(), ..style::ui_font(FontWeight::NORMAL) };
    style::label(g, swatch.right() + px(6.0), bar.center().y, style::Align::Left, hex, style::PLAIN_SIZE, mono, style::c(pal.tooltip_text));
}

/// Freezes every output and lets the person drag out a part, or pick a
/// colour (`pick`): runs until they're done.
fn freeze(pick: Option<Arc<Mutex<Option<[u8; 3]>>>>) -> Result<Option<Cut>, String> {
    let (cut, answer) = std::sync::mpsc::sync_channel(1);
    olo_kit::run(APP_ID, move |app| {
        // A dock may return under the same name while another output's
        // picture is still on its way. Keep the original arrival number.
        let mut outputs = olo_kit::display_arrivals();
        // Without a name, the server captures the display under the
        // pointer but opens the layer on the main display.
        outputs.retain(|(name, _)| name.as_ref().is_some_and(|n| !n.is_empty()));
        if outputs.is_empty() {
            return olo_kit::quit();
        }
        // With no window until the pictures are in.
        olo_kit::background_app();
        let mut waiting = outputs.len();
        let mut frozen = Vec::new();
        olo_kit::message_handler(app, move |m, _| {
            let Ok(m) = m.downcast::<Frozen>() else { return };
            let Frozen(display, image) = *m;
            waiting = waiting.saturating_sub(1);
            if let Some((image, drawn)) = image {
                frozen.push((display, image, drawn));
            }
            if waiting > 0 {
                return;
            }
            if frozen.is_empty() {
                return olo_kit::quit();
            }
            // Only the open windows and pending opens keep the picker alive.
            let shared = Arc::new(Shared { cut: cut.clone(), pick: pick.clone(), selection: Mutex::default(), overlays: Mutex::new(Vec::new()) });
            // Now cover each screen with its picture.
            for ((output, arrival), image, drawn) in std::mem::take(&mut frozen) {
                let on = output.clone();
                let options = WindowOptions::new("Screenshot", 1.0, 1.0).layer("screenshot-region", LayerShellLayer::Overlay, (true, true, true, true)).layer_options(|l| {
                    l.exclusive_zone = -1;
                    l.keyboard = LayerKeyboard::Exclusive;
                    l.output = on;
                    l.output_arrival = (arrival != 0).then_some(arrival);
                });
                let shared = shared.clone();
                olo_kit::open_window(options, move |cx| Overlay::new(shared, output, image, drawn, cx));
            }
        });
        // The first worker hides the banners. The last one releases
        // them once every output has its picture.
        let capture = Arc::new(std::sync::OnceLock::new());
        for display in outputs {
            let hold = capture.clone();
            let proxy = olo_kit::proxy();
            std::thread::spawn(move || {
                hold.get_or_init(crate::saved::put_away);
                let image = capture::take_output(display.0.clone()).map_err(crate::recording::warn).ok();
                drop(hold);
                let image = image.and_then(|image| drawn(&image).map(|d| (image, d)));
                proxy.send(Frozen(display, image));
            });
        }
    });
    // Escape sends None. Without a screen there was no picker to cancel.
    answer.try_recv().map_err(|_| "couldn't capture the screen".to_owned())
}

/// Run the region picker; save what was chosen, into the screenshots
/// folder, or at `to` as its format (`--to`). Returns the file, as it was
/// written, and the display it was cut from, or None if cancelled.
pub fn run(to: Option<(&Path, capture::Format)>) -> Result<Option<(PathBuf, olo_protocol::notifications::FileId, Option<String>)>, String> {
    let Some((image, [x, y, w, h], display, scale)) = freeze(None)? else { return Ok(None) };
    let settings = Settings::load();
    let crop = image::imageops::crop_imm(image.as_ref(), x, y, w, h).to_image();
    let png = capture::scratch_path();
    let file = std::fs::File::create(&png).map_err(|e| e.to_string())?;
    olo_xdg::write_screenshot_png(std::io::BufWriter::new(file), crop.dimensions(), &crop, scale).map_err(|e| e.to_string())?;
    let shot = Shot { png: png.clone(), image: Arc::new(crop) };
    let r = match to {
        Some((path, format)) => capture::save(&shot, path, format),
        None => capture::save_new(&shot, &settings.folder(), settings.format),
    };
    let _ = std::fs::remove_file(&png);
    r.map(|(path, id)| Some((path, id, display)))
}

/// Drag out the part of the screen to record (`--record --region`): the
/// output it's on and the rectangle in its device pixels, or None if
/// cancelled.
pub fn pick_region() -> Result<Option<(Option<String>, [u32; 4])>, String> {
    Ok(freeze(None)?.map(|(_, rect, output, _)| (output, rect)))
}

/// Pick a colour from the screen (`--pick-color`): the one clicked, or
/// None if cancelled.
pub fn pick_color() -> Result<Option<[u8; 3]>, String> {
    let picked: Arc<Mutex<Option<[u8; 3]>>> = Arc::default();
    freeze(Some(picked.clone()))?;
    let colour = *picked.lock().unwrap_or_else(|e| e.into_inner());
    Ok(colour)
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_kit::lint::{self, DRAWN_GUARD};
    use std::sync::mpsc;

    fn with_picker(test: impl FnOnce(olo_kit::WindowHandle<Overlay>, olo_kit::WindowHandle<Overlay>, mpsc::Receiver<Option<Cut>>)) {
        with_picker_image((1440, 900), test);
    }

    fn with_picker_image((w, h): (u32, u32), test: impl FnOnce(olo_kit::WindowHandle<Overlay>, olo_kit::WindowHandle<Overlay>, mpsc::Receiver<Option<Cut>>)) {
        // The picker quits its program after sending the selection.
        let mut scratch = None;
        if lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            let home = scratch.insert(crate::test_dir::new("screenshot-region.")).path();
            child.env_clear().env("HOME", home).env("TMPDIR", home).env("XDG_RUNTIME_DIR", home);
        })
        .is_some()
        {
            return;
        }

        let (cut, answer) = mpsc::sync_channel(1);
        let (send, windows) = mpsc::channel();
        let ended = lint::program_that_ends(move |_| {
            olo_kit::background_app();
            let shared = Arc::new(Shared { cut, pick: None, selection: Mutex::default(), overlays: Mutex::new(Vec::new()) });
            let open = |index, name: &str| {
                let shared = shared.clone();
                let output = Some(name.to_owned());
                olo_kit::open_window(WindowOptions::new("Screenshot", w as f32, h as f32), move |cx| {
                    let image = image::RgbaImage::from_pixel(w, h, image::Rgba([index as u8, 0, 0, 255]));
                    let frame = drawn(&image).unwrap();
                    Overlay::new(shared, output, image, frame, cx)
                })
            };
            send.send((open(0, "Left"), open(1, "Right"))).unwrap();
        });
        let (left, right) = windows.recv_timeout(DRAWN_GUARD).unwrap();
        test(left, right, answer);
        ended.recv_timeout(DRAWN_GUARD).unwrap();
    }

    // A 1442 × 902 display at 150% gives Wayland a 961 × 601 layer.
    // A point on either outer edge arrives one 24.8 step inside it.
    fn drag_at_edge(from: (f32, f32), to: (f32, f32), expected: [u32; 4]) {
        let (width, height) = (1442, 902);
        with_picker_image((width, height), |_, right, answer| {
            // Wayland lays out the whole buffer. The headless window uses
            // the requested size as is, so give it that same viewport.
            let viewport = size(px(width as f32 / 1.5), px(height as f32 / 1.5));
            lint::drawn(&right, move |cx| {
                cx.resize_window(viewport);
                cx.set_headless_scale(1.5);
            });
            lint::until_drawn(&right, "the picker at 150%", move |_, cx| cx.scale_factor() == 1.5 && cx.viewport_size() == viewport);
            let a = point(px(from.0), px(from.1));
            let z = point(px(to.0), px(to.1));
            lint::drawn(&right, move |cx| cx.headless_button(a, MouseButton::Left, true)).recv_timeout(DRAWN_GUARD).unwrap();
            lint::drawn(&right, move |cx| cx.headless_move(z, Some(MouseButton::Left), Default::default())).recv_timeout(DRAWN_GUARD).unwrap();
            lint::drawn(&right, move |cx| cx.headless_button(z, MouseButton::Left, false)).recv_timeout(DRAWN_GUARD).unwrap();
            let (_, rect, _, _) = answer.recv_timeout(DRAWN_GUARD).unwrap().unwrap();
            assert_eq!(rect, expected);
        });
    }

    #[test]
    fn dragging_to_the_right_edge_keeps_the_last_column_but_not_an_extra_row() {
        drag_at_edge((400., 200.375), (961. - 1. / 256., 600.75), [600, 301, 842, 600]);
    }

    #[test]
    fn dragging_from_the_bottom_keeps_the_last_row_but_not_an_extra_column() {
        drag_at_edge((960.75, 601. - 1. / 256.), (400.375, 200.), [601, 300, 840, 602]);
    }

    #[test]
    fn return_on_another_display_takes_the_last_frame_after_moving_it() {
        with_picker(|left, right, answer| {
            lint::drawn(&left, |cx| cx.headless_key("8")).recv_timeout(DRAWN_GUARD).unwrap();
            lint::drawn(&left, |_| ());
            let place = lint::drawn(&right, |cx| {
                let button = cx.agent_nodes().into_iter().find(|n| n.role == "Button" && n.name.as_ref().is_some_and(|label| label.as_str() == "1280 × 720")).unwrap();
                cx.headless_click(button.bounds.center())
            });
            place.recv_timeout(DRAWN_GUARD).unwrap();
            let start = point(px(720.), px(450.));
            let end = point(px(770.), px(490.));
            lint::drawn(&right, move |cx| cx.headless_button(start, MouseButton::Left, true)).recv_timeout(DRAWN_GUARD).unwrap();
            lint::drawn(&right, move |cx| cx.headless_move(end, Some(MouseButton::Left), Default::default())).recv_timeout(DRAWN_GUARD).unwrap();
            lint::drawn(&right, move |cx| cx.headless_button(end, MouseButton::Left, false)).recv_timeout(DRAWN_GUARD).unwrap();
            lint::drawn(&right, |_| ());
            assert!(matches!(answer.try_recv(), Err(mpsc::TryRecvError::Empty)), "moving the frame took the picture");
            lint::drawn(&right, |cx| cx.set_headless_scale(1.5));
            lint::until_drawn(&right, "the new display scale", |_, cx| cx.scale_factor() == 1.5);
            lint::drawn(&left, |cx| cx.headless_key("enter")).recv_timeout(DRAWN_GUARD).unwrap();
            let (image, rect, output, scale) = answer.recv_timeout(DRAWN_GUARD).unwrap().unwrap();
            assert_eq!(scale, 1.5);
            assert_eq!(output.as_deref(), Some("Right"));
            assert_eq!(image.get_pixel(rect[0], rect[1]).0[0], 1);
            assert_eq!(rect, [130, 130, 1280, 720]);
        });
    }

    #[test]
    fn closing_every_display_before_placing_a_frame_cancels_the_picker() {
        with_picker(|left, right, answer| {
            lint::drawn(&left, |_| ());
            lint::drawn(&right, |_| ());
            left.close();
            right.close();
            assert!(answer.recv_timeout(DRAWN_GUARD).unwrap().is_none());
        });
    }

    #[test]
    fn losing_the_display_with_the_selection_cancels_the_picker() {
        with_picker(|left, right, answer| {
            lint::drawn(&left, |_| ());
            lint::drawn(&right, |cx| cx.headless_key("7")).recv_timeout(DRAWN_GUARD).unwrap();
            right.close();
            assert!(answer.recv_timeout(DRAWN_GUARD).unwrap().is_none());
        });
    }

    #[test]
    fn return_takes_the_preset_visible_before_the_next_key() {
        with_picker(|left, right, answer| {
            // Return without a preset does nothing. A new preset replaces
            // the press on the other display before it can cancel the picker.
            let at = point(px(720.), px(450.));
            lint::drawn(&right, move |cx| cx.headless_button(at, MouseButton::Left, true)).recv_timeout(DRAWN_GUARD).unwrap();
            lint::drawn(&right, |_| ());
            for key in ["enter", "7"] {
                lint::drawn(&left, move |cx| cx.headless_key(key)).recv_timeout(DRAWN_GUARD).unwrap();
            }
            lint::drawn(&left, |_| ());
            lint::drawn(&right, move |cx| cx.headless_button(at, MouseButton::Left, false)).recv_timeout(DRAWN_GUARD).unwrap();
            lint::drawn(&right, |_| ());
            assert!(matches!(answer.try_recv(), Err(mpsc::TryRecvError::Empty)), "a displaced press canceled the selection");

            // The display that lost its selection can go away without
            // canceling the chosen preset on the other one.
            lint::drawn(&right, |cx| cx.close_window_seen()).recv_timeout(DRAWN_GUARD).unwrap();
            // Return must take the frame before the next size on this turn.
            left.update(|picker, cx| {
                for key in ["enter", "8"] {
                    picker.key(&KeyDownEvent { keystroke: olo_kit::Keystroke::parse(key).unwrap(), is_held: false }, cx);
                }
            });
            let (_, rect, output, _) = answer.recv_timeout(DRAWN_GUARD).unwrap().unwrap();
            assert_eq!(output.as_deref(), Some("Left"));
            assert_eq!(rect, [80, 90, 1280, 720]);
        });
    }
}
