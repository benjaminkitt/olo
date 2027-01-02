//! 120 Hz GPU terminal pane renderer over `olo_rex_vt::GhosttyTerminal` + `RenderState`.
//!
//! Performance & visual architecture (matching Olo's strict fast-and-light + pixel-perfect rules):
//! - Two-phase `RenderState::begin_update`/`end_update` keeps terminal lock hold tiny.
//! - `RowCache` keyed by `RowKey` + Ghostty's stable `RowId([u64; 2])` + `dirty` flag skips
//!   unchanged rows completely, painting cached `GlyphRun`s straight from the atlas inside
//!   a single `Painter::paint_layer`.
//! - Fast-path printable ASCII glyph lookup avoids HarfBuzz shaping on normal monospace runs.
//! - Crisp device-pixel vector drawing for box-drawing (U+2500..259F), Powerline (E0B0..E0B3),
//!   and all 5 underline styles (`Single`, `Double`, `Curly`, `Dotted`, `Dashed`), strikethrough,
//!   and overline.
//! - Kitty graphics `RenderImage` texture cache (RGBA→BGRA) across all 3 Z-layers
//!   (`BelowBackground`, `BelowText`, `AboveText`) with animation tick support.
//! - Sub-row `Elastic` smooth scrolling reporting `g.note_scroll([0.0, seen, 0.0, max])`.
//! - Search highlights, Copy Mode and an optional blinking cursor in the focused pane.

mod block;
mod drag;
mod effects;
mod palette;
mod reflow;
pub use effects::FocusTrail;

use std::{
    cell::{Cell as StdCell, RefCell},
    sync::Arc,
};

use olo_kit::{Bounds, ContentMask, Font, FontId, FontStyle, FontWeight, GlyphId, GlyphRun, Hsla, Painter, PathBuilder, Pixels, Point, RenderImage, TextRun, point, px, size, style};
use olo_rex_vt::{CellWide, CursorInfo, CursorStyle as VtCursorStyle, GhosttyTerminal, ImageLayer, ImagePlacement, RenderRow, Rgb, RowId, TerminalTheme, UnderlineStyle, ViewportMatch};

use crate::{
    copy_mode::CopyMode,
    links::Hover,
    settings::{self, PaddingFill, PaneStyle, SelectionColor, TermChoices},
    themes::{self, hsla},
};

/// Cell and font metrics snapped to device pixels for the active display scale.
#[derive(Debug, Clone, PartialEq)]
pub struct Metrics {
    pub font_family: Option<String>,
    pub size: f32,
    pub line_height: f32,
    pub char_spacing: f32,
    pub padding: (f32, f32),
    /// A fixed pane header already separates the first row from the pane above.
    pub below_header: bool,
    pub minimum_contrast: f32,
    pub bold_is_bright: bool,
    pub style: PaneStyle,
    pub cell: (f32, f32),
    pub advance: f32,
    pub baseline: f32,
    pub row: f32,
    pub scale: f32,
}

impl Metrics {
    pub fn from_settings(scale: f32, settings: &impl TermChoices) -> Self {
        let size = settings.font_size().clamp(settings::TEXT_SIZES.0, settings::TEXT_SIZES.1);
        let mut metrics = Self::with_style(scale, settings.font_family().map(str::to_owned), size, settings.line_height(), settings.char_spacing(), settings.pane_style());
        metrics.padding = settings.padding();
        metrics.minimum_contrast = settings.minimum_contrast();
        metrics.bold_is_bright = settings.bold_is_bright();
        metrics
    }

    pub fn new(scale: f32, font_family: Option<String>, size: f32, line_height: f32, char_spacing: f32) -> Self {
        Self::with_style(scale, font_family, size, line_height, char_spacing, PaneStyle::default())
    }

    fn with_style(scale: f32, font_family: Option<String>, size: f32, line_height: f32, char_spacing: f32, style: PaneStyle) -> Self {
        let ts = olo_kit::text_system();
        let base_font = pane_font(&style, font_family.as_deref(), false, false);
        let id = ts.resolve_font(&base_font);
        let fs = px(size);
        let advance = ts.advance(id, fs, 'M').map_or(size * 0.6, |a| f32::from(a.width));
        let ascent = f32::from(ts.ascent(id, fs));
        let descent = f32::from(ts.descent(id, fs)).abs();
        let raw_row = (ascent + descent).max(size);
        let row = raw_row * line_height;
        let snap = |v: f32| (v * scale).ceil().max(1.0) / scale;
        let char_spacing = style.spacing_unit.points(char_spacing, advance, scale);
        let cell = (snap((advance + char_spacing).max(4.0)), snap(row));
        let baseline = (((cell.1 - raw_row) / 2.0 + ascent) * scale).round() / scale;
        Self {
            font_family,
            size,
            line_height,
            char_spacing,
            cell,
            advance,
            baseline,
            row: raw_row,
            scale,
            padding: settings::PADDING,
            below_header: false,
            minimum_contrast: settings::MINIMUM_CONTRAST,
            bold_is_bright: false,
            style,
        }
    }

    pub fn device_cell(&self) -> (u32, u32) {
        ((self.cell.0 * self.scale).round().max(1.0) as u32, (self.cell.1 * self.scale).round().max(1.0) as u32)
    }

    pub fn grid_size(&self, w: f32, h: f32, pad: (f32, f32)) -> (u16, u16) {
        // The layout snaps both edges to device pixels. Subtracting them
        // in points can leave the last whole column a fraction short.
        let (cw, ch) = self.device_cell();
        let count = |extent: f32, inset: f32, pitch: u32| (((extent * self.scale).round() - inset * self.scale) / pitch as f32) as u16;
        let vertical = if self.below_header { pad.1 } else { 2. * pad.1 };
        (count(w, 2. * pad.0, cw).clamp(2, 500), count(h, vertical, ch).clamp(1, 300))
    }

    /// Device pixel under the pointer relative to the first visible cell.
    /// Mouse reporting and selection must agree on both sides of a border.
    pub fn pointer_pixels(&self, rect: Bounds<Pixels>, pad: (f32, f32), pos: Point<Pixels>, shift: f32) -> (f32, f32) {
        let axis = |at: f32, origin: f32| {
            // As in the kit’s hit test, compare the pointer to the edge in
            // points. Multiplying 31 / 1.75 by 1.75 falls just short of 31.
            let edge = (at * self.scale).round();
            let pixel = if at < edge / self.scale { edge - 1. } else { edge };
            pixel - first_pixel(origin, self.scale)
        };
        (axis(pos.x.into(), f32::from(rect.left()) + pad.0), axis(pos.y.into(), f32::from(rect.top()) + pad.1 + shift))
    }

    pub fn cell_at(&self, rect: Bounds<Pixels>, pad: (f32, f32), pos: Point<Pixels>, shift: f32) -> (u16, u16) {
        let (x, y) = self.pointer_pixels(rect, pad, pos, shift);
        let (cw, ch) = self.device_cell();
        ((x / cw as f32) as u16, (y / ch as f32) as u16)
    }
}

fn pane_raster(choices: &PaneStyle, bold: bool, italic: bool) -> olo_kit::FontRaster {
    olo_kit::FontRaster { no_smoothing: !choices.smoothing, synthesize_bold: choices.synthesize && choices.bold && bold, synthesize_italic: choices.synthesize && choices.italic && italic }
}

fn drawing_face(g: &Painter, style: &PaneStyle, id: FontId, cell: GlyphStyle) -> FontId {
    let raster = pane_raster(style, cell.bold, cell.italic);
    if raster == olo_kit::FontRaster::default() { id } else { g.text_system().raster_face(id, raster) }
}

fn pane_font(choices: &PaneStyle, family: Option<&str>, bold: bool, italic: bool) -> Font {
    let mut f = style::mono_font(if choices.bold && bold { FontWeight::BOLD } else { FontWeight::NORMAL });
    if let Some(name) = family.filter(|s| !s.trim().is_empty()) {
        f.family = name.trim().to_owned().into();
        if choices.mono_fallback {
            static MONO: std::sync::LazyLock<olo_kit::FontFallbacks> =
                std::sync::LazyLock::new(|| olo_kit::FontFallbacks::from_fonts(olo_theme::fonts::MONO.iter().map(|s| (*s).to_owned()).collect()));
            f.fallbacks = Some(MONO.clone());
        }
    }
    if choices.italic && italic {
        f.style = FontStyle::Italic;
    } else if (!bold || !choices.bold)
        && let Some(face) = choices.face.as_deref()
    {
        f.face_style = Some(face.to_owned().into());
    }
    if family.is_some() && !choices.ligatures {
        static NO_LIGATURES: std::sync::LazyLock<olo_kit::FontFeatures> =
            std::sync::LazyLock::new(|| olo_kit::FontFeatures(Arc::new(vec![("calt".into(), 0), ("liga".into(), 0), ("clig".into(), 0)])));
        f.features = NO_LIGATURES.clone();
    }
    f
}

/// Sub-row elastic scrollback state.
#[derive(Default)]
struct SmoothScroll {
    elastic: olo_kit::Elastic,
    /// Pixels scrolled up from the live bottom (`0.0` = bottom).
    pos: f32,
    /// Last whole-row display offset applied to Ghostty.
    rows: u64,
    row_height: f32,
}

impl SmoothScroll {
    fn sync(&mut self, display_from_bottom: u64, history: u64, view_h: f32, ch: f32) -> (Point<Pixels>, f32) {
        if display_from_bottom != self.rows || self.row_height != ch {
            self.row_height = ch;
            self.pos = display_from_bottom as f32 * ch;
            self.rows = display_from_bottom;
        }
        let max = history as f32 * ch;
        self.pos = self.pos.clamp(0.0, max);
        self.elastic.set_extent(size(px(0.0), px(max)), size(px(1.0), px(view_h.max(1.0))));
        (point(px(0.0), px(self.pos - max)), max)
    }

    pub fn scroll_by(&mut self, delta_px: f32, history: u64, view_h: f32, ch: f32, term: &mut GhosttyTerminal) {
        let max = history as f32 * ch;
        self.pos = (self.pos + delta_px).clamp(0.0, max);
        let target_from_bottom = (self.pos / ch).floor().max(0.0) as u64;
        if target_from_bottom != self.rows {
            let target_offset = history.saturating_sub(target_from_bottom);
            let _ = term.scroll_to_row(target_offset as usize);
            self.rows = target_from_bottom;
        }
        self.elastic.set_extent(size(px(0.0), px(max)), size(px(1.0), px(view_h.max(1.0))));
    }
}

/// Cursor options do not change the text metrics or the PTY grid.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CursorLook {
    pub thickness: Option<f32>,
    pub rounded: bool,
    pub glide: Option<crate::settings::MotionStyle>,
}

impl CursorLook {
    fn stroke(self, line_px: f32, native: f32) -> (f32, f32) {
        let Some(width) = self.thickness.filter(|w| (0.5..=3.0).contains(w)) else { return (native, 1.) };
        // Keep a half-pixel stroke on one device pixel at half coverage.
        (width.max(1.) * line_px, width.min(1.))
    }

    fn radius(self, width: f32, height: f32) -> Pixels {
        px(if self.rounded { width.min(height) * 0.35 } else { 0. })
    }
}

/// Per-pane visual caches kept between frames on the UI thread (not shared across threads).
#[derive(Default)]
pub struct PaneVisualState {
    rows: RefCell<RowCache>,

