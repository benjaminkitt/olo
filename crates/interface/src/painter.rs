//! Painting: what a view draws with.
//!
//! BeOS's `BView::Draw` drew straight to the screen each time app_server
//! asked. Here a view draws into a [`Painter`] only when what it shows
//! changed, and what it drew is kept (its display list): the window is
//! put together from those, and one that only moved (scrolled, or pushed
//! along by its neighbours) isn't drawn again at all.
//!
//! Everything is placed in the window's own coordinates, in points, and
//! lands on device pixels as Olo's GPUI put it there (the paint functions
//! are its own, from `Window`).

use std::{borrow::Cow, fmt::Debug, sync::Arc};

use anyhow::Result;
use rustc_hash::FxHashMap;

use crate::refineable::Refineable as _;
use crate::{
    AtlasTile, Background, BorderStyle, Bounds, BoxShadow, Corners, DevicePixels, Edges, FontId, GlyphId, Hsla, IsZero as _, MonochromeSprite, Path, Pixels, PlatformAtlas, Point, PolychromeSprite,
    Quad, RenderGlyphParams, RenderImage, RenderImageParams, RenderSvgParams, SUBPIXEL_VARIANTS_X, SUBPIXEL_VARIANTS_Y, ScaledPixels, Scene, Sector, Segment, Shadow, SharedString, StrikethroughStyle,
    SvgRenderer, TextRendering, TextStyle, TextStyleRefinement, TransformationMatrix, Underline, UnderlineStyle, WindowTextSystem, point, px, size, transparent_black,
};

/// How much larger than its size on screen an SVG is rasterized, so its
/// edges stay smooth where it lands between pixels.
pub(crate) const SMOOTH_SVG_SCALE_FACTOR: f32 = 2.;

/// rendered. Currently, only rectangular content masks are supported, but we give the mask its own type
/// to leave room to support more complex shapes in the future.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct ContentMask<P: Clone + Debug + Default + PartialEq> {
    /// The bounds
    pub bounds: Bounds<P>,
}

impl ContentMask<Pixels> {
    /// Scale the content mask's pixel units by the given scaling factor.
    pub fn scale(&self, factor: f32) -> ContentMask<ScaledPixels> {
        if self == &Self::everything() {
            return ContentMask::everything();
        }
        ContentMask { bounds: self.bounds.scale(factor) }
    }

    /// Intersect the content mask with the given content mask.
    pub fn intersect(&self, other: &Self) -> Self {
        Self { bounds: intersect_clips(&self.bounds, &other.bounds) }
    }
}

/// Two masks in the same layer, before it scrolls. Measure the remaining
/// lengths from their common origin. Forming the far edges in f32 can
/// round off a column that should appear when the layer moves.
pub(crate) fn intersect_clips<U>(a: &Bounds<U>, b: &Bounds<U>) -> Bounds<U>
where
    U: Copy + Debug + Default + PartialOrd + From<f32> + Into<f64>,
{
    let origin = a.origin.max(&b.origin);
    let rest = |start: U, length: U, cut: U| {
        if cut == start { length } else { U::from((length.into() - (cut.into() - start.into())) as f32) }
    };
    let remaining = |b: &Bounds<U>| size(rest(b.origin.x, b.size.width, origin.x), rest(b.origin.y, b.size.height, origin.y));
    Bounds { origin, size: remaining(a).min(&remaining(b)) }
}

impl<U: Copy + Debug + Default + PartialEq + From<f32>> ContentMask<U> {
    /// No clip at all: what a view's own drawing starts with (what holds
    /// it clips it when the window is put together).
    pub(crate) fn everything() -> Self {
        // A recording can be anywhere along a scroll. This marker spans
        // every finite position. Its near edge is finite so adding the
        // size gives a defined far edge. Never scale or move the marker.
        let start = U::from(f32::MIN);
        let length = U::from(f32::INFINITY);
        ContentMask { bounds: Bounds::new(point(start, start), size(length, length)) }
    }
}

/// A glyph found in the atlas this pass: where its picture sits by its
/// origin, and its tile.
type FoundGlyph = Option<(Bounds<DevicePixels>, AtlasTile)>;

/// What a window keeps to paint with, on its looper's thread.
pub(crate) struct Gfx {
    pub(crate) scale_factor: f32,
    pub(crate) rem_size: Pixels,
    pub(crate) text_rendering: TextRendering,
    pub(crate) text_system: Arc<WindowTextSystem>,
    pub(crate) sprite_atlas: Arc<dyn PlatformAtlas>,
    pub(crate) svg_renderer: SvgRenderer,
    /// Glyphs looked up since the scale or text rendering last changed
    /// (font, glyph, size, subpixel place).
    pub(crate) glyph_memo: FxHashMap<(u32, u32, u32, u8, u8), FoundGlyph>,
    pub(crate) outlines: crate::outline::Outlines,
    pub(crate) text_style: TextStyle,
    /// Something of the kit's that drawing fills in while it's there
    /// (what a layout review is told of each thing drawn).
    pub(crate) ext: Option<Box<dyn std::any::Any>>,
}

/// What a view left for others as it drew, kept with its display list.
#[derive(Default)]
pub(crate) struct Notes {
    /// What was painted waits for something (a picture still loading):
    /// it's drawn again when that comes.
    pub(crate) unfinished: bool,
    /// The drawing looked at what can be seen of it: it's drawn again
    /// when that changes.
    pub(crate) by_visible: bool,
    /// Device pixels used by a drawing that asked for its left padding.
    pub(crate) left_padding: Option<f32>,
    /// What could be seen of it then.
    pub(crate) visible: Bounds<Pixels>,
    pub(crate) agent: Vec<crate::agent::Node>,
    pub(crate) cursors: Vec<(Bounds<Pixels>, crate::CursorStyle)>,
    /// Where the pointer coming or going matters
    /// ([`Painter::note_pointer_edge`]).
    pub(crate) edges: Vec<Bounds<Pixels>>,
    /// Texts that don't show in full (cut short to fit, or cut by what
    /// they're in): each whole, and where what shows of it is; or
    /// (true) that are cut only if what holds the drawing cuts them at a
    /// side, where they are.
    pub(crate) cuts: Vec<(Bounds<Pixels>, SharedString, bool)>,
    /// It moves with time: drawn again within this many seconds
    /// (`Painter::paint_again_within`; taken by the window's clock as
    /// the drawing is kept).
    pub(crate) again: Option<f64>,
    /// Pictures of another program's, shown by the compositor itself
    /// (`Painter::place_external`): which, and where.
    pub(crate) externals: Vec<crate::ExternalPlacement>,
    /// It scrolls what it draws itself ([`Painter::note_scroll`]): where
    /// that was as it drew.
    pub(crate) scrolled: Option<[f32; 4]>,
}

impl Notes {
    pub(crate) fn is_empty(&self) -> bool {
        !self.unfinished
            && !self.by_visible
            && self.left_padding.is_none()
            && self.agent.is_empty()
            && self.cursors.is_empty()
            && self.edges.is_empty()
            && self.cuts.is_empty()
            && self.externals.is_empty()
            && self.scrolled.is_none()
    }
}

/// An element's own state, of the type asked for (made if it isn't
/// there, or is another's).
pub(crate) fn node_state<T: Default + 'static>(slot: &mut Option<Box<dyn std::any::Any>>) -> &mut T {
    if !slot.as_ref().is_some_and(|s| s.is::<T>()) {
        *slot = Some(Box::new(T::default()));
    }
    slot.as_mut().and_then(|s| s.downcast_mut::<T>()).expect("made above")
}

/// What a view draws with: its drawing is recorded and kept until the
/// view changes.
pub struct Painter<'a> {
    pub(crate) gfx: &'a mut Gfx,
    pub(crate) scene: &'a mut Scene,
    pub(crate) notes: &'a mut Notes,
    pub(crate) layout: Option<(&'a crate::layout::Layout<crate::tree::NodeId>, crate::layout::LayoutId)>,
    content_mask_stack: Vec<ContentMask<Pixels>>,
    text_style_stack: Vec<TextStyleRefinement>,
    element_opacity: f32,
    display_p3: bool,
    /// What can be seen of the view being painted (in the window).
    visible: Bounds<Pixels>,
    /// What the element being painted keeps (`node_state`).
    state: &'a mut Option<Box<dyn std::any::Any>>,
    /// How far what's painted shows from where it's laid out
    /// ([`Painter::scrolled_by`]).
    pub(crate) shift: Point<Pixels>,
    /// The moment what moves with time is drawn at ([`Painter::moment`]).
    pub(crate) moment: std::time::Duration,
    /// While a review draws ([`Painter::lineage`]): the element being
    /// painted and each holding it, innermost first. Empty otherwise.
    pub(crate) lineage: Vec<u64>,
}

