//! A picture to look at (the Viewer's, Quick Look's): fitted to the view
//! (never past a pixel a point, as a 72 dpi picture on a Mac), or zoomed
//! (⌘ and the wheel about the pointer, a double click between Actual Size
//! and fitting, [`ImageView::zoom`]) and panned (dragged, or scrolled)
//! when bigger than the view, on a light checkerboard so transparency
//! reads as such.
//!
//! Drawn exactly: shown smaller than it is, the picture is resampled on
//! a worker (Lanczos, its colours premultiplied) to the very device size
//! it's shown at and drawn a texture pixel to a device pixel, on whole
//! pixels; shown bigger, it's drawn from tiles of it made as they come
//! into view, a small picture's pixels kept as they are (nearest). While
//! a resampling is made (a zoom, a resize), the last one stands in.

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    rc::Rc,
    sync::Arc,
};

use olo_interface::{
    Bounds, Child, ContentMask, Corners, CursorStyle, Cx, Element, Gamut, InteractiveElement as _, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Painter, ParentElement as _, PinchEvent,
    Pixels, Point, RenderImage, ScrollDelta, ScrollWheelEvent, SharedString, Size, Styled as _, TouchPhase, View, WindowCx, div, fill, point, px, size,
};
use olo_kit_base::metrics as m;

use super::picture_text::{self, Place, TextLine};
use crate::{agent, style, theme};

/// A picture's pixels for an [`ImageView`]: RGBA, premultiplied, row by
/// row (olo-preview's `Bitmap` is one).
pub trait Rgba: Send + Sync + 'static {
    /// Its size in pixels.
    fn size(&self) -> [usize; 2];
    fn rgba(&self) -> &[u8];
    /// What its numbers are in (sRGB unless said): a Display P3 picture
    /// shows whole in a window drawing in P3, and
    /// converted into sRGB in any other.
    fn gamut(&self) -> Gamut {
        Gamut::Srgb
    }
}

/// How far outside a line's box (in its heights) a press still starts
/// selecting its text.
const TEXT_SLACK: f32 = 0.15;

pub const MIN_ZOOM: f32 = 0.05;
pub const MAX_ZOOM: f32 = 16.0;
const ZOOM_STEPS: [f32; 15] = [0.05, 0.1, 0.25, 0.33, 0.5, 0.67, 0.75, 1.0, 1.5, 2.0, 3.0, 4.0, 6.0, 8.0, 16.0];
/// Source pixels a side of a tile drawn magnified.
const TILE: usize = 512;
/// A picture this small (a side) is magnified with its pixels kept.
const SMALL: usize = 256;
/// A picture shown this many points across or fewer is small enough to
/// have a hairline round it (`paint_picture`).
const TINY: f32 = 128.0;

/// The checkerboard's square, in points.
const CHECK: f32 = 8.0;

/// A resampling: of which picture, to what device size, the result, and
/// where it was last drawn (where it stands in for the next picture
/// until that one's is made: stepping through pictures doesn't flash).
struct Exact {
    picture_id: u64,
    revision: u64,
    size: (u32, u32),
    image: Arc<RenderImage>,
    bounds: Bounds<Pixels>,
}

/// A command or gesture changed the zoom. Read the scale and fit mode
/// from the view so the controls follow both.
pub struct ZoomChanged;

/// What its drawing found it lacks, or a worker made.
pub enum Msg {
    /// The drawing wants a resampling or tiles made.
    Asked,
    Exact((u64, (u32, u32)), Option<Arc<RenderImage>>),
    Tile(u64, (usize, usize), Option<Arc<RenderImage>>),
}

/// What a drawing asks made, off the looper.
enum Ask {
    Exact((u32, u32)),
    Tile((usize, usize)),
}

pub struct ImageView {
    picture: Option<Arc<dyn Rgba>>,
    /// The picture's own size (it may have been decoded smaller).
    full: Size<f32>,
    /// Counts pictures shown, so what was made for one isn't shown for
    /// another.
    revision: u64,
    picture_id: u64,
    zoomable: bool,
    double_click_zoom: bool,
    /// Pan and zoom by dragging are paused (a tool over it takes them).
    still: bool,
    /// The text read in the picture (`set_text`: lines in the pixels of
    /// a picture `text_of` in size), what of it is selected (from where
    /// the pointer went down to where it is), and whether the pointer
    /// is selecting now.
    text: Vec<TextLine>,
    text_of: Size<f32>,
    selected: Option<(Place, Place)>,
    selecting: bool,
    /// Points per picture pixel; None fits it to the view.
    zoom: Option<f32>,
    /// The picture point at the view's middle (its own pixels), kept
    /// over the view as it's drawn.
    center: Cell<Point<f32>>,
    /// As last drawn: the scale that fits it, its view, and where it is.
    fit: Cell<f32>,
    view: Cell<Bounds<Pixels>>,
    shown: Cell<Option<Bounds<Pixels>>>,
    exact: RefCell<Option<Exact>>,
    /// The resampling being made (picture, device size), and the next one
    /// wanted once it's done.
    making: Option<(u64, (u32, u32))>,
    wanted: Option<(u64, (u32, u32))>,
    tiles: RefCell<HashMap<(usize, usize), Arc<RenderImage>>>,
    tiles_making: HashSet<(usize, usize)>,
    checker: RefCell<Option<(u32, Arc<RenderImage>)>>,
    /// What the last drawing lacked, for the view to have made (a
    /// drawing can only look).
    asks: RefCell<Vec<Ask>>,
    me: olo_interface::Messenger<Msg>,
    /// The pointer while panning, or where a press that may drag the
    /// picture out went down.
    drag: Option<Point<Pixels>>,
    dragging_out: bool,
    on_drag_out: Option<Rc<dyn Fn(&mut WindowCx)>>,
    /// Called when its text comes, or some of it becomes selected or
    /// none (a menu's Copy says so).
    on_text_change: Option<Rc<dyn Fn(&mut WindowCx)>>,
    /// What agents read it as.
    name: SharedString,
}