    pub bounds: StdCell<Bounds<Pixels>>,
    pub shift: StdCell<f32>,
    pub drag_anchor: StdCell<Option<(u16, u16)>>,
    selection_drag: StdCell<Option<drag::SelectionDrag>>,
    smooth: RefCell<SmoothScroll>,
    find_open: StdCell<bool>,
    kitty_deadline: StdCell<Option<(u64, u64)>>,
    blink: StdCell<Option<(std::time::Duration, (u16, u16), u32)>>,
    pub cursor_look: StdCell<CursorLook>,
    glide: effects::Glide,
    copy_pulse: effects::CopyPulse,
    motion: effects::Track,
    focus_trail: Option<std::rc::Rc<FocusTrail>>,
    /// Where the pointer last was over the pane (for when the key that
    /// opens a link goes down under a pointer at rest), and the link
    /// under it while that key is held: underlined, the pointer a hand.
    pub pointer: StdCell<Option<Point<Pixels>>>,
    pub hover: RefCell<Option<Hover>>,
    /// The frame in which the link under the pointer was found.
    pub(crate) hover_hit: StdCell<Option<(u64, u64)>>,
    /// Last hovered cell that yielded no link, stamped with `(frame.owner, frame.revision)`.
    pub(crate) hover_miss: StdCell<Option<(u16, u16, u64, u64)>>,
    /// `(frame.owner, frame.revision)` of the last painted frame.
    pub(crate) frame_stamp: StdCell<(u64, u64)>,
    /// The letters a link's underline has gone round, as drawn.
    inks: RefCell<olo_kit::underline::Inks>,
    /// A wheel's turn short of a whole line, kept for the next (what a
    /// program told of the wheel, or sent arrows, is told of in lines).
    pub wheel_rest: StdCell<f32>,
    /// The cell the pointer was last reported over, so a move within a
    /// cell tells the program nothing.
    pub reported_at: StdCell<Option<(u16, u16)>>,
    pub reported_point: StdCell<Option<crate::mouse::ReportPoint>>,
}

impl PaneVisualState {
    pub fn with_focus_trail(trail: std::rc::Rc<FocusTrail>) -> Self {
        Self { focus_trail: Some(trail), ..Default::default() }
    }

    fn kitty_delay(&self, owner: u64, now: u64, next: Option<u64>) -> Option<u64> {
        // Ghostty advances after capture. If a frame was due, draw the new
        // pixels once, even when playback ended on that frame.
        let old = self.kitty_deadline.replace(next.map(|at| (owner, at)));
        if old.is_some_and(|(id, at)| owner == id && at <= now) {
            return Some(0);
        }
        next.map(|at| at.saturating_sub(now))
    }

    fn blink_at(&self, now: std::time::Duration, blink: Option<((u16, u16), u32)>) -> Option<(bool, f64)> {
        let Some((pos, interval)) = blink else {
            self.blink.set(None);
            return None;
        };
        let interval = interval.clamp(100, 2000);
        let since = self.blink.get().filter(|&(_, old, ms)| old == pos && ms == interval).map_or(now, |(at, ..)| at);
        self.blink.set(Some((since, pos, interval)));
        let interval = u128::from(interval);
        let elapsed = now.saturating_sub(since).as_millis();
        Some(((elapsed / interval).is_multiple_of(2), (interval - elapsed % interval) as f64 / 1000.0))
    }

    pub fn confirm_copy(&self, duration: std::time::Duration) {
        self.copy_pulse.start(self.frame_stamp.get().0, std::time::Instant::now(), duration);
    }

    /// Find keeps the highlighted line on the cell grid. Do not carry a
    /// partial wheel step or a pixel offset across either transition.
    pub fn set_find_open(&self, open: bool) {
        if self.find_open.replace(open) != open {
            self.align_scroll();
        }
    }

    /// An explicit jump to the live row can leave Ghostty's row number
    /// unchanged even when the last wheel step moved the text a few pixels.
    pub fn align_scroll(&self) {
        self.wheel_rest.set(0.);
        *self.smooth.borrow_mut() = SmoothScroll::default();
    }

    pub fn smooth_enabled(&self, preference: bool) -> bool {
        preference && !self.find_open.get()
    }

    /// Check the link again on the next lookup, even in the same frame.
    pub fn clear_hover_cache(&self) {
        self.hover_hit.set(None);
        self.hover_miss.set(None);
    }

    /// Raw bit representation of the current smooth-scroll pixel offset, for `paint_key`.
    pub fn scroll_pos_bits(&self) -> u32 {
        self.smooth.borrow().pos.to_bits()
    }
    /// Whole lines of a turn of the wheel (`delta_px`, up positive; a
    /// line `ch` points), what is short of one kept for the next turn the
    /// same way. (Kept across a change of way, a notch, 15.3 points to a
    /// line of 14.5, only took back what was left of the last: one down
    /// after two up sent nothing.)
    pub fn wheel_lines(&self, delta_px: f32, ch: f32) -> i32 {
        let rest = self.wheel_rest.get();
        let rest = if rest * delta_px < 0.0 { 0.0 } else { rest };
        let total = rest + delta_px / ch.max(1.0);
        let lines = total.trunc() as i32;
        self.wheel_rest.set(total - lines as f32);
        lines
    }

    pub fn scroll_smooth(&self, delta_px: f32, ch: f32, term: &mut GhosttyTerminal) {
        let sb = term.scrollbar();
        let history = sb.history_rows();
        let view_h = sb.len as f32 * ch;
        let mut sm = self.smooth.borrow_mut();
        sm.sync(sb.display_offset_from_bottom(), history, view_h, ch);
        sm.scroll_by(delta_px, history, view_h, ch, term);
    }
}

type AsciiGlyphTable = [Option<(FontId, Box<[Option<Option<GlyphId>>; 95]>)>; 4];

#[derive(Default)]
struct RowCache {
    grid: Option<reflow::Grid>,
    blend: Option<reflow::Blend>,
    key: Option<RowKey>,
    owner: u64,
    revision: u64,
    by_id: olo_rex_vt::RowMap<CachedRow>,
    order: Vec<Option<RowId>>,
    ascii: AsciiGlyphTable,
    block: RefCell<block::Index>,
}

#[derive(Clone, PartialEq)]
struct RowKey {
    metrics: Metrics,
    default_fg: Rgb,
    default_bg: Rgb,
    selection_bg: Rgb,
    selection_fg: Option<Rgb>,
    palette: palette::Palette,
}

impl RowKey {
    fn matches(&self, m: &Metrics, default_fg: Rgb, default_bg: Rgb, selection_bg: Rgb, selection_fg: Option<Rgb>, palette: &palette::Palette) -> bool {
        self.metrics == *m && self.default_fg == default_fg && self.default_bg == default_bg && self.selection_bg == selection_bg && self.selection_fg == selection_fg && self.palette == *palette
    }
}

#[derive(Clone, Copy, PartialEq)]
struct GlyphStyle {
    concealed: bool,
    fg: Hsla,
    bold: bool,
    italic: bool,
}

impl GlyphStyle {
    fn cols(self, start: usize, end: usize) -> (u16, u16) {
        if self.concealed { (0, 0) } else { (start as u16, end as u16) }
    }
}

#[derive(PartialEq)]
struct CellBackground {
    x: f32,
    width: f32,
    color: Hsla,
    left: bool,
    right: bool,
}

// Flat quads include a pixel whose center lies exactly on the leading
// edge. Give rounded fills the same coverage along their straight edges.
fn first_pixel(origin: f32, scale: f32) -> f32 {
    (origin * scale - 0.5).ceil()
}

fn cell_start(origin: f32, scale: f32) -> f32 {
    first_pixel(origin, scale) / scale
}

fn background_span(col: usize, cells: usize, cols: usize, cw: f32) -> (f32, f32) {
    let x = col as f32 * cw;
    (x, ((col + cells).min(cols) as f32 * cw - x).max(0.0))
}

struct CachedRow {
    continued: bool,
    revision: u64,
    bgs: Vec<CellBackground>,
    glyphs: Vec<Glyph>,
    emoji: bool,
    run: RefCell<GlyphRun>,
    shapes: Vec<Shape>,
}

#[derive(Clone, Copy, PartialEq)]
struct Glyph {
    // The original columns of a cluster, including every cell of a
    // ligature. Equal foreground and background colors stay hidden.
    cols: (u16, u16),
    offset: Point<Pixels>,
    font: FontId,
    id: GlyphId,
    size: f32,
    color: Hsla,
    emoji: bool,
}

// Centre one cluster on its cell. Each attached mark then keeps the
// offsets the font gave it, including when a fallback starts another run.
#[derive(Default)]
struct CellAnchor {
    start: Option<usize>,
    shaped_x: f32,
    cell_x: f32,
}

impl CellAnchor {
    fn place(&mut self, byte: usize, shaped: Point<Pixels>, left: impl FnOnce() -> f32) -> Point<Pixels> {
        let x = f32::from(shaped.x);
        if self.start != Some(byte) {
            self.start = Some(byte);
            self.shaped_x = x;
            self.cell_x = left();
        }
        point(px(self.cell_x + (x - self.shaped_x)), shaped.y)
    }
}

#[derive(Clone, PartialEq)]
enum Shape {
    Rect(f32, f32, f32, f32, Hsla),
    Line(Vec<(f32, f32)>, f32, Hsla),
    Poly(Vec<(f32, f32)>, Hsla),
}

struct Run {
    text: String,
    style: GlyphStyle,
    starts: Vec<(usize, usize)>,
    next: usize,
    fallback: Option<usize>,
    wide: bool,
}

/// All inputs required to paint one Rex terminal pane.
pub struct PanePaintArgs<'a> {
    pub term: &'a mut GhosttyTerminal,
    pub frame: &'a crate::frame::Frame,
    pub theme: &'a TerminalTheme,
    pub metrics: &'a Metrics,
    pub focused: bool,
    pub window_active: bool,
    pub copy_mode: Option<&'a CopyMode>,
    pub search_matches: &'a [ViewportMatch],
    pub hover_link: Option<&'a Hover>,
    pub preedit: Option<&'a str>,
    /// What was typed and is drawn ahead of the host's echo of it
    /// (`predict`): painted over the caret's row as the row itself is.
    pub predicted: Option<&'a crate::predict::Overlay>,
}

// Smooth resize can keep the previous frame on screen after the terminal
// has rewrapped. Clear the motion history while those grids differ. The
// caret still paints and blinks on the held frame.
fn cursor_motion_at(position: Option<(u16, u16)>, smooth_resize: bool, frame: &crate::frame::Frame, term: &GhosttyTerminal) -> Option<(u16, u16)> {
    let at = position?;
    if smooth_resize {
        let (cols, rows) = term.size();
        let first = frame.rows.get(frame.order.first()?)?;
        if frame.order.len() != usize::from(rows) || first.row.cells.len() != usize::from(cols) {
            return None;
        }
    }
    Some(at)
}

/// Both the pane header and the padding use the terminal background.
/// With Always, also extend a common fill painted directly into the four
/// corners, even if the program has not changed its default background.
pub fn padding_background(frame: &crate::frame::Frame, fill: PaddingFill) -> Option<Rgb> {
    let default = frame.header.as_ref()?.0.background;
    match fill {
        PaddingFill::Off => None,
        PaddingFill::Automatic => Some(default),
        PaddingFill::Always => {
            let corners = |id: &RowId| {
                let cells = &frame.rows.get(id)?.row.cells;
                let left = cells.first()?;
                let right = cells.last()?;
                let bg = left.bg?;
                (!left.style.inverse && !right.style.inverse && right.bg == Some(bg)).then_some(bg)
            };
            let top = frame.order.first().and_then(corners);
            let bottom = frame.order.last().and_then(corners);
            top.filter(|&color| Some(color) == bottom).or(Some(default))
        }
    }
}

/// Paint one terminal pane into `rect` and return cursor bounds (in window pixels) for IME positioning.
pub fn paint_pane(g: &mut Painter, rect: Bounds<Pixels>, args: PanePaintArgs<'_>, visual: &PaneVisualState) -> Option<Bounds<Pixels>> {
    g.with_display_p3(args.metrics.style.display_p3, |g| paint_terminal(g, rect, args, visual))
}