/// Which of a glyph's sub-pixel drawings goes at `origin` (device
/// pixels): how far into its pixel it starts, in quarters across. Left
/// of or above the window too (`fract` of a negative is negative, and
/// every glyph there was the first variant: a line first drawn at a
/// negative place, a panel centred in a window not yet given its size,
/// kept those when it was moved into view).
fn subpixel_variant(origin: Point<ScaledPixels>) -> Point<u8> {
    let within = |v: f32, variants: u8| (((v - v.floor()) * variants as f32).floor() as u8).min(variants - 1);
    Point { x: within(origin.x.0, SUBPIXEL_VARIANTS_X), y: within(origin.y.0, SUBPIXEL_VARIANTS_Y) }
}

/// Olo: whether sums of numbers like `v` are exact: whole numbers of
/// device pixels, small enough that a line's glyph from its corner, the
/// corner and the glyph's size added in any order come to the same (an
/// f32 holds every whole number to 2^24; each of these is at most 2^22).
/// Every glyph on a screen is: its sprite lies at whole device pixels
/// (`Painter::glyph_sprite`).
fn adds_exactly(v: f32) -> bool {
    v.abs() <= 4_194_304.0 && v.fract() == 0.0
}

/// Where a glyph goes in device pixels, to the nearest 64th (the grain
/// [`Painter::paint_glyph_run`] keys on). A place in points adds up a
/// node's offsets from all that holds it, so at 1.25× a glyph meant to
/// start a quarter into a pixel is as likely to come out 126.24999 as
/// 126.25: a sub-pixel drawing and a whole pixel apart. Drawn afresh in
/// one place and moved there in another (a kept drawing, a run painted
/// from what it found), the same text came out a quarter pixel apart.
fn glyph_at(origin: Point<Pixels>, scale_factor: f32) -> Point<ScaledPixels> {
    let snap = |v: f32| ScaledPixels((v * scale_factor * 64.0).round() / 64.0);
    Point { x: snap(origin.x.0), y: snap(origin.y.0) }
}

impl<'a> Painter<'a> {
    pub(crate) fn new(
        gfx: &'a mut Gfx,
        scene: &'a mut Scene,
        notes: &'a mut Notes,
        state: &'a mut Option<Box<dyn std::any::Any>>,
        visible: Bounds<Pixels>,
        opacity: f32,
        text_style: Vec<TextStyleRefinement>,
    ) -> Self {
        Painter {
            gfx,
            scene,
            notes,
            layout: None,
            content_mask_stack: Vec::new(),
            text_style_stack: text_style,
            element_opacity: opacity,
            display_p3: false,
            visible,
            state,
            shift: Point::default(),
            moment: std::time::Duration::ZERO,
            lineage: Vec::new(),
        }
    }