/// A picture view with optional pointer zoom and pan.
pub fn image_view<V: View>(cx: &mut Cx<V>, zoomable: bool) -> Child<ImageView> {
    cx.new_view(|cx| ImageView {
        picture: None,
        full: size(1.0, 1.0),
        revision: 0,
        picture_id: 0,
        zoomable,
        double_click_zoom: zoomable,
        still: false,
        text: Vec::new(),
        text_of: size(1.0, 1.0),
        selected: None,
        selecting: false,
        zoom: None,
        center: Cell::new(point(0.0, 0.0)),
        fit: Cell::new(1.0),
        view: Cell::default(),
        shown: Cell::new(None),
        exact: RefCell::new(None),
        making: None,
        wanted: None,
        tiles: RefCell::default(),
        tiles_making: HashSet::new(),
        checker: RefCell::new(None),
        asks: RefCell::default(),
        me: cx.messenger(),
        drag: None,
        dragging_out: false,
        on_drag_out: None,
        on_text_change: None,
        name: "Picture".into(),
    })
}

impl ImageView {
    /// What the picture's numbers are in (sRGB without one): a window
    /// showing a Display P3 picture may draw in P3.
    pub fn gamut(&self) -> Gamut {
        self.picture.as_ref().map_or(Gamut::Srgb, |p| p.gamut())
    }

    /// Show `picture`, whose own size is `full` pixels (bigger than it if
    /// it was decoded smaller). A picture of the same size (an edit that
    /// flips it) stays where it was; another is fitted.
    pub fn set_picture(&mut self, picture: Arc<dyn Rgba>, full: [f32; 2], cx: &mut Cx<Self>) {
        let full = size(full[0].max(1.0), full[1].max(1.0));
        if full != self.full {
            self.zoom = None;
        }
        self.full = full;
        self.picture = Some(picture);
        self.revision += 1;
        self.picture_id += 1;
        self.forget();
        self.forget_text(cx);
        cx.invalidate();
    }

    /// Show nothing.
    pub fn clear(&mut self, cx: &mut Cx<Self>) {
        self.picture = None;
        self.revision += 1;
        self.picture_id += 1;
        self.forget();
        self.forget_text(cx);
        cx.invalidate();
    }

    /// Which picture is shown, counted: what's made for one (its text
    /// read on a worker) is for that one alone.
    pub fn generation(&self) -> u64 {
        self.picture_id
    }

    /// The text read in the picture shown (olo-ocr's, by whoever shows
    /// it), in the pixels of a picture `of` in size (the one that was
    /// read: the picture as decoded). It can then be selected with the
    /// pointer as text is (a drag over it, a double click a word, a
    /// triple click a line), and is what agents read of the picture.
    pub fn set_text(&mut self, lines: Vec<TextLine>, of: [f32; 2], cx: &mut Cx<Self>) {
        self.text = lines;
        self.text_of = size(of[0].max(1.0), of[1].max(1.0));
        (self.selected, self.selecting) = (None, false);
        self.text_changed(cx);
        cx.invalidate();
    }

    fn forget_text(&mut self, cx: &mut Cx<Self>) {
        let changed = !self.text.is_empty() || self.selected.is_some();
        self.text.clear();
        (self.selected, self.selecting) = (None, false);
        if changed {
            self.text_changed(cx);
        }
    }

    /// Called when its text comes, and when some of it becomes selected
    /// or none is: what says so elsewhere (a menu's Copy) is drawn again.
    pub fn on_text_change(&mut self, f: impl Fn(&mut WindowCx) + 'static) {
        self.on_text_change = Some(Rc::new(f));
    }

    fn text_changed(&self, cx: &mut Cx<Self>) {
        if let Some(f) = self.on_text_change.clone() {
            f(cx);
        }
    }

    /// Whether the picture has text that was read.
    pub fn has_text(&self) -> bool {
        !self.text.is_empty()
    }

    /// Whether some of its text is selected.
    pub fn has_text_selection(&self) -> bool {
        self.selected.is_some_and(|(a, b)| a != b)
    }

    /// The text selected, as it's copied (a line's end a new line).
    pub fn selected_text(&self) -> String {
        self.selected.map(|(a, b)| picture_text::text_between(&self.text, a, b)).unwrap_or_default()
    }

    /// All of the picture's text.
    pub fn all_text(&self) -> String {
        picture_text::all(&self.text).map(|(a, b)| picture_text::text_between(&self.text, a, b)).unwrap_or_default()
    }

    /// Select all of its text.
    pub fn select_all_text(&mut self, cx: &mut Cx<Self>) {
        self.selected = picture_text::all(&self.text);
        self.text_changed(cx);
        cx.invalidate();
    }

    /// A point of the view as a point of the picture the text was read
    /// from (where it was last drawn).
    fn text_point(&self, p: Point<Pixels>) -> Option<[f32; 2]> {
        let shown = self.shown.get()?;
        let (w, h) = (f32::from(shown.size.width), f32::from(shown.size.height));
        (w > 0.0 && h > 0.0).then(|| [f32::from(p.x - shown.origin.x) / w * self.text_of.width, f32::from(p.y - shown.origin.y) / h * self.text_of.height])
    }

    /// A box of the text's picture as it's drawn in the view.
    fn text_box(&self, [x, y, w, h]: [f32; 4], shown: Bounds<Pixels>) -> Bounds<Pixels> {
        let (kx, ky) = (f32::from(shown.size.width) / self.text_of.width, f32::from(shown.size.height) / self.text_of.height);
        Bounds::new(point(shown.origin.x + px(x * kx), shown.origin.y + px(y * ky)), size(px(w * kx), px(h * ky)))
    }