fn paint_terminal(g: &mut Painter, rect: Bounds<Pixels>, args: PanePaintArgs<'_>, visual: &PaneVisualState) -> Option<Bounds<Pixels>> {
    let PanePaintArgs { term, frame, theme, metrics: m, focused, window_active, copy_mode, search_matches, hover_link, preedit, predicted } = args;

    visual.bounds.set(rect);
    olo_kit::review::own_grid(g, rect);

    let pad = m.padding;
    let (cw, ch) = m.cell;
    let line_px = (1.0 / m.scale).max(0.5);

    // A desktop change can reach a pane with the same cached metrics.
    let reduced = olo_kit::reduce_motion();
    let background_opacity = if focused { 1.0 } else { m.style.inactive_background };
    let content_opacity = (!focused && m.style.inactive_content < 1.0).then_some(m.style.inactive_content);
    let Some((colors, cursor)) = &frame.header else {
        g.paint_quad(olo_kit::fill(rect, hsla(theme.background).opacity(background_opacity)));
        return None;
    };
    let rows = frame.order.len();

    // By default the surrounding padding takes the program's background.
    let default_bg = colors.background;
    let default_fg = colors.foreground;
    let bg_hsla = hsla(default_bg);
    let grid_height = rows as f32 * ch;
    // Paint, IME and pointer input use the same shift from the padded origin.
    let anchor = if m.style.terminal_anchor_bottom {
        ((f32::from(rect.size.height) - 2.0 * pad.1 - grid_height) * m.scale).round() / m.scale
    } else if m.below_header {
        -pad.1
    } else {
        0.0
    };
    let edge = match m.style.padding_fill {
        PaddingFill::Off => Some(style::c(olo_kit::theme::palette().panel_background)),
        PaddingFill::Automatic => None,
        PaddingFill::Always => padding_background(frame, PaddingFill::Always).filter(|&bg| bg != default_bg).map(hsla),
    };
    let panel = m.style.padding_fill == PaddingFill::Off;
    // Identical RGB numbers can refer to different colors at the panel edge.
    if let Some(edge) = edge.filter(|&color| color != bg_hsla || panel && m.style.display_p3) {
        let paint_edge = |g: &mut Painter, bounds: Bounds<Pixels>| {
            g.with_display_p3(m.style.display_p3 && !panel, |g| g.paint_quad(olo_kit::fill(bounds, edge.opacity(background_opacity))));
        };
        let grid_width = f32::from(term.size().0) * cw;
        let top = rect.top() + px(pad.1 + anchor);
        let grid = Bounds::new(point(rect.left() + px(pad.0), top), size(px(grid_width), px(grid_height))).intersect(&rect);
        if grid.is_empty() {
            paint_edge(g, rect);
        } else {
            for (left, top, right, bottom) in [
                (rect.left(), rect.top(), rect.right(), grid.top()),
                (rect.left(), grid.bottom(), rect.right(), rect.bottom()),
                (rect.left(), grid.top(), grid.left(), grid.bottom()),
                (grid.right(), grid.top(), rect.right(), grid.bottom()),
            ] {
                if left < right && top < bottom {
                    paint_edge(g, Bounds::new(point(left, top), size(right - left, bottom - top)));
                }
            }
            g.paint_quad(olo_kit::fill(grid, bg_hsla.opacity(background_opacity)));
        }
    } else {
        g.paint_quad(olo_kit::fill(rect, bg_hsla.opacity(background_opacity)));
    }

    // Sub-row elastic scrollback offset.
    let sb = term.scrollbar();
    let display_from_bottom = sb.display_offset_from_bottom();
    let history = sb.history_rows();
    let (slide, max_scroll, seen_scroll, moving) = {
        let mut sm = visual.smooth.borrow_mut();
        let (at, max) = sm.sync(display_from_bottom, history, rows as f32 * ch, ch);
        let (shown, moving) = if visual.smooth_enabled(m.style.smooth_scroll) {
            sm.elastic.offset(at)
        } else {
            sm.pos = display_from_bottom as f32 * ch;
            (at, false)
        };
        let slide = sm.pos - display_from_bottom as f32 * ch + f32::from(shown.y - at.y);
        ((slide * m.scale).round() / m.scale, max, -f32::from(shown.y), moving)
    };
    g.note_scroll([0.0, seen_scroll, 0.0, max_scroll]);
    if moving {
        g.paint_again_within(0.0);
    }
    let slide = slide + anchor;
    visual.shift.set(slide);

    let origin = (f32::from(rect.left()) + pad.0, f32::from(rect.top()) + pad.1 + slide);

    // Selection colors.
    let selection_bg = theme.selection_bg.unwrap_or(Rgb::new(56, 114, 212));
    let selection_fg = theme.selection_fg;
    let palette = palette::Palette::new(&colors.palette, theme, m.style.force_palette);

    // Update RowCache only for rows that changed (or full dirty / key change).
    let stamp = (frame.owner, frame.revision);
    if visual.frame_stamp.replace(stamp) != stamp {
        visual.hover_miss.set(None);
    }
    let blend = {
        let mut cache = visual.rows.borrow_mut();
        let rebuild = cache.owner != frame.owner || !cache.key.as_ref().is_some_and(|k| k.matches(m, default_fg, default_bg, selection_bg, selection_fg, &palette));
        let animate = m.style.smooth_resize
            && !reduced
            && m.style.resize_motion.is_some()
            && window_active
            && !cursor.password_input
            && display_from_bottom == 0
            && slide == anchor
            && copy_mode.is_none()
            && hover_link.is_none()
            && predicted.is_none()
            && search_matches.is_empty()
            && preedit.is_none()
            && frame.placements.is_empty()
            && visual.drag_anchor.get().is_none()
            && term.active_screen() != olo_rex_vt::ScreenKind::Alternate;
        cache.begin_reflow(frame, &m.style, animate, rebuild);
        if rebuild || cache.revision != frame.revision {
            if rebuild {
                cache.key = Some(RowKey { metrics: m.clone(), default_fg, default_bg, selection_bg, selection_fg, palette });
                cache.owner = frame.owner;
                cache.by_id.clear();
                cache.block.get_mut().row = None;
                cache.ascii = [None, None, None, None];
            }
            cache.order.clear();
            for id in &frame.order {
                let source = &frame.rows[id];
                let (stamp, r) = (source.revision, &source.row);
                cache.order.push(Some(*id));
                if !cache.by_id.get(id).is_some_and(|cached| cached.revision == stamp) {
                    let mut built = build_cached_row(g, &mut cache.ascii, r, m, default_fg, default_bg, selection_bg, selection_fg, &palette);
                    built.revision = stamp;
                    cache.by_id.insert(*id, built);
                }
            }
            cache.by_id.retain(|id, _| frame.rows.contains_key(id));
            cache.revision = frame.revision;
            cache.finish_reflow();
        }
        cache.blend_phase(cursor.viewport_pos, term)
    };
    // The caret's row with what is drawn ahead on it: the row's own
    // cells with those over them, built as any row is (the same
    // letters, colours and weights as the host's echo will have, so
    // nothing moves when it comes). Kept apart from the rows that are
    // the host's: built for each paint it is in, which is while
    // someone types on a slow link.
    // Copy Mode selects the text the host sent, including its cell widths.
    let ahead = predicted.filter(|_| copy_mode.is_none()).and_then(|overlay| {
        let at = frame.order.iter().position(|id| frame.rows.get(id).is_some_and(|r| r.row.viewport_y == i32::from(overlay.row)))?;
        let row = crate::predict::predicted_row(&frame.rows[&frame.order[at]].row, overlay);
        let built = build_cached_row(g, &mut visual.rows.borrow_mut().ascii, &row, m, default_fg, default_bg, selection_bg, selection_fg, &palette);
        let wide = row.cells.get(usize::from(overlay.caret)).map(|cell| cell.wide).unwrap_or_default();
        Some((at, built, wide))
    });

    // The terminal's cursor, where what was typed ahead leaves it (a
    // caret the program draws is among the cells drawn ahead).
    let mut caret = match predicted.filter(|overlay| !overlay.drawn && ahead.is_some()) {
        Some(overlay) => CursorInfo { viewport_pos: Some((overlay.caret, overlay.row)), wide_tail: false, ..*cursor },
        None => *cursor,
    };
    if let Some(shape) = m.style.cursor {
        caret.style = shape;
    }

    let mut ime_rect = None;
    let contents = |g: &mut Painter| {
        // 1. Kitty graphics BelowBackground.
        paint_kitty_layer(g, frame, ImageLayer::BelowBackground, origin, (cw, ch), m.scale);

        // 2. All cached rows in one `paint_layer` (backgrounds first, then shapes + glyphs).
        {
            let cache = visual.rows.borrow();
            g.paint_layer(rect, |g| {
                for (r_idx, maybe_id) in cache.order.iter().enumerate() {
                    let Some(id) = maybe_id else { continue };
                    let Some(row) = ahead.as_ref().filter(|(at, ..)| *at == r_idx).map(|(_, row, _)| row).or_else(|| cache.by_id.get(id)) else { continue };
                    let y = origin.1 + r_idx as f32 * ch;
                    for bg in &row.bgs {
                        let mut quad = olo_kit::fill(Bounds::new(point(px(origin.0 + bg.x), px(y)), size(px(bg.width), px(ch))), bg.color);
                        if bg.left || bg.right {
                            // Cell advances already span whole device pixels.
                            let x = cell_start(origin.0, m.scale) + bg.x;
                            let y = cell_start(origin.1, m.scale) + r_idx as f32 * ch;
                            quad.bounds.origin = point(px(x), px(y));
                            let radius = px(((ch / 4.).min(cw / 2.).min(3.) * m.scale).round() / m.scale);
                            let left = if bg.left { radius } else { px(0.) };
                            let right = if bg.right { radius } else { px(0.) };
                            quad = quad.corner_radii(olo_kit::Corners { top_left: left, top_right: right, bottom_left: left, bottom_right: right });
                        }
                        g.paint_quad(quad);
                    }
                }
                visual.copy_pulse.paint(g, frame, !reduced && focused && window_active && !caret.password_input, origin, m, hsla(selection_fg.unwrap_or(default_fg)));
                // Kitty graphics BelowText (above cell backgrounds, under glyphs).
                paint_kitty_layer(g, frame, ImageLayer::BelowText, origin, (cw, ch), m.scale);

                for (r_idx, maybe_id) in cache.order.iter().enumerate() {
                    let Some(id) = maybe_id else { continue };
                    let Some(row) = ahead.as_ref().filter(|(at, ..)| *at == r_idx).map(|(_, row, _)| row).or_else(|| cache.by_id.get(id)) else { continue };
                    let y = origin.1 + r_idx as f32 * ch;
                    paint_ink(g, row, origin.0, y, m.baseline);
                }
            });
            if let Some((old, phase)) = cache.blend.as_ref().zip(blend) {
                old.paint(g, origin, m, bg_hsla, phase);
            }
        }

        // 3. Kitty graphics AboveText.
        paint_kitty_layer(g, frame, ImageLayer::AboveText, origin, (cw, ch), m.scale);

        // Schedule Kitty animation tick only when placements are present.
        if !frame.placements.is_empty() {
            // A pane can appear in multiple windows. Give its VT one monotonic clock.
            static CLOCK: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
            let now_ms = CLOCK.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64;
            if let Some(delay_ms) = visual.kitty_delay(frame.owner, now_ms, term.kitty_animation_tick(now_ms)) {
                g.paint_again_within(delay_ms as f64 / 1000.0);
            }
        } else {
            visual.kitty_deadline.set(None);
        }

        // 4. Search match highlights.
        if !search_matches.is_empty() {
            let match_bg = style::c([255, 210, 64, 105]);
            let selected_bg = style::c([255, 149, 0, 170]);
            let term_last_col = term.size().0.saturating_sub(1);
            for sm in search_matches {
                let col = if sm.selected { selected_bg } else { match_bg };
                for row_y in sm.start_row..=sm.end_row {
                    let c0 = if row_y == sm.start_row { sm.start_col } else { 0 };
                    let c1 = if row_y == sm.end_row { sm.end_col } else { term_last_col };
                    let x = origin.0 + c0 as f32 * cw;
                    let y = origin.1 + row_y as f32 * ch;
                    let w = (c1.saturating_sub(c0) + 1) as f32 * cw;
                    let highlight = olo_kit::fill(Bounds::new(point(px(x), px(y)), size(px(w), px(ch))), col);
                    g.with_display_p3(false, |g| g.paint_quad(highlight));
                }
            }
        }

        // 5. Hovered link underline.
        let cursor_rgb = colors.cursor.or(theme.cursor).unwrap_or(default_fg);
        let cursor_color = hsla(cursor_rgb);
        if let Some(link) = hover_link {
            let mut link_fonts: [Option<Font>; 4] = [None, None, None, None];
            let mut link_font = |bold: bool, italic: bool| -> Font {
                let idx = usize::from(bold) | (usize::from(italic) << 1);
                link_fonts[idx].get_or_insert_with(|| pane_font(&m.style, m.font_family.as_deref(), bold, italic)).clone()
            };
            // (One line for each run of its cells on a row: a link may
            // lie over several rows.)
            let mut cells = link.cells.iter().copied().peekable();
            while let Some((row, from)) = cells.next() {
                let mut to = from;
                while let Some(&(r, c)) = cells.peek()
                    && r == row
                    && c == to + 1
                {
                    to = c;
                    cells.next();
                }
                // Under the baseline and round the letters' tails
                // (`olo_kit::underline`: both design reviews, of a line
                // two pixels thick drawn through them).
                let cells = frame.order.iter().filter_map(|id| frame.rows.get(id)).map(|r| &r.row).find(|r| r.viewport_y == row as i32).map(|r| r.cells.as_slice()).unwrap_or(&[]);
                let text: Vec<(char, Font)> = (from..=to)
                    .map(|col| match cells.get(col as usize) {
                        Some(cell) if cell.wide != CellWide::SpacerTail => (char::from_u32(cell.codepoint).filter(|c| *c != '\0').unwrap_or(' '), link_font(cell.style.bold, cell.style.italic)),
                        _ => (' ', link_font(false, false)),
                    })
                    .collect();
                olo_kit::underline::paint(g, &mut visual.inks.borrow_mut(), origin.0 + from as f32 * cw, origin.1 + row as f32 * ch + m.baseline, cw, &text, m.size, cursor_color);
            }
        }

        // 7. IME Preedit composition text at cursor.
        let mut preedit_advance = 0.0f32;
        if let Some(text) = preedit.filter(|t| !t.is_empty())
            && copy_mode.is_none()
            && !cursor.password_input
            && let Some((cx, cy)) = cursor.viewport_pos
        {
            let x = origin.0 + cx as f32 * cw;
            let y = origin.1 + cy as f32 * ch;
            let font = pane_font(&m.style, m.font_family.as_deref(), false, false);
            let run = TextRun { len: text.len(), font, color: hsla(default_fg), background_color: None, underline: None, strikethrough: None, size: None };
            // ASCII occupies one cell per character. A combining mark
            // or a wide glyph needs the advance of its shaped cluster.
            let shaped = g.text_system().shape_line(text.to_owned().into(), px(m.size), &[run], text.is_ascii().then_some(px(cw)));
            let width = if text.is_ascii() { text.len() as f32 * cw } else { (f32::from(shaped.width) * m.scale).ceil() / m.scale };
            // Keep the end of a long composition visible next to its caret.
            // Clip the overlay without changing any cells in the terminal.
            let last = origin.0 + f32::from(term.size().0.saturating_sub(1)) * cw;
            let limit = last.min(f32::from(rect.right()) - pad.0 - cw).max(x);
            let end = (x + width.max(cw)).min(limit);
            let left = x.min(end - cw).max(origin.0);
            let area = Bounds::new(point(px(left), px(y)), size(px(end - left), px(ch)));
            if !area.is_empty() {
                g.with_content_mask(Some(ContentMask { bounds: area }), |g| {
                    g.paint_quad(olo_kit::fill(area, bg_hsla));
                    let h = shaped.ascent + shaped.descent;
                    let _ = shaped.paint(point(px(end - width.max(cw)), px(y + m.baseline) - shaped.ascent), h, g);
                    g.paint_quad(olo_kit::fill(Bounds::new(point(px(left), px(y + ch - 2.0 * line_px)), size(area.size.width, px((2.0 * line_px).max(1.0)))), hsla(default_fg)));
                });
            }
            preedit_advance = end - x;
        }

        // 8. Cursor (Copy Mode cursor takes precedence when active; else live terminal cursor).
        let look = visual.cursor_look.get();
        let effect = m.style.cursor_effect.filter(|_| !reduced);
        let glide = look.glide.filter(|_| !reduced);
        let animate = m.style.blink_ms.is_some() || effect.is_some() || glide.is_some();
        let position = if animate && focused && window_active && caret.visible && copy_mode.is_none() && preedit_advance == 0.0 {
            caret.viewport_pos.filter(|&(col, row)| {
                let at = point(px(origin.0 + f32::from(col) * cw), px(origin.1 + f32::from(row) * ch));
                g.visible_bounds().intersects(&Bounds::new(at, size(px(cw), px(ch))))
            })
        } else {
            None
        };
        // The painter’s clock can still show the last tick before a long
        // idle. Start each new trail at the actual transition.
        let now = if position.is_some() {
            static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
            EPOCH.get_or_init(std::time::Instant::now).elapsed()
        } else {
            std::time::Duration::ZERO
        };
        let motion = if effect.is_some() || glide.is_some() { cursor_motion_at(position, m.style.smooth_resize, frame, term) } else { None };
        let arrival = visual.focus_trail.as_ref().and_then(|trail| {
            if !focused {
                return None;
            }
            if let Some(at) = motion.filter(|_| effect.is_some() && !caret.password_input) {
                trail.arrival(frame.owner, at, origin, (cw, ch))
            } else {
                trail.clear();
                None
            }
        });
        if let Some((visible, delay)) = visual.blink_at(now, position.zip(m.style.blink_ms)) {
            caret.visible = visible;
            g.paint_again_within(delay);
        }
        let at = motion.filter(|_| caret.visible && !caret.password_input);
        if let Some(step) = visual.motion.step(now, frame.owner, at, effect, arrival) {
            step.paint(g, origin, m, cursor_color, &palette.ansi);
        }
        let mut caret_origin = origin;
        if let Some(offset) = visual.glide.offset(now, frame.owner, at, (cw, ch), glide) {
            let device_offset = (offset * m.scale).round();
            if device_offset != 0.0 {
                caret_origin.0 += device_offset / m.scale;
            }
            // The spring crosses zero before it settles.
            g.paint_again_within(0.);
        }
        // Copy Mode keeps a steady yellow block even when the application
        // hides its own cursor. Both blocks repaint the letter underneath.
        let draw_block = |g: &mut Painter, bounds: Bounds<Pixels>, col: u16, at: usize, outline: Option<Hsla>| {
            let id = frame.order.get(at).copied();
            let predicted = ahead.as_ref().filter(|(r, ..)| *r == at);
            let composing = copy_mode.is_none() && preedit.is_some_and(|text| !text.is_empty());
            let wide = if composing {
                CellWide::Narrow
            } else if let Some((_, _, wide)) = predicted {
                *wide
            } else {
                id.and_then(|id| frame.rows.get(&id)?.row.cells.get(usize::from(col))).map(|cell| cell.wide).unwrap_or_default()
            };
            if let Some(color) = outline {
                return block::outline(g, block::cell_bounds(bounds, wide), color, line_px, look);
            }
            let block = if copy_mode.is_some() {
                let colors = olo_kit::theme::palette();
                let fill = colors.hue(olo_theme::Hue::Yellow);
                let rgb = |[r, g, b, _]: olo_theme::Rgba| Rgb::new(r, g, b);
                block::Block::new(bounds, wide, rgb(fill), rgb(colors.ink_on(fill)), m.minimum_contrast, CursorLook::default())
            } else {
                block::Block::new(bounds, wide, cursor_rgb, theme.cursor_text.unwrap_or(default_bg), m.minimum_contrast, look)
            };
            let rect = block.fill.bounds;
            g.paint_quad(block.fill);
            let cache = visual.rows.borrow();
            if !composing
                && let Some(id) = id
                && let Some(row) = predicted.map(|(_, row, _)| row).or_else(|| cache.by_id.get(&id))
            {
                let mut index = cache.block.borrow_mut();
                index.prepare(id, row, cw);
                index.paint(g, row, rect, origin.0, m, block.ink);
            }
        };
        if let Some(cm) = copy_mode {
            let x = origin.0 + cm.col as f32 * cw;
            let y = origin.1 + cm.row as f32 * ch;
            let bounds = Bounds::new(point(px(x), px(y)), size(px(cw), px(ch)));
            g.with_display_p3(false, |g| draw_block(g, bounds, cm.col, cm.row as usize, None));
        } else {
            paint_cursor(g, &caret, caret_origin, (cw, ch), preedit_advance, cursor_color, line_px, focused && window_active, look, |g, bounds, col, row, outline| {
                draw_block(g, bounds, col, usize::from(row), outline);
            });
            if !caret.password_input
                && let Some((col, row)) = caret.viewport_pos
            {
                let at = point(px(caret_origin.0 + f32::from(col) * cw + preedit_advance), px(caret_origin.1 + f32::from(row) * ch));
                let visible = Bounds::new(at, size(px(cw), px(ch))).intersect(&rect);
                ime_rect = (!visible.is_empty()).then_some(visible);
            }
        }
    };
    g.with_content_mask(Some(ContentMask { bounds: rect }), |g| g.with_element_opacity(content_opacity, contents));
    ime_rect
}