    /// What the element being painted keeps from one drawing to the
    /// next and between its handlers (`WindowCx::node_state`): what a
    /// control is in the middle of (a scroll bar's held arrow, a
    /// slider's drag). Made the first time it's asked for; one type an
    /// element.
    pub fn node_state<T: Default + 'static>(&mut self) -> &mut T {
        node_state(self.state)
    }

    /// Device pixels to a point on the window's display.
    pub fn scale_factor(&self) -> f32 {
        self.gfx.scale_factor
    }

    /// The canvas's left padding in points, rounded as layout placed it.
    /// Use this to line up a painted label with a child in another row.
    /// A change in the rounded inset redraws the canvas even if its
    /// outer edges stay on the same pixels.
    pub fn left_padding(&mut self) -> Pixels {
        let Some((layout, id)) = self.layout else { return px(0.) };
        let inset = layout.left_padding(id);
        self.notes.left_padding = Some(inset);
        px(inset / self.scale_factor())
    }

    /// The size of a rem, in points.
    pub fn rem_size(&self) -> Pixels {
        self.gfx.rem_size
    }

    /// How text is drawn for the display the window is on.
    pub fn text_rendering(&self) -> TextRendering {
        self.gfx.text_rendering
    }

    /// The text system, for shaping and measuring.
    pub fn text_system(&self) -> &Arc<WindowTextSystem> {
        &self.gfx.text_system
    }

    /// The text style in force: the window's, as refined by what holds
    /// what's being painted.
    pub fn text_style(&self) -> TextStyle {
        let mut style = self.gfx.text_style.clone();
        for refinement in &self.text_style_stack {
            style.refine(refinement);
        }
        style
    }

    /// The line height of the text style in force.
    pub fn line_height(&self) -> Pixels {
        self.text_style().line_height_in_pixels(self.rem_size())
    }

    /// Paints with `style` refining the text style.
    pub fn with_text_style<R>(&mut self, style: Option<TextStyleRefinement>, f: impl FnOnce(&mut Self) -> R) -> R {
        if let Some(style) = style {
            self.text_style_stack.push(style);
            let result = f(self);
            self.text_style_stack.pop();
            result
        } else {
            f(self)
        }
    }

    /// The clip in force: what `with_content_mask` set, or none.
    pub fn content_mask(&self) -> ContentMask<Pixels> {
        self.content_mask_stack.last().cloned().unwrap_or_else(ContentMask::everything)
    }

    /// Paints clipped to `mask` (and to any clip already in force).
    pub fn with_content_mask<R>(&mut self, mask: Option<ContentMask<Pixels>>, f: impl FnOnce(&mut Self) -> R) -> R {
        if let Some(mask) = mask {
            let mask = match self.content_mask_stack.last() {
                Some(parent) => mask.intersect(parent),
                None => mask,
            };
            self.content_mask_stack.push(mask);
            let result = f(self);
            self.content_mask_stack.pop();
            result
        } else {
            f(self)
        }
    }

    /// What can be seen of the view being painted, in the window's
    /// coordinates: for a view that draws only what shows (a long text's
    /// lines in view). Asking makes the view drawn again whenever that
    /// changes, so ask only to draw less. (In a scroll view it is the
    /// band kept painted round what shows, more than the view: where
    /// it's scrolled to is its handle's offset.)
    pub fn visible_bounds(&mut self) -> Bounds<Pixels> {
        self.notes.by_visible = true;
        self.visible.intersect(&self.content_mask().bounds)
    }

    /// Read the colors of quads, paths, glyphs, text decorations and monochrome
    /// masks as Display P3 inside this call. Pass false to draw in sRGB again.
    /// The renderer converts to the actual surface, including sRGB fallbacks.
    /// Images and emoji keep their own color spaces. Shadows, sectors and
    /// segments keep the desktop's sRGB colors.
    pub fn with_display_p3<R>(&mut self, display_p3: bool, f: impl FnOnce(&mut Self) -> R) -> R {
        let previous = std::mem::replace(&mut self.display_p3, display_p3);
        let result = f(self);
        self.display_p3 = previous;
        result
    }

    fn mask_flags(&self) -> u32 {
        u32::from(self.display_p3) << 1
    }

    /// The opacity in force (what holds the view may be faded).
    pub fn element_opacity(&self) -> f32 {
        self.element_opacity
    }

    /// Paints faded to `opacity` (times any already in force).
    pub fn with_element_opacity<R>(&mut self, opacity: Option<f32>, f: impl FnOnce(&mut Self) -> R) -> R {
        let Some(opacity) = opacity else { return f(self) };
        let previous = self.element_opacity;
        self.element_opacity = previous * opacity;
        let result = f(self);
        self.element_opacity = previous;
        result
    }

    /// Something was left out of the drawing, wholly outside the clip.
    pub(crate) fn note_culled(&mut self) {
        self.scene.culled += 1;
    }

    /// Says what's being drawn is, for agents (a part of a drawing that
    /// stands for something: a key of a drawn keypad, a row of a drawn
    /// list). Kept with the drawing.
    pub fn agent(&mut self, mut node: crate::agent::Node) {
        // (Its own clip, if the drawing has one: what the window clips
        // of it is worked out when it's asked for, from where things
        // are then.)
        if node.clip.is_none() {
            node.clip = self.content_mask_stack.last().map(|mask| mask.bounds);
        }
        self.notes.agent.push(node);
    }

    /// `full` was drawn cut short in `bounds`: its whole is what agents
    /// read, and what a tip shows when the pointer rests on it.
    pub fn note_cut(&mut self, full: SharedString, bounds: Bounds<Pixels>) {
        let shown = bounds.intersect(&self.content_mask().bounds);
        if shown.size.width > px(0.0) && shown.size.height > px(0.0) && !full.trim().is_empty() {
            self.notes.cuts.push((shown, full, false));
        }
    }

    /// `full` was drawn whole in `bounds`: if what holds the drawing
    /// cuts it at a side (now, or as things are laid out later), its
    /// whole is what a tip shows and agents read. (A row scrolled half
    /// out of view, top or bottom, isn't cut.)
    pub fn note_if_cut(&mut self, full: SharedString, bounds: Bounds<Pixels>) {
        if full.trim().is_empty() {
            return;
        }
        // Cut by the drawing's own clip: so whatever holds it.
        let mask = self.content_mask().bounds;
        if bounds.left() < mask.left() - px(1.0) || bounds.right() > mask.right() + px(1.0) {
            if bounds.top() < mask.bottom() && bounds.bottom() > mask.top() {
                self.note_cut(full, bounds);
            }
            return;
        }
        self.notes.cuts.push((bounds, full, true));
    }

    /// What clips what's being painted now: what can be seen of the
    /// view, within any clip of its own. (Unlike
    /// [`Self::visible_bounds`], asking doesn't make the view drawn again
    /// when it changes: for notes on a drawing, not for what to draw.)
    pub fn clip(&self) -> Bounds<Pixels> {
        self.visible.intersect(&self.content_mask().bounds)
    }

    /// How far what's painted shows from where it's laid out and
    /// painted: by everything round it that scrolls. (Known while
    /// something is there to fill in, [`Self::ext`]: a review places what
    /// was drawn where it shows.)
    pub fn scrolled_by(&self) -> Point<Pixels> {
        self.shift
    }

    /// While a review draws ([`Self::ext`]): the element being painted
    /// and each holding it in the window's tree, innermost first, each as
    /// a number that names it for the drawing. What a review knows of
    /// what holds what, as each element is painted on its own: a box drawn
    /// beside what it holds (a tab view's pane, a BBox's frame) holds
    /// whatever its holder does, wherever that is laid out. Empty when no
    /// review draws.
    pub fn lineage(&self) -> &[u64] {
        &self.lineage
    }

    /// What the kit put with the window for drawings to fill in
    /// (`WindowCx::set_paint_ext`), if it's there and of this type.
    pub fn ext<T: 'static>(&mut self) -> Option<&mut T> {
        self.gfx.ext.as_mut()?.downcast_mut()
    }

    /// Whether anything is there to fill in ([`Self::ext`]).
    pub fn has_ext(&self) -> bool {
        self.gfx.ext.is_some()
    }

    /// Paints with `f`, none of whose text is noted as cut short: text
    /// that's a picture, not something to read whole in a tip (a screen
    /// saver's words running off the screen's edge).
    pub fn without_cut_notes<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let before = self.notes.cuts.len();
        let result = f(self);
        self.notes.cuts.truncate(before);
        result
    }

    /// What was painted waits for something still coming (a picture
    /// being decoded): the view is drawn again when it has.
    pub fn paint_unfinished(&mut self) {
        self.notes.unfinished = true;
    }

    /// What's being painted moves with time (a graph scrolling, a
    /// clock's hand): it's drawn again, alone, within `seconds` (how
    /// long until it would look different: a graph's samples a device
    /// pixel along). The window has one clock for all that ask: it
    /// ticks at the finest step asked, and each tick draws them all, so
    /// they move together in one frame. Each drawing asks for the next;
    /// what stops asking stops, and nothing runs while the window isn't
    /// shown (the clock waits for the frame its drawings went in).
    pub fn paint_again_within(&mut self, seconds: f64) {
        if seconds.is_finite() {
            self.notes.again = Some(self.notes.again.map_or(seconds, |s| s.min(seconds)).max(0.0));
        }
    }

    /// The moment what moves with time is drawn at: when the window's
    /// clock last ticked ([`Painter::paint_again_within`]), counted from
    /// when the program's first window opened; not now. Everything a
    /// tick draws is drawn at one moment (two working agents' rings at
    /// one place in their turn). Drawn again between ticks (its row's
    /// words changed), it's the picture already shown, so no frame. In
    /// a window not shown, whose clock is still, it stays as it was.
    /// (Drawn by the time now, a working agent's ring made a frame each
    /// time its row was drawn again for its words, four times a second
    /// as well as its own ten, and a minimized window drew once a
    /// second.)
    pub fn moment(&self) -> std::time::Duration {
        self.moment
    }

    /// A picture of another program's (`WindowCx::set_external_buffer`,
    /// by `key`: an Agent Screen's frames) shows at `bounds`, put there
    /// by the compositor itself and never copied: over everything this
    /// window draws. One not placed as its drawing is made again is
    /// hidden. It shows at whole logical pixels (a subsurface can't be
    /// placed finer): draw round it at [`Self::external_bounds`].
    pub fn place_external(&mut self, key: u64, bounds: Bounds<Pixels>) {
        self.place_external_with_opacity(key, bounds, 1.0);
    }

    /// Place a picture as in [`Self::place_external`]. The compositor applies
    /// `opacity` from 0 to 1 without copying the picture. Paint black under it
    /// to dim it. Older compositors can draw a translucent black layer instead,
    /// or leave the picture at full opacity if they support neither protocol.
    pub fn place_external_with_opacity(&mut self, key: u64, bounds: Bounds<Pixels>, opacity: f32) {
        let opacity = if opacity.is_finite() { opacity.clamp(0.0, 1.0) } else { 1.0 };
        let opacity = (f64::from(opacity) * f64::from(u32::MAX)).round() as u32;
        self.notes.externals.push(crate::ExternalPlacement { key, bounds, opacity });
    }

    /// What's being drawn scrolls itself (a text editor, a terminal's
    /// scrollback: its view moves what it draws, not a scroller the
    /// display thread keeps), and is here: how far it's scrolled across
    /// and down, and the furthest it goes each way (points; past either
    /// end, pulled past its edge). It goes in the marks of the frames
    /// that show this drawing, with the window's scrollers' places, so
    /// how evenly it scrolls can be measured (`tools/dev/scroll-check`,
    /// the benchmark). Costs nothing when nobody asks.
    pub fn note_scroll(&mut self, at: [f32; 4]) {
        self.notes.scrolled = Some(at);
    }

    /// Where a picture placed at `bounds` shows, to the device pixel:
    /// its corners at whole logical pixels, then at the device pixels
    /// the compositor rounds them to.
    pub fn external_bounds(&self, bounds: Bounds<Pixels>) -> Bounds<Pixels> {
        let s = self.scale_factor();
        let (x, y) = (f32::from(bounds.origin.x).round(), f32::from(bounds.origin.y).round());
        let (w, h) = (f32::from(bounds.size.width).round().max(1.0), f32::from(bounds.size.height).round().max(1.0));
        let dev = |v: f32| (v * s).round() / s;
        Bounds::from_corners(crate::point(crate::px(dev(x)), crate::px(dev(y))), crate::point(crate::px(dev(x + w)), crate::px(dev(y + h))))
    }

    /// The pointer's shape while it's over `bounds`.
    pub fn set_cursor_style(&mut self, style: crate::CursorStyle, bounds: Bounds<Pixels>) {
        self.notes.cursors.push((bounds, style));
    }

    /// The pointer coming over `bounds` or leaving it matters to what
    /// follows it (a window listener, `on_drag_move`: a scroll bar shown
    /// as the pointer comes near the edge): the moves across its edge
    /// are sent to the window. (Moves with no button held reach a
    /// window's looper only where something notes they matter.)
    pub fn note_pointer_edge(&mut self, bounds: Bounds<Pixels>) {
        self.notes.edges.push(bounds);
    }

    /// Creates a new painting layer for the specified bounds. A "layer" is a batch
    /// of geometry that are non-overlapping and have the same draw order. This is typically used
    /// for performance reasons.
    pub fn paint_layer<R>(&mut self, bounds: Bounds<Pixels>, f: impl FnOnce(&mut Self) -> R) -> R {
        let scale_factor = self.scale_factor();
        let content_mask = self.content_mask();
        let clipped_bounds = bounds.intersect(&content_mask.bounds);
        if !clipped_bounds.is_empty() {
            self.scene.push_layer(clipped_bounds.scale(scale_factor));
        }

        let result = f(self);

        if !clipped_bounds.is_empty() {
            self.scene.pop_layer();
        }

        result
    }

    /// Paint one or more drop shadows .
    pub fn paint_shadows(&mut self, bounds: Bounds<Pixels>, corner_radii: Corners<Pixels>, shadows: &[BoxShadow]) {
        let scale_factor = self.scale_factor();
        let content_mask = self.content_mask();
        let opacity = self.element_opacity();
        for shadow in shadows {
            let shadow_bounds = (bounds + shadow.offset).dilate(shadow.spread_radius);
            self.scene.insert_primitive(Shadow {
                order: 0,
                blur_radius: shadow.blur_radius.scale(scale_factor),
                bounds: shadow_bounds.scale(scale_factor),
                content_mask: content_mask.scale(scale_factor),
                corner_radii: corner_radii.scale(scale_factor),
                color: shadow.color.opacity(opacity),
            });
        }
    }

    /// Paint one or more quads .
    /// Quads are colored rectangular regions with an optional background, border, and corner radius.
    /// see [`fill`], [`outline`], and [`quad`] to construct this type.
    ///
    /// Note that the `quad.corner_radii` are allowed to exceed the bounds, creating sharp corners
    /// where the circular arcs meet. This will not display well when combined with dashed borders.
    /// Use `Corners::clamp_radii_for_quad_size` if the radii should fit within the bounds.
    pub fn paint_quad(&mut self, quad: PaintQuad) {
        let scale_factor = self.scale_factor();
        let content_mask = self.content_mask();
        let opacity = self.element_opacity();
        self.scene.insert_primitive(Quad {
            order: 0,
            bounds: quad.bounds.scale(scale_factor),
            content_mask: content_mask.scale(scale_factor),
            background: quad.background.opacity(opacity).paint_source(self.display_p3),
            border_color: quad.border_color.opacity(opacity),
            corner_radii: quad.corner_radii.scale(scale_factor),
            border_widths: quad.border_widths.scale(scale_factor),
            border_style: quad.border_style,
        });
    }

    /// Paint the given `Path` .
    pub fn paint_path(&mut self, mut path: Path<Pixels>, color: impl Into<Background>) {
        let scale_factor = self.scale_factor();
        let content_mask = self.content_mask();
        let opacity = self.element_opacity();
        let color: Background = color.into();
        // Olo: a small one in a plain colour, with exact coverage.
        let outline = path.outline.take();
        if let Some(outline) = &outline
            && color.tag == crate::BackgroundTag::Solid
            && let Some(placed) = crate::outline::place(outline, path.bounds.bounds(), scale_factor)
            && let Ok(Some(tile)) = self.gfx.outlines.tile(self.gfx.sprite_atlas.as_ref(), &placed.key)
        {
            self.scene.insert_primitive(MonochromeSprite {
                order: 0,
                coverage: self.mask_flags() | 1,
                bounds: placed.bounds,
                content_mask: content_mask.scale(scale_factor),
                color: color.solid.opacity(opacity),
                tile,
                transformation: TransformationMatrix::unit(),
            });
            return;
        }
        // Drawn by its triangles after all: a polygon built without
        // them has them made now (`PathBuilder::build`).
        if let Some(outline) = outline.filter(|o| o.unmade.is_some()) {
            let Some(made) = crate::PathBuilder::made(&outline) else { return };
            path = made;
        }
        path.content_mask = content_mask;
        path.color = color.opacity(opacity).paint_source(self.display_p3);
        self.scene.insert_primitive(path.scale(scale_factor));
    }

    /// paints a straight line from `from` to `to`, `width` wide, its
    /// ends square (`round`: rounded) and its edges antialiased by each
    /// pixel's distance to it, drawn on the GPU (graphs, screen savers,
    /// strokes): where a path would be tessellated, one instance.
    pub fn paint_segment(&mut self, from: Point<Pixels>, to: Point<Pixels>, width: Pixels, round: bool, color: Hsla) {
        let scale = self.scale_factor();
        let (a, b) = (from.scale(scale), to.scale(scale));
        let half = width.scale(scale) / 2.0;
        let reach = half + ScaledPixels(1.0) + if round { half } else { ScaledPixels(0.0) };
        let min = point(a.x.min(b.x) - reach, a.y.min(b.y) - reach);
        let max = point(a.x.max(b.x) + reach, a.y.max(b.y) + reach);
        let opacity = self.element_opacity();
        let content_mask = self.content_mask().scale(scale);
        self.scene.insert_primitive(Segment {
            order: 0,
            round: round as u32,
            bounds: Bounds::from_corners(min, max),
            content_mask,
            color: color.opacity(opacity),
            from: a,
            to: b,
            half_width: half,
            bottom: ScaledPixels(0.0),
        });
    }

    /// paints straight lines, each piece `width` wide, their ends
    /// square (`round`: rounded, so the pieces of a polyline join), in
    /// one colour: [`Window::paint_segment`] for many, the clip, opacity
    /// and scale looked up once (a curve of a thousand pieces).
    pub fn paint_segments(&mut self, pieces: &[(Point<Pixels>, Point<Pixels>)], width: Pixels, round: bool, color: Hsla) {
        let scale = self.scale_factor();
        let half = width.scale(scale) / 2.0;
        let reach = half + ScaledPixels(1.0) + if round { half } else { ScaledPixels(0.0) };
        let color = color.opacity(self.element_opacity());
        let content_mask = self.content_mask().scale(scale);
        // (Each written into the scene as it's made: no list of them.)
        let segments = pieces.iter().map(|(from, to)| {
            let (a, b) = (from.scale(scale), to.scale(scale));
            Segment {
                order: 0,
                round: round as u32,
                bounds: Bounds::from_corners(point(a.x.min(b.x) - reach, a.y.min(b.y) - reach), point(a.x.max(b.x) + reach, a.y.max(b.y) + reach)),
                content_mask: content_mask.clone(),
                color,
                from: a,
                to: b,
                half_width: half,
                bottom: ScaledPixels(0.0),
            }
        });
        self.scene.insert_segments(segments);
    }

    /// paints what's under the line from `from` to `to` (left to
    /// right), down to `bottom`: a graph's fill, a column of it a
    /// segment. Drawn on the GPU in one instance, its slanted top
    /// antialiased by each pixel's distance to the line, and its sides
    /// taking the pixels whose middles they hold, so areas side by side
    /// share each pixel once (no seam, nothing drawn twice) — where a path
    /// would be tessellated, or filled multisampled through textures as
    /// large as the window.
    pub fn paint_area(&mut self, from: Point<Pixels>, to: Point<Pixels>, bottom: Pixels, color: Hsla) {
        let scale = self.scale_factor();
        let (a, b, bottom) = (from.scale(scale), to.scale(scale), bottom.scale(scale));
        if b.x <= a.x {
            return;
        }
        let top = a.y.min(b.y) - ScaledPixels(1.0);
        let opacity = self.element_opacity();
        let content_mask = self.content_mask().scale(scale);
        self.scene.insert_primitive(Segment {
            order: 0,
            round: 2,
            bounds: Bounds::from_corners(point(a.x, top), point(b.x, bottom.max(top))),
            content_mask,
            color: color.opacity(opacity),
            from: a,
            to: b,
            half_width: ScaledPixels(0.0),
            bottom,
        });
    }

    /// paints a slice of a ring around `center`, from radius `inner`
    /// to `outer` and from `start` radians clockwise from 12 o'clock
    /// `sweep` radians round (a whole turn or more: the whole ring; inner
    /// 0: a pie's slice, or a disc), its edges antialiased by each pixel's
    /// distance to them, drawn on the GPU: one instance, where a path
    /// would be tessellated or rasterised (ring charts, gauges, dials,
    /// round marks, a circle's outline as a ring a line wide).
    pub fn paint_sector(&mut self, center: Point<Pixels>, inner: Pixels, outer: Pixels, start: f32, sweep: f32, color: Hsla) {
        if !(sweep > 0.0) || !(outer > inner) {
            return;
        }
        let scale = self.scale_factor();
        let c = center.scale(scale);
        let (r0, r1) = (inner.scale(scale).max(ScaledPixels(0.0)), outer.scale(scale));
        // What it covers: its corners (the middle, with no hole), and the
        // ring's extremes at the quarter turns it passes, a pixel more for
        // the edges.
        let tau = std::f32::consts::TAU;
        let at = |r: ScaledPixels, a: f32| point(c.x + r * a.sin(), c.y - r * a.cos());
        let (mut min, mut max) = (point(ScaledPixels(f32::MAX), ScaledPixels(f32::MAX)), point(ScaledPixels(f32::MIN), ScaledPixels(f32::MIN)));
        let mut take = |p: Point<ScaledPixels>| {
            min = point(min.x.min(p.x), min.y.min(p.y));
            max = point(max.x.max(p.x), max.y.max(p.y));
        };
        if sweep >= tau {
            take(point(c.x - r1, c.y - r1));
            take(point(c.x + r1, c.y + r1));
        } else {
            let end = start + sweep;
            for a in [start, end] {
                take(at(r0, a));
                take(at(r1, a));
            }
            let quarter = tau / 4.0;
            let mut k = (start / quarter).ceil();
            while k * quarter <= end {
                take(at(r1, k * quarter));
                k += 1.0;
            }
        }
        let pad = ScaledPixels(1.0);
        let bounds = Bounds::from_corners(point(min.x - pad, min.y - pad), point(max.x + pad, max.y + pad));
        let opacity = self.element_opacity();
        let content_mask = self.content_mask().scale(scale);
        self.scene.insert_primitive(Sector { order: 0, pad: 0, bounds, content_mask, color: color.opacity(opacity), center: c, inner: r0, outer: r1, start, sweep: sweep.min(tau) });
    }

    /// Paint an underline .
    pub fn paint_underline(&mut self, origin: Point<Pixels>, width: Pixels, style: &UnderlineStyle) {
        let scale_factor = self.scale_factor();
        let height = if style.wavy { style.thickness * 3. } else { style.thickness };
        let bounds = Bounds { origin, size: size(width, height) };
        let content_mask = self.content_mask();
        let element_opacity = self.element_opacity();

        self.scene.insert_primitive(Underline {
            order: 0,
            pad: u32::from(self.display_p3),
            bounds: bounds.scale(scale_factor),
            content_mask: content_mask.scale(scale_factor),
            color: style.color.unwrap_or_default().opacity(element_opacity),
            thickness: style.thickness.scale(scale_factor),
            wavy: if style.wavy { 1 } else { 0 },
        });
    }

    /// Paint a strikethrough .
    pub fn paint_strikethrough(&mut self, origin: Point<Pixels>, width: Pixels, style: &StrikethroughStyle) {
        let scale_factor = self.scale_factor();
        let height = style.thickness;
        let bounds = Bounds { origin, size: size(width, height) };
        let content_mask = self.content_mask();
        let opacity = self.element_opacity();

        self.scene.insert_primitive(Underline {
            order: 0,
            pad: u32::from(self.display_p3),
            bounds: bounds.scale(scale_factor),
            content_mask: content_mask.scale(scale_factor),
            thickness: style.thickness.scale(scale_factor),
            color: style.color.unwrap_or_default().opacity(opacity),
            wavy: 0,
        });
    }

    /// Paints a monochrome (non-emoji) glyph .
    ///
    /// The y component of the origin is the baseline of the glyph.
    /// You should generally prefer to use the [`ShapedLine::paint`](crate::ShapedLine::paint) or
    /// [`WrappedLine::paint`](crate::WrappedLine::paint) methods in the [`TextSystem`](crate::TextSystem).
    /// This method is only useful if you need to paint a single glyph that has already been shaped.
    pub fn paint_glyph(&mut self, origin: Point<Pixels>, font_id: FontId, glyph_id: GlyphId, font_size: Pixels, color: Hsla) -> Result<()> {
        let element_opacity = self.element_opacity();
        let scale_factor = self.scale_factor();
        let glyph_origin = glyph_at(origin, scale_factor);

        let subpixel_variant = subpixel_variant(glyph_origin);
        let key = (font_id.0 as u32, glyph_id.0, font_size.0.to_bits(), subpixel_variant.x, subpixel_variant.y);
        let found = match self.gfx.glyph_memo.get(&key) {
            Some(found) => found.clone(),
            None => {
                let params = RenderGlyphParams { font_id, glyph_id, font_size, subpixel_variant, scale_factor, is_emoji: false, rendering: self.gfx.text_rendering };
                let raster_bounds = self.gfx.text_system.raster_bounds(&params)?;
                let found = if raster_bounds.is_zero() {
                    None
                } else {
                    let tile = self
                        .gfx
                        .sprite_atlas
                        .get_or_insert_with(&params.clone().into(), &mut || {
                            // Olo: counted, so a face drawn as running text has
                            // the rest of its glyphs drawn ahead, off this thread.
                            self.gfx.text_system.drawn_first(params.font_id, params.font_size, params.scale_factor, params.rendering);
                            let (size, bytes) = self.gfx.text_system.rasterize_glyph(&params)?;
                            Ok(Some((size, Cow::Owned(bytes))))
                        })?
                        .expect("Callback above only errors or returns Some");
                    Some((raster_bounds, tile))
                };
                self.gfx.glyph_memo.insert(key, found.clone());
                found
            }
        };
        if let Some((raster_bounds, tile)) = found {
            let bounds = Bounds { origin: glyph_origin.map(|px| px.floor()) + raster_bounds.origin.map(Into::into), size: tile.bounds.size.map(Into::into) };
            let content_mask = self.content_mask().scale(scale_factor);
            self.scene.insert_primitive(MonochromeSprite { order: 0, coverage: self.mask_flags(), bounds, content_mask, color: color.opacity(element_opacity), tile, transformation: TransformationMatrix::unit() });
        }
        Ok(())
    }

    /// paints many glyphs at once, each at its baseline origin in
    /// its face, size and colour: as [`Window::paint_glyph`] each, but
    /// one paint operation for them all (a page of text).
    pub fn paint_glyphs(&mut self, glyphs: impl IntoIterator<Item = (Point<Pixels>, FontId, GlyphId, Pixels, Hsla)>) {
        let element_opacity = self.element_opacity();
        let content_mask = self.content_mask().scale(self.scale_factor());
        let mut sprites = Vec::new();
        for (origin, font_id, glyph_id, font_size, color) in glyphs {
            if let Some((bounds, tile)) = self.glyph_sprite(glyph_at(origin, self.scale_factor()), font_id, glyph_id, font_size) {
                sprites.push(MonochromeSprite {
                    order: 0,
                    coverage: self.mask_flags(),
                    bounds,
                    content_mask: content_mask.clone(),
                    color: color.opacity(element_opacity),
                    tile,
                    transformation: TransformationMatrix::unit(),
                });
            }
        }
        self.scene.insert_sprites(sprites);
    }

    /// Paints `run`'s glyphs (as [`Painter::paint_glyphs`]), each at its
    /// offset from `origin`. The first time (and when the window's scale
    /// or text rendering, the caller's `stamp` for what `glyphs` gives,
    /// or where `origin` falls within a device pixel changes) they are
    /// looked up in the atlas; after that the run is painted from what
    /// was found, moved, without a lookup a glyph.
    pub fn paint_glyph_run(&mut self, run: &mut GlyphRun, origin: Point<Pixels>, stamp: u64, glyphs: impl FnOnce(&mut dyn FnMut(Point<Pixels>, FontId, GlyphId, Pixels, Hsla))) {
        let scale_factor = self.scale_factor();
        let device = glyph_at(origin, scale_factor);
        // Its whole device pixel and where within it (in 64ths).
        let base = Point { x: device.x.0.floor(), y: device.y.0.floor() };
        // A float has 24 significant bits. Beyond 18 whole bits it can
        // round a glyph 63/64 of a pixel along to the next column. That
        // would change the bearing and carry it back to a nearer line.
        const LIMIT: f32 = 262_144.;
        // Only the sprite positions need those fractional bits. A line
        // origin can still hold a whole-pixel offset to a nearby glyph.
        let near = adds_exactly(base.x) && adds_exactly(base.y);
        let rendering = self.gfx.text_rendering;
        let display_p3 = self.display_p3;
        let key = |relative| {
            let position = if relative {
                GlyphPosition::Phase(((device.x.0 - base.x) * 64.0).round() as i32, ((device.y.0 - base.y) * 64.0).round() as i32)
            } else {
                GlyphPosition::Absolute(origin.x.0.to_bits(), origin.y.0.to_bits())
            };
            GlyphRunKey { scale: scale_factor.to_bits(), rendering, display_p3, stamp, position }
        };
        if run.key != Some(key(near && matches!(&run.saved, SavedGlyphs::Line(_)))) {
            let cold = crate::stats::frame_phases().then(std::time::Instant::now);
            let mut relative = near;
            let mut groups = Vec::new();
            let mut anchor = base;
            let mut sprites = Vec::new();
            glyphs(&mut |at, font_id, glyph_id, font_size, color| {
                let ordinary = glyph_at(origin + at, scale_factor);
                // Switch on the first distant glyph. Earlier sprites
                // already use the line's base as their group anchor.
                relative &= ordinary.x.0.abs() < LIMIT && ordinary.y.0.abs() < LIMIT;
                let position = if relative {
                    ordinary
                } else {
                    // Round before subtracting. A negative offset
                    // halfway between steps must keep the same row.
                    let snap = |start: Pixels, offset: Pixels, whole: f32, rounded: ScaledPixels| {
                        if whole.abs() < LIMIT && rounded.0.abs() < LIMIT {
                            f64::from(rounded.0)
                        } else {
                            let v = (f64::from(start.0) + f64::from(offset.0)) * f64::from(scale_factor);
                            (v * 64.).round() / 64.
                        }
                    };
                    let (x, y) = (snap(origin.x, at.x, base.x, ordinary.x), snap(origin.y, at.y, base.y, ordinary.y));
                    let local = |p: Point<f32>| point(ScaledPixels((x - f64::from(p.x)) as f32), ScaledPixels((y - f64::from(p.y)) as f32));
                    let offset = local(anchor);
                    if offset.x.0.abs() >= LIMIT || offset.y.0.abs() >= LIMIT {
                        if !sprites.is_empty() {
                            groups.push((anchor, GlyphBatch::new(std::mem::take(&mut sprites))));
                        }
                        let anchor_at = |v: f64| if v.abs() < f64::from(LIMIT) { 0. } else { v.floor() as f32 };
                        anchor = point(anchor_at(x), anchor_at(y));
                        local(anchor)
                    } else {
                        offset
                    }
                };
                if let Some((mut bounds, tile)) = self.glyph_sprite(position, font_id, glyph_id, font_size) {
                    if relative {
                        bounds.origin = bounds.origin - point(ScaledPixels(base.x), ScaledPixels(base.y));
                    }
                    sprites.push(MonochromeSprite { order: 0, coverage: self.mask_flags(), bounds, content_mask: ContentMask::default(), color, tile, transformation: TransformationMatrix::unit() });
                }
            });
            run.key = Some(key(relative));
            if relative {
                match &mut run.saved {
                    SavedGlyphs::Line(line) => line.set(sprites),
                    saved => *saved = SavedGlyphs::Line(GlyphBatch::new(sprites)),
                }
            } else {
                if !sprites.is_empty() {
                    groups.push((anchor, GlyphBatch::new(sprites)));
                }
                run.saved = SavedGlyphs::Groups(groups);
            }
            if let Some(t) = cold {
                crate::stats::FRAME_WORK.note(&crate::stats::FRAME_WORK.runs, t);
            }
        }
        match &run.saved {
            SavedGlyphs::Line(line) => self.paint_glyph_batch(line, base, true),
            SavedGlyphs::Groups(groups) => {
                for (at, group) in groups {
                    self.paint_glyph_batch(group, *at, false);
                }
            }
        }
    }

    fn paint_glyph_batch(&mut self, run: &GlyphBatch, base: Point<f32>, relative: bool) {
        let anchored = !relative && base != Point::default();
        let scale_factor = self.scale_factor();
        let element_opacity = self.element_opacity();
        let content_mask = self.content_mask().scale(scale_factor);
        let at = |rel: &Bounds<ScaledPixels>| Bounds { origin: Point { x: ScaledPixels(rel.origin.x.0 + base.x), y: ScaledPixels(rel.origin.y.0 + base.y) }, size: rel.size };
        // Use the full line when its clip and its measured reach agree.
        // A line half a billion pixels from its corner used to report a
        // reach of 64 pixels while its glyphs covered 72.
        let reach = at(&run.reach);
        // Keep a distant line in its own coordinates even under a partial
        // clip. Cutting it now could move a glyph by a pixel.
        if self.scene.is_recording() && !run.reach.is_empty() && (anchored || (relative && reach.is_contained_within(&content_mask.bounds))) {
            let c = &content_mask.bounds;
            let made = crate::scene::RunMade {
                found: run.found,
                anchored,
                at: [base.x.to_bits(), base.y.to_bits()],
                clip: [c.origin.x.0.to_bits(), c.origin.y.0.to_bits(), c.size.width.0.to_bits(), c.size.height.0.to_bits()],
                opacity: element_opacity.to_bits(),
                part: 0,
            };
            self.scene.insert_kept_run(&run.sprites, &run.parts, if anchored { run.reach } else { reach }, made);
        } else {
            self.scene.insert_sprites(run.sprites.iter().map(|g| MonochromeSprite { bounds: at(&g.bounds), content_mask: content_mask.clone(), color: g.color.opacity(element_opacity), ..g.clone() }));
        }
    }

    /// Place the sprite at the supplied baseline in device pixels.
    /// The atlas lookup is shared within a frame.
    fn glyph_sprite(&mut self, glyph_origin: Point<ScaledPixels>, font_id: FontId, glyph_id: GlyphId, font_size: Pixels) -> Option<(Bounds<ScaledPixels>, AtlasTile)> {
        let scale_factor = self.scale_factor();
        let subpixel_variant = subpixel_variant(glyph_origin);
        let key = (font_id.0 as u32, glyph_id.0, font_size.0.to_bits(), subpixel_variant.x, subpixel_variant.y);
        let found = match self.gfx.glyph_memo.get(&key) {
            Some(found) => found.clone(),
            None => {
                let params = RenderGlyphParams { font_id, glyph_id, font_size, subpixel_variant, scale_factor, is_emoji: false, rendering: self.gfx.text_rendering };
                let found = match self.gfx.text_system.raster_bounds(&params) {
                    Ok(b) if !b.is_zero() => self
                        .gfx
                        .sprite_atlas
                        .get_or_insert_with(&params.clone().into(), &mut || {
                            self.gfx.text_system.drawn_first(params.font_id, params.font_size, params.scale_factor, params.rendering);
                            let t = crate::stats::frame_phases().then(std::time::Instant::now);
                            let (size, bytes) = self.gfx.text_system.rasterize_glyph(&params)?;
                            if let Some(t) = t {
                                crate::stats::FRAME_WORK.note(&crate::stats::FRAME_WORK.rasterized, t);
                            }
                            Ok(Some((size, Cow::Owned(bytes))))
                        })
                        .ok()
                        .flatten()
                        .map(|tile| (b, tile)),
                    _ => None,
                };
                self.gfx.glyph_memo.insert(key, found.clone());
                found
            }
        };
        let (raster_bounds, tile) = found?;
        Some((Bounds { origin: glyph_origin.map(|px| px.floor()) + raster_bounds.origin.map(Into::into), size: tile.bounds.size.map(Into::into) }, tile))
    }

    /// Paints an emoji glyph .
    ///
    /// The y component of the origin is the baseline of the glyph.
    /// You should generally prefer to use the [`ShapedLine::paint`](crate::ShapedLine::paint) or
    /// [`WrappedLine::paint`](crate::WrappedLine::paint) methods in the [`TextSystem`](crate::TextSystem).
    /// This method is only useful if you need to paint a single emoji that has already been shaped.
    pub fn paint_emoji(&mut self, origin: Point<Pixels>, font_id: FontId, glyph_id: GlyphId, font_size: Pixels) -> Result<()> {
        let scale_factor = self.scale_factor();
        let glyph_origin = glyph_at(origin, scale_factor);
        let params = RenderGlyphParams {
            font_id,
            glyph_id,
            font_size,
            // We don't render emojis with subpixel variants.
            subpixel_variant: Default::default(),
            scale_factor,
            is_emoji: true,
            rendering: TextRendering::default(),
        };

        let raster_bounds = self.gfx.text_system.raster_bounds(&params)?;
        if !raster_bounds.is_zero() {
            let tile = self
                .gfx
                .sprite_atlas
                .get_or_insert_with(&params.clone().into(), &mut || {
                    let (size, bytes) = self.gfx.text_system.rasterize_glyph(&params)?;
                    Ok(Some((size, Cow::Owned(bytes))))
                })?
                .expect("Callback above only errors or returns Some");

            let bounds = Bounds { origin: glyph_origin.map(|px| px.floor()) + raster_bounds.origin.map(Into::into), size: tile.bounds.size.map(Into::into) };
            let content_mask = self.content_mask().scale(scale_factor);
            let opacity = self.element_opacity();

            self.scene.insert_primitive(PolychromeSprite { order: 0, nearest: 0, grayscale: false, bounds, corner_radii: Default::default(), content_mask, tile, opacity });
        }
        Ok(())
    }

    /// Paint a monochrome SVG .
    pub fn paint_svg(&mut self, bounds: Bounds<Pixels>, path: SharedString, transformation: TransformationMatrix, color: Hsla) -> Result<()> {
        let element_opacity = self.element_opacity();
        let scale_factor = self.scale_factor();

        let bounds = bounds.scale(scale_factor);
        let params = RenderSvgParams { path, size: bounds.size.map(|pixels| DevicePixels::from((pixels.0 * SMOOTH_SVG_SCALE_FACTOR).ceil() as i32)) };

        let Some(tile) = self.gfx.sprite_atlas.get_or_insert_with(&params.clone().into(), &mut || {
            let Some((size, bytes)) = self.gfx.svg_renderer.render(&params)? else {
                return Ok(None);
            };
            Ok(Some((size, Cow::Owned(bytes))))
        })?
        else {
            return Ok(());
        };
        let content_mask = self.content_mask().scale(scale_factor);
        let svg_bounds = Bounds {
            origin: bounds.center()
                - Point::new(ScaledPixels(tile.bounds.size.width.0 as f32 / SMOOTH_SVG_SCALE_FACTOR / 2.), ScaledPixels(tile.bounds.size.height.0 as f32 / SMOOTH_SVG_SCALE_FACTOR / 2.)),
            size: tile.bounds.size.map(|value| ScaledPixels(value.0 as f32 / SMOOTH_SVG_SCALE_FACTOR)),
        };

        self.scene.insert_primitive(MonochromeSprite {
            order: 0,
            coverage: self.mask_flags(),
            bounds: svg_bounds.map_origin(|origin| origin.round()).map_size(|size| size.ceil()),
            content_mask,
            color: color.opacity(element_opacity),
            tile,
            transformation,
        });

        Ok(())
    }

    /// Paint an image .
    /// This method will panic if the frame_index is not valid
    pub fn paint_image(&mut self, bounds: Bounds<Pixels>, corner_radii: Corners<Pixels>, data: Arc<RenderImage>, frame_index: usize, grayscale: bool) -> Result<()> {
        self.paint_image_sampled(bounds, corner_radii, data, frame_index, grayscale, false)
    }

    /// [`Window::paint_image`], its texels shown as they are when
    /// magnified (nearest), not blended with their neighbours: a small
    /// picture (an icon) looked at closely keeps its pixels.
    pub fn paint_image_nearest(&mut self, bounds: Bounds<Pixels>, data: Arc<RenderImage>) -> Result<()> {
        self.paint_image_sampled(bounds, Corners::default(), data, 0, false, true)
    }

    /// paints triangles of an image, each corner a point in the
    /// window and where in the image (0–1 across it) it shows, the image
    /// tinted (white leaves it as it is): a picture bent in perspective
    /// (the Flip screen saver), a lens's magnified disc. On the GPU, one
    /// instance a triangle, sampled from the image's atlas tile.
    pub fn paint_image_triangles(&mut self, data: Arc<RenderImage>, triangles: &[[(Point<Pixels>, Point<f32>); 3]], tint: Hsla) -> Result<()> {
        self.paint_tinted_image_triangles(data, triangles.iter().map(|t| (*t, tint)))
    }

    /// [`Self::paint_image_triangles`], each triangle with a tint of its
    /// own, painted in the order given (a later triangle over an earlier
    /// one): a lit model sorted back to front, its edges smoothed by thin
    /// strips of one colour (the Olo screen saver's donut).
    pub fn paint_tinted_image_triangles(&mut self, data: Arc<RenderImage>, triangles: impl IntoIterator<Item = ([(Point<Pixels>, Point<f32>); 3], Hsla)>) -> Result<()> {
        let scale_factor = self.scale_factor();
        let params = RenderImageParams { image_id: data.id, frame_index: 0, deep: data.is_deep() };
        let tile = self
            .gfx
            .sprite_atlas
            .get_or_insert_with(&params.into(), &mut || Ok(Some((data.size(0), Cow::Borrowed(data.as_bytes(0).expect("an image has a first frame"))))))?
            .expect("Callback above only returns Some");
        let content_mask = self.content_mask().scale(scale_factor);
        let opacity = self.element_opacity();
        self.scene.images.push(data.clone());
        for (t, tint) in triangles {
            let corners = [t[0].0.scale(scale_factor), t[1].0.scale(scale_factor), t[2].0.scale(scale_factor)];
            let min = point(corners[0].x.min(corners[1].x).min(corners[2].x), corners[0].y.min(corners[1].y).min(corners[2].y));
            let max = point(corners[0].x.max(corners[1].x).max(corners[2].x), corners[0].y.max(corners[1].y).max(corners[2].y));
            self.scene.insert_primitive(crate::ImageTriangle {
                order: 0,
                opacity,
                bounds: Bounds::from_corners(min, max),
                content_mask: content_mask.clone(),
                tile: tile.clone(),
                corners,
                uvs: [t[0].1, t[1].1, t[2].1],
                tint,
            });
        }
        Ok(())
    }

    fn paint_image_sampled(&mut self, bounds: Bounds<Pixels>, corner_radii: Corners<Pixels>, data: Arc<RenderImage>, frame_index: usize, grayscale: bool, nearest: bool) -> Result<()> {
        let scale_factor = self.scale_factor();
        let bounds = bounds.scale(scale_factor);
        let params = RenderImageParams { image_id: data.id, frame_index, deep: data.is_deep() };

        let tile = self
            .gfx
            .sprite_atlas
            .get_or_insert_with(&params.into(), &mut || Ok(Some((data.size(frame_index), Cow::Borrowed(data.as_bytes(frame_index).expect("It's the caller's job to pass a valid frame index"))))))?
            .expect("Callback above only returns Some");
        let content_mask = self.content_mask().scale(scale_factor);
        let corner_radii = corner_radii.scale(scale_factor);
        let opacity = self.element_opacity();
        // (Held while the frame shows it: its tile goes when it does.)
        self.scene.images.push(data.clone());

        self.scene.insert_primitive(PolychromeSprite {
            order: 0,
            // (Bit 1: the image is Display P3's numbers; bit 2, HDR10's.)
            nearest: u32::from(nearest)
                | match data.color_space {
                    crate::Gamut::DisplayP3 => 2,
                    crate::Gamut::Hdr10 => 4,
                    crate::Gamut::Srgb => 0,
                },
            grayscale,
            bounds: sprite_bounds(bounds),
            content_mask,
            corner_radii,
            tile,
            opacity,
        });
        Ok(())
    }

    /// Draw a picture at device resolution. Its WGSL entry points use
    /// vertex_index and one read-only storage array of vec4f named b_scene.
    /// The top left of the picture is fragment position (0, 0). Depth
    /// runs from 0 (near) to 1. The opaque result uses sRGB colours.
    pub fn paint_shaded(&mut self, bounds: Bounds<Pixels>, picture: std::sync::Arc<crate::ShadePicture>) {
        let scale = self.scale_factor();
        let mut bounds = bounds.scale(scale);
        bounds.origin = bounds.origin.map(|v| v.round());
        bounds.size = crate::size(bounds.size.width.round(), bounds.size.height.round());
        if bounds.is_empty() || !bounds.size.width.0.is_finite() || !bounds.size.height.0.is_finite() || picture.data.is_empty() || picture.draws.is_empty() {
            return;
        }
        let content_mask = self.content_mask().scale(scale);
        self.scene.insert_primitive(crate::PaintSurface { order: 0, bounds, content_mask, frame: crate::SurfaceFrame::Paint(picture, self.element_opacity()) });
    }

    /// paint a video's picture as decoded (Y'CbCr planes: `frame`)
    /// into `bounds`, turned into RGB by the GPU. A stream's frames keep
    /// its textures (`YuvFrame::stream`), filled again for each new one.
    pub fn paint_yuv(&mut self, bounds: Bounds<Pixels>, frame: std::sync::Arc<crate::YuvFrame>) {
        use crate::PaintSurface;

        let scale_factor = self.scale_factor();
        let bounds = bounds.scale(scale_factor);
        let content_mask = self.content_mask().scale(scale_factor);
        self.scene.insert_primitive(PaintSurface { order: 0, bounds, content_mask, frame: crate::SurfaceFrame::Video(frame) });
    }
}