    /// What agents read it as ("Picture" until said).
    pub fn set_name(&mut self, name: impl Into<SharedString>) {
        self.name = name.into();
    }

    /// Lets go of what was made for the last picture. (The last
    /// resampling stands in until the new one comes.)
    fn forget(&mut self) {
        self.making = None;
        self.wanted = None;
        self.tiles_making.clear();
        self.tiles.borrow_mut().clear();
        self.asks.borrow_mut().clear();
    }

    pub fn set_still(&mut self, on: bool) {
        self.still = on;
    }

    /// Called when a drag starts on the picture where there's nothing to
    /// pan (it fits): the app drags its file out.
    pub fn on_drag_out(&mut self, f: impl Fn(&mut WindowCx) + 'static) {
        self.on_drag_out = Some(Rc::new(f));
    }

    /// The scale it was last shown at (1: a picture pixel a point).
    pub fn scale(&self) -> f32 {
        self.zoom.unwrap_or(self.fit.get())
    }

    /// Whether it's fitted to the view (no zoom chosen).
    pub fn fitted(&self) -> bool {
        self.zoom.is_none()
    }

    /// Where the picture was last drawn, and the view it was drawn in.
    pub fn picture_bounds(&self) -> Option<(Bounds<Pixels>, Bounds<Pixels>)> {
        self.shown.get().map(|s| (s, self.view.get()))
    }

    /// Longest side needed in device pixels at the current zoom.
    pub fn wanted_pixels(&self, scale: f32) -> usize {
        (self.full.width.max(self.full.height) * self.scale() * scale).round() as usize
    }

    /// Quick Look keeps double clicks for selecting words.
    pub fn enable_pan_and_zoom(&mut self) {
        self.zoomable = true;
    }

    /// Keep the visible centre, selection and recognized words when a
    /// higher resolution copy of this same picture arrives.
    pub fn sharpen(&mut self, picture: Arc<dyn Rgba>, cx: &mut Cx<Self>) {
        self.picture = Some(picture);
        self.revision += 1;
        self.forget();
        cx.invalidate();
    }

    pub fn actual_size(&self) -> bool {
        self.zoom == Some(1.0)
    }

    pub fn percent(&self) -> String {
        format!("{:.0}%", self.scale() * 100.0)
    }

    fn next_step(&self, bigger: bool) -> Option<f32> {
        let cur = self.scale();
        if bigger { ZOOM_STEPS.iter().copied().find(|s| *s > cur) } else { ZOOM_STEPS.iter().rev().copied().find(|s| *s < cur) }
    }

    /// Quick Look and Armada offer the same commands on a picture.
    pub fn zoom_menu(&self) -> crate::Menu {
        crate::Menu::new("View")
            .item("Zoom In", "zoom-in")
            .enabled(self.next_step(true).is_some())
            .item("Zoom Out", "zoom-out")
            .enabled(self.next_step(false).is_some())
            .separator()
            .item("Actual Size", "zoom-100")
            .checked(self.actual_size())
            .item("Zoom to Fit", "zoom-fit")
            .checked(self.fitted())
    }