fn paint_ink(g: &mut Painter, row: &CachedRow, x: f32, y: f32, baseline: f32) {
    paint_shapes(g, &row.shapes, (x, y));
    let base = point(px(x), px(y + baseline));
    g.paint_glyph_run(&mut row.run.borrow_mut(), base, 0, |glyph| {
        for it in row.glyphs.iter().filter(|it| !it.emoji) {
            glyph(it.offset, it.font, it.id, px(it.size), it.color);
        }
    });
    if row.emoji {
        for it in row.glyphs.iter().filter(|it| it.emoji) {
            let _ = g.paint_emoji(point(base.x + it.offset.x, base.y + it.offset.y), it.font, it.id, px(it.size));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_cursor(
    g: &mut Painter,
    cursor: &CursorInfo,
    origin: (f32, f32),
    (cw, ch): (f32, f32),
    preedit_advance: f32,
    cursor_color: Hsla,
    line_px: f32,
    focused: bool,
    look: CursorLook,
    draw_block: impl FnOnce(&mut Painter, Bounds<Pixels>, u16, u16, Option<Hsla>),
) {
    if !cursor.visible {
        return;
    }
    let Some((col, row)) = cursor.viewport_pos else {
        return;
    };
    let x = origin.0 + col as f32 * cw + preedit_advance;
    let y = origin.1 + row as f32 * ch;
    let w = if cursor.wide_tail { cw * 2.0 } else { cw };

    let shape = cursor.style;
    let r = Bounds::new(point(px(x), px(y)), size(px(w), px(ch)));
    let cell = Bounds::new(r.origin, size(px(cw), px(ch)));
    if !focused || shape == VtCursorStyle::BlockHollow {
        let color = if focused { cursor_color.opacity(0.65) } else { cursor_color };
        if cursor.password_input {
            block::outline(g, r, color, line_px, look);
        } else {
            draw_block(g, cell, col, row, Some(color));
        }
        return;
    }

    match shape {
        VtCursorStyle::Bar => {
            let (bw, coverage) = look.stroke(line_px, (2.0 * line_px).max(1.5));
            g.paint_quad(olo_kit::fill(Bounds::new(r.origin, size(px(bw), px(ch))), cursor_color.opacity(coverage)).corner_radii(look.radius(bw, ch)));
        }
        VtCursorStyle::Underline => {
            let (uh, coverage) = look.stroke(line_px, (2.5 * line_px).max(2.0));
            let underline = Bounds::new(point(px(x), px(y + ch - uh)), size(px(w), px(uh)));
            g.paint_quad(olo_kit::fill(underline, cursor_color.opacity(coverage)).corner_radii(look.radius(w, uh)));
        }
        VtCursorStyle::Block | VtCursorStyle::BlockHollow => {
            let block = |color| olo_kit::fill(r, color).corner_radii(look.radius(w, ch));
            if cursor.password_input {
                g.with_display_p3(false, |g| g.paint_quad(block(style::c([235, 168, 52, 210]))));
            } else {
                draw_block(g, cell, col, row, None);
            }
        }
    }
}

fn selection_ends(selected: Option<(u16, u16)>, rounded: bool, col: usize, span: usize) -> (bool, bool) {
    let Some((a, b)) = selected.filter(|_| rounded) else { return (false, false) };
    (usize::from(a) >= col, usize::from(b) < col + span)
}

fn selected_colors(style: &PaneStyle, fg: Rgb, bg: Rgb, selection_fg: Option<Rgb>, selection_bg: Rgb) -> (Rgb, Rgb) {
    let paint = |choice, theme| match choice {
        SelectionColor::CellForeground => fg,
        SelectionColor::CellBackground => bg,
        SelectionColor::Theme => theme,
    };
    (paint(style.selection_fg, selection_fg.unwrap_or(fg)), paint(style.selection_bg, selection_bg))
}

#[allow(clippy::too_many_arguments)]
fn build_cached_row(
    g: &Painter,
    ascii_table: &mut AsciiGlyphTable,
    row: &RenderRow,
    m: &Metrics,
    default_fg: Rgb,
    default_bg: Rgb,
    selection_bg: Rgb,
    selection_fg: Option<Rgb>,
    palette: &palette::Palette,
) -> CachedRow {
    let (cw, ch) = m.cell;
    let line_px = (1.0 / m.scale).max(0.5);
    let mut bgs: Vec<CellBackground> = Vec::new();
    let mut glyphs: Vec<Glyph> = Vec::new();
    let mut runs: Vec<Run> = Vec::new();
    let mut shapes: Vec<Shape> = Vec::new();
    let mut emoji_clusters: Vec<(usize, String, GlyphStyle, usize)> = Vec::new();
    let mut last_bg: Option<(usize, Rgb)> = None;
    let cols = row.cells.len();
    let mut text_ink = palette.row(m.minimum_contrast);
    let mut last_ink = None;

    for (col, cell) in row.cells.iter().enumerate() {
        if matches!(cell.wide, CellWide::SpacerTail | CellWide::SpacerHead) {
            continue;
        }
        let wide = cell.wide == CellWide::Wide;
        let span = if wide { 2 } else { 1 };

        let mut fg = cell.fg.unwrap_or(default_fg);
        let mut bg = cell.bg.unwrap_or(default_bg);

        if m.bold_is_bright
            && cell.style.bold
            && let Some(idx) = cell.style.fg_palette_index
            && idx < 8
        {
            fg = palette.ansi[(idx + 8) as usize];
        }
        (fg, bg) = themes::cell_colors(fg, bg, cell.style.faint, cell.style.inverse);
        let selected = row.selection.filter(|&(a, b)| usize::from(a) < col + span && col <= usize::from(b));
        if selected.is_some() {
            (fg, bg) = selected_colors(&m.style, fg, bg, selection_fg, selection_bg);
        }

        let primary_char = char::from_u32(cell.codepoint).unwrap_or(' ');
        fg = text_ink.resolve(cell, primary_char, fg, bg, selected.is_some());

        if bg != default_bg {
            // A colour change inside the selection leaves a straight seam.
            let (left, right) = selection_ends(selected, m.style.selection_corners, col, span);
            let (x, width) = background_span(col, span, cols, cw);
            match (bgs.last_mut(), last_bg) {
                (Some(prev), Some((end_col, prev_rgb))) if end_col == col && prev_rgb == bg && !left && !prev.right => {
                    prev.width = x + width - prev.x;
                    prev.right = right;
                }
                _ => bgs.push(CellBackground { x, width, color: hsla(bg), left, right }),
            }
            last_bg = Some((col + span, bg));
        }

        if cell.style.invisible {
            continue;
        }

        let ink = match last_ink {
            Some((rgb, ink)) if rgb == fg => ink,
            _ => {
                let ink = hsla(fg);
                last_ink = Some((fg, ink));
                ink
            }
        };
        let st = GlyphStyle { concealed: fg == bg, fg: ink, bold: cell.style.bold, italic: cell.style.italic };
        let x = col as f32 * cw;
        let w = cw * span as f32;

        // The block recolors visible strokes. A program can hide its
        // lettering and still give the underline a color of its own.
        if cell.style.underline != UnderlineStyle::None && cell.style.underline_color.unwrap_or(fg) != bg {
            let color = cell.style.underline_color.map(hsla).unwrap_or(st.fg);
            underline(&mut shapes, cell.style.underline, m, x, w, color);
        }

        if cell.style.strikethrough && !st.concealed {
            let sy = m.baseline - m.row * 0.24;
            shapes.push(Shape::Rect(x, sy, w, line_px, st.fg));
        }
        if cell.style.overline && !st.concealed {
            shapes.push(Shape::Rect(x, line_px, w, line_px, st.fg));
        }

        if cell.codepoint == 0 || (primary_char == ' ' && cell.grapheme.is_empty()) {
            continue;
        }

        // (Drawn on the cell grid, so lines join; what isn't drawn is the font's.)
        if cell.grapheme.is_empty() && is_box_char(primary_char) && (st.concealed || draw_box(&mut shapes, (x, 0.0, cw, ch), primary_char, st.fg, m.scale)) {
            continue;
        }

        // Fast path: printable ASCII without combining marks emits directly into `glyphs`
        // with zero per-cell String, Run, or glyph-ID Vec allocations.
        if cell.grapheme.is_empty()
            && (0x21..=0x7e).contains(&cell.codepoint)
            && !(m.style.ligatures && m.font_family.is_some())
            && let Some((font, id)) = ascii_glyph_one(g, ascii_table, m, st, cell.codepoint as u8)
        {
            if glyphs.is_empty() {
                glyphs.reserve(cols);
            }
            glyphs.push(Glyph { cols: st.cols(col, col + 1), offset: point(px(x), px(0.)), font, id, size: m.size, color: st.fg, emoji: false });
            continue;
        }

        let mut utf8 = [0u8; 4];
        let cluster: &str = if cell.grapheme.is_empty() { primary_char.encode_utf8(&mut utf8) } else { &cell.grapheme };

        if wants_color_emoji(cluster) {
            emoji_clusters.push((col, cluster.to_owned(), st, span));
            continue;
        }

        let fallback = if m.style.fallbacks.is_empty() {
            None
        } else {
            let has = |font: Font| g.text_system().glyph_for_char(g.text_system().resolve_font(&font), primary_char).is_some();
            if has(pane_font(&m.style, m.font_family.as_deref(), st.bold, st.italic)) {
                None
            } else {
                m.style.fallbacks.iter().position(|name| has(pane_font(&m.style, Some(name), st.bold, st.italic)))
            }
        };
        // A wide fallback can add a second font run. Keep it separate
        // so a preceding ligature still spans all its terminal cells.
        match runs.last_mut() {
            Some(r) if r.style == st && r.next == col && r.fallback == fallback && r.wide == wide => {
                r.starts.push((r.text.len(), col));
                r.text.push_str(cluster);
                r.next = col + span;
            }
            _ => runs.push(Run { text: cluster.to_owned(), style: st, starts: vec![(0, col)], next: col + span, fallback, wide }),
        }
    }

    for Run { text, style: st, starts, next, fallback, .. } in &runs {
        let family = fallback.map(|i| m.style.fallbacks[i].as_str()).or(m.font_family.as_deref());
        let font = pane_font(&m.style, family, st.bold, st.italic);
        let run = TextRun { len: text.len(), font, color: st.fg, background_color: None, underline: None, strikethrough: None, size: None };
        let layout = g.text_system().layout_line_now(text, px(m.size), &[run]);
        let mut anchor = CellAnchor::default();
        let mut through = 0usize;
        for (run_index, shaped) in layout.runs.iter().enumerate() {
            let font = drawing_face(g, &m.style, shaped.font_id, *st);
            let monotonic = shaped.glyphs.windows(2).all(|w| w[0].index <= w[1].index);
            for (gi, gl) in shaped.glyphs.iter().enumerate() {
                let k = starts.partition_point(|&(byte, _)| byte <= gl.index).saturating_sub(1);
                let (byte, col) = starts[k];
                let offset = anchor.place(byte, gl.position, || {
                    let end = starts.get(k + 1).map_or(text.len(), |&(start, _)| start);
                    let later = if monotonic { &shaped.glyphs[gi + 1..] } else { &shaped.glyphs[..] };
                    let next_glyph = later.iter().chain(layout.runs[run_index + 1..].iter().flat_map(|run| &run.glyphs)).find(|n| n.index >= end);
                    let next_pos = next_glyph.map_or(layout.width, |n| n.position.x);
                    let next_col = if m.style.ligatures && monotonic && layout.runs.len() == 1 {
                        // A ligature can cover several cells. Centre it across all of them.
                        next_glyph.and_then(|gl| starts.get(starts.partition_point(|&(at, _)| at < gl.index))).map_or(*next, |&(_, col)| col)
                    } else {
                        starts.get(k + 1).map_or(*next, |&(_, col)| col)
                    };
                    through = next_col.max(col + 1);
                    let adv = (through - col) as f32 * cw;
                    let width = f32::from(next_pos - gl.position.x).max(0.0);
                    let centre = if (width - m.advance).abs() > 0.5 { ((adv - width) / 2.0 * m.scale).round() / m.scale } else { 0.0 };
                    col as f32 * cw + centre
                });
                glyphs.push(Glyph { cols: st.cols(col, through), offset, font, id: gl.id, size: f32::from(shaped.font_size), color: st.fg, emoji: gl.is_emoji });
            }
        }
    }

    for (col, text, st, span) in emoji_clusters {
        let next_used = row
            .cells
            .get(col + 1)
            .is_some_and(|c| !matches!(c.wide, CellWide::SpacerTail | CellWide::SpacerHead) && !c.style.invisible && c.codepoint != 0 && !(c.codepoint == u32::from(' ') && c.grapheme.is_empty()));
        let eff_span = if span == 1 && col + 1 < cols && !next_used { 2 } else { span };
        let font = pane_font(&m.style, m.font_family.as_deref(), st.bold, st.italic);
        let run = TextRun { len: text.len(), font, color: st.fg, background_color: None, underline: None, strikethrough: None, size: None };
        let layout = g.text_system().layout_line_now(&text, px(m.size), &[run]);
        let w = f32::from(layout.width);
        let x0 = col as f32 * cw + ((eff_span.min(2) as f32 * cw - w) / 2.0 * m.scale).round() / m.scale;
        for shaped in &layout.runs {
            let font = drawing_face(g, &m.style, shaped.font_id, st);
            for gl in &shaped.glyphs {
                glyphs.push(Glyph {
                    cols: st.cols(col, col + span),
                    offset: point(px(x0) + gl.position.x, gl.position.y),
                    font,
                    id: gl.id,
                    size: f32::from(shaped.font_size),
                    color: st.fg,
                    emoji: gl.is_emoji,
                });
            }
        }
    }

    let emoji = glyphs.iter().any(|gl| gl.emoji);
    CachedRow { continued: row.wrap_continuation, revision: 0, bgs, glyphs, emoji, run: RefCell::default(), shapes }
}

#[inline]
fn ascii_glyph_one(g: &Painter, table: &mut AsciiGlyphTable, metrics: &Metrics, st: GlyphStyle, byte: u8) -> Option<(FontId, GlyphId)> {
    let idx = usize::from(st.bold) | (usize::from(st.italic) << 1);
    let ts = g.text_system();
    let (font, slots) = table[idx].get_or_insert_with(|| {
        let font = pane_font(&metrics.style, metrics.font_family.as_deref(), st.bold, st.italic);
        (drawing_face(g, &metrics.style, ts.resolve_font(&font), st), Box::new([None; 95]))
    });
    let slot = &mut slots[usize::from(byte - 0x20)];
    let id = *slot.get_or_insert_with(|| ts.glyph_for_char(*font, char::from(byte)));
    Some((*font, id?))
}

fn image_rect(p: &ImagePlacement, origin: (f32, f32), cell: (f32, f32), scale: f32) -> Bounds<Pixels> {
    // The kit floors a sprite's origin. A fractional mask beyond its first
    // pixel center would hide that pixel, or the entire image at 1 × 1.
    let x = cell_start(origin.0, scale) + p.viewport_col as f32 * cell.0 + p.cell_offset_x as f32 / scale;
    let y = cell_start(origin.1, scale) + p.viewport_row as f32 * cell.1 + p.cell_offset_y as f32 / scale;
    Bounds::new(point(px(x), px(y)), size(px(p.pixel_width as f32 / scale), px(p.pixel_height as f32 / scale)))
}

// Position the full texture so exactly the source rectangle is inside the clip.
// Nearest sampling on enlargement keeps a neighbour outside the crop from bleeding in.
fn image_texture_bounds(p: &ImagePlacement, dest: Bounds<Pixels>, w: f32, h: f32) -> Option<Bounds<Pixels>> {
    if p.source_width == 0 || p.source_height == 0 {
        return None;
    }
    let sx = f32::from(dest.size.width) / p.source_width as f32;
    let sy = f32::from(dest.size.height) / p.source_height as f32;
    Some(Bounds::new(point(dest.left() - px(p.source_x as f32 * sx), dest.top() - px(p.source_y as f32 * sy)), size(px(w * sx), px(h * sy))))
}
fn paint_kitty_layer(g: &mut Painter, frame: &crate::frame::Frame, layer: ImageLayer, origin: (f32, f32), cell: (f32, f32), scale: f32) {
    for p in frame.placements.iter().filter(|p| p.layer == layer) {
        let Some(Some(img)) = frame.textures.get(&(p.image_id, p.image_generation)) else {
            continue;
        };
        let b = image_rect(p, origin, cell, scale);
        let wh = img.size(0);
        let (w, h) = (u32::from(wh.width) as f32, u32::from(wh.height) as f32);
        let Some(bounds) = image_texture_bounds(p, b, w, h) else {
            continue;
        };
        g.with_content_mask(Some(ContentMask { bounds: b }), |g| {
            if p.pixel_width >= p.source_width || p.pixel_height >= p.source_height {
                let _ = g.paint_image_nearest(bounds, img.clone());
            } else {
                let _ = g.paint_image(bounds, olo_kit::Corners::default(), img.clone(), 0, false);
            }
        });
    }
}

/// Convert straight RGBA8 pixels to Olo's BGRA `RenderImage`.
pub fn rgba_to_render_image(rgba: &[u8], width: u32, height: u32) -> Option<Arc<RenderImage>> {
    if width == 0 || height == 0 || rgba.len() != (width as usize).checked_mul(height as usize)?.checked_mul(4)? {
        return None;
    }
    let mut bgra = Vec::with_capacity(rgba.len());
    for px_ in rgba.as_chunks::<4>().0 {
        bgra.extend_from_slice(&[px_[2], px_[1], px_[0], px_[3]]);
    }
    let buf = image::RgbaImage::from_raw(width, height, bgra)?;
    Some(Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(buf)])))
}