/// A rectangle to be rendered in the window at the given position and size.
/// Passed to [`Painter::paint_quad`].
#[derive(Clone)]
pub struct PaintQuad {
    /// The bounds of the quad within the window.
    pub bounds: Bounds<Pixels>,
    /// The radii of the quad's corners.
    pub corner_radii: Corners<Pixels>,
    /// The background color of the quad.
    pub background: Background,
    /// The widths of the quad's borders.
    pub border_widths: Edges<Pixels>,
    /// The color of the quad's borders.
    pub border_color: Hsla,
    /// The style of the quad's borders.
    pub border_style: BorderStyle,
}

impl PaintQuad {
    /// Sets the corner radii of the quad.
    pub fn corner_radii(self, corner_radii: impl Into<Corners<Pixels>>) -> Self {
        PaintQuad { corner_radii: corner_radii.into(), ..self }
    }

    /// Sets the border widths of the quad.
    pub fn border_widths(self, border_widths: impl Into<Edges<Pixels>>) -> Self {
        PaintQuad { border_widths: border_widths.into(), ..self }
    }

    /// Sets the border color of the quad.
    pub fn border_color(self, border_color: impl Into<Hsla>) -> Self {
        PaintQuad { border_color: border_color.into(), ..self }
    }

    /// Sets the background color of the quad.
    pub fn background(self, background: impl Into<Background>) -> Self {
        PaintQuad { background: background.into(), ..self }
    }
}