    pub fn zoom_command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        match command {
            "zoom-in" => self.zoom(Some(true), cx),
            "zoom-out" => self.zoom(Some(false), cx),
            "zoom-100" => self.set_scale(1.0, cx),
            "zoom-fit" => self.zoom(None, cx),
            _ => return false,
        }
        true
    }

    /// Zoom about the visible centre or return to fitting the window.
    pub fn zoom(&mut self, step: Option<bool>, cx: &mut Cx<Self>) {
        if let Some(bigger) = step {
            let Some(k) = self.next_step(bigger) else { return };
            self.set_scale(k, cx);
        } else {
            self.zoom = None;
            self.zoom_changed(cx);
        }
    }

    /// Show it at `k` points a pixel (1: Actual Size).
    pub fn set_scale(&mut self, k: f32, cx: &mut Cx<Self>) {
        self.zoom = Some(k.clamp(MIN_ZOOM, MAX_ZOOM));
        self.zoom_changed(cx);
    }

    fn zoom_changed(&self, cx: &mut Cx<Self>) {
        self.keep_in();
        cx.emit(ZoomChanged);
        cx.invalidate();
    }

    /// The picture point under `at` stays there as the scale goes to `to`.
    fn rescale(&mut self, to: f32, at: Point<Pixels>) {
        let k = self.scale();
        let to = to.clamp(MIN_ZOOM.min(self.fit.get()), MAX_ZOOM);
        let c = self.view.get().center();
        let (dx, dy) = (f32::from(at.x - c.x), f32::from(at.y - c.y));
        if self.zoom.is_none() {
            self.center.set(point(self.full.width / 2.0, self.full.height / 2.0));
        }
        let center = self.center.get();
        let under = point(center.x + dx / k, center.y + dy / k);
        self.center.set(point(under.x - dx / to, under.y - dy / to));
        self.zoom = Some(to);
    }

    /// Bigger than the view along either side (so it pans).
    fn bigger(&self) -> bool {
        let (wide, tall) = self.overflows();
        wide || tall
    }

    /// Whether the picture, as zoomed, is wider than the view, and
    /// taller (where the keys pan it, a viewer's arrows: else they go
    /// through the folder's pictures).
    pub fn overflows(&self) -> (bool, bool) {
        let (k, view) = (self.scale(), self.view.get());
        if !self.zoomable || self.picture.is_none() {
            return (false, false);
        }
        (self.full.width * k > f32::from(view.size.width) + 0.5, self.full.height * k > f32::from(view.size.height) + 0.5)
    }

    /// Moves what shows `by` points over the picture (positive: towards
    /// its right and its foot), as the wheel does, kept over the view.
    pub fn pan(&mut self, by: Point<f32>, cx: &mut Cx<Self>) {
        if !self.bigger() {
            return;
        }
        let (k, c) = (self.scale(), self.center.get());
        self.center.set(point(c.x + by.x / k, c.y + by.y / k));
        self.keep_in();
        // (Held at an edge, nothing moves and nothing is drawn.)
        if self.center.get() != c {
            cx.invalidate();
        }
    }

    /// Shows the picture's foot (`foot`) or its top, where it is taller
    /// than the view as zoomed, keeping its place sideways. Worked out
    /// from its size and the scale chosen, so a zoom not yet drawn counts.
    pub fn pan_to_edge(&mut self, foot: bool, cx: &mut Cx<Self>) {
        if !self.overflows().1 {
            return;
        }
        let c = self.center.get();
        // (Past the edge, and `keep_in` brings it back to it.)
        self.center.set(point(c.x, if foot { self.full.height } else { 0.0 }));
        self.keep_in();
        if self.center.get() != c {
            cx.invalidate();
        }
    }

    /// Keeps the picture over the view: centred along a side where it
    /// fits, edge to edge where it doesn't.
    fn keep_in(&self) {
        if self.zoom.is_none() {
            self.center.set(point(self.full.width / 2.0, self.full.height / 2.0));
            return;
        }
        let (k, view) = (self.scale(), self.view.get());
        let (vw, vh) = (f32::from(view.size.width), f32::from(view.size.height));
        let mut center = self.center.get();
        for (c, len, view) in [(&mut center.x, self.full.width, vw), (&mut center.y, self.full.height, vh)] {
            let half = view / 2.0 / k;
            *c = if len * k <= view { len / 2.0 } else { c.clamp(half, len - half) };
        }
        self.center.set(center);
    }

    fn wheel(&mut self, e: &ScrollWheelEvent, cx: &mut Cx<Self>) {
        if !self.zoomable || self.picture.is_none() {
            return;
        }
        let d = match e.delta {
            ScrollDelta::Pixels(p) => point(f32::from(p.x), f32::from(p.y)),
            ScrollDelta::Lines(l) => point(l.x * 40.0, l.y * 40.0),
        };
        if e.modifiers.control || e.modifiers.platform {
            let k = self.scale();
            if k < MIN_ZOOM && d.y <= 0.0 {
                return;
            }
            self.rescale(k * 1.0025f32.powf(d.y), e.position);
            cx.emit(ZoomChanged);
        } else if self.bigger() {
            let (k, c) = (self.scale(), self.center.get());
            self.center.set(point(c.x - d.x / k, c.y - d.y / k));
        } else {
            return;
        }
        self.keep_in();
        cx.invalidate();
    }

    /// Two fingers pinching (a touchpad's, a touch screen's): zoomed by
    /// as much, about the fingers.
    fn pinch(&mut self, e: &PinchEvent, cx: &mut Cx<Self>) {
        if !self.zoomable || self.picture.is_none() || !matches!(e.phase, TouchPhase::Moved) || !e.step.is_finite() || e.step <= 0.0 {
            return;
        }
        let k = self.scale();
        if k < MIN_ZOOM && e.step <= 1.0 {
            return;
        }
        self.rescale(k * e.step, e.position);
        cx.emit(ZoomChanged);
        self.keep_in();
        cx.stop_propagation();
        cx.invalidate();
    }

    fn press(&mut self, e: &MouseDownEvent, cx: &mut Cx<Self>) {
        if self.picture.is_none() || !self.shown.get().is_some_and(|s| s.contains(&e.position)) {
            return;
        }
        // On its text: selected as text is (a word at the second click, a
        // line at the third), not panned or dragged out.
        if !self.still
            && let Some(at) = self.text_point(e.position)
            && picture_text::line_at(&self.text, at, TEXT_SLACK).is_some()
            && let Some(place) = picture_text::place_at(&self.text, at)
        {
            self.selected = Some(match e.click_count {
                2 => picture_text::word_at(&self.text, place),
                n if n >= 3 => ((place.0, 0), (place.0, self.text[place.0].chars.len())),
                _ => (place, place),
            });
            self.selecting = e.click_count == 1;
            self.drag = None;
            self.text_changed(cx);
            cx.stop_propagation();
            cx.invalidate();
            return;
        }
        // (Anywhere else: what was selected no longer is.)
        if self.selected.take().is_some() {
            self.text_changed(cx);
            cx.invalidate();
        }
        if self.double_click_zoom && !self.still && e.click_count == 2 {
            if (self.zoom.is_some_and(|z| (z - 1.0).abs() < 1e-3)) || (self.fit.get() >= 1.0 && self.zoom.is_some()) {
                self.zoom = None;
            } else {
                self.rescale(1.0, e.position);
            }
            self.zoom_changed(cx);
            return;
        }
        self.drag = Some(e.position);
        self.dragging_out = false;
    }

    fn moved(&mut self, e: &MouseMoveEvent, cx: &mut Cx<Self>) {
        if self.selecting {
            if e.pressed_button != Some(MouseButton::Left) {
                self.selecting = false;
            } else if let (Some((anchor, head)), Some(at)) = (self.selected, self.text_point(e.position))
                && let Some(place) = picture_text::place_at(&self.text, at)
                && place != head
            {
                // (Something selected where nothing was, or nothing
                // where something was: said.)
                let said = (anchor == head) != (anchor == place);
                self.selected = Some((anchor, place));
                if said {
                    self.text_changed(cx);
                }
                cx.invalidate();
            }
            return;
        }
        let Some(from) = self.drag else { return };
        if e.pressed_button != Some(MouseButton::Left) {
            self.drag = None;
            return;
        }
        if self.zoomable && !self.still && self.bigger() {
            let (k, c) = (self.scale(), self.center.get());
            let d = e.position - from;
            self.center.set(point(c.x - f32::from(d.x) / k, c.y - f32::from(d.y) / k));
            self.drag = Some(e.position);
            self.keep_in();
            cx.invalidate();
        } else if !self.still && !self.dragging_out && {
            let d = e.position - from;
            f32::from(d.x).hypot(f32::from(d.y)) > 4.0
        } {
            self.dragging_out = true;
            if let Some(f) = self.on_drag_out.clone() {
                f(cx);
            }
        }
    }

    /// The resampling for device size `want` of this picture: asked of a
    /// worker unless it's being made (then it's next).
    fn want_exact(&mut self, want: (u32, u32), cx: &mut Cx<Self>) {
        let key = (self.revision, want);
        if self.making == Some(key) {
            return;
        }
        if self.making.is_some() {
            self.wanted = Some(key);
            return;
        }
        let Some(src) = self.picture.clone() else { return };
        self.making = Some(key);
        cx.work(move || resampled(&*src, want), move |made| Msg::Exact(key, made));
    }

    fn want_tile(&mut self, at: (usize, usize), cx: &mut Cx<Self>) {
        if !self.tiles_making.insert(at) {
            return;
        }
        let Some(src) = self.picture.clone() else { return };
        let generation = self.revision;
        cx.work(move || tile(&*src, at), move |made| Msg::Tile(generation, at, made));
    }

    /// Asks the view (from its drawing, which can only look) to have
    /// something made.
    fn ask(&self, ask: Ask) {
        let mut asks = self.asks.borrow_mut();
        if asks.is_empty() {
            self.me.send(Msg::Asked);
        }
        asks.push(ask);
    }

    fn paint(&self, g: &mut Painter, b: Bounds<Pixels>) {
        self.paint_picture(g, b);
        // Its text: what's selected, over the picture; and all of it for
        // an agent to read.
        let Some(shown) = self.shown.get().filter(|_| !self.text.is_empty()) else { return };
        let visible = shown.intersect(&b);
        agent::record(g, agent::Node { role: "Text", name: Some(self.all_text().into()), bounds: visible, enabled: true, ..Default::default() });
        if let Some((from, to)) = self.selected.filter(|(a, b)| a != b) {
            let p = theme::palette();
            // (Over the picture, not behind its text: see-through.)
            let wash = style::c(p.control_highlight).opacity(0.4);
            g.with_content_mask(Some(ContentMask { bounds: b }), |g| {
                for r in picture_text::boxes_between(&self.text, from, to) {
                    g.paint_quad(fill(self.text_box(r, shown), wash));
                }
            });
        }
    }

    fn paint_picture(&self, g: &mut Painter, b: Bounds<Pixels>) {
        let p = theme::palette();
        g.paint_quad(fill(b, style::c(p.panel_background)));
        self.view.set(b);
        let Some(src) = self.picture.clone() else {
            self.shown.set(None);
            return;
        };
        let s = g.scale_factor();
        let (vw, vh) = (f32::from(b.size.width), f32::from(b.size.height));
        self.fit.set(((vw - 2.0 * m::SPACING) / self.full.width).min((vh - 2.0 * m::SPACING) / self.full.height).clamp(0.001, 1.0));
        self.keep_in();
        let (k, center) = (self.scale(), self.center.get());
        // Its device size and place, on whole device pixels.
        let (dw, dh) = ((self.full.width * k * s).round().max(1.0), (self.full.height * k * s).round().max(1.0));
        let c = b.center();
        let x0 = ((f32::from(c.x) - center.x * k) * s).round() / s;
        let y0 = ((f32::from(c.y) - center.y * k) * s).round() / s;
        let shown = Bounds::new(point(px(x0), px(y0)), size(px(dw / s), px(dh / s)));
        self.shown.set(Some(shown));
        let visible = shown.intersect(&b);
        let value = self.zoomable.then(|| if self.fitted() { format!("{} (fit)", self.percent()) } else { self.percent() }.into());
        // The image name and zoom arrive before its pixels. Keep the
        // image busy until every visible part of this revision is ready.
        let mut busy = false;
        // A small picture (an icon, 16 × 16) floats in the panel with no
        // edge to say where it ends (a white one on the light panel isn't
        // seen at all): a hairline round it, just outside it, covering
        // none of it (Opus's look, 2026-11-28).
        let tiny = f32::from(shown.size.width).max(f32::from(shown.size.height)) <= TINY;
        g.with_content_mask(Some(ContentMask { bounds: b }), |g| {
            // (In the view's clip, as the picture is: panned to its edge,
            // it was drawn outside the view.)
            if tiny {
                let w = style::hairline(g);
                let around = Bounds::from_corners(point(shown.left() - w, shown.top() - w), point(shown.right() + w, shown.bottom() + w));
                style::frame_rect(g, around, style::shade(&p, p.panel_background, 1.3));
            }
            self.paint_checker(visible, s, g);
            let [sw, sh] = src.size();
            // Device pixels a source pixel.
            let d = dw / sw.max(1) as f32;
            let whole = (dw as u32, dh as u32);
            let view_area = vw * vh * s * s;
            if d <= 1.0 + 1e-3 && dw * dh <= 2.0 * view_area.max(1.0) {
                let mut exact = self.exact.borrow_mut();
                if exact.as_ref().is_none_or(|e| e.revision != self.revision || e.size != whole) {
                    busy = true;
                    self.ask(Ask::Exact(whole));
                }
                if let Some(e) = exact.as_mut() {
                    // The last picture's where it was, until this one's.
                    let at = if e.picture_id == self.picture_id { shown } else { e.bounds };
                    e.bounds = at;
                    let _ = g.paint_image(at, Corners::default(), e.image.clone(), 0, false);
                }
                return;
            }
            // Magnified (or minified past what a resampling is made for):
            // the tiles in view, the resampling under them meanwhile.
            // A sharper copy needs new tiles. Keep the fitted copy of
            // this picture underneath until those tiles arrive.
            if let Some(e) = self.exact.borrow().as_ref()
                && e.picture_id == self.picture_id
            {
                let _ = g.paint_image(shown, Corners::default(), e.image.clone(), 0, false);
            }
            let per = f32::from(shown.size.width) / sw as f32;
            let small = sw.max(sh) <= SMALL;
            let (cols, rows) = (sw.div_ceil(TILE), sh.div_ceil(TILE));
            let mut keep = Vec::new();
            let mut tiles = self.tiles.borrow_mut();
            for ty in 0..rows {
                for tx in 0..cols {
                    let (ox, oy) = (tx * TILE, ty * TILE);
                    let (tw, th) = ((sw - ox).min(TILE), (sh - oy).min(TILE));
                    let tb = Bounds::new(point(shown.origin.x + px(ox as f32 * per), shown.origin.y + px(oy as f32 * per)), size(px(tw as f32 * per), px(th as f32 * per)));
                    if tb.intersect(&b).is_empty() {
                        continue;
                    }
                    keep.push((tx, ty));
                    match tiles.get(&(tx, ty)) {
                        Some(t) if small => {
                            let _ = g.paint_image_nearest(tb, t.clone());
                        }
                        Some(t) => {
                            let _ = g.paint_image(tb, Corners::default(), t.clone(), 0, false);
                        }
                        None => {
                            busy = true;
                            self.ask(Ask::Tile((tx, ty)));
                        }
                    }
                }
            }
            // Tiles far out of view go (made again if it comes back).
            if tiles.len() > keep.len() + 16 {
                tiles.retain(|k, _| keep.contains(k));
            }
        });
        agent::record(g, agent::Node { role: "Image", name: Some(self.name.clone()), value, bounds: visible, enabled: true, busy, ..Default::default() });
    }

    /// The light checkerboard under `r` (always light: dark artwork must
    /// show), from a tile made at the scale, a texture pixel to a device
    /// pixel.
    fn paint_checker(&self, r: Bounds<Pixels>, s: f32, g: &mut Painter) {
        if r.is_empty() {
            return;
        }
        let cell = (CHECK * s).round().max(1.0) as u32;
        let mut checker = self.checker.borrow_mut();
        if checker.as_ref().is_none_or(|(c, _)| *c != cell) {
            *checker = Some((cell, checker_tile(cell)));
        }
        let Some((cell, img)) = checker.as_ref() else { return };
        let n = (2 * cell * 16) as f32 / s;
        let r = style::snap(g, r);
        g.with_content_mask(Some(ContentMask { bounds: r }), |g| {
            let mut y = f32::from(r.origin.y);
            while y < f32::from(r.bottom()) {
                let mut x = f32::from(r.origin.x);
                while x < f32::from(r.right()) {
                    let _ = g.paint_image(Bounds::new(point(px(x), px(y)), size(px(n), px(n))), Corners::default(), img.clone(), 0, false);
                    x += n;
                }
                y += n;
            }
        });
    }
}