fn wants_color_emoji(cluster: &str) -> bool {
    // A wide letter still needs the user's fallback fonts. Use the
    // same emoji boundary as the text system, including keycaps.
    let mut chars = cluster.chars();
    cluster.len() > 1 && chars.next().is_some_and(|first| olo_emoji::starts_emoji(first, chars.next()))
}

/// The underline of the cell `x` along its row and `w` wide, in one of the five styles.
fn underline(shapes: &mut Vec<Shape>, style: UnderlineStyle, m: &Metrics, x: f32, w: f32, uc: Hsla) {
    let line_px = (1.0 / m.scale).max(0.5);
    let uy = m.baseline + (m.row * 0.12).max(1.0);
    let t = (m.size / 12.0).round().max(1.0) * line_px;
    match style {
        UnderlineStyle::None => {}
        UnderlineStyle::Single => shapes.push(Shape::Rect(x, uy, w, t, uc)),
        UnderlineStyle::Double => {
            shapes.push(Shape::Rect(x, uy, w, t, uc));
            shapes.push(Shape::Rect(x, uy + 2.0 * t, w, t, uc));
        }
        UnderlineStyle::Curly => {
            let amp = (t * 1.35).max(1.0);
            let steps = 8usize;
            let mut pts = Vec::with_capacity(steps + 1);
            for i in 0..=steps {
                let frac = i as f32 / steps as f32;
                let px_ = x + w * frac;
                let py_ = uy + (frac * std::f32::consts::TAU).sin() * amp;
                pts.push((px_, py_));
            }
            shapes.push(Shape::Line(pts, t, uc));
        }
        UnderlineStyle::Dotted => {
            let dot = (t * 1.4).max(1.0);
            let mut dx = x;
            while dx < x + w {
                shapes.push(Shape::Rect(dx, uy, dot.min(x + w - dx), t, uc));
                dx += dot * 2.0;
            }
        }
        UnderlineStyle::Dashed => {
            let dash = (w * 0.36).max(2.0);
            let gap = (w * 0.16).max(1.0);
            let mut dx = x;
            while dx < x + w {
                shapes.push(Shape::Rect(dx, uy, dash.min(x + w - dx), t, uc));
                dx += dash + gap;
            }
        }
    }
}