/// Creates a quad with the given parameters.
pub fn quad(
    bounds: Bounds<Pixels>,
    corner_radii: impl Into<Corners<Pixels>>,
    background: impl Into<Background>,
    border_widths: impl Into<Edges<Pixels>>,
    border_color: impl Into<Hsla>,
    border_style: BorderStyle,
) -> PaintQuad {
    PaintQuad { bounds, corner_radii: corner_radii.into(), background: background.into(), border_widths: border_widths.into(), border_color: border_color.into(), border_style }
}

/// Creates a filled quad with the given bounds and background color.
pub fn fill(bounds: impl Into<Bounds<Pixels>>, background: impl Into<Background>) -> PaintQuad {
    PaintQuad { bounds: bounds.into(), corner_radii: (0.).into(), background: background.into(), border_widths: (0.).into(), border_color: transparent_black(), border_style: BorderStyle::default() }
}

/// Creates a rectangle outline with the given bounds, border color, and a 1px border width
pub fn outline(bounds: impl Into<Bounds<Pixels>>, border_color: impl Into<Hsla>, border_style: BorderStyle) -> PaintQuad {
    PaintQuad { bounds: bounds.into(), corner_radii: (0.).into(), background: transparent_black().into(), border_widths: (1.).into(), border_color: border_color.into(), border_style }
}