/// 16 × 16 squares of `cell` device pixels, white and a light grey.
fn checker_tile(cell: u32) -> Arc<RenderImage> {
    let n = 2 * cell * 16;
    let mut bgra = vec![0u8; (n * n * 4) as usize];
    for (i, px) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let (x, y) = (i as u32 % n, i as u32 / n);
        let v = if (x / cell + y / cell).is_multiple_of(2) { 255 } else { 232 };
        *px = [v, v, v, 255];
    }
    Arc::new(RenderImage::new([image::Frame::new(image::RgbaImage::from_raw(n, n, bgra).expect("sized"))]))
}

/// Premultiplied RGBA to straight BGRA (the Interface Kit's images), in place.
fn to_bgra(px: &mut [u8]) {
    for p in px.as_chunks_mut::<4>().0 {
        let a = p[3];
        if a != 0 && a != 255 {
            let k = 255.0 / f32::from(a);
            for c in &mut p[..3] {
                *c = (f32::from(*c) * k).round().min(255.0) as u8;
            }
        }
        p.swap(0, 2);
    }
}

/// `src` resampled to `(w, h)` device pixels, to draw a texel a device
/// pixel (`pictures::resampled`, in its gamut).
pub fn resampled(src: &dyn Rgba, (w, h): (u32, u32)) -> Option<Arc<RenderImage>> {
    let [sw, sh] = src.size();
    let image = crate::pictures::resampled(src.rgba(), (sw as u32, sh as u32), (w, h))?;
    Some(match src.gamut() {
        Gamut::Srgb => image,
        // (Just made: nothing else holds it.)
        gamut => match Arc::try_unwrap(image) {
            Ok(image) => Arc::new(image.with_gamut(gamut)),
            Err(image) => image,
        },
    })
}