/// Underlines `cells` cells from (`x`, `y`), each `w` wide, as the pane does its own: for a
/// picture of a terminal.
pub fn paint_underline(g: &mut Painter, m: &Metrics, at: (f32, f32), w: f32, cells: usize, style: UnderlineStyle, color: Hsla) {
    let mut shapes = Vec::new();
    for i in 0..cells {
        underline(&mut shapes, style, m, i as f32 * w, w, color);
    }
    paint_shapes(g, &shapes, at);
}

fn is_box_char(c: char) -> bool {
    ('\u{2500}'..='\u{259f}').contains(&c) || ('\u{e0b0}'..='\u{e0b3}').contains(&c)
}

fn paint_shapes(g: &mut Painter, shapes: &[Shape], (ox, oy): (f32, f32)) {
    for shape in shapes {
        shape.paint(g, (ox, oy), None);
    }
}

impl Shape {
    fn extent(&self) -> (f32, f32) {
        match self {
            Self::Rect(x, _, width, ..) => (*x, x + width),
            Self::Line(points, ..) | Self::Poly(points, ..) => points.iter().fold((f32::MAX, f32::MIN), |(a, b), &(x, _)| (a.min(x), b.max(x))),
        }
    }

    fn paint(&self, g: &mut Painter, (ox, oy): (f32, f32), ink: Option<Hsla>) {
        // Shaded blocks use the same ink at different opacities.
        let color = |base: &Hsla| ink.map_or(*base, |tint| tint.opacity(base.a));
        match self {
            Shape::Rect(x, y, w, h, c) => g.paint_quad(olo_kit::fill(Bounds::new(point(px(ox + x), px(oy + y)), size(px(*w), px(*h))), color(c))),
            Shape::Line(pts, width, c) => {
                let mut b = PathBuilder::stroke(px(*width));
                for (k, &(x, y)) in pts.iter().enumerate() {
                    let pt = point(px(ox + x), px(oy + y));
                    if k == 0 { b.move_to(pt) } else { b.line_to(pt) }
                }
                if let Ok(path) = b.build() {
                    g.paint_path(path, color(c));
                }
            }
            Shape::Poly(pts, c) => {
                let mut b = PathBuilder::fill();
                for (k, &(x, y)) in pts.iter().enumerate() {
                    let pt = point(px(ox + x), px(oy + y));
                    if k == 0 { b.move_to(pt) } else { b.line_to(pt) }
                }
                b.close();
                if let Ok(path) = b.build() {
                    g.paint_path(path, color(c));
                }
            }
        }
    }
}

/// The arms of each light and heavy line of U+2500 to U+254B, left, right, up and down
/// (0 none, 1 light, 2 heavy), by their Unicode names; the dashed ones (U+2504 to U+250B)
/// are drawn apart, as dashes.
const LINES: [[u8; 4]; 76] = [
    [1, 1, 0, 0],
    [2, 2, 0, 0],
    [0, 0, 1, 1],
    [0, 0, 2, 2], // ─ ━ │ ┃
    [0; 4],
    [0; 4],
    [0; 4],
    [0; 4],
    [0; 4],
    [0; 4],
    [0; 4],
    [0; 4], // ┄ ┅ ┆ ┇ ┈ ┉ ┊ ┋
    [0, 1, 0, 1],
    [0, 2, 0, 1],
    [0, 1, 0, 2],
    [0, 2, 0, 2], // ┌ ┍ ┎ ┏
    [1, 0, 0, 1],
    [2, 0, 0, 1],
    [1, 0, 0, 2],
    [2, 0, 0, 2], // ┐ ┑ ┒ ┓
    [0, 1, 1, 0],
    [0, 2, 1, 0],
    [0, 1, 2, 0],
    [0, 2, 2, 0], // └ ┕ ┖ ┗
    [1, 0, 1, 0],
    [2, 0, 1, 0],
    [1, 0, 2, 0],
    [2, 0, 2, 0], // ┘ ┙ ┚ ┛
    [0, 1, 1, 1],
    [0, 2, 1, 1],
    [0, 1, 2, 1],
    [0, 1, 1, 2],
    [0, 1, 2, 2],
    [0, 2, 2, 1],
    [0, 2, 1, 2],
    [0, 2, 2, 2], // ├ ┝ ┞ ┟ ┠ ┡ ┢ ┣
    [1, 0, 1, 1],
    [2, 0, 1, 1],
    [1, 0, 2, 1],
    [1, 0, 1, 2],
    [1, 0, 2, 2],
    [2, 0, 2, 1],
    [2, 0, 1, 2],
    [2, 0, 2, 2], // ┤ ┥ ┦ ┧ ┨ ┩ ┪ ┫
    [1, 1, 0, 1],
    [2, 1, 0, 1],
    [1, 2, 0, 1],
    [2, 2, 0, 1],
    [1, 1, 0, 2],
    [2, 1, 0, 2],
    [1, 2, 0, 2],
    [2, 2, 0, 2], // ┬ ┭ ┮ ┯ ┰ ┱ ┲ ┳
    [1, 1, 1, 0],
    [2, 1, 1, 0],
    [1, 2, 1, 0],
    [2, 2, 1, 0],
    [1, 1, 2, 0],
    [2, 1, 2, 0],
    [1, 2, 2, 0],
    [2, 2, 2, 0], // ┴ ┵ ┶ ┷ ┸ ┹ ┺ ┻
    [1, 1, 1, 1],
    [2, 1, 1, 1],
    [1, 2, 1, 1],
    [2, 2, 1, 1],
    [1, 1, 2, 1],
    [1, 1, 1, 2],
    [1, 1, 2, 2],
    [2, 1, 2, 1], // ┼ ┽ ┾ ┿ ╀ ╁ ╂ ╃
    [1, 2, 2, 1],
    [2, 1, 1, 2],
    [1, 2, 1, 2],
    [2, 2, 2, 1],
    [2, 2, 1, 2],
    [2, 1, 2, 2],
    [1, 2, 2, 2],
    [2, 2, 2, 2], // ╄ ╅ ╆ ╇ ╈ ╉ ╊ ╋
];