/// A run of glyphs as [`Painter::paint_glyph_run`] last found them in
/// the atlas (keep one per run, from frame to frame).
#[derive(Clone, Default)]
pub struct GlyphRun {
    key: Option<GlyphRunKey>,
    saved: SavedGlyphs,
}

#[derive(Clone)]
enum SavedGlyphs {
    Line(GlyphBatch),
    Groups(Vec<(Point<f32>, GlyphBatch)>),
}

impl Default for SavedGlyphs {
    fn default() -> Self {
        Self::Line(GlyphBatch::default())
    }
}

#[derive(Clone, Default)]
struct GlyphBatch {
    /// Each glyph's sprite, from the run's whole device pixel (its tile
    /// and colour; its order, clip and opacity set where it's put),
    /// those of a texture together: shared with the drawings it's in
    /// (`Scene::insert_kept_run`), not copied into each.
    sprites: std::sync::Arc<[MonochromeSprite]>,
    /// Each of their textures, and where its glyphs end.
    parts: Vec<((u8, u32), u32)>,
    /// What they reach together, from the same pixel: a run painted
    /// again within its clip goes into the drawing whole, none of its
    /// glyphs looked at.
    reach: Bounds<ScaledPixels>,
    /// Which finding of its glyphs this is (new each time they're
    /// found), so a drawing made again is seen to hold the same glyphs
    /// without comparing them (`scene::RunMade`).
    found: u64,
}