/// The tile at `(tx, ty)` (of [`TILE`] source pixels a side) as it is.
fn tile(src: &dyn Rgba, (tx, ty): (usize, usize)) -> Option<Arc<RenderImage>> {
    let [sw, sh] = src.size();
    let (ox, oy) = (tx * TILE, ty * TILE);
    if ox >= sw || oy >= sh {
        return None;
    }
    let (tw, th) = ((sw - ox).min(TILE), (sh - oy).min(TILE));
    let rgba = src.rgba();
    let mut out = Vec::with_capacity(tw * th * 4);
    for y in oy..oy + th {
        let row = (y * sw + ox) * 4;
        out.extend_from_slice(&rgba[row..row + tw * 4]);
    }
    to_bgra(&mut out);
    Some(Arc::new(RenderImage::new([image::Frame::new(image::RgbaImage::from_raw(tw as u32, th as u32, out)?)]).with_gamut(src.gamut())))
}

impl View for ImageView {
    type Message = Msg;

    fn message(&mut self, msg: Msg, cx: &mut Cx<Self>) {
        match msg {
            Msg::Asked => {
                let asks = std::mem::take(&mut *self.asks.borrow_mut());
                for ask in asks {
                    match ask {
                        Ask::Exact(size) => self.want_exact(size, cx),
                        Ask::Tile(at) => self.want_tile(at, cx),
                    }
                }
                return;
            }
            Msg::Exact(key, made) => {
                if let Some(image) = made
                    && self.revision == key.0
                {
                    *self.exact.borrow_mut() = Some(Exact { picture_id: self.picture_id, revision: key.0, size: key.1, image, bounds: Bounds::default() });
                }
                self.making = None;
                if let Some((generation, next)) = self.wanted.take()
                    && generation == self.revision
                {
                    self.want_exact(next, cx);
                }
            }
            Msg::Tile(generation, at, made) => {
                if generation != self.revision {
                    return;
                }
                self.tiles_making.remove(&at);
                if let Some(t) = made {
                    self.tiles.borrow_mut().insert(at, t);
                }
            }
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let cursor = if self.zoomable && !self.still && self.picture.is_some() && self.bigger() {
            if self.drag.is_some() { CursorStyle::ClosedHand } else { CursorStyle::OpenHand }
        } else {
            CursorStyle::Arrow
        };
        // Over each line of its text, the text's pointer (where the lines
        // were last drawn: one frame behind a zoom, as a cursor may be).
        let mut over_text = Vec::new();
        if !self.still
            && let (Some(shown), view) = (self.shown.get(), self.view.get())
        {
            for line in &self.text {
                let r = self.text_box(line.rect(), shown).intersect(&view);
                if !r.is_empty() {
                    over_text.push(div().absolute().left(r.origin.x - view.origin.x).top(r.origin.y - view.origin.y).w(r.size.width).h(r.size.height).cursor(CursorStyle::IBeam));
                }
            }
        }
        div()
            .id("image-view")
            .size_full()
            .relative()
            .cursor(cursor)
            .child(cx.canvas(|v: &ImageView, g, b| v.paint(g, b)).size_full())
            .children(over_text)
            .on_scroll_wheel(cx.listener(|v: &mut Self, e: &ScrollWheelEvent, cx| v.wheel(e, cx)))
            .on_pinch(cx.listener(|v: &mut Self, e: &PinchEvent, cx| v.pinch(e, cx)))
            .on_mouse_down(MouseButton::Left, cx.listener(|v: &mut Self, e: &MouseDownEvent, cx| v.press(e, cx)))
            // (Dragged to pan: only with the button held.)
            .moves_matter_while_pressed()
            .on_mouse_move(cx.listener(|v: &mut Self, e: &MouseMoveEvent, cx| v.moved(e, cx)))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|v: &mut Self, _: &MouseUpEvent, cx| {
                    v.selecting = false;
                    if v.drag.take().is_some() {
                        cx.invalidate();
                    }
                }),
            )
    }
}