/// The same of U+2574 to U+257F: half lines, and lines light one half and heavy the other.
const HALVES: [[u8; 4]; 12] = [
    [1, 0, 0, 0],
    [0, 0, 1, 0],
    [0, 1, 0, 0],
    [0, 0, 0, 1], // ╴ ╵ ╶ ╷
    [2, 0, 0, 0],
    [0, 0, 2, 0],
    [0, 2, 0, 0],
    [0, 0, 0, 2], // ╸ ╹ ╺ ╻
    [1, 2, 0, 0],
    [0, 0, 1, 2],
    [2, 1, 0, 0],
    [0, 0, 2, 1], // ╼ ╽ ╾ ╿
];

/// Box character `c` drawn in the cell at (`rx`, `ry`), `rw` × `rh`, on the device's pixel
/// grid, so a run of them joins as one line. False for a diagonal, which the font draws.
fn draw_box(out: &mut Vec<Shape>, (rx, ry, rw, rh): (f32, f32, f32, f32), c: char, color: Hsla, scale: f32) -> bool {
    let one = 1.0 / scale;
    let snap = |v: f32| (v * scale).round() / scale;
    let light = (rw / 8.0 * scale).round().max(1.0) / scale;
    let heavy = light * 2.0;
    let (cx, cy) = (rx + rw / 2.0, ry + rh / 2.0);
    let (x1, y1) = (rx + rw, ry + rh);
    let mut fill = |x0: f32, y0: f32, x1_: f32, y1_: f32| out.push(Shape::Rect(x0, y0, (x1_ - x0).max(0.0), (y1_ - y0).max(0.0), color));
    let seg = |fill: &mut dyn FnMut(f32, f32, f32, f32), l: f32, rgt: f32, u: f32, d: f32| {
        let hy = |t: f32| snap(cy - t / 2.0);
        let vx = |t: f32| snap(cx - t / 2.0);
        if l > 0.0 {
            let t = u.max(d).max(l);
            fill(rx, hy(l), vx(t) + t, hy(l) + l);
        }
        if rgt > 0.0 {
            fill(vx(u.max(d).max(rgt)), hy(rgt), x1, hy(rgt) + rgt);
        }
        if u > 0.0 {
            let t = l.max(rgt).max(u);
            fill(vx(u), ry, vx(u) + u, hy(t) + t);
        }
        if d > 0.0 {
            fill(vx(d), hy(l.max(rgt).max(d)), vx(d) + d, y1);
        }
    };
    let (n, h) = (light, heavy);
    let code = c as u32;
    // (Dashed: two, three or four dashes a cell where the solid line of their weight is,
    // each gap halved at the cell's ends, so a run of them is one line of even dashes.
    // U+2504 to U+250B: triple then quadruple; U+254C to U+254F: double; each light and
    // heavy across, then light and heavy down.)
    let dashed = match code {
        0x2504..=0x250b => Some((3 + (code - 0x2504) / 4, (code - 0x2504) % 4)),
        0x254c..=0x254f => Some((2, code - 0x254c)),
        _ => None,
    };
    if let Some((count, kind)) = dashed {
        let t = if kind % 2 == 0 { n } else { h };
        let across = kind < 2;
        let (from, len) = if across { (rx, rw) } else { (ry, rh) };
        // (Never more dashes than fit with a gap of a pixel between: four in a cell seven
        // pixels wide, as the terminal's is at 1×, are three, and never a solid line.)
        let count = count.min(((len * scale).round() / 2.0).floor().max(1.0) as u32);
        let part = (len * scale).round() / count as f32;
        // (The gap a light line's width at either weight, as a heavy one's left two-pixel
        // dashes in a cell of twelve at 1.5×; never wider than the dash.)
        let gap = (n * scale).round().max(1.0).min((part / 2.0).floor());
        let at = |v: f32| snap(v - t / 2.0);
        for i in 0..count {
            let a = from + ((i as f32 * part).round() + (gap / 2.0).floor()) / scale;
            let b = from + (((i + 1) as f32 * part).round() - (gap / 2.0).ceil()) / scale;
            if across {
                fill(a, at(cy), b, at(cy) + t);
            } else {
                fill(at(cx), a, at(cx) + t, b);
            }
        }
        return true;
    }
    let arms = match code {
        0x2500..=0x254b => Some(LINES[(code - 0x2500) as usize]),
        0x2574..=0x257f => Some(HALVES[(code - 0x2574) as usize]),
        _ => None,
    };
    if let Some(arms) = arms {
        let w = |a: u8| [0.0, n, h][usize::from(a)];
        seg(&mut fill, w(arms[0]), w(arms[1]), w(arms[2]), w(arms[3]));
        return true;
    }
    match code {
        0x256d..=0x2570 => {
            let (hx, vy) = match code {
                0x256d => (1.0, 1.0),
                0x256e => (-1.0, 1.0),
                0x256f => (-1.0, -1.0),
                _ => (1.0, -1.0),
            };
            let c_ = (snap(cx - n / 2.0) + n / 2.0, snap(cy - n / 2.0) + n / 2.0);
            let radius = (rw / 2.0).min(rh / 2.0);
            let arc = (c_.0 + hx * radius, c_.1 + vy * radius);
            let mut pts = vec![(c_.0, if vy > 0.0 { y1 } else { ry })];
            for k in 0..=12 {
                let t = k as f32 / 12.0 * std::f32::consts::FRAC_PI_2;
                pts.push((arc.0 - hx * radius * t.cos(), arc.1 - vy * radius * t.sin()));
            }
            pts.push((if hx > 0.0 { x1 } else { rx }, c_.1));
            out.push(Shape::Line(pts, n, color));
        }
        // Double lines, and single ones that meet them. Where arms meet, a line stops short
        // (inner) or runs on to the corner (outer) depending on whether another arm is on
        // its side.
        0x2550..=0x256c => {
            // ═ and ║, then ┌ ┐ └ ┘ ├ ┤ ┬ ┴ ┼ in threes: double across, double down and
            // double both ways.
            let (shape, way) = match code {
                0x2550 => ('─', 2),
                0x2551 => ('│', 2),
                _ => (['┌', '┐', '└', '┘', '├', '┤', '┬', '┴', '┼'][(code - 0x2552) as usize / 3], (code - 0x2552) % 3),
            };
            let [al, ar, au, ad] = LINES[shape as usize - 0x2500].map(|arm| arm > 0);
            let (across, down) = (way != 1, way != 0);
            // (A double line is two, one on each side of the middle.)
            let sides = |double: bool| -> &'static [i8] { if double { &[-1, 1] } else { &[0] } };
            // Reserve a pixel between the two strokes. At the smallest
            // text size a four-pixel cell has only one pixel to spare.
            let (width, height) = ((rw * scale).round(), (rh * scale).round());
            let room = width.min(height);
            let stroke = (light * scale).round().min((room / 3.).floor()).max(1.);
            let gap = (stroke * 1.5).round().min(((room - stroke) / 2.).floor()) / scale;
            let (ga, gd) = (if across { gap } else { 0. }, if down { gap } else { 0. });
            let middle = |from: f32, len: f32| from + ((len - stroke) / 2.).round() / scale;
            // Where the lines down and across are, and how thick. A single one is ─ or │.
            let (x, tx) = if down { (middle(rx, width), stroke / scale) } else { (snap(cx - n / 2.0), n) };
            let (y, ty) = if across { (middle(ry, height), stroke / scale) } else { (snap(cy - n / 2.0), n) };
            for &side in sides(across) {
                let y = y + f32::from(side) * gap;
                let stops = match side {
                    -1 => au,
                    1 => ad,
                    // (A single line stops at a double one that runs past it.)
                    _ => au && ad && !(al && ar),
                };
                let inner = if stops { gd } else { -gd };
                if ar {
                    fill(x + inner, y, x1, y + ty);
                }
                if al {
                    fill(rx, y, x - inner + tx, y + ty);
                }
            }
            for &side in sides(down) {
                let x = x + f32::from(side) * gap;
                let stops = match side {
                    -1 => al,
                    1 => ar,
                    _ => al && ar && !(au && ad),
                };
                let inner = if stops { ga } else { -ga };
                if ad {
                    fill(x, y + inner, x + tx, y1);
                }
                if au {
                    fill(x, ry, x + tx, y - inner + ty);
                }
            }
        }
        0x2580 => fill(rx, ry, x1, snap(cy)),
        0x2581..=0x2588 => {
            let e = (code - 0x2580) as f32;
            fill(rx, snap(y1 - rh * e / 8.0), x1, y1);
        }
        0x2589 | 0x2595 => {
            // These complementary blocks share an edge. Rounding 3.5
            // up to 4 would erase the last column of a four-pixel cell.
            let width = (rw * scale).round();
            let split = rx + (width * 7. / 8.).round().min(width - 1.) / scale;
            if code == 0x2589 { fill(rx, ry, split, y1) } else { fill(split, ry, x1, y1) }
        }
        0x258a..=0x258f => {
            let e = (0x2590 - code) as f32;
            fill(rx, ry, snap(rx + rw * e / 8.0), y1);
        }
        0x2590 => fill(snap(cx), ry, x1, y1),
        0x2591..=0x2593 => {
            let a = [0.25, 0.5, 0.75][(code - 0x2591) as usize];
            out.push(Shape::Rect(rx, ry, rw, rh, color.opacity(a)));
        }
        0x2594 => fill(rx, ry, x1, snap(ry + rh / 8.0)),
        0x2596..=0x259f => {
            let q = [0b0010, 0b0001, 0b1000, 0b1011, 0b1001, 0b1110, 0b1101, 0b0100, 0b0110, 0b0111][(code - 0x2596) as usize];
            let (mx, my) = (snap(cx), snap(cy));
            let quads = [(rx, ry, mx, my), (mx, ry, x1, my), (rx, my, mx, y1), (mx, my, x1, y1)];
            for (i, (a, b, c2, d)) in quads.into_iter().enumerate() {
                if q & (0b1000 >> i) != 0 {
                    fill(a, b, c2, d);
                }
            }
        }
        0xe0b0 => out.push(Shape::Poly(vec![(rx, ry), (x1, cy), (rx, y1)], color)),
        0xe0b2 => out.push(Shape::Poly(vec![(x1, ry), (x1, y1), (rx, cy)], color)),
        0xe0b1 => out.push(Shape::Line(vec![(rx, ry), (x1 - one, cy), (rx, y1)], light, color)),
        0xe0b3 => out.push(Shape::Line(vec![(x1, ry), (rx + one, cy), (x1, y1)], light, color)),
        // (Never a cross for a character not drawn here: the font's own.)
        _ => return false,
    }
    true
}

#[cfg(test)]
mod appearance_tests;

#[cfg(test)]
mod image_tests {
    use super::*;
    #[test]
    fn source_crop_pixel_extents_and_fractional_offsets() {
        let p = ImagePlacement {
            image_id: 1,
            image_generation: 1,
            placement_id: 1,
            layer: ImageLayer::AboveText,
            z: 1,
            viewport_col: 2,
            viewport_row: 1,
            grid_cols: 3,
            grid_rows: 2,
            cell_offset_x: 3,
            cell_offset_y: 6,
            pixel_width: 12,
            pixel_height: 9,
            source_x: 2,
            source_y: 4,
            source_width: 2,
            source_height: 2,
        };

        let r = image_rect(&p, (10., 20.), (6., 12.), 1.5);
        assert_eq!(r, Bounds::new(point(px(24.), px(36.)), size(px(8.), px(6.))));
        assert_eq!(image_texture_bounds(&p, r, 8., 8.), Some(Bounds::new(point(px(16.), px(24.)), size(px(32.), px(24.)))));
        assert!(rgba_to_render_image(&[0; 3], 1, 1).is_none());
        assert!(rgba_to_render_image(&[0; 5], 1, 1).is_none());
        assert!(rgba_to_render_image(&[], u32::MAX, u32::MAX).is_none());
        assert_eq!(rgba_to_render_image(&[1, 2, 3, 255], 1, 1).unwrap().as_bytes(0).unwrap(), &[3, 2, 1, 255]);
    }
}