impl GlyphBatch {
    fn new(sprites: Vec<MonochromeSprite>) -> Self {
        let mut batch = Self::default();
        batch.set(sprites);
        batch
    }

    fn set(&mut self, mut sprites: Vec<MonochromeSprite>) {
        // (Not known when a glyph shows nothing: each is looked at.
        // Nor when one lies too far from the line's corner to add
        // exactly, below.)
        let exact = |g: &MonochromeSprite| [g.bounds.origin.x.0, g.bounds.origin.y.0, g.bounds.size.width.0, g.bounds.size.height.0].into_iter().all(adds_exactly);
        self.reach = match sprites.iter().any(|g| g.bounds.is_empty() || !exact(g)) {
            true => Bounds::default(),
            false => sprites.iter().map(|g| g.bounds).reduce(|a, b| a.union(&b)).unwrap_or_default(),
        };
        // Those of a texture together (a batch is one texture), as a
        // drawing would sort them: nearly always one.
        let texture = |g: &MonochromeSprite| crate::scene::texture_key(&g.tile);
        sprites.sort_by_key(texture);
        self.parts.clear();
        for (i, g) in sprites.iter().enumerate() {
            match self.parts.last_mut() {
                Some((t, end)) if *t == texture(g) => *end = i as u32 + 1,
                _ => self.parts.push((texture(g), i as u32 + 1)),
            }
        }
        self.sprites = sprites.into();
        self.found = FOUND.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Each finding of a run's glyphs, numbered (never 0).
static FOUND: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[derive(Clone, Copy, PartialEq, Eq)]
struct GlyphRunKey {
    scale: u32,
    rendering: TextRendering,
    display_p3: bool,
    stamp: u64,
    position: GlyphPosition,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GlyphPosition {
    Phase(i32, i32),
    Absolute(u32, u32),
}

/// A picture's place in device pixels: its corner floored and its size
/// ceiled, as a picture that covers part of a pixel must be, but first
/// whatever of them is a whole pixel save for its arithmetic made that
/// pixel. Bounds come here as logical pixels times the scale, and a
/// picture made for the device (a 968-pixel tile of a PDF's page, at
/// 1.5×) has a size of 968 / 1.5 × 1.5, which is 968.00006: ceiled as
/// it came, the tile was drawn 969 wide, every texel across it blended
/// with its neighbour (Viewer's pages at 1.5×, soft over their right-hand
/// part, a seam where the tiles met).
fn sprite_bounds(bounds: Bounds<ScaledPixels>) -> Bounds<ScaledPixels> {
    let whole = |v: ScaledPixels| if (v.0 - v.0.round()).abs() < 0.01 { ScaledPixels(v.0.round()) } else { v };
    Bounds { origin: point(whole(bounds.origin.x).floor(), whole(bounds.origin.y).floor()), size: size(whole(bounds.size.width).ceil(), whole(bounds.size.height).ceil()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Size;

    /// A glyph's sub-pixel variant is how far into its device pixel it
    /// starts, whichever side of the window's corner it's on.
    #[test]
    fn subpixel_variants_left_of_the_window() {
        let at = |x: f32| subpixel_variant(Point { x: ScaledPixels(x), y: ScaledPixels(-19.104) }).x;
        assert_eq!([at(0.0), at(0.3), at(0.5), at(0.99)], [0, 1, 2, 3]);
        // (-83.4 is 0.6 into the pixel from -84.)
        assert_eq!([at(-84.0), at(-83.7), at(-83.4), at(-83.01)], [0, 1, 2, 3]);
        assert_eq!(subpixel_variant(Point { x: ScaledPixels(-0.25), y: ScaledPixels(-0.5) }).y, 0);
    }

    /// A picture made for the device is drawn at its own size whatever
    /// the float noise of its bounds: a 968-pixel tile at 1.5×, placed
    /// 1024 pixels along, is 968 wide at 1125 (it was 969: every texel
    /// blended with the next). One that truly covers part of a pixel
    /// still covers the whole of it.
    #[test]
    fn a_picture_is_its_own_size_whatever_the_float_noise() {
        let scale = 1.5f32;
        // As Viewer places a page's second tile: the page's corner on a
        // device pixel, the tile's place and size in logical pixels.
        let k = 1.0 / scale;
        let at = Pixels((101.0f32 / scale * scale).round() / scale) + Pixels(1024.0 * k);
        let logical = Bounds { origin: Point { x: at, y: Pixels(183.0 / scale) }, size: Size { width: Pixels(968.0 * k), height: Pixels(1024.0 * k) } };
        let device = logical.scale(scale);
        assert!(device.size.width.0 > 968.0, "the noise this is about: {}", device.size.width.0);
        let b = sprite_bounds(device);
        assert_eq!((b.origin.x.0, b.origin.y.0, b.size.width.0, b.size.height.0), (1125.0, 183.0, 968.0, 1024.0));
        // Every size from 1 to 4096 device pixels, at the fractional
        // scales, comes back as itself.
        for scale in [1.25f32, 1.5, 1.75] {
            for n in 1..=4096 {
                let b = sprite_bounds(Bounds { origin: Point { x: Pixels(n as f32 / scale), y: Pixels(0.0) }, size: Size { width: Pixels(n as f32 / scale), height: Pixels(1.0) } }.scale(scale));
                assert_eq!((b.origin.x.0, b.size.width.0), (n as f32, n as f32), "{n} at {scale}");
            }
        }
        // A picture stretched over 100.4 pixels from 10.6 covers 10 to 111.
        let b = sprite_bounds(Bounds { origin: Point { x: ScaledPixels(10.6), y: ScaledPixels(0.0) }, size: Size { width: ScaledPixels(100.4), height: ScaledPixels(7.0) } });
        assert_eq!((b.origin.x.0, b.size.width.0), (10.0, 101.0));
    }

    /// A glyph a quarter into a pixel at 1.25× is drawn there however its
    /// place in points was added up.
    #[test]
    fn a_glyph_is_drawn_where_it_is_whatever_the_float_noise() {
        // (101 + 0.2 points, at 1.25×: 126.5, give or take.)
        let summed = [Pixels(101.0) + Pixels(0.2), Pixels(100.2) + Pixels(1.0), Pixels(126.5 / 1.25), Pixels(80.96) + Pixels(20.24)];
        let at = summed.map(|x| glyph_at(Point { x, y: Pixels(0.0) }, 1.25).x);
        assert!(at.iter().all(|&x| x == ScaledPixels(126.5)), "{at:?}");
        let variants = at.map(|x| subpixel_variant(Point { x, y: ScaledPixels(0.0) }).x);
        assert_eq!(variants, [2; 4]);
    }
}