#[cfg(all(test, feature = "lint"))]
mod readiness {
    use super::*;

    #[test]
    fn agents_see_a_busy_image_until_the_fitted_pixels_or_zoom_tiles_arrive() {
        use crate::lint::{self, DRAWN_GUARD};
        use std::sync::{Mutex, mpsc};
        struct Delayed {
            started: mpsc::Sender<()>,
            resume: Mutex<Option<mpsc::Receiver<()>>>,
        }
        impl Rgba for Delayed {
            fn size(&self) -> [usize; 2] {
                [16, 16]
            }
            fn rgba(&self) -> &[u8] {
                if let Some(resume) = self.resume.lock().unwrap().take() {
                    self.started.send(()).unwrap();
                    resume.recv_timeout(DRAWN_GUARD).unwrap();
                }
                &[255; 16 * 16 * 4]
            }
        }
        struct Picture(Child<ImageView>);
        impl View for Picture {
            type Message = ();
            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                self.0.element()
            }
        }

        let _lint = lint::Lint::new();
        let window = crate::open_window(crate::WindowOptions::new("Picture", 320., 240.), |cx| Picture(image_view(cx, true)));
        lint::on(&window, |cx| cx.set_headless_scale(1.));
        lint::until_drawn(&window, "unit scale", |_, cx| cx.scale_factor() == 1.);
        for scale in [0.5, 2.] {
            let (started, waiting) = mpsc::channel();
            let (release, resume) = mpsc::channel();
            window.update(move |p, cx| {
                p.0.update(cx, |image, cx| {
                    let picture = Delayed { started, resume: Mutex::new(Some(resume)) };
                    image.set_picture(Arc::new(picture), [16., 16.], cx);
                    image.set_scale(scale, cx);
                })
            });
            waiting.recv_timeout(DRAWN_GUARD).unwrap();
            let busy = lint::drawn(&window, |cx| agent::tree(cx).nodes.into_iter().any(|n| n.role == "Image" && n.busy));
            release.send(()).unwrap();
            assert!(busy, "{scale}× preview was still waiting for pixels");
            lint::until_drawn(&window, "the displayed picture", |_, cx| agent::tree(cx).nodes.into_iter().any(|n| n.role == "Image" && !n.busy));
        }
        window.close();
    }
}