#[cfg(test)]
mod wheel_tests {
    use super::*;

    #[test]
    fn a_new_cell_height_realigns_scrollback_to_the_same_terminal_row() {
        let mut scroll = SmoothScroll::default();
        scroll.sync(12, 60, 400., 20.);
        scroll.pos += 6.;
        scroll.sync(12, 60, 400., 20.);
        assert_eq!(scroll.pos, 246., "a normal redraw keeps fractional movement");
        scroll.sync(12, 60, 420., 28.);
        assert_eq!(scroll.pos, 336., "do not paint 90 pixels above the new top row");
        scroll.sync(12, 60, 420., 14.);
        assert_eq!(scroll.pos, 168., "shrinking the text must not leave a gap above it");
    }

    #[test]
    fn find_discards_partial_motion_once_and_scrolls_in_whole_lines() {
        let v = PaneVisualState::default();
        v.smooth.borrow_mut().pos = 7.;
        assert_eq!(v.wheel_lines(8., 16.), 0);
        v.set_find_open(true);
        assert!(!v.smooth_enabled(true));
        assert_eq!(v.scroll_pos_bits(), 0.0f32.to_bits());
        assert_eq!(v.wheel_lines(8., 16.), 0);
        v.set_find_open(true);
        assert_eq!(v.wheel_lines(8., 16.), 1);
        v.set_find_open(false);
        assert!(v.smooth_enabled(true));
        assert!(!v.smooth_enabled(false));
    }

    /// A notch is a line whichever way it turns, what is left of one kept
    /// only for the same way.
    #[test]
    fn each_notch_is_a_line_either_way() {
        let v = PaneVisualState::default();
        let (notch, line) = (15.3, 14.5);
        assert_eq!(v.wheel_lines(2.0 * notch, line), 2);
        assert_eq!(v.wheel_lines(-notch, line), -1, "down after up");
        assert_eq!(v.wheel_lines(notch, line), 1, "up after down");
        assert_eq!(v.wheel_lines(line / 2.0, line), 0, "half a line kept");
        assert_eq!(v.wheel_lines(line / 2.0, line), 1, "and made whole");
    }
}

#[cfg(test)]
mod box_tests {
    use super::*;

    /// The rectangles box character `c` is drawn as in a cell at scale `scale`, in device
    /// pixels, or none where the font draws it.
    fn drawn(c: char, (w, h): (f32, f32), scale: f32) -> Option<Vec<[f32; 4]>> {
        let mut out = Vec::new();
        let at = (2.0 * w, 0.0);
        draw_box(&mut out, (at.0, at.1, w, h), c, olo_kit::black(), scale).then(|| {
            out.iter()
                .filter_map(|s| match s {
                    Shape::Rect(x, y, rw, rh, _) => Some([(x - at.0) * scale, (y - at.1) * scale, (x - at.0 + rw) * scale, (y - at.1 + rh) * scale].map(|v| (v * 1000.0).round() / 1000.0)),
                    _ => None,
                })
                .collect()
        })
    }

    #[test]
    fn the_right_eighth_remains_visible_at_the_minimum_cell_width() {
        for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            for width in [4., 7., 12., 20.] {
                let dw = (width * scale).ceil();
                let cell = (dw / scale, (10. * scale).ceil() / scale);
                let left = drawn('▉', cell, scale).unwrap()[0];
                let right = drawn('▕', cell, scale).unwrap()[0];
                assert_eq!(left[2], right[0], "the two blocks must meet at {width} pt, {scale}×");
                assert_eq!(right[2], dw);
                assert!(right[2] - right[0] >= 1., "missing right edge at {width} pt, {scale}×");
            }
        }
    }

    #[test]
    fn double_rules_and_corners_stay_inside_narrow_and_short_cells() {
        for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            for (w, h) in [(4., 10.), (7., 16.), (29., 8.)] {
                let (dw, dh) = ((w * scale).ceil(), (h * scale).ceil());
                let cell = (dw / scale, dh / scale);
                for c in '═'..='╬' {
                    let rects = drawn(c, cell, scale).unwrap();
                    for [x, y, end, bottom] in &rects {
                        assert!(*x >= 0. && *y >= 0. && *end <= dw && *bottom <= dh, "{c} crossed a {dw} × {dh} cell at {scale}×: {rects:?}");
                    }
                    if matches!(c, '║' | '═') {
                        let axis = usize::from(c == '═');
                        let mut strokes: Vec<_> = rects.iter().map(|r| (r[axis], r[axis + 2])).collect();
                        strokes.dedup();
                        assert_eq!(strokes.len(), 2);
                        assert!(strokes[1].0 - strokes[0].1 >= 1., "the two strokes of {c} merged at {scale}×");
                    }
                }
            }
        }
    }

    /// Python's tabulate draws tables with `╒═╤═╕`. The font drew the characters where a
    /// double line meets a single one, short of their cells, and the lines broke there.
    #[test]
    fn the_lines_of_a_table_join_from_cell_to_cell() {
        let tables = [["╒═╤═╕", "│ │ │", "╞═╪═╡", "╘═╧═╛"], ["╓─╥─╖", "║ ║ ║", "╟─╫─╢", "╙─╨─╜"], ["╔═╦═╗", "║ ║ ║", "╠═╬═╣", "╚═╩═╝"]];
        for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            for (w, h) in [(7., 16.), (8., 17.)] {
                let size = [(w * scale).ceil(), (h * scale).ceil()];
                let cell = (size[0] / scale, size[1] / scale);
                // The strokes of `c` at an edge of its cell: left, top, right or bottom.
                let at = |c: char, edge: usize| {
                    let rects = if c == ' ' { Vec::new() } else { drawn(c, cell, scale).unwrap_or_else(|| panic!("the font draws {c}")) };
                    let (along, end) = (1 - edge % 2, if edge < 2 { 0. } else { size[edge % 2] });
                    rects.iter().filter(|r| r[edge] == end).map(|r| [r[along], r[along + 2]]).collect::<Vec<_>>()
                };
                for table in tables {
                    let rows = table.map(|row| row.chars().collect::<Vec<_>>());
                    for pair in rows.iter().flat_map(|row| row.windows(2)) {
                        assert_eq!(at(pair[0], 2), at(pair[1], 0), "{pair:?} don't join in a cell of {size:?} at {scale}×");
                    }
                    for (above, below) in rows.windows(2).flat_map(|pair| pair[0].iter().zip(&pair[1])) {
                        assert_eq!(at(*above, 3), at(*below, 1), "{below} doesn't join {above} in a cell of {size:?} at {scale}×");
                    }
                }
            }
        }
    }

    /// Every character of U+2500 to U+257F is drawn as itself or left to the font: none
    /// becomes a cross that isn't one (Claude Code 2.1's dashed rules, `╌`, were two rows of
    /// `┼` over its permission box, in Olo Agent Armada's terminal and Rex's), and a run of
    /// dashed ones is one line of even dashes where the solid line of their weight is, at
    /// 1×, 1.5× and 2×.
    #[test]
    fn a_box_character_is_drawn_as_itself_or_by_the_font_never_as_a_cross() {
        // (Cells as the metrics make them: whole device pixels. Seven wide is the terminal's
        // at 1×, too narrow for four dashes and their gaps: they were drawn solid.)
        for (scale, cell) in [(1.0, (7.0, 15.0)), (1.0, (8.0, 17.0)), (1.5, (22.0 / 3.0, 23.0 / 1.5)), (1.5, (8.0, 26.0 / 1.5)), (2.0, (7.0, 15.0)), (2.0, (8.0, 17.0))] {
            let mut by_font = Vec::new();
            for c in ('\u{2500}'..='\u{257f}').chain('\u{2580}'..='\u{259f}') {
                let Some(rects) = drawn(c, cell, scale) else {
                    by_font.push(c);
                    continue;
                };
                assert!(!rects.is_empty() || ('\u{256d}'..='\u{2570}').contains(&c), "{c} drew nothing at {scale}×");
                let (dw, dh) = (cell.0 * scale, cell.1 * scale);
                // (An arm: drawn from about the middle to that edge of the cell; a double
                // line's two strokes lie either side of the middle.)
                let near = dw / 4.0;
                let (across, down) = (|r: &[f32; 4]| r[1] < dh / 2.0 + near && r[3] > dh / 2.0 - near, |r: &[f32; 4]| r[0] < dw / 2.0 + near && r[2] > dw / 2.0 - near);
                let reaches = |edge: usize| match edge {
                    0 => rects.iter().any(|r| r[0] <= 0.0 && across(r)),
                    1 => rects.iter().any(|r| r[2] >= dw && across(r)),
                    2 => rects.iter().any(|r| r[1] <= 0.0 && down(r)),
                    _ => rects.iter().any(|r| r[3] >= dh && down(r)),
                };
                let cross = ('┼'..='╋').contains(&c) || ('╪'..='╬').contains(&c);
                if ('\u{2500}'..='\u{257f}').contains(&c) {
                    assert_eq!((0..4).all(reaches), cross, "{c} (U+{:04X}) {} a cross at {scale}×", c as u32, if cross { "isn't drawn as" } else { "is drawn as" });
                }
            }
            assert_eq!(by_font.iter().collect::<String>(), "╱╲╳", "at {scale}×: the font is left to draw other box characters than the diagonals");

            // Dashed: across, light and heavy, where ─ and ━ are; down, where │ and ┃ are.
            for (dashes, count) in [("╌╍╎╏", 2), ("┄┅┆┇", 3), ("┈┉┊┋", 4)] {
                for (k, (dash, solid)) in dashes.chars().zip("─━│┃".chars()).enumerate() {
                    let across = k < 2;
                    let rects = drawn(dash, cell, scale).expect("a dashed line wasn't drawn");
                    // (As many as fit with a pixel's gap each: never one solid line.)
                    let len = (if across { cell.0 } else { cell.1 } * scale).round();
                    let count = count.min((len / 2.0) as usize);
                    assert!(count >= 2 && rects.len() == count, "{dash} at {scale}× in a cell of {cell:?}: {rects:?}");
                    let line = drawn(solid, cell, scale).unwrap()[0];
                    let (pos, along) = if across { ((1, 3), (0, 2)) } else { ((0, 2), (1, 3)) };
                    assert!(rects.iter().all(|r| (r[pos.0], r[pos.1]) == (line[pos.0], line[pos.1])), "{dash} isn't where {solid} is at {scale}×: {rects:?}, {line:?}");
                    // (Its gaps, inside the cell and across its end into the next, alike to a
                    // pixel; every dash longer than a gap.)
                    let mut gaps: Vec<f32> = rects.windows(2).map(|w| w[1][along.0] - w[0][along.1]).collect();
                    gaps.push(rects[0][along.0] + len - rects[count - 1][along.1]);
                    let (least, most) = gaps.iter().fold((f32::MAX, 0.0f32), |(a, b), g| (a.min(*g), b.max(*g)));
                    assert!(least >= 1.0 && most - least <= 1.0, "{dash}'s gaps at {scale}×: {gaps:?}");
                    assert!(rects.iter().all(|r| r[along.1] - r[along.0] >= least), "{dash}'s dashes are shorter than its gaps at {scale}×: {rects:?}");
                }
            }
        }
    }
}