#[cfg(all(test, feature = "lint"))]
#[test]
fn the_controls_and_menu_follow_a_pinch_and_the_next_zoom_command() {
    use crate::lint::{DRAWN_GUARD, Lint, drawn};

    struct Pixel;
    impl Rgba for Pixel {
        fn size(&self) -> [usize; 2] {
            [1, 1]
        }
        fn rgba(&self) -> &[u8] {
            &[255; 4]
        }
    }
    struct Window(Child<ImageView>);
    impl View for Window {
        type Message = ();

        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            self.0.element()
        }
    }

    let _lint = Lint::new();
    let (send, changed) = std::sync::mpsc::channel();
    let window = crate::open_window(crate::WindowOptions::new("Picture", 320.0, 240.0), move |cx| {
        let image = image_view(cx, true);
        image.update(cx, |v, cx| v.set_picture(Arc::new(Pixel), [1., 1.], cx));
        cx.subscribe(&image, move |w: &mut Window, _: &ZoomChanged, cx| {
            let v = w.0.read(cx);
            let menu = v.zoom_menu();
            let action = |name: &str| menu.find_action(name).unwrap();
            let _ = send.send((v.percent(), v.fitted(), v.actual_size(), action("zoom-fit").checked, action("zoom-100").checked, action("zoom-in").enabled, action("zoom-out").enabled));
        });
        Window(image)
    });
    drawn(&window, |_| ());
    let check = |percent: &str, fit, actual, bigger, smaller| {
        assert_eq!(changed.recv_timeout(DRAWN_GUARD).unwrap(), (percent.to_owned(), fit, actual, fit, actual, bigger, smaller));
    };
    window.update(|w, cx| {
        let pinch = PinchEvent { position: point(px(160.), px(120.)), step: 1.5, scale: 1.5, phase: TouchPhase::Moved, modifiers: Default::default() };
        w.0.update(cx, |v, cx| v.pinch(&pinch, cx));
    });
    check("150%", false, false, true, true);
    window.update(|w, cx| {
        w.0.update(cx, |v, cx| {
            v.zoom_command("zoom-out", cx);
        })
    });
    check("100%", false, true, true, true);
    window.update(|w, cx| {
        w.0.update(cx, |v, cx| {
            v.zoom_command("zoom-fit", cx);
        })
    });
    check("100%", true, false, true, true);
    window.update(|w, cx| w.0.update(cx, |v, cx| v.set_scale(MAX_ZOOM, cx)));
    check("1600%", false, false, false, true);
    window.update(|w, cx| w.0.update(cx, |v, cx| v.set_scale(MIN_ZOOM, cx)));
    check("5%", false, false, true, false);
    window.close();
}

#[cfg(all(test, feature = "lint"))]
#[test]
fn replacing_or_clearing_a_picture_reports_that_its_text_is_gone() {
    use crate::lint::{DRAWN_GUARD, Lint, drawn};
    use std::cell::Cell;

    struct TinyPicture;
    impl Rgba for TinyPicture {
        fn size(&self) -> [usize; 2] {
            [1, 1]
        }
        fn rgba(&self) -> &[u8] {
            &[255; 4]
        }
    }
    struct TestPicture(Child<ImageView>);
    impl View for TestPicture {
        type Message = ();

        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            self.0.element()
        }
    }

    let _lint = Lint::new();
    let window = crate::open_window(crate::WindowOptions::new("Picture", 320., 240.), |cx| TestPicture(image_view(cx, true)));
    drawn(&window, |_| ());
    let (done, read) = std::sync::mpsc::channel();
    window.update(move |window, cx| {
        window.0.update(cx, |view, cx| {
            let changes = Rc::new(Cell::new(0));
            let counted = changes.clone();
            view.on_text_change(move |_| counted.set(counted.get() + 1));
            view.set_picture(Arc::new(TinyPicture), [1., 1.], cx);
            let empty = changes.get();
            let text = || vec![TextLine { chars: vec![('A', [0., 0., 1., 1.])] }];
            view.set_text(text(), [1., 1.], cx);
            view.select_all_text(cx);
            let before = changes.get();
            view.sharpen(Arc::new(TinyPicture), cx);
            let sharpened = (view.selected_text(), changes.get() - before);
            view.set_picture(Arc::new(TinyPicture), [2., 1.], cx);
            let replaced = (view.has_text(), view.has_text_selection(), changes.get() - before);
            view.clear(cx);
            let empty_again = changes.get() - before;
            view.set_picture(Arc::new(TinyPicture), [1., 1.], cx);
            view.set_text(text(), [1., 1.], cx);
            view.select_all_text(cx);
            let before_clear = changes.get();
            view.clear(cx);
            let cleared = (view.has_text(), view.has_text_selection(), changes.get() - before_clear);
            done.send((empty, sharpened, replaced, empty_again, cleared)).unwrap();
        });
    });
    let (empty, sharpened, replaced, empty_again, cleared) = read.recv_timeout(DRAWN_GUARD).unwrap();
    window.close();
    assert_eq!(empty, 0);
    assert_eq!(sharpened, ("A".into(), 0));
    assert_eq!(replaced, (false, false, 1));
    assert_eq!(empty_again, 1);
    assert_eq!(cleared, (false, false, 1));
}

/// How long each filter takes to resample a screen (`cargo test -p
/// olo-kit resample_timing -- --ignored --nocapture`): why a picture
/// made bigger takes Catmull-Rom, not Lanczos (3 ms against 9 for a
/// 1024 × 640 screen to 1421 × 888).
#[cfg(test)]
mod resample_timing {
    #[test]
    #[ignore]
    fn filters() {
        use fast_image_resize::{
            FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer,
            images::{Image, ImageRef},
        };
        let (sw, sh) = (1024u32, 640u32);
        let src: Vec<u8> = (0..sw * sh * 4).map(|i| (i * 7 % 251) as u8).collect();
        for (to_w, to_h) in [(1421u32, 888u32), (710, 444)] {
            for f in [FilterType::Lanczos3, FilterType::CatmullRom, FilterType::Bilinear] {
                let from = ImageRef::new(sw, sh, &src, PixelType::U8x4).unwrap();
                let mut to = Image::new(to_w, to_h, PixelType::U8x4);
                let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(f)).use_alpha(false);
                let mut r = Resizer::new();
                let t = std::time::Instant::now();
                for _ in 0..10 {
                    r.resize(&from, &mut to, &options).unwrap();
                }
                eprintln!("{to_w}x{to_h} {f:?}: {:.2} ms", t.elapsed().as_secs_f64() * 100.0);
            }
        }
    }
}
