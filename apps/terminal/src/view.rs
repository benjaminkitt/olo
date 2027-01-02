//! Drawing the terminal grid and turning keys and the mouse into bytes for
//! the program inside.
//!
//! Every cell sits on a grid snapped to device pixels: each character's
//! glyph is placed at its own cell (wide characters centred in their two),
//! from whichever font has it; box-drawing and block characters are drawn
//! as shapes so lines join seamlessly.
//!
//! Each row is worked out once (`RowCache`): a frame compares each row's
//! cells with those it was drawn from and lays out again only rows that
//! changed (an agent's spinner, a line typed); the rest are painted as
//! they were, their glyphs straight from where the atlas had them
//! (`Painter::paint_glyph_run`), so a frame neither resolves colours, lays
//! out nor looks up glyphs for the screen again. A row laid out is the
//! same wherever it is, so when the screen scrolls (output, the
//! scrollback) each row is found where it was: only the rows new to the
//! screen are laid out. The cursor, the hovered link and pictures are
//! drawn live over them.

use std::{
    cell::{Cell as StdCell, RefCell},
    collections::HashMap,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use alacritty_terminal::{
    grid::{Dimensions, Scroll},
    index::{Column, Line, Point, Side},
    selection::{Selection, SelectionRange, SelectionType},
    term::{
        Term, TermDamage, TermMode,
        cell::{Cell, Flags},
        color::COUNT,
    },
    vte::ansi::{Color, CursorShape, NamedColor, Rgb},
};
use olo_kit::{Bounds, ContentMask, FontId, GlyphId, GlyphRun, Hsla, Modifiers, Painter, PathBuilder, Pixels, RenderImage, TextRun, point, px, size, style};

use crate::{
    colors::{Scheme, mix},
    graphics, links,
    session::{Session, Size, Source},
};

/// An emulator colour as the kit's.
pub fn hsla(c: Rgb) -> Hsla {
    style::c([c.r, c.g, c.b, 255])
}

/// Space between the window edge and the text, in logical pixels: across,
/// a window's inset, so the text is under the menu bar's first title and
/// the tabs' icons; less down, as a cell's line box already has some.
pub const PAD: (f32, f32) = (olo_kit_base::metrics::WINDOW_INSET, 6.0);

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Metrics {
    pub size: f32,
    /// Cell size, a whole number of device pixels.
    pub cell: (f32, f32),
    /// The font's own advance.
    advance: f32,
    /// A cell's top to its baseline, on a device pixel.
    baseline: f32,
    /// The font's line box (ascent and descent).
    row: f32,
    pub scale: f32,
}

impl Metrics {
    pub fn new(scale: f32, size: f32, font: &olo_kit::Font) -> Metrics {
        let ts = olo_kit::text_system();
        let id = ts.resolve_font(font);
        let fs = px(size);
        let advance = ts.advance(id, fs, 'M').map_or(size * 0.6, |a| f32::from(a.width));
        let ascent = f32::from(ts.ascent(id, fs));
        let descent = f32::from(ts.descent(id, fs)).abs();
        let row = ascent + descent;
        let snap = |v: f32| (v * scale).ceil() / scale;
        let cell = (snap(advance), snap(row));
        // The font's line box centred in the (slightly taller) cell, its
        // baseline on a device pixel.
        let baseline = (((cell.1 - row) / 2.0 + ascent) * scale).round() / scale;
        Metrics { size, cell, advance, baseline, row, scale }
    }

    /// Cell size in device pixels, for the PTY's pixel-size report.
    pub fn device_cell(&self) -> (u16, u16) {
        ((self.cell.0 * self.scale).round() as u16, (self.cell.1 * self.scale).round() as u16)
    }

    /// How many cells fit in `w`×`h`.
    pub fn grid_size(&self, w: f32, h: f32) -> Size {
        Size { cols: (((w - 2.0 * PAD.0) / self.cell.0).floor() as usize).max(2), rows: (((h - 2.0 * PAD.1) / self.cell.1).floor() as usize).max(1) }
    }

    /// Content size for a `cols`×`rows` g.
    pub fn content_size(&self, cols: usize, rows: usize) -> (f32, f32) {
        ((cols as f32 * self.cell.0 + 2.0 * PAD.0).ceil(), (rows as f32 * self.cell.1 + 2.0 * PAD.1).ceil())
    }
}

/// A screen's background and text colours as it draws them (a program
/// may have changed them).
pub fn screen_colors(s: &Session, scheme: &Scheme) -> (Hsla, Hsla) {
    // (Its own while being reflowed, the scheme's.)
    let term = if s.reflowing() { s.term.try_lock_unfair() } else { Some(s.term.lock()) };
    let scheme_only = alacritty_terminal::term::color::Colors::default();
    let colors = term.as_ref().map_or(&scheme_only, |t| t.colors());
    let named = |n| hsla(scheme.resolve(Color::Named(n), colors));
    (named(NamedColor::Background), named(NamedColor::Foreground))
}

/// Mouse state between events.
#[derive(Default)]
pub struct Mouse {
    /// When, where and how many times the button last went down.
    last_click: Option<(std::time::Instant, Point, u8)>,
    selecting: bool,
    /// Buttons reported down, in press order, with their last reported cells.
    reporting: Vec<(u8, Point, usize)>,
    last_cell: Option<Point>,
    /// Scroll that hasn't added up to a whole line yet.
    scroll: f32,
    /// The link under the pointer while ⌘ is held: its cells and target.
    pub hover: Option<Hover>,
    queued_hover: Option<PathCandidates>,
    link_press: Option<LinkPress>,
    probing_link: Option<(u64, LinkPoint)>,
}

/// What a screen keeps between frames for drawing: its rows as last laid
/// out, its pictures, where it is.
#[derive(Default)]
pub struct Pane {
    rows: RefCell<RowCache>,
    /// Pictures by placement, with the image generation and source they
    /// were made from.
    images: RefCell<HashMap<u32, (u64, [u32; 4], Arc<RenderImage>)>>,
    /// Where the screen was last drawn, in the g.
    pub bounds: StdCell<Bounds<Pixels>>,
    /// The frame drawn while the screen is being reflowed (`Session::resize`).
    last: RefCell<Option<Frame>>,
    /// The rows as drawn, for link hit testing.
    pub rows_drawn: StdCell<PaintedRows>,
    painted_metrics: StdCell<Option<Metrics>>,
    /// The last scrollbar position and extent read from this tab's grid.
    scrollbar: StdCell<Option<(f32, f32, f32)>>,
}

#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) struct PaintedRows {
    shift: f32,
    extra_top: bool,
    offset: Option<usize>,
    size: Option<Size>,
}

impl PaintedRows {
    pub(crate) fn unshift(self, pos: olo_kit::Point<Pixels>) -> olo_kit::Point<Pixels> {
        point(pos.x, pos.y - px(self.shift))
    }
}

impl Pane {
    pub(crate) fn input_metrics(&self) -> Option<Metrics> {
        self.painted_metrics.get()
    }

    pub(crate) fn scrollbar_metrics(&self, s: &Session) -> Option<(f32, f32, f32)> {
        let term = if s.reflowing() { s.term.try_lock_unfair() } else { Some(s.term.lock()) };
        if let Some(term) = term {
            let history = term.grid().history_size() as f32;
            let rows = term.screen_lines() as f32;
            self.scrollbar.set(Some((history - term.grid().display_offset() as f32, rows, history + rows)));
        }
        self.scrollbar.get()
    }
}

pub(crate) fn scrollbar_scroll(s: &Source, top: f32) -> bool {
    let term = if s.reflowing() { s.term.try_lock_unfair() } else { Some(s.term.lock()) };
    let Some(mut term) = term else { return false };
    s.drain_grid_edits(&mut term);
    let history = term.grid().history_size();
    let want = history.saturating_sub(top.round().max(0.0) as usize);
    let offset = term.grid().display_offset();
    if want == offset {
        return false;
    }
    s.shared.scroll_display(&mut term, Scroll::Delta(want as i32 - offset as i32));
    true
}

/// The normal screen's scrollback scrolled by the point, as everything
/// else that scrolls: fingers, their glide and a wheel's eased notches
/// move it as far as they go (not a line at a time), past its ends against
/// The kit's rubber band (`Elastic`), springing back. alacritty's display
/// offset is its whole rows; the rest shifts the rows drawn.
#[derive(Default)]
pub(crate) struct Smooth {
    elastic: olo_kit::Elastic,
    /// How far up the scrollback, in points (0: at its end, the live
    /// screen).
    pos: f32,
    /// The display offset `pos` last set: if the terminal's is another
    /// (output came, typing scrolled it down) that's where it is.
    rows: usize,
    cell_height: f32,
}

pub(crate) struct WheelScroll {
    dy: f32,
    ch: f32,
    kind: olo_kit::ScrollKind,
    phase: olo_kit::TouchPhase,
}

impl Smooth {
    /// In step with the terminal's display offset (`display`), its ends
    /// for `history` rows above a view `view` tall, rows `ch` tall: where
    /// it's scrolled to as a scroller has it (from minus its end to zero).
    fn sync(&mut self, display: usize, history: usize, view: f32, ch: f32) -> (olo_kit::Point<Pixels>, f32) {
        if display != self.rows {
            self.pos = display as f32 * ch;
            self.rows = display;
        } else if self.cell_height != ch && self.cell_height > 0.0 {
            let fraction = (self.pos - display as f32 * self.cell_height) / self.cell_height;
            self.pos = (display as f32 + fraction) * ch;
        }
        if self.cell_height != ch {
            self.cell_height = ch;
            self.elastic = olo_kit::Elastic::default();
        }
        let max = history as f32 * ch;
        self.pos = self.pos.clamp(0.0, max);
        self.elastic.set_extent(size(px(0.0), px(max)), size(px(1.0), px(view)));
        (point(px(0.0), px(self.pos - max)), max)
    }

    pub fn wheel(&mut self, term: &mut Term<crate::session::Listener>, shared: &crate::io::Shared, WheelScroll { dy, ch, kind, phase }: WheelScroll) -> bool {
        let offset = term.grid().display_offset();
        let history = term.grid().history_size();
        let previous = self.pos;
        let (mut at, max) = self.sync(offset, history, term.screen_lines() as f32 * ch, ch);
        let elastic_moved = self.elastic.scroll(&mut at, point(px(0.0), px(dy)), kind, phase);
        self.pos = (f32::from(at.y) + max).clamp(0.0, max);
        let moved = elastic_moved || self.pos != previous;
        self.rows = ((self.pos / ch).floor() as usize).min(history);
        if self.rows != offset {
            shared.scroll_display(term, Scroll::Delta(self.rows as i32 - offset as i32));
        } else if moved {
            shared.link_generation.fetch_add(1, Ordering::Relaxed);
        }
        moved
    }
}

/// The screen's rows as last laid out, each with the cells (and
/// selection) it was laid out from. Dropped whole when anything they were
/// laid out for changes (`RowKey`).
#[derive(Default)]
struct RowCache {
    key: Option<RowKey>,
    rows: Vec<Option<CachedRow>>,
    /// Each style's font and its glyphs for printable ASCII, as found
    /// (None: not looked for yet; Some(None): the font hasn't it).
    ascii: Vec<(Style, FontId, Box<[Option<Option<GlyphId>>; 95]>)>,
    /// Where the screen's first row was in the scrollback (its history's
    /// length less the view's offset up it): how far it has scrolled.
    top: i64,
}

/// What every row is laid out for: the cell metrics and scale, the
/// colours. (Not the grid's size: a row the same but for blanks at its end
/// is laid out the same, so a resize lays out only what it changes.)
#[derive(PartialEq)]
struct RowKey {
    metrics: Metrics,
    font: Fonts,
    scheme: Scheme,
    /// The program's own colours (OSC 4, 10, 11, …).
    colors: Vec<Option<Rgb>>,
}

/// A row as laid out, relative to its top left: backgrounds, glyphs,
/// shapes (boxes, lines), and pictures' cells.
struct CachedRow {
    cells: Vec<Cell>,
    /// The columns selected in it, first and last.
    selected: Option<(usize, usize)>,
    bgs: Vec<(f32, f32, Hsla)>,
    glyphs: Vec<Glyph>,
    /// Some of its glyphs are colour emoji (painted apart: most lines
    /// have none, and aren't looked through for them at each paint).
    emoji: bool,
    /// Its glyphs as last painted (where the atlas has them).
    run: RefCell<GlyphRun>,
    shapes: Vec<Shape>,
    /// Pictures' cells: column, placement, row of the picture.
    images: Vec<(usize, u32, usize)>,
}

#[derive(Clone, Copy)]
struct Glyph {
    x: f32,
    font: FontId,
    id: GlyphId,
    size: f32,
    color: Hsla,
    emoji: bool,
}

/// What box drawing draws: rectangles (with an opacity), lines through
/// points, filled polygons; relative to the row's top left.
#[derive(Clone)]
enum Shape {
    Rect(f32, f32, f32, f32, Hsla),
    Line(Vec<(f32, f32)>, f32, Hsla),
    Poly(Vec<(f32, f32)>, Hsla),
}

/// The screen as last drawn whole, for the frames while it's reflowed.
struct Frame {
    background: Hsla,
}

/// The columns of `line` in a selection, first and last.
fn selected_in(s: &SelectionRange, line: i32) -> Option<(usize, usize)> {
    if line < s.start.line.0 || line > s.end.line.0 {
        return None;
    }
    let first = if s.start.line.0 != line && !s.is_block { 0 } else { s.start.column.0 };
    let last = if s.end.line.0 != line && !s.is_block { usize::MAX } else { s.end.column.0 };
    (first <= last).then_some((first, last))
}

#[derive(Clone)]
pub struct Hover {
    point: LinkPoint,
    cells: Vec<Point>,
    target: Option<links::Target>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct LinkPoint {
    at: Point,
    generation: u64,
    offset: usize,
}

impl Hover {
    fn none(point: LinkPoint) -> Self {
        Self { point, cells: Vec::new(), target: None }
    }

    fn visible_cells(&self, generation: u64, offset: usize) -> Option<&[Point]> {
        (self.target.is_some() && self.point.generation == generation && self.point.offset == offset).then_some(self.cells.as_slice())
    }
}

struct PathCandidates {
    point: LinkPoint,
    candidates: Vec<Hover>,
    fallback: Option<Hover>,
}

pub(crate) struct PathLookup {
    id: u64,
    paths: PathCandidates,
}

pub(crate) struct ResolvedPath {
    id: u64,
    hover: Hover,
}

impl PathLookup {
    pub(crate) fn unavailable(&self) -> ResolvedPath {
        ResolvedPath { id: self.id, hover: self.paths.fallback.clone().unwrap_or_else(|| Hover::none(self.paths.point)) }
    }

    pub(crate) fn resolve(self, cwd: impl Fn() -> Option<std::path::PathBuf>, exists: impl Fn(&Path) -> bool) -> ResolvedPath {
        let mut directory = None;
        for mut hover in self.paths.candidates {
            if let Some(links::Target::Path(path, _)) = &mut hover.target
                && let Some(full) = links::resolve_path(path, || directory.get_or_insert_with(&cwd).clone()).filter(|p| exists(p))
            {
                *path = full;
                return ResolvedPath { id: self.id, hover };
            }
        }
        ResolvedPath { id: self.id, hover: self.paths.fallback.unwrap_or_else(|| Hover::none(self.paths.point)) }
    }
}

struct LinkPress {
    point: LinkPoint,
    queued: Option<PathCandidates>,
    metrics: Metrics,
    rect: Bounds<Pixels>,
    position: olo_kit::Point<Pixels>,
    count: usize,
    mods: Mods,
    moved: Option<(olo_kit::Point<Pixels>, Mods)>,
    released: Option<(olo_kit::Point<Pixels>, Mods)>,
}

enum LinkAt {
    Ready(Hover),
    Bare(PathCandidates),
}

pub struct Output {
    pub paste: bool,
    pub context_menu: Option<olo_kit::Point<Pixels>>,
    /// A link ⌘-clicked.
    pub open: Option<links::Target>,
}

fn is_box(c: char) -> bool {
    ('\u{2500}'..='\u{259f}').contains(&c) || ('\u{e0b0}'..='\u{e0b3}').contains(&c)
}

#[derive(Clone, Copy, PartialEq)]
struct Style {
    fg: Hsla,
    bold: bool,
    italic: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Fonts {
    pub normal: olo_kit::Font,
    pub bold: olo_kit::Font,
}

impl Default for Fonts {
    fn default() -> Self {
        Self { normal: style::mono_font(olo_kit::FontWeight::NORMAL), bold: style::mono_font(olo_kit::FontWeight::BOLD) }
    }
}

fn font_for(base: &Fonts, st: Style) -> olo_kit::Font {
    let mut f = if st.bold { &base.bold } else { &base.normal }.clone();
    if st.italic {
        f.style = olo_kit::FontStyle::Italic;
        f.face_style = None;
    }
    f
}

/// Whether a colour cluster (an emoji) wants its colour glyph: a wide one
/// that isn't ASCII, one with the emoji presentation selector, a flag.
fn wants_color(cluster: &str, wide: bool) -> bool {
    let mut chars = cluster.chars();
    let Some(first) = chars.next() else { return false };
    (wide && !first.is_ascii()) || cluster.contains('\u{FE0F}') || is_regional(first)
}

fn is_regional(c: char) -> bool {
    ('\u{1F1E6}'..='\u{1F1FF}').contains(&c)
}

/// Whether `next` (a cell's text) goes on with the sequence in `prev`:
/// after a zero-width joiner, a skin tone, or a flag's second letter.
fn continues(prev: &str, next: &str) -> bool {
    let Some(first) = next.chars().next() else { return false };
    let skin = ('\u{1F3FB}'..='\u{1F3FF}').contains(&first);
    let flag = is_regional(first) && prev.chars().count() == 1 && prev.chars().all(is_regional);
    prev.ends_with('\u{200D}') || skin || flag
}

/// What [`paint`] draws a screen with.
pub struct Paint<'a> {
    pub source: &'a Source,
    pub scheme: &'a Scheme,
    pub metrics: Metrics,
    pub font: &'a Fonts,
    pub focused: bool,
    /// The link under the pointer, underlined.
    pub hover: Option<&'a Hover>,
    /// Text being composed with an input method, at the cursor.
    pub preedit: Option<&'a str>,
}

/// `text`'s glyphs (printable ASCII) in `st`'s font, from what's been
/// found already: None if the font lacks one (it's shaped, with fallback).
fn ascii_glyphs(g: &Painter, found: &mut Vec<(Style, FontId, Box<[Option<Option<GlyphId>>; 95]>)>, base: &Fonts, st: Style, text: &str) -> Option<(FontId, Vec<GlyphId>)> {
    let ts = g.text_system();
    let k = match found.iter().position(|(s, _, _)| s.bold == st.bold && s.italic == st.italic) {
        Some(k) => k,
        None => {
            found.push((st, ts.resolve_font(&font_for(base, st)), Box::new([None; 95])));
            found.len() - 1
        }
    };
    let (_, font, table) = &mut found[k];
    let mut ids = Vec::with_capacity(text.len());
    for b in text.bytes() {
        let slot = &mut table[usize::from(b - 0x20)];
        let id = *slot.get_or_insert_with(|| ts.glyph_for_char(*font, char::from(b)));
        ids.push(id?);
    }
    Some((*font, ids))
}

/// Whether a row laid out from `a` is laid out the same from `b`: the
/// same cells, or (the grid resized) the same but for blanks at the end
/// of the longer, the shorter's last cell blank too (a narrow emoji at
/// the edge borrows the cell beside it only where there is one).
fn same_cells(a: &[Cell], b: &[Cell]) -> bool {
    if a.len() == b.len() {
        return a == b;
    }
    let (short, long) = if a.len() < b.len() { (a, b) } else { (b, a) };
    let blank = Cell::default();
    long[..short.len()] == *short && short.last().is_none_or(|c| *c == blank) && long[short.len()..].iter().all(|c| *c == blank)
}

#[derive(Default)]
pub(crate) struct Painted {
    pub link: bool,
    pub caret: Option<Bounds<Pixels>>,
}

pub fn paint(g: &mut Painter, rect: Bounds<Pixels>, p: Paint, pane: &Pane) -> Painted {
    let Paint { source: s, scheme, metrics: m, font, focused, hover, preedit } = p;
    // Being reflowed to a new width: its background, while that takes (the
    // new width shows the next frame).
    let term = if s.reflowing() { s.term.try_lock_unfair() } else { Some(s.term.lock()) };
    let Some(mut term) = term else {
        if let Some(f) = &*pane.last.borrow() {
            g.paint_quad(olo_kit::fill(rect, f.background));
        }
        return Painted::default();
    };
    s.drain_grid_edits(&mut term);
    let bounds_changed = pane.bounds.replace(rect) != rect;
    // The lines changed since the screen was last drawn (alacritty's
    // damage, taken here, its only reader): the others needn't be looked
    // at. Scrolling (output, the view), a resize, a colour or a cleared
    // screen damage it all (None).
    let lines = term.screen_lines();
    let damaged: Option<Vec<bool>> = match term.damage() {
        TermDamage::Full => None,
        TermDamage::Partial(changed) => {
            let mut d = vec![false; lines];
            for l in changed {
                if let Some(x) = d.get_mut(l.line) {
                    *x = true;
                }
            }
            Some(d)
        }
    };
    term.reset_damage();
    let mut origin = (f32::from(rect.left()) + PAD.0, f32::from(rect.top()) + PAD.1);
    let history = term.grid().history_size();
    let content = term.renderable_content();
    let colors = content.colors;
    let bg_default = scheme.resolve(Color::Named(NamedColor::Background), colors);
    let background = hsla(bg_default);
    g.paint_quad(olo_kit::fill(rect, background));
    *pane.last.borrow_mut() = Some(Frame { background });
    let offset = content.display_offset as i32;
    let selection = content.selection;
    let show_cursor = content.mode.contains(TermMode::SHOW_CURSOR) && content.cursor.shape != CursorShape::Hidden;
    let cursor = content.cursor;
    let cols = term.columns();
    let rows = term.screen_lines();
    let (cw, ch) = m.cell;
    // The scrollback scrolled by the point: the rows drawn as far below
    // their places as it's scrolled past a whole row, or as it's stretched
    // past an end (on device pixels); the row above them too when part of
    // it shows. Still springing back: another frame.
    let (slide, max, seen, moving) = {
        let mut sm = s.smooth(&term);
        let (at, max) = sm.sync(offset as usize, history, rows as f32 * ch, ch);
        let (shown, moving) = sm.elastic.offset(at);
        let slide = sm.pos - offset as f32 * ch + f32::from(shown.y - at.y);
        ((slide * m.scale).round() / m.scale, max, -f32::from(shown.y), moving)
    };
    // (It scrolls itself: where it is goes in the frame's mark, for the
    // scroll check and the benchmark.)
    g.note_scroll([0.0, seen, 0.0, max]);
    if moving {
        g.paint_again_within(0.0);
    }
    let painted = PaintedRows { shift: slide, extra_top: slide > 0.0 && (offset as usize) < history, offset: Some(offset as usize), size: Some(Size { cols, rows }) };
    let metrics_changed = pane.painted_metrics.replace(Some(m)) != Some(m);
    let rows_changed = pane.rows_drawn.replace(painted) != painted;
    if bounds_changed || metrics_changed || rows_changed {
        s.shared.link_generation.fetch_add(1, Ordering::Relaxed);
    }
    let extra = usize::from(painted.extra_top);
    origin.1 += slide - extra as f32 * ch;
    // The lines drawn: from `first`, `drawn` of them.
    let first = -offset - extra as i32;
    let drawn = rows + extra;
    let at = |line: i32, col: usize| (origin.0 + col as f32 * cw, origin.1 + (line - first) as f32 * ch);
    // A cell's text and background colours (before any selection). (The
    // last pair made legible kept: colours come in runs along a row.)
    let legible_last = std::cell::Cell::new(None::<(Rgb, Rgb, Rgb)>);
    let cell_colors = |c: &Cell| {
        let mut fg = scheme.resolve(c.fg, colors);
        let mut bg = scheme.resolve(c.bg, colors);
        if c.flags.contains(Flags::DIM) {
            fg = mix(fg, bg, 0.66);
        }
        if c.flags.contains(Flags::INVERSE) {
            std::mem::swap(&mut fg, &mut bg);
        }
        // Readable whatever background the program had in mind
        // (`colors::legible`); pictures drawn in characters as they are.
        if !crate::colors::graphic(c.c) {
            fg = match legible_last.get() {
                Some((f, b, made)) if f == fg && b == bg => made,
                _ => {
                    let made = crate::colors::legible(fg, bg, crate::colors::MIN_CONTRAST);
                    legible_last.set(Some((fg, bg, made)));
                    made
                }
            };
        }
        (fg, bg)
    };
    let style_of = |c: &Cell, fg| Style { fg: hsla(fg), bold: c.flags.contains(Flags::BOLD), italic: c.flags.contains(Flags::ITALIC) };
    let spacer = |c: &Cell| c.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER);

    let key = RowKey { metrics: m, font: font.clone(), scheme: scheme.clone(), colors: (0..COUNT).map(|i| colors[i]).collect() };
    let mut cache = pane.rows.borrow_mut();
    if cache.key.as_ref() != Some(&key) {
        if cache.key.as_ref().is_none_or(|key| key.font != *font) {
            cache.ascii.clear();
        }
        cache.key = Some(key);
        cache.rows.clear();
    }
    let grid = term.grid();
    // The rows as last drawn, each to be found where it is now: moved by
    // as far as the screen scrolled (new row r was old row r + shift),
    // else as the row before was, else (twice a frame at most, when output
    // scrolls a full scrollback, which doesn't move `top`) looked for.
    let top = grid.history_size() as i64 + i64::from(first);
    let mut shift = top - std::mem::replace(&mut cache.top, top);
    let mut old = std::mem::take(&mut cache.rows);
    old.resize_with(drawn, || None);
    cache.rows.resize_with(drawn, || None);
    let mut searches = 0;
    let line_px = 1.0 / m.scale;
    for r in 0..drawn {
        let line = first + r as i32;
        let row = &grid[Line(line)];
        let cells = &row[..Column(cols.min(row.len()))];
        let selected = selection.and_then(|s| selected_in(&s, line));
        // Not damaged, where it was, the selection as it was: as drawn.
        // (The row above the screen isn't in the damage: compared.)
        if shift == 0 && r >= extra && damaged.as_ref().is_some_and(|d| d.get(r - extra) == Some(&false)) && old[r].as_ref().is_some_and(|c| c.selected == selected) {
            cache.rows[r] = old[r].take();
            continue;
        }
        let same = |c: &Option<CachedRow>| c.as_ref().is_some_and(|c| c.selected == selected && same_cells(&c.cells, cells));
        let at = |j: i64| usize::try_from(j).ok().filter(|&j| j < drawn);
        let mut was = [r as i64 + shift, r as i64].into_iter().filter_map(at).find(|&j| same(&old[j]));
        if was.is_none() && searches < 2 {
            searches += 1;
            was = (0..drawn).find(|&j| same(&old[j]));
            if let Some(j) = was {
                shift = j as i64 - r as i64;
            }
        }
        if let Some(j) = was {
            cache.rows[r] = old[j].take();
            continue;
        }
        let mut bgs: Vec<(f32, f32, Hsla)> = Vec::new();
        // Runs of text in one style, each character at its cell.
        let mut runs: Vec<Run> = Vec::new();
        let mut shapes = Vec::new();
        let mut images = Vec::new();
        let mut last_bg: Option<(usize, Rgb)> = None;
        // Emoji clusters: column, text, style, cells.
        let mut emoji: Vec<(usize, String, Style, usize)> = Vec::new();
        let mut used = vec![false; cols + 1];
        // Blank cells draw nothing: up to the last that isn't.
        let blank = Cell::default();
        let end = cells.iter().rposition(|c| *c != blank).map_or(0, |i| i + 1);
        for (col, cell) in cells[..end].iter().enumerate() {
            let flags = cell.flags;
            if spacer(cell) {
                continue;
            }
            if let Some(h) = cell.hyperlink()
                && let Some((uid, row)) = graphics::parse_uri(h.uri())
            {
                images.push((col, uid, row));
            }
            let (fg, mut bg) = cell_colors(cell);
            let wide = flags.contains(Flags::WIDE_CHAR);
            let width = if wide { 2 } else { 1 };
            // Copy includes a wide character when either cell is selected.
            if selected.is_some_and(|(first, last)| first < col + width && col <= last) {
                bg = scheme.selection;
            }
            if bg != bg_default {
                // One rectangle for a stretch of one colour.
                match (bgs.last_mut(), last_bg) {
                    (Some(b), Some((end, c))) if end == col && c == bg => {
                        b.1 += width as f32 * cw;
                    }
                    _ => bgs.push((col as f32 * cw, width as f32 * cw, hsla(bg))),
                }
                last_bg = Some((col + width, bg));
            }
            if flags.contains(Flags::HIDDEN) {
                continue;
            }
            let style = style_of(cell, fg);
            let x = col as f32 * cw;
            let w = cw * width as f32;
            if flags.intersects(Flags::ALL_UNDERLINES) {
                let uc = cell.underline_color().map(|c| hsla(scheme.resolve(c, colors))).unwrap_or(style.fg);
                let y = m.baseline + (m.row * 0.12).max(1.0);
                let t = (m.size / 12.0).round().max(1.0) * line_px.max(0.5);
                shapes.push(Shape::Rect(x, y, w, t, uc));
                if flags.contains(Flags::DOUBLE_UNDERLINE) {
                    shapes.push(Shape::Rect(x, y + 2.0 * t, w, t, uc));
                }
            }
            if flags.contains(Flags::STRIKEOUT) {
                let y = m.baseline - m.row * 0.22;
                shapes.push(Shape::Rect(x, y, w, line_px.max(0.5), style.fg));
            }
            let c = cell.c;
            if draws_nothing(c) {
                continue;
            }
            used[col] = true;
            if is_box(c) && draw_box(&mut shapes, (x, 0.0, cw, ch), c, style.fg, m.scale) {
                continue;
            }
            let mut cluster = String::from(c);
            cluster.extend(cell.zerowidth().into_iter().flatten());
            // alacritty gives each part of a sequence its own cell: join
            // skin tones, ZWJ sequences and flags back up.
            if let Some(prev) = emoji.last_mut()
                && prev.0 + prev.3 == col
                && continues(&prev.1, &cluster)
            {
                prev.1.push_str(&cluster);
                prev.3 += width;
                continue;
            }
            if wants_color(&cluster, wide) {
                emoji.push((col, cluster, style, width));
                continue;
            }
            match runs.last_mut() {
                Some(r) if r.style == style && r.next == col => {
                    r.starts.push((r.text.len(), col));
                    r.text.push_str(&cluster);
                    r.next = col + width;
                }
                _ => runs.push(Run { text: cluster, style, starts: vec![(0, col)], next: col + width }),
            }
        }
        // Lay out each run, every glyph at its character's cell.
        let mut glyphs = Vec::new();
        for Run { text, style: st, starts, .. } in &runs {
            // Printable ASCII the style's font has: each glyph straight
            // from the font at its cell, not shaped (19 µs a run, a full
            // screen of short lines 2 ms at 1×); the same as shaping gives
            // a monospaced font's own characters.
            if text.bytes().all(|b| (0x21..0x7f).contains(&b))
                && let Some(ids) = ascii_glyphs(g, &mut cache.ascii, font, *st, text)
            {
                let (font, ids) = ids;
                for (&(_, col), id) in starts.iter().zip(ids) {
                    glyphs.push(Glyph { x: col as f32 * cw, font, id, size: m.size, color: st.fg, emoji: false });
                }
                continue;
            }
            let font = font_for(font, *st);
            let run = TextRun { len: text.len(), font, color: st.fg, background_color: None, underline: None, strikethrough: None, size: None };
            let layout = g.text_system().layout_line_now(text, px(m.size), &[run]);
            for shaped in &layout.runs {
                // A cluster's glyphs after its first keep their place from it.
                let mut cluster: Option<(usize, f32)> = None;
                for g in &shaped.glyphs {
                    let k = starts.partition_point(|&(byte, _)| byte <= g.index).saturating_sub(1);
                    let (byte, col) = starts[k];
                    let gx = f32::from(g.position.x);
                    let base = match cluster {
                        Some((b, x0)) if b == byte => x0,
                        _ => {
                            cluster = Some((byte, gx));
                            gx
                        }
                    };
                    // Wider than its cell (a fallback font's): centred in it.
                    let adv = if cells.get(col).is_some_and(|c| c.flags.contains(Flags::WIDE_CHAR)) { 2.0 * cw } else { cw };
                    let glyph_w = next_x(&shaped.glyphs, g.index, layout.width).map_or(m.advance, |nx| f32::from(nx) - gx).max(0.0);
                    let centre = if (glyph_w - m.advance).abs() > 0.5 { ((adv - glyph_w) / 2.0 * m.scale).round() / m.scale } else { 0.0 };
                    let x = col as f32 * cw + (gx - base) + centre;
                    glyphs.push(Glyph { x, font: shaped.font_id, id: g.id, size: f32::from(shaped.font_size), color: st.fg, emoji: g.is_emoji });
                }
            }
        }
        // Colour emoji, two cells wide as an emoji should be: a narrow one
        // borrows a free cell beside it.
        for (col, text, st, n) in emoji {
            let span = if n == 1 && col + 1 < cols && !used[col + 1] { 2 } else { n };
            let run = TextRun { len: text.len(), font: font_for(font, st), color: st.fg, background_color: None, underline: None, strikethrough: None, size: None };
            let layout = g.text_system().layout_line_now(&text, px(m.size), &[run]);
            let w = f32::from(layout.width);
            let x0 = col as f32 * cw + ((span.min(2) as f32 * cw - w) / 2.0 * m.scale).round() / m.scale + (span.saturating_sub(2)) as f32 * cw / 2.0;
            for shaped in &layout.runs {
                for g in &shaped.glyphs {
                    glyphs.push(Glyph { x: x0 + f32::from(g.position.x), font: shaped.font_id, id: g.id, size: f32::from(shaped.font_size), color: st.fg, emoji: g.is_emoji });
                }
            }
        }
        let emoji = glyphs.iter().any(|g| g.emoji);
        cache.rows[r] = Some(CachedRow { cells: cells.to_vec(), selected, bgs, glyphs, emoji, run: RefCell::default(), shapes, images });
    }
    // The rows in one layer: one place in the scene's order for all of
    // them, not each glyph's own, worked out against everything drawn so
    // far (2 µs a glyph: 1.4 ms a frame for a screen of short lines at 1×
    // on a big display). In it every row's backgrounds are under every
    // row's text, so a glyph reaching into the next row isn't covered;
    // lines and shapes over the backgrounds. The cursor, links and
    // pictures come after, over it.
    g.paint_layer(rect, |g| {
        for (r, row) in cache.rows.iter().enumerate() {
            let Some(row) = row else { continue };
            let y = origin.1 + r as f32 * ch;
            for &(x, w, color) in &row.bgs {
                g.paint_quad(olo_kit::fill(Bounds { origin: point(px(origin.0 + x), px(y)), size: size(px(w), px(ch)) }, color));
            }
        }
        for (r, row) in cache.rows.iter().enumerate() {
            let Some(row) = row else { continue };
            let y = origin.1 + r as f32 * ch;
            paint_shapes(g, &row.shapes, (origin.0, y));
            let base = point(px(origin.0), px(y + m.baseline));
            g.paint_glyph_run(&mut row.run.borrow_mut(), base, 0, |glyph| {
                for it in row.glyphs.iter().filter(|it| !it.emoji) {
                    glyph(point(px(it.x), px(0.0)), it.font, it.id, px(it.size), it.color);
                }
            });
            if row.emoji {
                for it in row.glyphs.iter().filter(|it| it.emoji) {
                    let _ = g.paint_emoji(point(base.x + px(it.x), base.y), it.font, it.id, px(it.size));
                }
            }
        }
    });
    let image_cells: Vec<(i32, usize, u32, usize)> =
        cache.rows.iter().enumerate().filter_map(|(r, d)| Some((first + r as i32, d.as_ref()?))).flat_map(|(line, d)| d.images.iter().map(move |&(col, uid, row)| (line, col, uid, row))).collect();
    drop(cache);
    draw_images(g, s, &image_cells, pane, &at, m.cell);

    // The hovered link, underlined.
    let cursor_color = hsla(scheme.resolve(Color::Named(NamedColor::Cursor), colors));
    let link_cells = hover.and_then(|h| h.visible_cells(s.shared.link_generation.load(Ordering::Relaxed), offset as usize));
    s.shared.link_underlined.store(link_cells.is_some(), Ordering::Relaxed);
    if let Some(cells) = link_cells {
        let t = line_px.max(0.5) * 2.0;
        for p in cells {
            let (x, y) = at(p.line.0, p.column.0);
            g.paint_quad(olo_kit::fill(Bounds { origin: point(px(x), px(y + m.baseline + (m.row * 0.12).max(1.0))), size: size(px(cw), px(t)) }, cursor_color));
        }
    }
    // Text being composed: at the cursor, underlined, over what's there.
    let mut cursor_x = 0.0;
    if let Some(text) = preedit.filter(|t| !t.is_empty()) {
        let (x, y) = at(cursor.point.line.0, cursor.point.column.0);
        let fg = hsla(scheme.resolve(Color::Named(NamedColor::Foreground), colors));
        let run = TextRun { len: text.len(), font: font.normal.clone(), color: fg, background_color: None, underline: None, strikethrough: None, size: None };
        let line = g.text_system().shape_line(text.to_owned().into(), px(m.size), &[run], Some(px(cw)));
        let w = f32::from(line.width).max(cw);
        g.paint_quad(olo_kit::fill(Bounds { origin: point(px(x), px(y)), size: size(px(w), px(ch)) }, background));
        paint_at_baseline(g, &line, x, y + m.baseline);
        g.paint_quad(olo_kit::fill(Bounds { origin: point(px(x), px(y + ch - 2.0 * line_px)), size: size(px(w), px((2.0 * line_px).max(1.0))) }, fg));
        cursor_x = w;
    }
    // The cursor: a solid block when focused (with its character in the
    // background colour), an outline when not.
    let caret = (0..rows as i32).contains(&(cursor.point.line.0 + offset)).then(|| {
        let cell = &grid[cursor.point];
        let wide = !spacer(cell) && cell.flags.contains(Flags::WIDE_CHAR);
        let (x, y) = at(cursor.point.line.0, cursor.point.column.0);
        let w = if wide { cw * 2.0 } else { cw };
        Bounds { origin: point(px(x + cursor_x), px(y)), size: size(px(w), px(ch)) }
    });
    if let Some(r) = caret.filter(|_| show_cursor) {
        let cell = &grid[cursor.point];
        let (x, y, w) = (f32::from(r.origin.x), f32::from(r.origin.y), f32::from(r.size.width));
        match (focused, cursor.shape) {
            (true, CursorShape::Beam) => g.paint_quad(olo_kit::fill(Bounds { origin: r.origin, size: size(px((2.0 * line_px).max(1.0)), px(ch)) }, cursor_color)),
            (true, CursorShape::Underline) => {
                let t = 2.0 * line_px.max(0.5) * 2.0;
                g.paint_quad(olo_kit::fill(Bounds { origin: point(px(x), px(y + ch - t)), size: size(px(w), px(t)) }, cursor_color));
            }
            (true, _) => {
                g.paint_quad(olo_kit::fill(r, cursor_color));
                let c = cell.c;
                if !spacer(cell) && !draws_nothing(c) && !is_box(c) && preedit.is_none_or(str::is_empty) {
                    let st = style_of(cell, bg_default);
                    let text: String = std::iter::once(c).chain(cell.zerowidth().into_iter().flatten().copied()).collect();
                    let run = TextRun { len: text.len(), font: font_for(font, st), color: background, background_color: None, underline: None, strikethrough: None, size: None };
                    let line = g.text_system().shape_line(text.into(), px(m.size), &[run], None);
                    let lx = x + ((w - f32::from(line.width)) / 2.0 * m.scale).round() / m.scale;
                    paint_at_baseline(g, &line, lx, y + m.baseline);
                }
            }
            (false, _) => {
                let t = line_px.max(0.5);
                g.paint_quad(
                    olo_kit::outline(Bounds { origin: point(px(x + t / 2.0), px(y + t / 2.0)), size: size(px(w - t), px(ch - t)) }, cursor_color, olo_kit::BorderStyle::Solid)
                        .border_widths(px(2.0 * t)),
                );
            }
        }
    }
    // (Where it is in the scrollback: the kit's slim scroll bar over the
    // screen, ui.rs.)
    Painted { link: link_cells.is_some(), caret: caret.filter(|_| focused) }
}

/// Characters in one style on adjacent cells, laid out together.
struct Run {
    text: String,
    style: Style,
    /// Each character's byte in `text` and its column.
    starts: Vec<(usize, usize)>,
    /// The column the run goes on at.
    next: usize,
}

/// Paints `line` with its baseline at `baseline`.
fn paint_at_baseline(g: &mut Painter, line: &olo_kit::ShapedLine, x: f32, baseline: f32) {
    let h = line.ascent + line.descent;
    let _ = line.paint(point(px(x), px(baseline) - line.ascent), h, g);
}

/// Where the glyph after the ones for text byte `index` starts: the next
/// cluster's first glyph, else the line's end.
fn next_x(glyphs: &[olo_kit::ShapedGlyph], index: usize, end: Pixels) -> Option<Pixels> {
    Some(glyphs.iter().find(|g| g.index > index).map_or(end, |g| g.position.x))
}

fn paint_shapes(g: &mut Painter, shapes: &[Shape], (ox, oy): (f32, f32)) {
    for s in shapes {
        match s {
            Shape::Rect(x, y, w, h, c) => g.paint_quad(olo_kit::fill(Bounds { origin: point(px(ox + x), px(oy + y)), size: size(px(*w), px(*h)) }, *c)),
            Shape::Line(pts, width, c) => {
                let mut b = PathBuilder::stroke(px(*width));
                for (k, &(x, y)) in pts.iter().enumerate() {
                    let p = point(px(ox + x), px(oy + y));
                    if k == 0 { b.move_to(p) } else { b.line_to(p) }
                }
                if let Ok(path) = b.build() {
                    g.paint_path(path, *c);
                }
            }
            Shape::Poly(pts, c) => {
                let mut b = PathBuilder::fill();
                for (k, &(x, y)) in pts.iter().enumerate() {
                    let p = point(px(ox + x), px(oy + y));
                    if k == 0 { b.move_to(p) } else { b.line_to(p) }
                }
                b.close();
                if let Ok(path) = b.build() {
                    g.paint_path(path, *c);
                }
            }
        }
    }
}

/// The arms of each line from U+2500 to U+254B: left, right, up and down
/// (0 none, 1 light, 2 heavy). The dashed ones have none here.
#[rustfmt::skip]
const LINES: [[u8; 4]; 76] = [
    [1, 1, 0, 0], [2, 2, 0, 0], [0, 0, 1, 1], [0, 0, 2, 2], // ─ ━ │ ┃
    [0; 4], [0; 4], [0; 4], [0; 4], [0; 4], [0; 4], [0; 4], [0; 4], // ┄ ┅ ┆ ┇ ┈ ┉ ┊ ┋
    [0, 1, 0, 1], [0, 2, 0, 1], [0, 1, 0, 2], [0, 2, 0, 2], // ┌ ┍ ┎ ┏
    [1, 0, 0, 1], [2, 0, 0, 1], [1, 0, 0, 2], [2, 0, 0, 2], // ┐ ┑ ┒ ┓
    [0, 1, 1, 0], [0, 2, 1, 0], [0, 1, 2, 0], [0, 2, 2, 0], // └ ┕ ┖ ┗
    [1, 0, 1, 0], [2, 0, 1, 0], [1, 0, 2, 0], [2, 0, 2, 0], // ┘ ┙ ┚ ┛
    [0, 1, 1, 1], [0, 2, 1, 1], [0, 1, 2, 1], [0, 1, 1, 2], // ├ ┝ ┞ ┟
    [0, 1, 2, 2], [0, 2, 2, 1], [0, 2, 1, 2], [0, 2, 2, 2], // ┠ ┡ ┢ ┣
    [1, 0, 1, 1], [2, 0, 1, 1], [1, 0, 2, 1], [1, 0, 1, 2], // ┤ ┥ ┦ ┧
    [1, 0, 2, 2], [2, 0, 2, 1], [2, 0, 1, 2], [2, 0, 2, 2], // ┨ ┩ ┪ ┫
    [1, 1, 0, 1], [2, 1, 0, 1], [1, 2, 0, 1], [2, 2, 0, 1], // ┬ ┭ ┮ ┯
    [1, 1, 0, 2], [2, 1, 0, 2], [1, 2, 0, 2], [2, 2, 0, 2], // ┰ ┱ ┲ ┳
    [1, 1, 1, 0], [2, 1, 1, 0], [1, 2, 1, 0], [2, 2, 1, 0], // ┴ ┵ ┶ ┷
    [1, 1, 2, 0], [2, 1, 2, 0], [1, 2, 2, 0], [2, 2, 2, 0], // ┸ ┹ ┺ ┻
    [1, 1, 1, 1], [2, 1, 1, 1], [1, 2, 1, 1], [2, 2, 1, 1], // ┼ ┽ ┾ ┿
    [1, 1, 2, 1], [1, 1, 1, 2], [1, 1, 2, 2], [2, 1, 2, 1], // ╀ ╁ ╂ ╃
    [1, 2, 2, 1], [2, 1, 1, 2], [1, 2, 1, 2], [2, 2, 2, 1], // ╄ ╅ ╆ ╇
    [2, 2, 1, 2], [2, 1, 2, 2], [1, 2, 2, 2], [2, 2, 2, 2], // ╈ ╉ ╊ ╋
];

/// The same for U+2574 to U+257F: half lines, and lines that are light in
/// one half and heavy in the other.
#[rustfmt::skip]
const HALVES: [[u8; 4]; 12] = [
    [1, 0, 0, 0], [0, 0, 1, 0], [0, 1, 0, 0], [0, 0, 0, 1], // ╴ ╵ ╶ ╷
    [2, 0, 0, 0], [0, 0, 2, 0], [0, 2, 0, 0], [0, 0, 0, 2], // ╸ ╹ ╺ ╻
    [1, 2, 0, 0], [0, 0, 1, 2], [2, 1, 0, 0], [0, 0, 2, 1], // ╼ ╽ ╾ ╿
];

/// Box drawing (U+2500 to U+257F), blocks (U+2580 to U+259F) and the
/// Powerline arrows, drawn to the cell (`x, y, w, h`) so adjacent cells
/// connect exactly. False for a diagonal, which the font draws.
fn draw_box(out: &mut Vec<Shape>, (rx, ry, rw, rh): (f32, f32, f32, f32), c: char, color: Hsla, scale: f32) -> bool {
    let one = 1.0 / scale;
    let snap = |v: f32| (v * scale).round() / scale;
    let light = (rw / 8.0 * scale).round().max(1.0) / scale;
    let heavy = light * 2.0;
    let (cx, cy) = (rx + rw / 2.0, ry + rh / 2.0);
    let (x1, y1) = (rx + rw, ry + rh);
    let mut fill = |x0: f32, y0: f32, x1: f32, y1: f32| out.push(Shape::Rect(x0, y0, x1 - x0, y1 - y0, color));
    let code = c as u32;
    // Lines: which of left/right/up/down are drawn, and how thick.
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
    // Dashes, two to four in a cell, where the solid line of their weight
    // is. Each end of the cell has half a gap, so a run of cells is one
    // even line. (Light then heavy across, then light and heavy down.)
    let dashed = match code {
        0x2504..=0x250b => Some((3 + (code - 0x2504) / 4, (code - 0x2504) % 4)),
        0x254c..=0x254f => Some((2, code - 0x254c)),
        _ => None,
    };
    if let Some((count, kind)) = dashed {
        let t = if kind % 2 == 0 { n } else { h };
        let across = kind < 2;
        let (from, len) = if across { (rx, rw) } else { (ry, rh) };
        // (No more dashes than fit with a pixel between them, and no gap
        // wider than a dash.)
        let count = count.min(((len * scale).round() / 2.0).floor().max(1.0) as u32);
        let part = (len * scale).round() / count as f32;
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
        let [left, right, up, down] = arms.map(|arm| [0.0, n, h][usize::from(arm)]);
        seg(&mut fill, left, right, up, down);
        return true;
    }
    match code {
        // Rounded corners: straight arms meeting a quarter circle.
        0x256d..=0x2570 => {
            let (hx, vy) = match code {
                0x256d => (1.0, 1.0),
                0x256e => (-1.0, 1.0),
                0x256f => (-1.0, -1.0),
                _ => (1.0, -1.0),
            };
            let c = (snap(cx - n / 2.0) + n / 2.0, snap(cy - n / 2.0) + n / 2.0);
            let radius = (rw / 2.0).min(rh / 2.0);
            let arc = (c.0 + hx * radius, c.1 + vy * radius);
            let mut pts = vec![(c.0, if vy > 0.0 { y1 } else { ry })];
            for k in 0..=12 {
                let t = k as f32 / 12.0 * std::f32::consts::FRAC_PI_2;
                pts.push((arc.0 - hx * radius * t.cos(), arc.1 - vy * radius * t.sin()));
            }
            pts.push((if hx > 0.0 { x1 } else { rx }, c.1));
            out.push(Shape::Line(pts, n, color));
        }
        // Double lines, and single ones that meet them. Where arms meet, a
        // line stops short (inner) or runs on to the corner (outer)
        // depending on whether another arm is on its side.
        0x2550..=0x256c => {
            // ═ and ║, then ┌ ┐ └ ┘ ├ ┤ ┬ ┴ ┼ in threes: double across,
            // double down and double both ways.
            let (shape, way) = match code {
                0x2550 => ('─', 2),
                0x2551 => ('│', 2),
                _ => (['┌', '┐', '└', '┘', '├', '┤', '┬', '┴', '┼'][(code - 0x2552) as usize / 3], (code - 0x2552) % 3),
            };
            let [al, ar, au, ad] = LINES[shape as usize - 0x2500].map(|arm| arm > 0);
            let (across, down) = (way != 1, way != 0);
            // (A double line is two, one on each side of the middle.)
            let sides = |double: bool| -> &'static [i8] { if double { &[-1, 1] } else { &[0] } };
            let g = snap(light * 1.5).max(light * 1.5);
            let (ga, gd) = (if across { g } else { 0.0 }, if down { g } else { 0.0 });
            let c = (snap(cx - n / 2.0), snap(cy - n / 2.0));
            for &side in sides(across) {
                let y = c.1 + f32::from(side) * g;
                let stops = match side {
                    -1 => au,
                    1 => ad,
                    // (A single line stops at a double one that runs past it.)
                    _ => au && ad && !(al && ar),
                };
                let inner = if stops { gd } else { -gd };
                if ar {
                    fill(c.0 + inner, y, x1, y + n);
                }
                if al {
                    fill(rx, y, c.0 - inner + n, y + n);
                }
            }
            for &side in sides(down) {
                let x = c.0 + f32::from(side) * g;
                let stops = match side {
                    -1 => al,
                    1 => ar,
                    _ => al && ar && !(au && ad),
                };
                let inner = if stops { ga } else { -ga };
                if ad {
                    fill(x, c.1 + inner, x + n, y1);
                }
                if au {
                    fill(x, ry, x + n, c.1 - inner + n);
                }
            }
        }
        // Blocks.
        0x2580 => fill(rx, ry, x1, snap(cy)),
        0x2581..=0x2588 => {
            let eighths = (code - 0x2580) as f32;
            fill(rx, snap(y1 - rh * eighths / 8.0), x1, y1);
        }
        0x2589..=0x258f => {
            let eighths = (0x2590 - code) as f32;
            fill(rx, ry, snap(rx + rw * eighths / 8.0), y1);
        }
        0x2590 => fill(snap(cx), ry, x1, y1),
        0x2591..=0x2593 => {
            let a = [0.25, 0.5, 0.75][(code - 0x2591) as usize];
            out.push(Shape::Rect(rx, ry, rw, rh, color.opacity(a)));
        }
        0x2594 => fill(rx, ry, x1, snap(ry + rh / 8.0)),
        0x2595 => fill(snap(x1 - rw / 8.0), ry, x1, y1),
        0x2596..=0x259f => {
            // Quadrants: bit order upper-left, upper-right, lower-left, lower-right.
            let q = [0b0010, 0b0001, 0b1000, 0b1011, 0b1001, 0b1110, 0b1101, 0b0100, 0b0110, 0b0111][(code - 0x2596) as usize];
            let (mx, my) = (snap(cx), snap(cy));
            let quads = [(rx, ry, mx, my), (mx, ry, x1, my), (rx, my, mx, y1), (mx, my, x1, y1)];
            for (i, (a, b, c2, d)) in quads.into_iter().enumerate() {
                if q & (0b1000 >> i) != 0 {
                    fill(a, b, c2, d);
                }
            }
        }
        // Powerline separators.
        0xe0b0 => out.push(Shape::Poly(vec![(rx, ry), (x1, cy), (rx, y1)], color)),
        0xe0b2 => out.push(Shape::Poly(vec![(x1, ry), (x1, y1), (rx, cy)], color)),
        0xe0b1 => out.push(Shape::Line(vec![(rx, ry), (x1 - one, cy), (rx, y1)], light, color)),
        0xe0b3 => out.push(Shape::Line(vec![(x1, ry), (rx + one, cy), (x1, y1)], light, color)),
        _ => return false,
    }
    true
}

// ---- images and links -------------------------------------------------------

/// Paint the pictures in tagged cells: each placement whole, cut to the
/// runs of its cells on the screen.
fn draw_images(g: &mut Painter, s: &Source, cells: &[(i32, usize, u32, usize)], pane: &Pane, at: &dyn Fn(i32, usize) -> (f32, f32), (cw, ch): (f32, f32)) {
    let mut made = pane.images.borrow_mut();
    if cells.is_empty() {
        for (_, (_, _, img)) in made.drain() {
            drop(img);
        }
        return;
    }
    let store = s.shared.images.lock().unwrap();
    let mut i = 0;
    while i < cells.len() {
        let (line, col, uid, row) = cells[i];
        let mut j = i + 1;
        while j < cells.len() && cells[j].0 == line && cells[j].2 == uid && cells[j].3 == row && cells[j].1 == cells[j - 1].1 + 1 {
            j += 1;
        }
        let last_col = cells[j - 1].1;
        i = j;
        let Some(p) = store.placements.get(&uid) else { continue };
        let Some(img) = store.images.get(&p.image) else { continue };
        let fresh = made.get(&uid).is_some_and(|(g, src, _)| *g == img.generation && *src == p.src);
        if !fresh {
            let Some(picture) = crop(&img.rgba, img.width, img.height, p.src) else { continue };
            if let Some((_, _, old)) = made.insert(uid, (img.generation, p.src, picture)) {
                drop(old);
            }
        }
        let Some((_, _, picture)) = made.get(&uid) else { continue };
        // The placement's whole box, cut to these cells.
        let (x0, y0) = at(line - row as i32, p.start_col);
        let whole = Bounds { origin: point(px(x0), px(y0)), size: size(px(cw * p.cols as f32), px(ch * p.rows as f32)) };
        let (sx, sy) = at(line, col);
        let shown = Bounds { origin: point(px(sx), px(sy)), size: size(px(cw * (last_col + 1 - col) as f32), px(ch)) };
        let picture = picture.clone();
        g.with_content_mask(Some(ContentMask { bounds: shown }), |g| {
            let _ = g.paint_image(whole, olo_kit::Corners::default(), picture, 0, false);
        });
    }
    // Forget pictures that are gone.
    let gone: Vec<u32> = made.keys().copied().filter(|uid| !store.placements.contains_key(uid)).collect();
    for uid in gone {
        if let Some((_, _, img)) = made.remove(&uid) {
            drop(img);
        }
    }
}

/// The part `[x, y, w, h]` of an RGBA image, as the kit draws pictures (BGRA).
fn crop(rgba: &[u8], width: u32, height: u32, [x, y, w, h]: [u32; 4]) -> Option<Arc<RenderImage>> {
    let (x, y) = (x.min(width), y.min(height));
    let (w, h) = (w.min(width - x).max(1), h.min(height - y).max(1));
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for row in y..y + h {
        let start = ((row * width + x) * 4) as usize;
        let line = rgba.get(start..start + (w * 4) as usize)?;
        for p in line.chunks_exact(4) {
            out.extend_from_slice(&[p[2], p[1], p[0], p[3]]);
        }
    }
    let buffer = image::RgbaImage::from_raw(w, h, out)?;
    Some(Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(buffer)])))
}

fn append_link_cell(cell: &Cell, at: Point, text: &mut String, points: &mut Vec<Point>) {
    if cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
        return;
    }
    text.push(if cell.c == '\0' { ' ' } else { cell.c });
    points.push(at);
    if let Some(marks) = cell.zerowidth() {
        text.extend(marks);
        points.resize(points.len() + marks.len(), at);
    }
}

/// The logical line (following wraps) through `pt`, as text with the grid
/// point of each character.
fn logical_line<T>(term: &alacritty_terminal::Term<T>, pt: Point) -> (String, Vec<Point>) {
    let grid = term.grid();
    let cols = term.columns();
    let top = -(grid.history_size() as i32);
    let bottom = term.screen_lines() as i32 - 1;
    let wraps = |line: i32| grid[Line(line)][Column(cols - 1)].flags.contains(Flags::WRAPLINE);
    let mut first = pt.line.0;
    while first > top && wraps(first - 1) {
        first -= 1;
    }
    let mut last = pt.line.0;
    while last < bottom && wraps(last) {
        last += 1;
    }
    let mut text = String::new();
    let mut points = Vec::new();
    for line in first..=last {
        for col in 0..cols {
            let at = Point::new(Line(line), Column(col));
            append_link_cell(&grid[at.line][at.column], at, &mut text, &mut points);
        }
    }
    (text, points)
}

struct BrokenLine {
    text: String,
    hovered: usize,
    points: Vec<Point>,
    /// Byte offsets where the program started a new row.
    hard_breaks: Vec<usize>,
}

impl BrokenLine {
    fn find_from(&self, start: usize) -> Option<links::Link> {
        let hovered = self.hovered.checked_sub(start)?;
        let byte = self.text.char_indices().nth(start)?.0;
        let mut link = links::candidate(&self.text[byte..], hovered, |i| self.hard_breaks.binary_search(&(byte + i)).is_ok())?;
        link.start += start;
        link.end += start;
        Some(link)
    }

    fn retry_after_word(&self, rejected: &links::Link) -> Option<links::Link> {
        let start_byte = self.text.char_indices().nth(rejected.start)?.0;
        let mut checked_to = start_byte;
        for boundary in self.hard_breaks.iter().copied().skip_while(|&byte| byte <= start_byte) {
            let start = rejected.start + (boundary - start_byte);
            if start > self.hovered || start >= rejected.end || !self.text.as_bytes()[checked_to..boundary].iter().all(u8::is_ascii_alphanumeric) {
                break;
            }
            checked_to = boundary;
            if let Some(link) = self.find_from(start)
                && link.start == start
                && matches!(&link.target, Some(links::Target::Url(_) | links::Target::File(_)))
            {
                return Some(link);
            }
        }
        None
    }
}

fn broken_line<T>(term: &alacritty_terminal::Term<T>, at: Point) -> Option<BrokenLine> {
    let grid = term.grid();
    let top = (at.line.0 - 24).max(grid.topmost_line().0);
    let bottom = (at.line.0 + 24).min(grid.bottommost_line().0);
    let cols = term.columns();
    let rows: Vec<Vec<char>> = (top..=bottom)
        .map(|l| {
            (0..cols)
                .map(|c| {
                    let cell = &grid[Line(l)][Column(c)];
                    // A wide glyph's second column still belongs to its word.
                    if cell.flags.contains(Flags::WIDE_CHAR_SPACER) { '_' } else { cell.c }
                })
                .collect()
        })
        .collect();
    let (_, _, cells) = links::broken(&rows, (at.line.0 - top) as usize, at.column.0, cols)?;
    let mut text = String::new();
    let mut points = Vec::with_capacity(cells.len());
    let mut hard_breaks = Vec::new();
    let mut previous = None;
    for (row, col) in cells {
        let point = Point::new(Line(top + row as i32), Column(col));
        if let Some(line) = previous.replace(point.line)
            && line != point.line
            && !grid[line][Column(cols - 1)].flags.contains(Flags::WRAPLINE)
        {
            hard_breaks.push(text.len());
        }
        append_link_cell(&grid[point.line][point.column], point, &mut text, &mut points);
    }
    let hovered = points.iter().position(|p| *p == at)?;
    Some(BrokenLine { text, hovered, points, hard_breaks })
}

fn find_link<T>(term: &alacritty_terminal::Term<T>, point: LinkPoint) -> LinkAt {
    let grid = term.grid();
    let mut at = point.at;
    if at.column.0 > 0 && grid[at].flags.contains(Flags::WIDE_CHAR_SPACER) {
        at.column.0 -= 1;
    }
    // An OSC 8 hyperlink the program wrote.
    let cell = &grid[at];
    if let Some(h) = cell.hyperlink()
        && graphics::parse_uri(h.uri()).is_none()
    {
        let Some(target) = links::osc8_target(h.uri()) else { return LinkAt::Ready(Hover::none(point)) };
        let (_, points) = logical_line(term, at);
        let id = h.id().to_owned();
        let cells: Vec<Point> = points.into_iter().filter(|p| grid[*p].hyperlink().is_some_and(|o| o.id() == id)).collect();
        return LinkAt::Ready(Hover { point, cells: link_cells(grid, &cells), target: Some(target) });
    }
    let (text, points) = logical_line(term, at);
    let Some(col) = points.iter().position(|p| *p == at) else { return LinkAt::Ready(Hover::none(point)) };
    let hover = |link: links::Link, points: &[Point]| Hover { point, cells: link_cells(grid, &points[link.start..link.end]), target: link.target };
    let mut candidates = Vec::new();
    if let Some(broken) = broken_line(term, at)
        && let Some(joined) = broken.find_from(0)
        && broken.points[joined.start].line != broken.points[joined.end - 1].line
    {
        // A guessed join can attach the preceding row's last word to a URI's scheme.
        let candidate = if joined.target.is_some() { Some(joined) } else { broken.retry_after_word(&joined) };
        let Some(candidate) = candidate else { return LinkAt::Ready(Hover::none(point)) };
        if !matches!(candidate.target, Some(links::Target::Path(..))) {
            return LinkAt::Ready(hover(candidate, &broken.points));
        }
        candidates.push(hover(candidate, &broken.points));
    }
    let fallback = links::candidate(&text, col, |_| false).and_then(|candidate| {
        let hit = hover(candidate, &points);
        if matches!(hit.target, Some(links::Target::Path(..))) {
            candidates.push(hit);
            None
        } else {
            Some(hit)
        }
    });
    if candidates.is_empty() { LinkAt::Ready(fallback.unwrap_or_else(|| Hover::none(point))) } else { LinkAt::Bare(PathCandidates { point, candidates, fallback }) }
}

fn link_cells(grid: &alacritty_terminal::Grid<Cell>, points: &[Point]) -> Vec<Point> {
    let mut cells = Vec::with_capacity(points.len());
    let mut previous = None;
    for &point in points {
        if previous.replace(point) == Some(point) {
            continue;
        }
        cells.push(point);
        if grid[point].flags.contains(Flags::WIDE_CHAR) && point.column.0 + 1 < grid.columns() {
            cells.push(Point::new(point.line, Column(point.column.0 + 1)));
        }
    }
    cells
}

// ---- keyboard ---------------------------------------------------------------

pub use olo_kit::term_keys::Key;
use olo_kit::term_keys::{modifier_param, single};

/// The bytes for a key, or None when it's left to the text it types
/// (`olo_kit::term_keys`: Rex's panes send the same).
pub fn key_bytes(k: Key, mode: TermMode) -> Option<Vec<u8>> {
    olo_kit::term_keys::bytes(k, olo_kit::term_keys::Modes { app_cursor: mode.contains(TermMode::APP_CURSOR), kitty: mode.intersects(TermMode::KITTY_KEYBOARD_PROTOCOL) })
}

/// The kitty keyboard protocol's code for a key: its Unicode codepoint
/// (unshifted) or a functional-key number. None for the arrows and other
/// keys that keep their legacy `CSI 1;mods X` form under the protocol.
fn kitty_code(name: &str) -> Option<u32> {
    Some(match name {
        "escape" => 27,
        "enter" => 13,
        "tab" => 9,
        "backspace" => 127,
        "space" => 32,
        "insert" => 2,
        "delete" => 3,
        _ => {
            let c = single(name)?;
            if !c.is_ascii() {
                return None;
            }
            c.to_ascii_lowercase() as u32
        }
    })
}

/// `CSI code ; mods [: event] u`, the kitty protocol's key report.
fn csi_u(code: u32, k: Key, event: u8) -> Vec<u8> {
    let mp = modifier_param(k);
    match (mp, event) {
        (1, 1) => format!("\x1b[{code}u"),
        (_, 1) => format!("\x1b[{code};{mp}u"),
        _ => format!("\x1b[{code};{mp}:{event}u"),
    }
    .into_bytes()
}

fn csi_tilde(n: u8, k: Key, event: u8) -> Vec<u8> {
    let mp = modifier_param(k);
    if mp == 1 && event == 1 { format!("\x1b[{n}~") } else { format!("\x1b[{n};{mp}:{event}~") }.into_bytes()
}

fn legacy_with_event(k: Key, event: u8) -> Option<Vec<u8>> {
    let mp = modifier_param(k);
    let letter = |l: char| Some(format!("\x1b[1;{mp}:{event}{l}").into_bytes());
    match k.name {
        "up" => letter('A'),
        "down" => letter('B'),
        "right" => letter('C'),
        "left" => letter('D'),
        "home" => letter('H'),
        "end" => letter('F'),
        "pageup" => Some(csi_tilde(5, k, event)),
        "pagedown" => Some(csi_tilde(6, k, event)),
        _ => None,
    }
}

/// Encode a key under the kitty keyboard protocol, or None for the
/// legacy encoding. `event` is 1 press, 2 repeat, 3 release.
pub fn kitty_key(k: Key, mode: TermMode, event: u8) -> Option<Vec<u8>> {
    let all = mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC);
    let events = mode.contains(TermMode::REPORT_EVENT_TYPES);
    if event == 3 && !events {
        return None;
    }
    let event = if events { event } else { 1 };
    let code = kitty_code(k.name);
    let functional = matches!(k.name, "escape" | "enter" | "tab" | "backspace");
    let insert_delete = matches!(k.name, "insert" | "delete");
    let text_key = code.is_some() && !functional && !insert_delete;
    if let Some(code) = code {
        if all {
            return Some(if insert_delete { csi_tilde(code as u8, k, event) } else { csi_u(code, k, event) });
        }
        if functional {
            // Esc is always disambiguated; Enter, Tab and Backspace only
            // with modifiers (plain ones keep their legacy bytes).
            let plain = !k.ctrl && !k.alt && !k.shift;
            return (k.name == "escape" || !plain || event != 1).then(|| csi_u(code, k, event));
        }
        if text_key && (k.ctrl || k.alt) {
            return Some(csi_u(code, k, event));
        }
        if text_key {
            // Plain typing stays text (releases are reported when asked).
            return (event == 3).then(|| csi_u(code, k, event));
        }
    }
    // Arrows, F-keys and friends keep their legacy form (with the event
    // type when reporting them).
    if event != 1 {
        return legacy_with_event(k, event);
    }
    None
}

/// A scroll consumes its press locally. Only send a release when the
/// program asked for it, using the modifiers that reached the program.
pub struct Press {
    pub handled: bool,
    pub release: Option<Vec<u8>>,
}

pub fn key(s: &Session, k: Key, repeat: bool) -> Press {
    if s.exited.is_some() {
        return Press { handled: false, release: None };
    }
    let mode = s.input_mode();
    if k.shift && !mode.contains(TermMode::ALT_SCREEN) {
        // Shift+Page Up/Down scroll the history, as everywhere.
        let page = s.size.rows as i32 - 1;
        let scroll = match k.name {
            "pageup" => Some(Scroll::Delta(page)),
            "pagedown" => Some(Scroll::Delta(-page)),
            "home" => Some(Scroll::Top),
            "end" => Some(Scroll::Bottom),
            _ => None,
        };
        if let Some(sc) = scroll {
            s.scroll(sc);
            return Press { handled: true, release: None };
        }
    }
    let release = if repeat { None } else { kitty_key(k, mode, 3) };
    let pressed = if mode.intersects(TermMode::KITTY_KEYBOARD_PROTOCOL) { kitty_key(k, mode, if repeat { 2 } else { 1 }) } else { None };
    if let Some(bytes) = pressed.or_else(|| key_bytes(k, mode)) {
        s.typed();
        s.write(bytes);
        Press { handled: true, release }
    } else {
        // Ordinary typing reaches the program through text input.
        Press { handled: false, release }
    }
}

pub fn release(s: &Session, bytes: Option<Vec<u8>>) -> bool {
    if let Some(bytes) = bytes
        && s.input_mode().contains(TermMode::REPORT_EVENT_TYPES)
    {
        s.write(bytes);
        return true;
    }
    false
}

/// Text typed (or an input method's): to the program.
pub fn text(s: &Session, text: &str) {
    if s.exited.is_some() || text.is_empty() {
        return;
    }
    s.typed();
    s.write(text.as_bytes().to_vec());
}

/// Send pasted text, bracketed when the program asked for that (so a
/// pasted command doesn't run until the user presses Return).
pub fn paste(s: &Session, text: &str) {
    if text.is_empty() {
        return;
    }
    let mode = s.input_mode();
    s.typed();
    if mode.contains(TermMode::BRACKETED_PASTE) {
        // A paste can't end the bracket early.
        let clean = text.replace("\x1b[201~", "");
        s.write(format!("\x1b[200~{clean}\x1b[201~").into_bytes());
    } else {
        s.write(text.replace("\r\n", "\r").replace('\n', "\r").into_bytes());
    }
}

// ---- mouse ------------------------------------------------------------------

/// The cell at `pos` (window coordinates) on the screen drawn in `rect`.
fn cell_at(pos: olo_kit::Point<Pixels>, rect: Bounds<Pixels>, m: &Metrics, size: Size, offset: usize) -> (Point, Side) {
    let x = (f32::from(pos.x - rect.left()) - PAD.0).max(0.0);
    let y = (f32::from(pos.y - rect.top()) - PAD.1).max(0.0);
    let col = ((x / m.cell.0) as usize).min(size.cols - 1);
    let row = ((y / m.cell.1) as usize).min(size.rows - 1);
    let side = if x - col as f32 * m.cell.0 > m.cell.0 / 2.0 { Side::Right } else { Side::Left };
    (Point::new(Line(row as i32 - offset as i32), Column(col)), side)
}

/// The modifiers as the program is told them.
#[derive(Clone, Copy, Default)]
pub struct Mods {
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
    /// The command key (⌘): links, not the program's.
    pub command: bool,
}

impl Mods {
    pub fn of(m: &Modifiers, command: bool) -> Mods {
        Mods { shift: m.shift, alt: m.alt, ctrl: m.control && !command, command }
    }
}

/// SGR mouse report (1006).
fn report(s: &Session, button: u8, point: Point, offset: usize, pressed: bool, m: Mods) {
    let mods = 4 * m.shift as u8 + 8 * m.alt as u8 + 16 * m.ctrl as u8;
    let line = point.line.0 + offset as i32 + 1;
    let col = point.column.0 + 1;
    let fin = if pressed { 'M' } else { 'm' };
    s.write(format!("\x1b[<{};{col};{line}{fin}", button + mods).into_bytes());
}

fn button_code(b: olo_kit::MouseButton) -> Option<u8> {
    match b {
        olo_kit::MouseButton::Left => Some(0),
        olo_kit::MouseButton::Middle => Some(1),
        olo_kit::MouseButton::Right => Some(2),
        _ => None,
    }
}

fn viewport(term: &Term<crate::session::Listener>) -> (Size, usize) {
    (Size { cols: term.columns(), rows: term.screen_lines() }, term.grid().display_offset())
}

impl Mouse {
    /// A button pressed on the screen is still down (a selection being
    /// dragged, a press reported to the program): its release is the
    /// screen's wherever the pointer is.
    pub fn held(&self) -> bool {
        self.selecting || !self.reporting.is_empty() || self.link_press.as_ref().is_some_and(|p| p.released.is_none())
    }

    pub(crate) fn clear_hover(&mut self) -> bool {
        self.queued_hover = None;
        self.hover.take().is_some()
    }

    pub(crate) fn cancel_link_press(&mut self) {
        self.link_press = None;
    }

    /// A hidden pane won't receive the window's next mouse-up. Release
    /// each button at the last cell its program heard about.
    pub(crate) fn leave(&mut self, session: &Session) {
        self.cancel_link_press();
        for (button, point, offset) in self.reporting.drain(..) {
            report(session, button, point, offset, false, Mods::default());
        }
        if std::mem::take(&mut self.selecting) {
            session.finish_selection();
        }
    }

    fn link_point(
        s: &Session,
        term: &alacritty_terminal::Term<crate::session::Listener>,
        m: &Metrics,
        rect: Bounds<Pixels>,
        (pos, painted): (olo_kit::Point<Pixels>, PaintedRows),
    ) -> Option<LinkPoint> {
        let offset = term.grid().display_offset();
        if painted.offset.is_some_and(|drawn| drawn != offset) {
            return None;
        }
        let size = Size { cols: term.columns(), rows: term.screen_lines() };
        let pos = painted.unshift(pos);
        let (mut at, _) = cell_at(pos, rect, m, size, offset);
        if painted.shift != 0.0 {
            // Keep the signed row for the exposed history line and the blank
            // space at either end of an elastic scroll.
            let row = ((f32::from(pos.y - rect.top()) - PAD.1) / m.cell.1).floor() as i32;
            let line = row - offset as i32;
            if row < -i32::from(painted.extra_top) || row >= size.rows as i32 || line < -(term.grid().history_size() as i32) {
                return None;
            }
            at.line = Line(line);
        }
        Some(LinkPoint { at, generation: s.shared.link_generation.load(Ordering::Relaxed), offset })
    }

    fn link_is_current(s: &Session, point: LinkPoint) -> bool {
        let term = if s.reflowing() { s.term.try_lock_unfair() } else { Some(s.term.lock()) };
        term.is_some_and(|term| point.generation == s.shared.link_generation.load(Ordering::Relaxed) && point.offset == term.grid().display_offset())
    }

    /// The link under the pointer while ⌘ is held.
    pub(crate) fn hover_at(&mut self, s: &Session, m: &Metrics, rect: Bounds<Pixels>, pos: (olo_kit::Point<Pixels>, PaintedRows), command: bool) -> bool {
        if !command || self.selecting || !rect.contains(&pos.0) {
            return self.clear_hover();
        }
        let term = if s.reflowing() { s.term.try_lock_unfair() } else { Some(s.term.lock()) };
        let Some(term) = term else { return false };
        let Some(point) = Self::link_point(s, &term, m, rect, pos) else { return self.clear_hover() };
        if self.hover.as_ref().is_some_and(|h| h.point == point) {
            return false;
        }
        self.queued_hover = None;
        let hover = match find_link(&term, point) {
            LinkAt::Ready(hover) => hover,
            LinkAt::Bare(paths) => {
                if !self.probing_link.is_some_and(|(_, active)| active == point) {
                    self.queued_hover = Some(paths);
                }
                Hover::none(point)
            }
        };
        let before = self.hover.as_ref().and_then(|h| h.visible_cells(point.generation, point.offset));
        let redraw = hover.visible_cells(point.generation, point.offset) != before;
        self.hover = Some(hover);
        redraw
    }

    /// At most one lookup for a tab can be on a worker. A press goes before
    /// a queued hover, and pointer moves replace that hover.
    pub(crate) fn next_link_lookup(&mut self, s: &Session) -> Option<PathLookup> {
        static NEXT: AtomicU64 = AtomicU64::new(0);

        if self.probing_link.is_some() {
            return None;
        }
        let generation = s.shared.link_generation.load(Ordering::Relaxed);
        if self.link_press.as_ref().is_some_and(|p| p.point.generation != generation) {
            self.link_press = None;
        }
        let paths = self.link_press.as_mut().and_then(|press| press.queued.take()).or_else(|| self.queued_hover.take().filter(|p| p.point.generation == generation))?;
        if self.queued_hover.as_ref().is_some_and(|p| p.point == paths.point) {
            self.queued_hover = None;
        }
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        self.probing_link = Some((id, paths.point));
        Some(PathLookup { id, paths })
    }

    pub(crate) fn link_resolved(&mut self, s: &Session, result: ResolvedPath) -> Option<links::Target> {
        let point = result.hover.point;
        if self.probing_link != Some((result.id, point)) {
            return None;
        }
        self.probing_link = None;
        if self.link_press.as_ref().is_some_and(|press| press.point == point && press.queued.is_some()) {
            return None;
        }
        let current = Self::link_is_current(s, point);
        let target = result.hover.target.clone();
        if self.hover.as_ref().is_some_and(|h| h.point == point) {
            self.hover = current.then_some(result.hover);
        }
        if self.link_press.as_ref().is_none_or(|press| press.point != point) {
            return None;
        }
        let press = self.link_press.take()?;
        if !current || target.is_some() {
            return current.then_some(target).flatten();
        }

        // A missing file leaves the original press with the terminal. Catch
        // up a drag or release that arrived during the lookup.
        let mut out = Output { paste: false, context_menu: None, open: None };
        let button = olo_kit::MouseButton::Left;
        let mods = Mods { command: false, ..press.mods };
        self.press(s, (&press.metrics, press.rect, (press.position, PaintedRows::default())), button, press.count, mods, &mut out);
        if let Some((pos, mods)) = press.moved {
            self.moved(s, &press.metrics, press.rect, pos, true, mods);
        }
        if let Some((pos, mods)) = press.released {
            self.up(s, &press.metrics, press.rect, pos, button, mods);
        }
        None
    }

    /// A scroll over the screen (`dy` points, up positive; from `kind`,
    /// in `phase`): the scrollback moved by as much (a program that takes
    /// the mouse, or on the alternate screen, gets it a line at a time).
    #[allow(clippy::too_many_arguments)]
    pub fn wheel(&mut self, s: &Session, pane: &Pane, m: &Metrics, rect: Bounds<Pixels>, pos: olo_kit::Point<Pixels>, dy: f32, (kind, phase): (olo_kit::ScrollKind, olo_kit::TouchPhase), mods: Mods) {
        let mut term = if s.reflowing() { s.term.try_lock_unfair() } else { Some(s.term.lock()) };
        let mode = term.as_ref().map_or_else(|| s.shared.mode(), |t| *t.mode());
        let reporting = mode.intersects(TermMode::MOUSE_MODE) && !mods.shift;
        if !reporting && !mode.contains(TermMode::ALT_SCREEN) {
            if s.scroll_wheel(term.as_deref_mut(), WheelScroll { dy, ch: m.cell.1, kind, phase }) {
                self.cancel_link_press();
                self.clear_hover();
            }
            return;
        }
        let painted = pane.rows_drawn.get();
        let (size, offset) = term.as_ref().map_or_else(|| (painted.size.unwrap_or(s.size), painted.offset.unwrap_or(0)), |t| viewport(t));
        drop(term);
        let lines = dy / m.cell.1;
        self.scroll += lines;
        let n = self.scroll.trunc() as i32;
        self.scroll -= n as f32;
        if n == 0 {
            return;
        }
        if reporting {
            let (pt, _) = cell_at(pos, rect, m, size, offset);
            for _ in 0..n.unsigned_abs() {
                report(s, if n > 0 { 64 } else { 65 }, pt, offset, true, mods);
            }
        } else if mode.contains(TermMode::ALTERNATE_SCROLL) && s.exited.is_none() {
            s.typed();
            let key = if n > 0 { "A" } else { "B" };
            let seq = if mode.contains(TermMode::APP_CURSOR) { format!("\x1bO{key}") } else { format!("\x1b[{key}") };
            s.write(seq.repeat(n.unsigned_abs() as usize).into_bytes());
        }
    }

    /// A button went down on the screen.
    pub(crate) fn down(&mut self, s: &Session, hit: (&Metrics, Bounds<Pixels>, (olo_kit::Point<Pixels>, PaintedRows)), button: olo_kit::MouseButton, count: usize, mods: Mods, out: &mut Output) {
        self.cancel_link_press();
        if !mods.command {
            self.clear_hover();
        }
        self.press(s, hit, button, count, mods, out);
    }

    fn press(&mut self, s: &Session, (m, rect, raw): (&Metrics, Bounds<Pixels>, (olo_kit::Point<Pixels>, PaintedRows)), button: olo_kit::MouseButton, count: usize, mods: Mods, out: &mut Output) {
        let opening = button == olo_kit::MouseButton::Left && mods.command && rect.contains(&raw.0);
        let pos = raw.1.unshift(raw.0);
        let mut term = if s.reflowing() { s.term.try_lock_unfair() } else { Some(s.term.lock()) };
        if let Some(t) = term.as_mut() {
            s.drain_grid_edits(t);
        } else if opening {
            return;
        }
        let mode = term.as_ref().map_or_else(|| s.shared.mode(), |t| *t.mode());
        let (size, offset) = term.as_ref().map_or_else(|| (raw.1.size.unwrap_or(s.size), raw.1.offset.unwrap_or(0)), |t| viewport(t));
        let link = term.as_ref().filter(|_| opening).and_then(|t| Self::link_point(s, t, m, rect, raw).map(|point| find_link(t, point)));
        let (point, side) = cell_at(pos, rect, m, size, offset);
        // ⌘-click on a link opens it, even in a program that takes the mouse.
        match link {
            Some(LinkAt::Ready(hover)) => {
                out.open = hover.target.clone();
                self.queued_hover = None;
                self.hover = Some(hover);
                if out.open.is_some() {
                    self.last_cell = Some(point);
                    return;
                }
            }
            Some(LinkAt::Bare(paths)) => {
                let point = paths.point;
                self.hover = Some(Hover::none(point));
                self.queued_hover = None;
                self.link_press = Some(LinkPress { point, queued: Some(paths), metrics: *m, rect, position: pos, count, mods, moved: None, released: None });
                return;
            }
            None => {}
        }
        if mode.intersects(TermMode::MOUSE_MODE) && !mods.shift {
            drop(term);
            if let Some(b) = button_code(button)
                && !self.reporting.iter().any(|&(held, _, _)| b == held)
            {
                self.reporting.push((b, point, offset));
                report(s, b, point, offset, true, mods);
            }
            self.last_cell = Some(point);
            return;
        }
        self.last_cell = Some(point);
        match button {
            olo_kit::MouseButton::Middle => out.paste = true,
            olo_kit::MouseButton::Right => out.context_menu = Some(pos),
            olo_kit::MouseButton::Left => {
                let Some(mut t) = term else { return };
                // Selection: drag for characters, double-click words,
                // triple-click lines; Shift extends.
                let now = std::time::Instant::now();
                let count = match self.last_click {
                    Some((t, p, n)) if now.duration_since(t).as_millis() < 400 && p == point => n % 3 + 1,
                    _ => count.clamp(1, 3) as u8,
                };
                self.last_click = Some((now, point, count));
                if mods.shift && t.selection.is_some() {
                    if let Some(sel) = t.selection.as_mut() {
                        sel.update(point, side);
                    }
                } else {
                    let ty = match count {
                        2 => SelectionType::Semantic,
                        3 => SelectionType::Lines,
                        _ => SelectionType::Simple,
                    };
                    let mut sel = Selection::new(ty, point, side);
                    if count > 1 {
                        // Words and lines select on the click itself.
                        sel.update(point, side);
                    }
                    t.selection = Some(sel);
                }
                s.selection_changed(&t);
                self.selecting = true;
            }
            _ => {}
        }
    }

    /// The pointer moved (a button held or not): drags select or report.
    /// Returns the lines to scroll while a selection is dragged past an
    /// edge (the caller keeps scrolling while it's held there).
    pub fn moved(&mut self, s: &Session, m: &Metrics, rect: Bounds<Pixels>, pos: olo_kit::Point<Pixels>, held: bool, mods: Mods) -> bool {
        if held && let Some(press) = self.link_press.as_mut().filter(|press| press.released.is_none()) {
            press.moved = Some((pos, mods));
            return false;
        }
        let term = if s.reflowing() { s.term.try_lock_unfair() } else { Some(s.term.lock()) };
        let Some(mut term) = term else { return false };
        if self.selecting && held {
            s.drain_grid_edits(&mut term);
        }
        let mode = *term.mode();
        let (size, offset) = viewport(&term);
        let (point, side) = cell_at(pos, rect, m, size, offset);
        if mode.intersects(TermMode::MOUSE_MODE) && !mods.shift {
            drop(term);
            if self.last_cell != Some(point) {
                if let Some(reported) = self.reporting.last_mut() {
                    if mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION) {
                        report(s, 32 + reported.0, point, offset, true, mods);
                        *reported = (reported.0, point, offset);
                    }
                } else if mode.contains(TermMode::MOUSE_MOTION) && rect.contains(&pos) {
                    report(s, 35, point, offset, true, mods);
                }
            }
            self.last_cell = Some(point);
            return false;
        }
        self.last_cell = Some(point);
        if !(self.selecting && held) {
            return false;
        }
        if let Some(sel) = term.selection.as_mut() {
            sel.update(point, side);
            s.selection_changed(&term);
        }
        // Past the top or bottom: a line scrolled.
        let past = if pos.y < rect.top() {
            1
        } else if pos.y > rect.bottom() {
            -1
        } else {
            0
        };
        if past != 0 {
            s.shared.scroll_display(&mut term, Scroll::Delta(past));
        }
        true
    }

    /// A button went up.
    pub fn up(&mut self, s: &Session, m: &Metrics, rect: Bounds<Pixels>, pos: olo_kit::Point<Pixels>, button: olo_kit::MouseButton, mods: Mods) {
        if button == olo_kit::MouseButton::Left
            && let Some(press) = self.link_press.as_mut()
        {
            press.released = Some((pos, mods));
            return;
        }
        if let Some(i) = self.reporting.iter().position(|&(b, _, _)| Some(b) == button_code(button)) {
            let (b, last_point, last_offset) = self.reporting.remove(i);
            let term = if s.reflowing() { s.term.try_lock_unfair() } else { Some(s.term.lock()) };
            let (point, offset) = term.map_or((last_point, last_offset), |term| {
                let (size, offset) = viewport(&term);
                (cell_at(pos, rect, m, size, offset).0, offset)
            });
            report(s, b, point, offset, false, mods);
            return;
        }
        if button == olo_kit::MouseButton::Left && self.selecting {
            self.selecting = false;
            // A plain click (no drag) clears the selection.
            s.finish_selection();
        }
    }
}

/// A cell's character with nothing to draw: a space, a cell never
/// written, and a tab (alacritty keeps the tab in the first cell it
/// crossed, so that a copy has it: `Term::put_tab`), or any other control
/// character. A tab was handed to the font as a letter: nothing in a
/// font that has an empty glyph for it (Noto Sans Mono), a missing
/// glyph's box after every `ls` column in one that has none.
fn draws_nothing(c: char) -> bool {
    c == ' ' || c.is_control()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{path::Path, sync::mpsc, time::Duration};

    use crate::{
        Tab, TermWin, Terminal, Win,
        client::Link,
        session::{Message, Start, TermEvent},
        ui::{Cx, WindowId},
        undo::TabStep,
    };

    fn mouse_link_session() -> (Session, Link, mpsc::Receiver<()>) {
        let link = Link::test_offline();
        let (session, drawn) = mouse_link_session_on(&link);
        (session, link, drawn)
    }

    fn mouse_link_session_on(link: &Link) -> (Session, mpsc::Receiver<()>) {
        let (wake, drawn) = mpsc::channel();
        let proxy = olo_kit_base::Proxy::new(move |message| {
            if matches!(message.downcast::<Message>().as_deref(), Ok(Message(_, TermEvent::Wakeup))) {
                let _ = wake.send(());
            }
        });
        let session = Session::start(proxy, link, Size { cols: 80, rows: 4 }, (8, 16), Scheme::light(), Start::Spawn { command: None, cwd: None });
        (session, drawn)
    }

    fn print_link_row(session: &Session, link: &Link, drawn: &mpsc::Receiver<()>, text: &str) {
        link.test_output(session.id, &format!("\x1b[H\x1b[2K{text}"));
        drawn.recv_timeout(Duration::from_secs(5)).unwrap();
        session.woke();
    }

    fn mouse_link_point() -> (Metrics, Bounds<Pixels>, olo_kit::Point<Pixels>) {
        let metrics = Metrics { size: 14.0, cell: (8.0, 16.0), advance: 8.0, baseline: 13.0, row: 16.0, scale: 1.0 };
        let bounds = Bounds { origin: point(px(0.0), px(0.0)), size: size(px(700.0), px(80.0)) };
        (metrics, bounds, point(px(PAD.0 + 14.0), px(PAD.1 + 3.0)))
    }

    fn scroll_position(s: &Session) -> (f32, usize) {
        let term = s.term.lock();
        (s.source().smooth(&term).pos, term.grid().display_offset())
    }

    #[test]
    fn terminal_metrics_rebase_fractional_scroll_at_the_same_offset() {
        let mut smooth = Smooth::default();
        smooth.sync(500, 700, 160.0, 16.0);
        smooth.pos += 8.0;
        smooth.sync(500, 700, 180.0, 18.0);
        assert_eq!(smooth.pos, 9009.0);
        smooth.sync(500, 700, 180.0, 18.0);
        assert_eq!(smooth.pos, 9009.0);
        smooth.sync(499, 700, 200.0, 20.0);
        assert_eq!(smooth.pos, 9980.0);
        let (mut at, _) = smooth.sync(700, 700, 200.0, 20.0);
        smooth.elastic.scroll(&mut at, point(px(0.0), px(10.0)), olo_kit::ScrollKind::Fingers, olo_kit::TouchPhase::Moved);
        assert!(smooth.elastic.stretched());
        smooth.sync(700, 700, 200.0, 24.0);
        assert_eq!(smooth.pos, 16800.0);
        assert!(!smooth.elastic.stretched());
    }

    #[test]
    fn terminal_metrics_link_uses_the_panes_painted_scale() {
        let (session, link, drawn) = mouse_link_session();
        let (latest, bounds, base) = mouse_link_point();
        let other = Pane::default();
        other.painted_metrics.set(Some(latest));
        let mut painted = latest;
        painted.cell.1 = 16.5;
        painted.scale = 2.0;
        let pane = Pane::default();
        pane.painted_metrics.set(Some(painted));
        assert_ne!(pane.input_metrics().unwrap().cell, other.input_metrics().unwrap().cell);
        let metrics = pane.input_metrics().unwrap();
        print_link_row(&session, &link, &drawn, "https://example.org/first\r\nhttps://example.org/second");
        let pos = point(base.x, px(PAD.1 + 16.25));
        let shown = PaintedRows { offset: Some(0), ..PaintedRows::default() };
        let mut mouse = Mouse::default();
        let mut out = Output { paste: false, context_menu: None, open: None };
        mouse.hover_at(&session, &metrics, bounds, (pos, shown), true);
        mouse.down(&session, (&metrics, bounds, (pos, shown)), olo_kit::MouseButton::Left, 1, Mods { command: true, ..Mods::default() }, &mut out);
        let expected = Some(links::Target::Url("https://example.org/first".into()));
        assert_eq!((mouse.hover.and_then(|hover| hover.target), out.open), (expected.clone(), expected));
    }

    #[test]
    fn terminal_link_hit_test_follows_the_rows_drawn_during_smooth_scroll() {
        let (session, link, drawn) = mouse_link_session();
        let (metrics, bounds, position) = mouse_link_point();
        let links = ["https://example.org/history", "https://example.org/first", "https://example.org/second", "https://example.org/third", "https://example.org/last"];
        print_link_row(&session, &link, &drawn, &links.join("\r\n"));
        assert_eq!(session.term.lock().grid().history_size(), 1);
        let mut hits = Vec::new();
        for (offset, shift, y, expected) in
            [(0, 10.0, 3.0, Some(links[0])), (0, 10.0, 8.0, Some(links[0])), (0, 10.0, 13.0, Some(links[1])), (0, -10.0, 11.0, Some(links[2])), (0, -10.0, 59.0, None), (1, 10.0, 8.0, None)]
        {
            let mut term = session.term.lock();
            let old = term.grid().display_offset();
            session.shared.scroll_display(&mut term, Scroll::Delta(offset - old as i32));
            drop(term);
            let expected = expected.map(|url| links::Target::Url(url.into()));
            let mut mouse = Mouse::default();
            let mut out = Output { paste: false, context_menu: None, open: None };
            let command = Mods { command: true, ..Mods::default() };
            let pos = point(position.x, px(PAD.1 + y));
            let painted = PaintedRows { shift, extra_top: shift > 0.0 && offset == 0, offset: Some(offset as usize), ..PaintedRows::default() };
            mouse.hover_at(&session, &metrics, bounds, (pos, painted), true);
            let hovered = mouse.hover.as_ref().and_then(|h| h.target.clone());
            mouse.down(&session, (&metrics, bounds, (pos, painted)), olo_kit::MouseButton::Left, 1, command, &mut out);
            if hovered != expected || out.open != expected {
                hits.push((offset, shift, y, expected, hovered, out.open));
            }
        }
        assert!(hits.is_empty(), "the hit test disagreed with the painted rows: {hits:?}");
    }

    #[test]
    fn terminal_link_refuses_a_mismatched_painted_scroll_offset() {
        let (session, link, drawn) = mouse_link_session();
        let (metrics, bounds, position) = mouse_link_point();
        let position = point(position.x, px(PAD.1 + 8.0));
        let shown = links::Target::Url("https://example.org/shown".into());
        print_link_row(&session, &link, &drawn, "https://example.org/older\r\nhttps://example.org/shown\r\nhttps://example.org/live\r\n\r\n\r\nlast");
        assert_eq!(session.term.lock().grid().history_size(), 2);
        let pane = Pane::default();
        let mut wheel = Mouse::default();
        let scroll = (olo_kit::ScrollKind::Fingers, olo_kit::TouchPhase::Moved);
        let command = Mods { command: true, ..Mods::default() };
        let hit = |painted| {
            let mut mouse = Mouse::default();
            let mut out = Output { paste: false, context_menu: None, open: None };
            mouse.hover_at(&session, &metrics, bounds, (position, painted), true);
            let hover = mouse.hover.as_ref().and_then(|hover| hover.target.clone());
            mouse.down(&session, (&metrics, bounds, (position, painted)), olo_kit::MouseButton::Left, 1, command, &mut out);
            (hover, out.open)
        };

        let unshifted = PaintedRows { offset: Some(0), ..PaintedRows::default() };
        wheel.wheel(&session, &pane, &metrics, bounds, position, 12.0, scroll, Mods::default());
        assert_eq!(scroll_position(&session), (12.0, 0));
        let painted = PaintedRows { shift: 12.0, extra_top: true, offset: Some(0), ..PaintedRows::default() };
        assert_eq!(hit(painted), (Some(shown.clone()), Some(shown.clone())));

        wheel.wheel(&session, &pane, &metrics, bounds, position, 6.0, scroll, Mods::default());
        assert_eq!(scroll_position(&session), (18.0, 1));
        let stale = [hit(painted), hit(unshifted)];
        assert_eq!(stale, [(None, None), (None, None)], "mixed painted and live offsets opened a link");
        let repainted = PaintedRows { shift: 2.0, extra_top: true, offset: Some(1), ..PaintedRows::default() };
        assert_eq!(hit(repainted), (Some(shown.clone()), Some(shown)));
    }

    fn during_locked_reflow<T: Send>(s: &mut Session, drawn: &mpsc::Receiver<()>, action: impl FnOnce(&Session) -> T + Send) -> (bool, T) {
        let grid = s.term.clone();
        let held = grid.lock();
        s.resize(Size { cols: 72, rows: 3 }, (8, 16));
        assert!(s.reflowing());
        let s = &*s;
        let result = std::thread::scope(|scope| {
            let (started, starting) = mpsc::channel();
            let (done, finished) = mpsc::channel();
            scope.spawn(move || {
                started.send(()).unwrap();
                done.send(action(s)).unwrap();
            });
            starting.recv_timeout(Duration::from_secs(5)).unwrap();
            let early = finished.recv_timeout(Duration::from_millis(400)).ok();
            drop(held);
            let completed_before_release = early.is_some();
            (completed_before_release, early.unwrap_or_else(|| finished.recv_timeout(Duration::from_secs(5)).unwrap()))
        });
        drawn.recv_timeout(Duration::from_secs(5)).unwrap();
        s.woke();
        assert!(!s.reflowing());
        result
    }

    #[test]
    fn terminal_selection_snapshot_returns_during_locked_reflow() {
        let (mut session, _link, drawn) = mouse_link_session();
        let (early, selected) = during_locked_reflow(&mut session, &drawn, |s| (s.has_selection(), s.selected_text()));
        assert!(early, "reading the selection for Ask waited for the grid");
        assert_eq!(selected, (false, None));
    }

    #[test]
    fn terminal_queued_selection_commands_observe_input_order_during_reflow() {
        let (wake, drawn) = mpsc::channel();
        let (copied, clipboard) = mpsc::channel();
        let proxy = olo_kit_base::Proxy::new(move |message| {
            let Ok(message) = message.downcast::<Message>() else { return };
            match message.1 {
                TermEvent::Wakeup => wake.send(()).unwrap(),
                TermEvent::Clipboard(text) => copied.send(text).unwrap(),
                _ => {}
            }
        });
        let link = Link::test_offline();
        let mut session = Session::start(proxy, &link, Size { cols: 80, rows: 4 }, (8, 16), Scheme::light(), Start::Spawn { command: None, cwd: None });
        print_link_row(&session, &link, &drawn, "one\r\ntwo");
        let (early, enabled) = during_locked_reflow(&mut session, &drawn, |s| {
            s.select_all();
            let copy_enabled = s.has_selection();
            s.copy();
            s.find(&crate::find::Search { text: "two".into(), ..Default::default() }, false);
            s.copy();
            s.typed();
            s.copy();
            (copy_enabled, s.has_selection())
        });
        assert!(early, "a selection command waited for the grid");
        assert_eq!(enabled, (true, false), "Copy must follow Select All and then typing");
        let text = clipboard.try_iter().collect::<Vec<_>>();
        assert_eq!(text.len(), 2, "{text:?}");
        assert!(text[0].contains("one\ntwo"), "{text:?}");
        assert_eq!(text[1], "two");
        assert!(!session.has_selection());
    }

    #[test]
    fn terminal_reflow_keeps_the_latest_pixel_size() {
        let (link, input) = Link::test_recording();
        let (mut session, drawn) = mouse_link_session_on(&link);
        let grid = session.term.clone();
        let held = grid.lock();
        let size = Size { cols: 72, rows: 3 };
        session.resize(size, (8, 16));
        session.resize(size, (10, 20));
        drop(held);
        drawn.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(input.last_resize(), Some(crate::wire::Grid { cols: 72, rows: 3, cell_w: 10, cell_h: 20 }));
    }

    #[test]
    fn terminal_tells_supervisor_which_tab_has_the_keyboard() {
        use olo_protocol::{performance::TerminalTab, program::started};
        use std::{
            os::unix::fs::PermissionsExt as _,
            process::{Command, Stdio},
        };
        let dir = tempfile::tempdir_in("/var/tmp").unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        if olo_kit::lint::own_program_with("view::tests::terminal_tells_supervisor_which_tab_has_the_keyboard", |child| {
            child.env("XDG_RUNTIME_DIR", dir.path()).env("WAYLAND_DISPLAY", "test-terminal");
        })
        .is_some()
        {
            return;
        }
        let runtime = std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
        crate::session::report_selection();
        let (changed, heard) = mpsc::channel();
        let _watch = olo_kit::watch::watch([runtime], move |_| {
            let _ = changed.send(());
        })
        .unwrap();
        let me = std::process::id() as i32;
        let start = started(me).unwrap().unwrap();
        let mut shell = Command::new("/usr/bin/cat").stdin(Stdio::piped()).spawn().unwrap();
        let other = shell.id() as i32;
        let link = Link::test_offline();
        let tabs = [me, other].map(|pid| {
            let (session, _) = mouse_link_session_on(&link);
            session.shared.pid.store(pid, Ordering::Relaxed);
            Tab::new(session)
        });
        let mut window = TermWin::new(tabs.into(), 0, None, Vec::new());
        let visible = |wanted| {
            let end = std::time::Instant::now() + Duration::from_secs(3);
            while TerminalTab::shell_for(me, start).map(|(pid, _)| pid) != wanted {
                heard.recv_timeout(end.saturating_duration_since(std::time::Instant::now())).expect("waiting for Terminal's selected tab");
            }
        };
        window.set_focused(true);
        visible(Some(me));
        window.select(1);
        visible(Some(other));
        window.set_focused(false);
        visible(None);
        drop(shell.stdin.take());
        assert!(shell.wait().unwrap().success());
    }

    fn in_terminal_window_test() -> bool {
        let home = crate::test_dir::new("terminal-window-");
        olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |cmd| {
            cmd.env_clear().env("OLO_HEADLESS", "1");
            for key in ["HOME", "TMPDIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_RUNTIME_DIR", "XDG_STATE_HOME"] {
                cmd.env(key, home.path());
            }
            if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
                cmd.env("LD_LIBRARY_PATH", path);
            }
        })
        .is_none()
    }

    /// A terminal's screen in a window, and the rows it last painted.
    struct Screen(Source, Arc<std::sync::Mutex<Pane>>);

    impl olo_kit::View for Screen {
        type Message = ();

        fn body(&mut self, cx: &mut olo_kit::Cx<Self>) -> olo_kit::Element {
            use olo_kit::Styled as _;
            cx.canvas(|screen, g, bounds| {
                let p = Paint { source: &screen.0, scheme: &Scheme::light(), metrics: mouse_link_point().0, font: &Fonts::default(), focused: false, hover: None, preedit: None };
                paint(g, bounds, p, &screen.1.lock().unwrap());
            })
            .size_full()
        }
    }

    // Claude Code draws `╌` across its questions, and Rich draws `┡━╇━┩`
    // under a table's head. Terminal drew each of those as a cross. Python's
    // tabulate draws `╒═╤═╕`, whose lines broke where the font drew one.
    #[test]
    fn terminal_draws_dashed_and_mixed_weight_lines_as_themselves() {
        use olo_kit::{WindowOptions, lint};

        if !in_terminal_window_test() {
            return;
        }
        let _lint = lint::Lint::new();
        let (session, link, drawn) = mouse_link_session();
        print_link_row(&session, &link, &drawn, "─│╌┊┡╇┩╱═║╤╟");
        let screen = Screen(session.source(), Arc::default());
        let pane = screen.1.clone();
        let window = olo_kit::open_window(WindowOptions::new("Lines", 700., 80.), move |_| screen);
        lint::drawn(&window, |_| ());
        window.close();

        let pane = pane.lock().unwrap();
        let rows = pane.rows.borrow();
        let row = rows.rows[0].as_ref().unwrap();
        // The pixels of a cell that its shapes cover, 8 across and 16 down.
        let inked = |col: usize, x: usize, y: usize| {
            let (x, y) = ((col * 8 + x) as f32 + 0.5, y as f32 + 0.5);
            row.shapes.iter().any(|s| matches!(*s, Shape::Rect(left, top, w, h, _) if (left..left + w).contains(&x) && (top..top + h).contains(&y)))
        };
        let (across, down) = ((0..16).find(|&y| inked(0, 0, y)).unwrap(), (0..8).find(|&x| inked(1, x, 0)).unwrap());
        for (x, y) in (0..8).flat_map(|x| (0..16).map(move |y| (x, y))) {
            assert!(!inked(2, x, y) || y == across, "╌ has a stroke at {x}, {y}, off the line ─ is on");
            assert!(!inked(3, x, y) || x == down, "┊ has a stroke at {x}, {y}, off the line │ is on");
        }
        let dashes = [(0..8).map(|x| inked(2, x, across)).collect::<Vec<_>>(), (0..16).map(|y| inked(3, down, y)).collect()];
        assert!(dashes.iter().all(|line| line.contains(&true) && line.contains(&false)), "╌ and ┊ aren't dashed: {dashes:?}");
        // Where a cell has ink at a side, and at its top or bottom.
        let side = |col, x| (0..16).filter(|&y| inked(col, x, y)).collect::<Vec<_>>();
        let end = |col, y| (0..8).filter(|&x| inked(col, x, y)).collect::<Vec<_>>();
        // How thick the line at each edge is: left, right, top and bottom.
        let edges = |col| [side(col, 0), side(col, 7), end(col, 0), end(col, 15)].map(|ink| ink.len());
        assert_eq!([4, 5, 6].map(edges), [[0, 2, 2, 1], [2, 2, 2, 1], [2, 0, 2, 1]], "the edges of ┡, ╇ and ┩");
        assert!(edges(7) == [0; 4] && !row.glyphs.is_empty(), "the font draws ╱");
        assert_eq!([side(10, 0), side(10, 7), end(10, 15)], [side(8, 7), side(8, 0), end(1, 0)], "═ and │ go on in ╤");
        assert_eq!([end(11, 0), end(11, 15), side(11, 7)], [end(9, 15), end(9, 0), side(0, 0)], "║ and ─ go on in ╟");
    }

    #[test]
    fn terminal_highlights_both_cells_of_a_copied_wide_character() {
        use olo_kit::{MouseButton, WindowOptions, lint};

        if !in_terminal_window_test() {
            return;
        }

        let _lint = lint::Lint::new();
        let (session, link, drawn) = mouse_link_session();
        print_link_row(&session, &link, &drawn, "Route 07    東京駅    横浜");
        let (m, bounds, _) = mouse_link_point();
        let at = |col: f32| point(px(PAD.0 + col * m.cell.0), px(PAD.1 + m.cell.1 / 2.));
        let screen = Screen(session.source(), Arc::default());
        let pane = screen.1.clone();
        let window = olo_kit::open_window(WindowOptions::new("Selection", 700., 80.), move |_| screen);
        let mods = Mods::default();
        // 東 occupies columns 12 and 13. Drag to each half, over only
        // its second cell, and over the following character alone.
        for (from, to, text, columns) in [(0.25, 12.75, "Route 07    東", 0..14), (25.75, 13.25, "東京駅    横浜", 12..26), (13.25, 13.75, "東", 12..14), (14.25, 15.75, "京", 14..16)] {
            let mut mouse = Mouse::default();
            let mut out = Output { paste: false, context_menu: None, open: None };
            mouse.down(&session, (&m, bounds, (at(from), PaintedRows::default())), MouseButton::Left, 1, mods, &mut out);
            mouse.moved(&session, &m, bounds, at(to), true, mods);
            mouse.up(&session, &m, bounds, at(to), MouseButton::Left, mods);
            window.update(|_, cx| cx.invalidate());
            lint::drawn(&window, |_| ());
            assert_eq!(session.term.lock().selection_to_string().as_deref(), Some(text));

            // Read the rectangles that paint sent to the Kit, independent
            // of how many adjacent backgrounds were drawn together.
            let pane = pane.lock().unwrap();
            let rows = pane.rows.borrow();
            let rects = &rows.rows[0].as_ref().unwrap().bgs;
            let chosen = hsla(Scheme::light().selection);
            for col in 0..26 {
                let middle = (col as f32 + 0.5) * m.cell.0;
                let lit = rects.iter().any(|&(x, width, c)| c == chosen && x <= middle && middle < x + width);
                assert_eq!(lit, columns.contains(&col), "column {col} when copying {text:?}");
            }
        }
        window.close();
    }

    #[test]
    fn a_quiet_terminal_window_follows_the_selected_tab_in_both_layouts() {
        use olo_kit::{View, lint};

        if !in_terminal_window_test() {
            return;
        }

        let _lint = lint::Lint::new();
        let link = Link::test_offline();
        let tabs = ["Field guide", "Preview"].map(|name| {
            let mut tab = Tab::new(mouse_link_session_on(&link).0);
            tab.session.title = Some(name.into());
            tab
        });
        let mut terminal = terminal_for_undo(link);
        terminal.remembering = true;
        crate::ui::set_terminal(terminal);
        let id = Cx.open_window(crate::ui::WindowOptions::new("Terminal", 720, 320));
        let window = Cx.test_window(id);
        let mut t = TermWin::new(tabs.into(), 1, None, Vec::new());
        crate::retitle(&mut Cx, id, &mut t);
        crate::ui::terminal().windows.insert(id, Win::Term(Box::new(t)));
        Cx.redraw(id);

        let check = |name: &'static str, active: usize, tiled: bool| {
            lint::until_drawn(&window, name, move |_, cx| {
                cx.window_title().as_str() == name && cx.agent_nodes().iter().any(|n| n.role == "Tab" && n.selected == Some(true) && n.name.as_ref().map(|label| label.as_str()) == Some(name))
            });
            let saved = crate::ui::terminal().layout();
            let w = &saved.windows[0];
            assert_eq!((w.active, w.tiled, w.shell), (active, tiled, w.tabs[active]));
        };
        let choose = |command: &'static str| {
            window.update(move |shell, cx| assert!(shell.command(command, cx)));
        };
        check("Preview", 1, false);
        choose("prev-tab");
        check("Field guide", 0, false);
        choose("tile-tabs");
        choose("next-tab");
        check("Preview", 1, true);
        choose("prev-tab");
        check("Field guide", 0, true);
        Cx.close_window(id);
    }

    // A tab whose program sets no title is named after the program in front.
    // Nothing draws the screen of a tab behind another, and the strip still
    // has to follow it. A tab left with a build kept the build's name long
    // after it had ended.
    #[test]
    fn a_background_tab_is_named_after_its_program_only_while_it_runs() {
        use alacritty_terminal::event::WindowSize;
        use olo_kit::lint;
        use std::time::Instant;

        if !in_terminal_window_test() {
            return;
        }

        // Terminal takes its messages and keeps its timers on the app's
        // looper here, as main.rs has it do.
        let ended = lint::program_that_ends(|app| {
            olo_kit::message_handler(app, |message, app| match message.downcast::<crate::ui::Later>() {
                Ok(later) => crate::ui::set_timer(app, *later),
                Err(message) => crate::ui::terminal().message(&mut Cx, message),
            });
        });
        let link = Link::test_offline();
        let mut terminal = terminal_for_undo(link.clone());
        terminal.remembering = true;
        crate::ui::set_terminal(terminal);

        let until = |what: &str, ready: &dyn Fn() -> bool| {
            let end = Instant::now() + lint::DRAWN_GUARD;
            while !ready() {
                assert!(Instant::now() < end, "hit the hang guard waiting for {what}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        // `set -m` has the shell give its program the terminal, as at a
        // prompt. The program ends by itself in a minute if the test never
        // ends it. The shell then waits until its pty closes with this test.
        let command = ["/bin/sh", "-c", "set -m; /usr/bin/sleep 60; read -r line"].map(str::to_owned);
        let size = WindowSize { num_cols: 80, num_lines: 4, cell_width: 8, cell_height: 16 };
        let pty = crate::pty::Pty::spawn(Some(&command), None, None, size, &[]).unwrap();
        let session = Session::start(olo_kit::proxy(), &link, Size { cols: 80, rows: 4 }, (8, 16), Scheme::light(), Start::Spawn { command: None, cwd: None });
        let (shell, shared) = (session.id, session.shared.clone());
        shared.pid.store(pty.pid, Ordering::Relaxed);
        *shared.pty.lock().unwrap() = Some(pty.master);
        until("the program to start", &|| session.foreground().as_deref() == Some("sleep"));

        let mut front = Tab::new(mouse_link_session_on(&link).0);
        front.session.title = Some("Field guide".into());
        let id = Cx.open_window(crate::ui::WindowOptions::new("Terminal", 720, 320));
        let window = Cx.test_window(id);
        let t = TermWin::new(vec![front, Tab::new(session)], 0, None, Vec::new());
        crate::ui::terminal().windows.insert(id, Win::Term(Box::new(t)));
        Cx.redraw(id);

        let named = |behind: &'static str| {
            lint::until_drawn(&window, &format!("the tab behind to be named {behind}"), move |_, cx| {
                cx.agent_nodes().iter().filter(|n| n.role == "Tab").filter_map(|n| n.name.as_ref().map(AsRef::<str>::as_ref)).eq(["Field guide", behind])
            });
        };
        link.test_output(shell, "Compiling");
        named("sleep");

        // SAFETY: the process group of the program started above.
        unsafe { libc::kill(-shared.foreground().unwrap(), libc::SIGTERM) };
        until("the shell to have its terminal back", &|| shared.shell_in_front());
        link.test_output(shell, "\r\n$ ");
        named("Terminal");

        Cx.close_window(id);
        ended.recv_timeout(lint::DRAWN_GUARD).expect("Terminal ran on with no window open");
    }

    #[test]
    fn terminal_kitty_releases_follow_the_press_across_repeats_and_tab_changes() {
        use olo_kit::{Element, KeyDownEvent, KeyUpEvent, Keystroke, View, WindowOptions, div, lint};
        use olo_protocol::{KeyboardProfile, Platform};
        // A private headless window and two recording links. Neither
        // session has a running program, shell or terminal daemon.
        let home = crate::test_dir::new("terminal-keys-");
        if lint::own_program_with(std::thread::current().name().unwrap(), |cmd| {
            cmd.env_clear().env("OLO_HEADLESS", "1");
            for key in ["HOME", "TMPDIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_RUNTIME_DIR", "XDG_STATE_HOME"] {
                cmd.env(key, home.path());
            }
            if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
                cmd.env("LD_LIBRARY_PATH", path);
            }
        })
        .is_some()
        {
            return;
        }

        struct Keys;
        impl View for Keys {
            type Message = ();
            fn body(&mut self, _: &mut olo_kit::Cx<Self>) -> Element {
                div()
            }
        }
        let _lint = lint::Lint::new();
        olo_kit_base::keys::set_app_id("olo.terminal");
        let window = olo_kit::open_window(WindowOptions::new("Input", 240., 80.), |_| Keys);
        let (repeat, scroll, before, after, lost, resumed) = lint::drawn(&window, |cx| {
            let shell = || {
                let (link, input) = Link::test_recording();
                let (session, drawn) = mouse_link_session_on(&link);
                print_link_row(&session, &link, &drawn, "\x1b[>11u");
                (Tab::new(session), input, link)
            };
            let (one, first, link) = shell();
            let (two, last, _other) = shell();
            let mut terminal = terminal_for_undo(link);
            terminal.retitling = true;
            let id = WindowId(1);
            terminal.windows.insert(id, Win::Term(Box::new(TermWin::new(vec![one, two], 0, None, Vec::new()))));
            let press = |name, is_held| KeyDownEvent { keystroke: Keystroke::parse(name).unwrap(), is_held };
            let up = |name| KeyUpEvent { keystroke: Keystroke::parse(name).unwrap() };
            olo_kit_base::keys::set(&KeyboardProfile::builtin(Platform::Windows));
            terminal.key_down(id, &press("ctrl-shift-r", false), cx);
            terminal.key_down(id, &press("ctrl-shift-r", true), cx);
            terminal.key_up(id, &up("ctrl-shift-r"), cx);
            let repeat = first.drain();

            olo_kit_base::keys::set(&KeyboardProfile::builtin(Platform::Mac));
            terminal.key_down(id, &press("shift-home", false), cx);
            terminal.key_up(id, &up("home"), cx);
            let scroll = first.drain();

            terminal.key_down(id, &press("ctrl-r", false), cx);
            terminal.key_down(id, &press("ctrl-pagedown", false), cx);
            terminal.key_up(id, &up("ctrl-pagedown"), cx);
            terminal.key_down(id, &press("ctrl-r", true), cx);
            terminal.key_up(id, &up("ctrl-r"), cx);
            let before = first.drain();
            let after = last.drain();
            terminal.key_down(id, &press("ctrl-a", false), cx);
            let Some(Win::Term(t)) = terminal.windows.get_mut(&id) else { unreachable!() };
            t.set_focused(false);
            t.set_focused(true);
            let lost = last.drain();
            terminal.key_down(id, &press("ctrl-a", true), cx);
            terminal.key_up(id, &up("ctrl-a"), cx);
            let resumed = last.drain();
            (repeat, scroll, before, after, lost, resumed)
        });
        window.close();
        assert_eq!(repeat, b"\x1b[114;5u\x1b[114;5:2u\x1b[114;5:3u", "the release changed modifiers");
        assert!(scroll.is_empty(), "history scrolling leaked a release");
        assert_eq!(before, b"\x1b[114;5u\x1b[114;5:3u");
        assert!(after.is_empty(), "a held key or the tab shortcut reached the new shell");
        assert_eq!(lost, b"\x1b[97;5u\x1b[97;5:3u");
        assert!(resumed.is_empty(), "a canceled key was still held");
    }

    #[test]
    fn terminal_switching_tabs_releases_the_pressed_button_in_the_original_shell() {
        let (link, input) = Link::test_recording();
        let (a, drawn) = mouse_link_session_on(&link);
        let (b, _) = mouse_link_session_on(&link);
        print_link_row(&a, &link, &drawn, "\x1b[?1002h\x1b[?1006h");
        let mut window = TermWin::new(vec![Tab::new(a), Tab::new(b)], 0, None, Vec::new());
        let (metrics, bounds, position) = mouse_link_point();
        let mut out = Output { paste: false, context_menu: None, open: None };
        let tab = window.tab_mut();
        tab.mouse.down(&tab.session, (&metrics, bounds, (position, PaintedRows::default())), olo_kit::MouseButton::Left, 1, Mods::default(), &mut out);
        window.select(1);
        assert_eq!(input.drain(), b"\x1b[<0;2;1M\x1b[<0;2;1m");
        assert!(!window.tabs[0].mouse.held());
    }

    #[test]
    fn terminal_fix1_local_wheel_during_reflow_keeps_fraction_and_order() {
        let controls = [false, true].map(|keyboard_scroll| {
            let (mut session, link, drawn) = mouse_link_session();
            let (metrics, bounds, pos) = mouse_link_point();
            print_link_row(&session, &link, &drawn, "1\r\n2\r\n3\r\n4\r\n5\r\n6\r\n7\r\n8");
            let (early, ()) = during_locked_reflow(&mut session, &drawn, move |s| {
                let pane = Pane::default();
                let mut mouse = Mouse::default();
                let step = (olo_kit::ScrollKind::Wheel, olo_kit::TouchPhase::Moved);
                mouse.wheel(s, &pane, &metrics, bounds, pos, 16.0, step, Mods::default());
                if keyboard_scroll {
                    assert!(key(s, Key { name: "end", shift: true, ctrl: false, alt: false }, false).handled);
                    let fingers = (olo_kit::ScrollKind::Fingers, olo_kit::TouchPhase::Moved);
                    mouse.wheel(s, &pane, &metrics, bounds, pos, 10.0, fingers, Mods::default());
                    mouse.wheel(s, &pane, &metrics, bounds, pos, 14.0, fingers, Mods::default());
                }
            });
            assert!(early, "local wheel input waited for the grid");
            let (position, offset) = scroll_position(&session);
            (offset, position - offset as f32 * metrics.cell.1)
        });
        assert_eq!(controls, [(1, 0.0), (1, 8.0)], "reflow lost or reordered local scroll input");
    }

    #[test]
    fn terminal_metrics_pty_keys_text_and_paste_during_reflow() {
        let (link, input) = Link::test_recording();
        let (mut session, drawn) = mouse_link_session_on(&link);
        print_link_row(&session, &link, &drawn, "\x1b[?2004h\x1b[?1004h\x1b[>3u1\r\n2\r\n3\r\n4\r\n5\r\n6");
        let (early, bytes) = during_locked_reflow(&mut session, &drawn, move |s| {
            let k = Key { name: "c", ctrl: true, alt: false, shift: false };
            let press = key(s, k, false);
            assert!(press.handled);
            assert!(key(s, k, true).handled);
            assert!(release(s, press.release));
            s.report_focus(false);
            text(s, "猫");
            paste(s, "x\ny");
            s.report_focus(true);
            assert!(key(s, Key { name: "home", ctrl: false, alt: false, shift: true }, false).handled);
            input.drain()
        });
        assert!(early, "key, IME text, paste or keyboard scroll waited for reflow");
        assert_eq!(bytes, "\x1b[99;5u\x1b[99;5:2u\x1b[99;5:3u\x1b[O猫\x1b[200~x\ny\x1b[201~\x1b[I".as_bytes());
        let term = session.term.lock();
        assert!(term.is_focused);
        assert!(term.grid().history_size() > 0);
        assert_eq!(term.grid().display_offset(), term.grid().history_size());
    }

    #[test]
    fn terminal_metrics_pty_mouse_buttons_and_wheel_during_reflow() {
        let (link, input) = Link::test_recording();
        let (mut session, drawn) = mouse_link_session_on(&link);
        print_link_row(&session, &link, &drawn, "\x1b[?1002h\x1b[?1006h");
        let (metrics, bounds, position) = mouse_link_point();
        let hit = (&metrics, bounds, (position, PaintedRows { offset: Some(0), ..PaintedRows::default() }));
        let (left, right) = (olo_kit::MouseButton::Left, olo_kit::MouseButton::Right);
        let mods = Mods::default();
        let mut mouse = Mouse::default();
        let mut out = Output { paste: false, context_menu: None, open: None };
        mouse.down(&session, hit, left, 1, mods, &mut out);
        let (early, (bytes, held)) = during_locked_reflow(&mut session, &drawn, move |s| {
            mouse.down(s, hit, right, 1, mods, &mut out);
            mouse.up(s, &metrics, bounds, position, right, mods);
            mouse.up(s, &metrics, bounds, position, left, mods);
            mouse.up(s, &metrics, bounds, position, left, mods);
            mouse.wheel(s, &Pane::default(), &metrics, bounds, position, 16.0, (olo_kit::ScrollKind::Fingers, olo_kit::TouchPhase::Moved), mods);
            (input.drain(), mouse.held())
        });
        assert!(early, "PTY mouse input waited for reflow");
        assert_eq!(bytes, b"\x1b[<0;2;1M\x1b[<2;2;1M\x1b[<2;2;1m\x1b[<0;2;1m\x1b[<64;2;1M");
        assert!(!held);
    }

    #[test]
    fn terminal_metrics_selection_release_during_reflow() {
        let (mut session, link, drawn) = mouse_link_session();
        let (metrics, bounds, position) = mouse_link_point();
        let mods = Mods::default();
        let mut mouse = Mouse::default();
        let mut out = Output { paste: false, context_menu: None, open: None };
        let pane = Pane::default();
        print_link_row(&session, &link, &drawn, "1\r\n2\r\n3\r\n4\r\n5");
        mouse.down(&session, (&metrics, bounds, (position, PaintedRows::default())), olo_kit::MouseButton::Left, 1, mods, &mut out);
        assert!(session.term.lock().selection.as_ref().is_some_and(Selection::is_empty));
        let (early, held) = during_locked_reflow(&mut session, &drawn, move |s| {
            mouse.up(s, &metrics, bounds, position, olo_kit::MouseButton::Left, mods);
            mouse.wheel(s, &pane, &metrics, bounds, position, 10.0, (olo_kit::ScrollKind::Fingers, olo_kit::TouchPhase::Ended), mods);
            mouse.held()
        });
        assert!(early, "local selection release or wheel waited for the grid");
        assert!(!held);
        assert!(session.term.lock().selection.is_none());
    }

    #[test]
    fn terminal_mouse_motion_returns_while_reflow_holds_the_grid() {
        let (mut session, link, drawn) = mouse_link_session();
        let (metrics, bounds, position) = mouse_link_point();
        print_link_row(&session, &link, &drawn, "https://example.org/a");
        let (early, _) = during_locked_reflow(&mut session, &drawn, |s| {
            let mut mouse = Mouse::default();
            assert!(!mouse.hover_at(s, &metrics, bounds, (position, PaintedRows::default()), true));
            mouse.moved(s, &metrics, bounds, position, false, Mods::default());
        });
        assert!(early, "mouse motion waited for the reflowing grid");
    }

    #[test]
    fn terminal_unowned_mouse_up_returns_while_reflow_holds_the_grid() {
        let (mut session, link, drawn) = mouse_link_session();
        let (metrics, bounds, position) = mouse_link_point();
        print_link_row(&session, &link, &drawn, "scrollbar release");
        let (early, _) = during_locked_reflow(&mut session, &drawn, |s| {
            let mut mouse = Mouse::default();
            assert!(!mouse.held());
            mouse.up(s, &metrics, bounds, position, olo_kit::MouseButton::Left, Mods::default());
        });
        assert!(early, "an unowned mouse release waited for the reflowing grid");
    }

    #[test]
    fn terminal_scrollbar_uses_its_own_pane_metrics_during_reflow() {
        let (mut session, link, drawn) = mouse_link_session();
        print_link_row(&session, &link, &drawn, "history\r\nfirst\r\nsecond\r\nthird\r\nlast");
        let pane = Pane::default();
        let before = pane.scrollbar_metrics(&session);
        let (early, (cached, uncached, scrolled, pane)) = during_locked_reflow(&mut session, &drawn, move |s| {
            let cached = pane.scrollbar_metrics(s);
            let uncached = Pane::default().scrollbar_metrics(s);
            let scrolled = scrollbar_scroll(&s.source(), 0.0);
            (cached, uncached, scrolled, pane)
        });
        assert!(early, "scrollbar construction or input waited for the reflowing grid");
        assert_eq!(cached, before);
        assert!(uncached.is_none());
        assert!(!scrolled);
        assert_eq!(pane.scrollbar_metrics(&session).unwrap().1, 3.0);
        assert!(scrollbar_scroll(&session.source(), 0.0));
        assert_eq!(pane.scrollbar_metrics(&session).unwrap().0, 0.0);
    }

    #[test]
    fn terminal_link_click_reads_the_cell_after_redraw() {
        let (session, link, drawn) = mouse_link_session();
        let (metrics, bounds, position) = mouse_link_point();
        let mods = Mods { command: true, ..Default::default() };
        let mut found = Vec::new();
        for text in ["https://example.org/b", "plain text"] {
            let mut mouse = Mouse::default();
            print_link_row(&session, &link, &drawn, "https://example.org/a");
            assert!(mouse.hover_at(&session, &metrics, bounds, (position, PaintedRows::default()), true));
            print_link_row(&session, &link, &drawn, text);
            let mut out = Output { paste: false, context_menu: None, open: None };
            mouse.down(&session, (&metrics, bounds, (position, PaintedRows::default())), olo_kit::MouseButton::Left, 1, mods, &mut out);
            found.push(out.open);
        }
        assert_eq!(found, [Some(links::Target::Url("https://example.org/b".into())), None], "a press reused the link from before the redraw");
    }

    #[test]
    fn terminal_replacing_a_hovered_link_with_the_same_span_requests_redraw() {
        let (session, link, drawn) = mouse_link_session();
        let (metrics, bounds, position) = mouse_link_point();
        let mut mouse = Mouse::default();
        print_link_row(&session, &link, &drawn, "https://example.org/a");
        assert!(mouse.hover_at(&session, &metrics, bounds, (position, PaintedRows::default()), true));
        let before = mouse.hover.as_ref().unwrap().point;
        print_link_row(&session, &link, &drawn, "https://example.org/b");
        assert!(!Mouse::link_is_current(&session, before));
        assert!(mouse.hover_at(&session, &metrics, bounds, (position, PaintedRows::default()), true), "a current replacement at the same span did not request a redraw");
        print_link_row(&session, &link, &drawn, "plain text");
        let generation = session.shared.link_generation.load(Ordering::Relaxed);
        assert!(mouse.hover.as_ref().unwrap().visible_cells(generation, 0).is_none(), "plain text left a current underline and hand cursor");
    }

    #[test]
    fn terminal_relative_link_follows_the_shells_reported_directory() {
        let root = crate::test_dir::new("terminal-brush-");
        let file = root.path().join("src/example.rs");
        std::fs::create_dir(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "").unwrap();
        let (wake, drawn) = mpsc::channel();
        let (answer, resolved) = mpsc::channel();
        let proxy = olo_kit_base::Proxy::new(move |message| {
            let Ok(message) = message.downcast::<Message>() else { return };
            match message.1 {
                TermEvent::Wakeup => wake.send(()).unwrap(),
                TermEvent::LinkResolved(path) => answer.send(path).unwrap(),
                _ => {}
            }
        });
        let link = Link::test_offline();
        let attach = Start::Attach { id: 1, pid: Some(std::process::id() as i32), cwd: None };
        let session = Session::start(proxy, &link, Size { cols: 80, rows: 4 }, (8, 16), Scheme::light(), attach);
        print_link_row(&session, &link, &drawn, "src/example.rs");
        let uri = format!("file://{}", root.path().display());
        let now = session.shared.shell_cwd();
        let here = crate::said::Here { user: "test".into(), host: "fixture".into(), home: root.path().to_owned() };
        session.shared.said.lock().unwrap().osc7(uri.as_bytes(), true, &here, now.as_deref());
        let (metrics, bounds, position) = mouse_link_point();
        let mut mouse = Mouse::default();
        mouse.hover_at(&session, &metrics, bounds, (position, PaintedRows::default()), true);
        let lookup = mouse.next_link_lookup(&session).unwrap();
        // Stand in for the PTY and an identified external brush shell.
        session.resolve_link_with(lookup, crate::io::Shared::shell, |_| true);
        let result = resolved.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(result.hover.target, Some(links::Target::Path(file, None)));
    }

    #[test]
    fn terminal_plain_press_clears_a_pending_path_hover() {
        let (session, link, drawn) = mouse_link_session();
        let (metrics, bounds, position) = mouse_link_point();
        let mut mouse = Mouse::default();
        print_link_row(&session, &link, &drawn, "src/example.rs");
        mouse.hover_at(&session, &metrics, bounds, (position, PaintedRows::default()), true);
        let active = mouse.next_link_lookup(&session).unwrap();
        let other = point(position.x + px(metrics.cell.0), position.y);
        mouse.hover_at(&session, &metrics, bounds, (other, PaintedRows::default()), true);
        let mut out = Output { paste: false, context_menu: None, open: None };
        mouse.down(&session, (&metrics, bounds, (other, PaintedRows::default())), olo_kit::MouseButton::Left, 1, Mods::default(), &mut out);
        mouse.link_resolved(&session, active.resolve(|| Some("/work".into()), |_| true));
        assert!(mouse.next_link_lookup(&session).is_none(), "a plain press left a hover probe queued");
        assert!(mouse.hover.is_none(), "a late file lookup restored Command-hover after a plain press");
    }

    #[test]
    fn terminal_link_actions_wait_for_a_busy_grid_outside_reflow() {
        let text = "https://example.org/a";
        let (session, link, drawn) = mouse_link_session();
        print_link_row(&session, &link, &drawn, text);
        assert!(!session.reflowing());
        let (metrics, bounds, position) = mouse_link_point();
        let point = Mouse::link_point(&session, &session.term.lock(), &metrics, bounds, (position, PaintedRows::default())).unwrap();
        let (target, current) = std::thread::scope(|scope| {
            let guard = session.term.lock();
            let (starting, ready) = mpsc::channel();
            let validate = starting.clone();
            let (clicked, click) = mpsc::channel();
            let (checked, check) = mpsc::channel();
            let session = &session;
            scope.spawn(move || {
                starting.send(()).unwrap();
                let mut mouse = Mouse::default();
                let mut out = Output { paste: false, context_menu: None, open: None };
                mouse.down(session, (&metrics, bounds, (position, PaintedRows::default())), olo_kit::MouseButton::Left, 1, Mods { command: true, ..Default::default() }, &mut out);
                clicked.send(out.open).unwrap();
            });
            scope.spawn(move || {
                validate.send(()).unwrap();
                checked.send(Mouse::link_is_current(session, point)).unwrap();
            });
            let wait = Duration::from_secs(5);
            ready.recv_timeout(wait).unwrap();
            ready.recv_timeout(wait).unwrap();
            let early_click = click.recv_timeout(Duration::from_millis(250)).ok();
            let early_check = check.recv_timeout(Duration::from_millis(250)).ok();
            drop(guard);
            (early_click.unwrap_or_else(|| click.recv_timeout(wait).unwrap()), early_check.unwrap_or_else(|| check.recv_timeout(wait).unwrap()))
        });
        assert_eq!((target, current), (Some(links::Target::Url(text.into())), true), "the busy grid discarded a Command-click or a current link result");
    }

    #[test]
    fn terminal_clear_history_invalidates_link_points_at_offset_zero() {
        let (session, link, drawn) = mouse_link_session();
        print_link_row(&session, &link, &drawn, "\r\n\r\n\r\n\r\n\x1b[Hsrc/example.rs");
        let (metrics, bounds, position) = mouse_link_point();
        let point = {
            let term = session.term.lock();
            assert!(term.grid().history_size() > 0);
            assert_eq!(term.grid().display_offset(), 0);
            Mouse::link_point(&session, &term, &metrics, bounds, (position, PaintedRows::default())).unwrap()
        };
        assert!(Mouse::link_is_current(&session, point));
        session.clear_history();
        assert_eq!(session.term.lock().grid().display_offset(), 0);
        assert!(!Mouse::link_is_current(&session, point), "clearing history left the old link point current");
    }

    #[test]
    fn terminal_path_hover_does_not_wait_for_a_directory_probe() {
        let (session, link, drawn) = mouse_link_session();
        let (metrics, bounds, position) = mouse_link_point();
        print_link_row(&session, &link, &drawn, "src/example.rs");
        let mut mouse = Mouse::default();
        mouse.hover_at(&session, &metrics, bounds, (position, PaintedRows::default()), true);
        let lookup = mouse.next_link_lookup(&session).unwrap();
        let (started, probe) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            lookup.resolve(
                || {
                    started.send(()).unwrap();
                    released.recv_timeout(Duration::from_secs(5)).unwrap();
                    Some("/work".into())
                },
                |_| true,
            )
        });
        probe.recv_timeout(Duration::from_secs(5)).unwrap();
        print_link_row(&session, &link, &drawn, "src/replacement.rs");
        mouse.hover_at(&session, &metrics, bounds, (position, PaintedRows::default()), true);
        assert!(mouse.next_link_lookup(&session).is_none(), "started another probe while the first was blocked");
        release.send(()).unwrap();
        assert!(mouse.link_resolved(&session, handle.join().unwrap()).is_none());
        assert!(mouse.hover.as_ref().unwrap().target.is_none(), "an obsolete probe replaced the hover");
        let latest = mouse.next_link_lookup(&session).unwrap().resolve(|| Some("/work".into()), |_| true);
        mouse.link_resolved(&session, latest);
        assert_eq!(mouse.hover.unwrap().target, Some(links::Target::Path("/work/src/replacement.rs".into(), None)));
    }

    #[test]
    fn terminal_delayed_path_click_matches_the_press_and_visible_grid() {
        let (session, link, drawn) = mouse_link_session();
        let (metrics, bounds, position) = mouse_link_point();
        let command = Mods { command: true, ..Default::default() };
        let left = olo_kit::MouseButton::Left;
        let mut mouse = Mouse::default();
        let mut out = Output { paste: false, context_menu: None, open: None };
        print_link_row(&session, &link, &drawn, "\r\n\r\n\r\n\r\n\x1b[Hsrc/example.rs");
        for invalidated in ["redraw", "scroll", "scroll round trip", "new press", "none"] {
            print_link_row(&session, &link, &drawn, "src/example.rs");
            mouse.down(&session, (&metrics, bounds, (position, PaintedRows::default())), left, 1, command, &mut out);
            let lookup = mouse.next_link_lookup(&session).unwrap();
            mouse.up(&session, &metrics, bounds, position, left, command);
            match invalidated {
                "redraw" => print_link_row(&session, &link, &drawn, "src/different.rs"),
                "scroll" | "scroll round trip" => {
                    let mut term = session.term.lock();
                    session.shared.scroll_display(&mut term, Scroll::Delta(1));
                    assert!(term.grid().display_offset() > 0);
                    if invalidated == "scroll round trip" {
                        session.shared.scroll_display(&mut term, Scroll::Bottom);
                    }
                }
                "new press" => mouse.down(&session, (&metrics, bounds, (position, PaintedRows::default())), left, 1, Mods::default(), &mut out),
                _ => {}
            }
            assert!(out.open.is_none());
            let resolved = lookup.resolve(|| Some("/work".into()), |_| true);
            let expected = (invalidated == "none").then(|| links::Target::Path("/work/src/example.rs".into(), None));
            assert_eq!(mouse.link_resolved(&session, resolved), expected, "{invalidated}");
            session.shared.scroll_display(&mut session.term.lock(), Scroll::Bottom);
        }
    }

    #[test]
    fn terminal_second_press_on_the_same_file_uses_its_own_lookup() {
        let (session, link, drawn) = mouse_link_session();
        let (metrics, bounds, position) = mouse_link_point();
        let command = Mods { command: true, ..Default::default() };
        let left = olo_kit::MouseButton::Left;
        let mut mouse = Mouse::default();
        let mut out = Output { paste: false, context_menu: None, open: None };
        print_link_row(&session, &link, &drawn, "src/example.rs");
        mouse.down(&session, (&metrics, bounds, (position, PaintedRows::default())), left, 1, command, &mut out);
        let first = mouse.next_link_lookup(&session).unwrap();
        mouse.up(&session, &metrics, bounds, position, left, command);
        mouse.down(&session, (&metrics, bounds, (position, PaintedRows::default())), left, 1, command, &mut out);
        mouse.up(&session, &metrics, bounds, position, left, command);
        assert!(mouse.next_link_lookup(&session).is_none());
        let earlier = first.resolve(|| Some("/earlier".into()), |_| true);
        assert!(mouse.link_resolved(&session, earlier).is_none(), "a second press on the same cell opened the first lookup's file");
        let later = mouse.next_link_lookup(&session).unwrap().resolve(|| Some("/later".into()), |_| true);
        assert_eq!(mouse.link_resolved(&session, later), Some(links::Target::Path("/later/src/example.rs".into(), None)));
    }

    #[test]
    fn terminal_delayed_path_click_is_cancelled_on_tab_selection() {
        let (metrics, bounds, position) = mouse_link_point();
        let command = Mods { command: true, ..Default::default() };
        let left = olo_kit::MouseButton::Left;
        for (tiled, exists) in [(true, true), (false, true), (true, false), (false, false)] {
            let (a, link, drawn) = mouse_link_session();
            let (b, _, _) = mouse_link_session();
            print_link_row(&a, &link, &drawn, "src/example.rs");
            let mut window = crate::TermWin::new(vec![crate::Tab::new(a), crate::Tab::new(b)], 0, None, Vec::new());
            window.tiled = tiled;
            let tab = &mut window.tabs[0];
            let mut out = Output { paste: false, context_menu: None, open: None };
            tab.mouse.down(&tab.session, (&metrics, bounds, (position, PaintedRows::default())), left, 1, command, &mut out);
            let lookup = tab.mouse.next_link_lookup(&tab.session).unwrap();
            tab.mouse.up(&tab.session, &metrics, bounds, position, left, command);
            window.select(1);
            assert_eq!(window.drawn(0), tiled);
            if !tiled {
                window.select(0);
            }
            assert!(window.drawn(0));
            let tab = &mut window.tabs[0];
            let resolved = lookup.resolve(|| Some("/work".into()), |_| exists);
            assert!(tab.mouse.link_resolved(&tab.session, resolved).is_none(), "a delayed path opened after a tab switch (tiled: {tiled})");
            assert!(tab.mouse.last_click.is_none(), "a missed lookup replayed a click after a tab switch (tiled: {tiled})");
        }
    }

    #[test]
    fn terminal_only_agrees_to_end_the_session_for_the_shells_it_asked_about() {
        use olo_kit::{
            SessionEnd,
            SessionEndAnswer::{self, Agreed, Asking, Refused, Withdrew},
            SessionEndEvent::{Cancelled, Ending},
            SessionEnding,
        };

        #[derive(Default)]
        struct Desktop {
            next: u64,
            closed: Vec<WindowId>,
            replies: Vec<(u32, SessionEndAnswer)>,
        }
        impl crate::ending::Prompt for Desktop {
            fn ask(&mut self) -> WindowId {
                self.next += 1;
                WindowId(self.next)
            }
            fn dismiss(&mut self, id: WindowId) {
                self.closed.push(id);
            }
            fn answer(&mut self, ending: SessionEnding, answer: SessionEndAnswer) {
                self.replies.push((ending.serial(), answer));
            }
        }
        let mut desktop = Desktop::default();
        let link = Link::test_offline();
        let mut terminal = terminal_for_undo(link.clone());
        let log_out = Ending { serial: 1, why: SessionEnd::LogOut };
        terminal.session_event(&mut desktop, log_out);
        terminal.shell_started(&mut desktop);
        let (session, _) = mouse_link_session_on(&link);
        let shell = session.id;
        terminal.windows.insert(WindowId(100), Win::Term(Box::new(TermWin::new(vec![Tab::new(session)], 0, None, Vec::new()))));
        terminal.session_event(&mut desktop, log_out);
        terminal.answer_session(&mut desktop, WindowId(1), true);
        terminal.session_event(&mut desktop, log_out);
        assert_eq!(desktop.replies, [(1, Agreed), (1, Withdrew), (1, Asking), (1, Agreed), (1, Agreed)]);
        terminal.session_event(&mut desktop, Cancelled { serial: 1 });
        terminal.session_event(&mut desktop, Ending { serial: 2, why: SessionEnd::Restart });
        terminal.session_event(&mut desktop, Cancelled { serial: 2 });
        terminal.answer_session(&mut desktop, WindowId(2), true);
        terminal.session_event(&mut desktop, Ending { serial: 3, why: SessionEnd::ShutDown });
        terminal.session_event(&mut desktop, Cancelled { serial: 2 });
        terminal.answer_session(&mut desktop, WindowId(3), false);
        assert_eq!(desktop.closed, [WindowId(1), WindowId(2), WindowId(3)]);
        assert_eq!(&desktop.replies[5..], [(2, Asking), (3, Asking), (3, Refused)]);
        assert_eq!(terminal.find_shell(shell), Some((WindowId(100), 0)));
    }

    #[test]
    fn a_codex_clock_above_a_long_queue_keeps_the_tab_working() {
        use crate::agent::{self, Agent, State};

        let (link, _sent) = Link::test_recording();
        let size = Size { cols: 90, rows: 60 };
        let session = Session::start(olo_kit_base::Proxy::new(|_| {}), &link, size, (8, 16), Scheme::light(), Start::Spawn { command: None, cwd: None });
        let mut feed = crate::io::Feeder::default();
        let queue = "    with another line\r\n".repeat(33);
        let rule = "─".repeat(68);
        for (clock, expected) in [("• Working (12s • esc to interrupt)", State::Working), ("• The result", State::Idle)] {
            let screen = format!(
                "\x1b[2J\x1b[20;1H{clock}\r\n• Messages to be submitted after next tool call\r\n  ↳ Check this\r\n{queue}{rule}\r\n› Ask Codex to do anything\r\n{rule}\r\n  model high · Amber\r\n  ← for agents · ? for shortcuts"
            );
            feed.feed(&mut session.term.lock(), &session.shared, screen.as_bytes(), &mut Vec::new());
            assert_eq!(agent::activity(Agent::Codex, &session.term.lock()).1, expected);
        }
    }

    // A settled watcher reading goes to Terminal. The link records input
    // locally and there is no PTY, foreground process or real agent.
    mod terminal_stop_lifecycle {
        use super::*;
        use crate::agent::{self, Agent};

        const QUESTION: &str = "Claude Code\r\n● Bash(ls)\r\n Do you want to proceed?\r\n ❯ 1. Yes\r\n   2. No\r\n Esc to cancel\r\n";
        const PARTIAL: &str = "Claude Code\r\n● Bash(ls)\r\n Do you want to proceed?\r\n";
        const REST: &str = "Claude Code\r\n● Done.\r\n──────────────────────────────\r\n❯ \r\n──────────────────────────────\r\n  ? for shortcuts\r\n";
        const ID: WindowId = WindowId(100);
        const SHELL: u64 = 7;

        struct Prompt {
            terminal: Terminal,
            sent: crate::client::TestInput,
            feed: crate::io::Feeder,
        }

        impl Prompt {
            fn new(stopped: Option<u64>) -> Self {
                let (link, sent) = Link::test_recording();
                let size = Size { cols: 90, rows: 10 };
                let session = Session::start(olo_kit_base::Proxy::new(|_| {}), &link, size, (8, 16), Scheme::light(), Start::Attach { id: SHELL, pid: None, cwd: None });
                let mut terminal = terminal_for_undo(link);
                terminal.windows.insert(ID, Win::Term(Box::new(TermWin::new(vec![Tab::new(session)], 0, None, Vec::new()))));
                terminal.set_auto_approve_from(&mut Cx, SHELL, true, stopped);
                Self { terminal, sent, feed: crate::io::Feeder::default() }
            }

            fn tab(&self) -> &Tab {
                let Some(Win::Term(win)) = self.terminal.windows.get(&ID) else { unreachable!() };
                &win.tabs[0]
            }

            fn window(&mut self) -> &mut TermWin {
                let Some(Win::Term(win)) = self.terminal.windows.get_mut(&ID) else { unreachable!() };
                win
            }

            fn another_tab(&mut self) -> crate::client::TestInput {
                let (link, sent) = Link::test_recording();
                let (session, _) = mouse_link_session_on(&link);
                self.window().tabs.push(Tab::new(session));
                sent
            }

            fn counting(&self) -> bool {
                // Terminal names the pending question to screen readers during the countdown.
                self.tab().status("").is_some_and(|name| name.contains("Do you want to proceed?"))
            }

            fn read(&mut self, rows: &str) {
                self.read_as(rows, rows == QUESTION);
            }

            fn read_as(&mut self, rows: &str, can_answer: bool) {
                let Some(Win::Term(win)) = self.terminal.windows.get_mut(&ID) else { unreachable!() };
                let tab = &mut win.tabs[0];
                let mut term = tab.session.term.lock();
                self.feed.feed(&mut term, &tab.session.shared, format!("\x1b[2J\x1b[H{rows}").as_bytes(), &mut Vec::new());
                let (screen, state) = agent::activity(Agent::Claude, &term);
                drop(term);
                tab.agent = Some((Agent::Claude, state));
                let ask = agent::Approval::read(Agent::Claude, &screen, state);
                assert_eq!(matches!(ask, agent::Approval::Question(_)), can_answer, "{rows}");
                assert_eq!(olo_agent_screen::at_prompt(Agent::Claude, &screen), rows == REST);
                self.terminal.auto_approve_asking(&mut Cx, agent::Asking(SHELL, ask));
                assert!(self.sent.drain().is_empty(), "a reading sent input");
            }

            fn watch(&mut self) -> mpsc::Receiver<agent::Asking> {
                let (tx, rx) = mpsc::channel();
                let proxy = olo_kit_base::Proxy::new(move |message| {
                    if let Ok(read) = message.downcast::<agent::Asking>() {
                        let _ = tx.send(*read);
                    }
                });
                // The foreground identity is synthetic. The real watcher
                // reads the emulator, settles the screen and posts changes.
                self.terminal.agents = agent::Watcher::watching(proxy, |_| Some(Agent::Claude));
                let grid = self.tab().session.term.clone();
                let shared = self.tab().session.shared.clone();
                self.terminal.agents.watch(SHELL, &grid, &shared);
                rx
            }

            fn stop(&mut self) {
                self.read(QUESTION);
                assert!(self.counting());
                self.terminal.auto_approve_stop(&mut Cx, SHELL);
                assert!(!self.counting());
            }
        }

        // Only the dedicated child can touch the layout. It has no
        // display, daemon or inherited user data.
        fn private_layout() -> bool {
            let temp = crate::test_dir::new("terminal-stop-");
            if olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |cmd| {
                cmd.env_clear().env("OLO_HEADLESS", "1");
                for var in ["HOME", "TMPDIR", "XDG_RUNTIME_DIR", "XDG_STATE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "OLO_TEST_STOP_HOME"] {
                    cmd.env(var, temp.path());
                }
                if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
                    cmd.env("LD_LIBRARY_PATH", path);
                }
            })
            .is_some()
            {
                return false;
            }
            let root = std::path::PathBuf::from(std::env::var_os("OLO_TEST_STOP_HOME").unwrap());
            assert_eq!(crate::layout_path(), Some(root.join("olo/terminal/windows.json")));
            assert!(!crate::layout_path().unwrap().exists());
            true
        }

        fn saved_stop() -> u64 {
            let layout = crate::remembered().expect("private saved window");
            assert_eq!(layout.windows[0].tabs, [SHELL]);
            layout.windows[0].auto_approve[0].expect("Auto Approve stayed on")
        }

        #[test]
        fn stop_save_an_older_snapshot_finishes_last() {
            if !private_layout() {
                return;
            }
            let mut pane = Prompt::new(None);
            // Hold the first worker's job until Quit has saved the Stop.
            let older = pane.terminal.layout_write().unwrap();
            pane.stop();
            pane.terminal.remember(true);
            let stopped = saved_stop();
            assert_ne!(stopped, 0);
            older();
            assert_eq!(saved_stop(), stopped, "a late save undid Stop");
            let mut restored = Prompt::new(Some(saved_stop()));
            restored.read(QUESTION);
            assert!(!restored.counting());
        }

        #[test]
        fn stop_save_without_drawing_the_window() {
            if !private_layout() {
                return;
            }
            struct Sent;
            let (tx, timers) = mpsc::channel();
            let ended = olo_kit::lint::program_that_ends(move |app| {
                olo_kit::stay_resident();
                olo_kit::message_handler(app, move |message, _| {
                    if message.is::<Sent>() {
                        tx.send(None).unwrap();
                    } else if let Ok(timer) = message.downcast::<crate::ui::Later>() {
                        tx.send(Some(timer)).unwrap();
                    }
                });
            });
            let mut pane = Prompt::new(None);
            pane.terminal.remember(true);
            assert_eq!(saved_stop(), 0);
            let saved = |pane: &mut Prompt, stopped: bool| {
                // Deliver queued timers before looking at the file. A
                // stopped countdown must never receive a tick here.
                olo_kit::proxy().send(Sent);
                let wait = Duration::from_secs(3);
                let end = std::time::Instant::now() + wait;
                while let Some(mut timer) = timers.recv_timeout(end.saturating_duration_since(std::time::Instant::now())).expect("Terminal timers") {
                    if timer.wait == crate::REMEMBER_AFTER && !timer.stopped.load(std::sync::atomic::Ordering::Acquire) {
                        let _ = (timer.then)(&mut pane.terminal, &mut Cx);
                    }
                }
                while (saved_stop() != 0) != stopped && std::time::Instant::now() < end {
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert!(pane.sent.drain().is_empty());
                assert_eq!(saved_stop() != 0, stopped, "the saved Stop depended on the window drawing");
            };
            pane.stop();
            saved(&mut pane, true);
            pane.read(REST);
            saved(&mut pane, false);
            olo_kit::quit();
            ended.recv_timeout(Duration::from_secs(3)).unwrap();
        }

        #[test]
        fn a_busy_grid_does_not_lose_the_last_field_report() {
            if !private_layout() {
                return;
            }
            let mut pane = Prompt::new(None);
            pane.stop();
            let grid = pane.tab().session.term.clone();
            let shared = pane.tab().session.shared.clone();
            pane.feed.feed(&mut grid.lock(), &shared, format!("\x1b[2J\x1b[H{REST}").as_bytes(), &mut Vec::new());
            let rx = pane.watch();
            let field = rx.recv_timeout(Duration::from_secs(5)).expect("the first field report");
            assert!(matches!(field.1, agent::Approval::Field(Agent::Claude)));
            // A redraw owns the grid as the looper hears about the field.
            // No more output arrives before the next question.
            let drawing = grid.lock();
            pane.terminal.auto_approve_asking(&mut Cx, field);
            drop(drawing);
            let retry = rx.recv_timeout(Duration::from_secs(5)).expect("the field should be checked again without new output");
            assert!(matches!(retry.1, agent::Approval::Field(Agent::Claude)));
            pane.terminal.auto_approve_asking(&mut Cx, retry);
            pane.read(QUESTION);
            assert!(pane.counting(), "the old Stop reached the next question");
        }

        #[test]
        fn a_choice_only_the_timer_saw_drawing_starts_a_fresh_countdown() {
            if !private_layout() {
                return;
            }
            let mut pane = Prompt::new(None);
            pane.read(QUESTION);
            let rx = pane.watch();
            let first = rx.recv_timeout(Duration::from_secs(5)).expect("the original question");
            pane.terminal.auto_approve_asking(&mut Cx, first);
            // The timer catches the new number between two watcher readings.
            let grid = pane.tab().session.term.clone();
            let shared = pane.tab().session.shared.clone();
            let partial = QUESTION.replace(" Esc to cancel", "   3.");
            pane.feed.feed(&mut grid.lock(), &shared, format!("\x1b[2J\x1b[H{partial}").as_bytes(), &mut Vec::new());
            let Some(Win::Term(win)) = pane.terminal.windows.get_mut(&ID) else { unreachable!() };
            let pending = win.tabs[0].auto_approve.as_mut().unwrap().pending.as_mut().unwrap();
            pending.due = std::time::Instant::now();
            let key = pending.key;
            assert_eq!(pane.terminal.auto_approve_tick(&mut Cx, SHELL, key, |_| Some(Agent::Claude)), None);
            assert!(!pane.counting() && pane.sent.drain().is_empty());

            pane.terminal.link.test_output(SHELL, &format!("\x1b[2J\x1b[H{QUESTION}"));
            let again = rx.recv_timeout(Duration::from_secs(5)).expect("the complete question after the redraw");
            pane.terminal.auto_approve_asking(&mut Cx, again);
            assert!(pane.counting() && pane.sent.drain().is_empty());
        }

        #[test]
        fn a_partial_redraw_keeps_the_stop() {
            let mut pane = Prompt::new(None);
            pane.stop();
            pane.read(PARTIAL);
            pane.read(QUESTION);
            assert!(!pane.counting(), "the same question started counting down after a partial redraw");
            pane.terminal.auto_approve_asking(&mut Cx, agent::Asking(SHELL, agent::Approval::Field(Agent::Claude)));
            pane.read(QUESTION);
            assert!(!pane.counting(), "a stale field report cleared Stop over a live chooser");
        }

        #[test]
        fn returning_to_the_input_field_ends_the_stop() {
            let mut pane = Prompt::new(None);
            pane.stop();
            pane.read(REST);
            pane.terminal.typed_text(&mut Cx, ID, "x");
            assert_eq!(pane.sent.drain(), b"x");
            pane.read(QUESTION);
            assert!(pane.counting(), "a new question inherited a Stop");
        }

        #[test]
        fn a_restored_stop_ends_at_the_input_field() {
            let mut pane = Prompt::new(None);
            pane.stop();
            let saved = pane.tab().auto_approve.as_ref().unwrap().saved();
            drop(pane);
            let mut restored = Prompt::new(Some(saved));
            restored.read(QUESTION);
            assert!(!restored.counting(), "a restart lost the Stop");
            restored.read(REST);
            restored.read(QUESTION);
            assert!(restored.counting(), "the saved Stop outlived the prompt");
        }

        #[test]
        fn typing_while_the_choices_are_being_drawn_claims_the_question() {
            let unfinished = QUESTION.replace(" Esc to cancel", "   3.");
            for partial in [PARTIAL, &unfinished] {
                let mut pane = Prompt::new(None);
                pane.read(partial);
                assert!(!pane.counting());
                pane.terminal.typed_text(&mut Cx, ID, "x");
                assert_eq!(pane.sent.drain(), b"x");
                pane.read(QUESTION);
                assert!(!pane.counting(), "the person typed before the choices finished drawing");
            }
        }

        #[test]
        fn empty_text_leaves_the_countdown_alone() {
            let mut pane = Prompt::new(None);
            pane.read(QUESTION);
            pane.terminal.typed_text(&mut Cx, ID, "");
            assert!(pane.sent.drain().is_empty());
            assert!(pane.counting(), "the shell received no input");
        }

        #[test]
        fn a_wheel_arrow_claims_the_question_but_scrolling_history_does_not() {
            let (metrics, rect, position) = mouse_link_point();
            for (modes, expected) in [("", ""), ("\x1b[?1049h\x1b[?1007l", ""), ("\x1b[?1049h\x1b[?1007h", "\x1b[A"), ("\x1b[?1049h\x1b[?1007h\x1b[?1h", "\x1bOA")] {
                let mut pane = Prompt::new(None);
                let session = &pane.tab().session;
                crate::io::Feeder::default().feed(&mut session.term.lock(), &session.shared, modes.as_bytes(), &mut Vec::new());
                pane.read(QUESTION);
                let half_step = |p: &mut Prompt| {
                    let Some(Win::Term(win)) = p.terminal.windows.get_mut(&ID) else { unreachable!() };
                    win.tabs[0].scroll_pane(ID, (&metrics, rect, position), metrics.cell.1 / 2.0, (olo_kit::ScrollKind::Fingers, olo_kit::TouchPhase::Moved), Mods::default());
                };
                half_step(&mut pane);
                assert!(pane.sent.drain().is_empty() && pane.counting());
                half_step(&mut pane);
                assert_eq!(pane.sent.drain(), expected.as_bytes());
                assert_eq!(pane.counting(), expected.is_empty());
            }
        }

        #[test]
        fn a_late_paste_cannot_follow_a_tab_switch_or_return_to_an_old_visit() {
            let mut pane = Prompt::new(None);
            let other = pane.another_tab();
            pane.read(QUESTION);
            let switched = pane.terminal.paste_reply(ID).unwrap();
            let back = pane.terminal.paste_reply(ID).unwrap();
            pane.window().select(1);
            switched(&mut pane.terminal, "wrong tab");
            pane.window().select(0);
            back(&mut pane.terminal, "old visit");
            let blurred = pane.terminal.paste_reply(ID).unwrap();
            pane.window().tab_mut().deactivated();
            pane.window().set_focused(false);
            pane.window().set_focused(true);
            blurred(&mut pane.terminal, "old focus");
            assert!(other.drain().is_empty() && pane.sent.drain().is_empty());
            assert!(pane.counting());
            // Paste chosen from the pane's menu. The frame after it closes
            // can arrive before Wayland returns the keyboard to the pane.
            pane.window().tab_mut().deactivated();
            let immediate = pane.terminal.paste_reply(ID).unwrap();
            let current = pane.terminal.paste_reply(ID).unwrap();
            pane.window().set_focused(false);
            assert!(pane.terminal.paste_reply(ID).is_none());
            immediate(&mut pane.terminal, "still ");
            pane.window().set_focused(true);
            current(&mut pane.terminal, "here");
            assert_eq!(pane.sent.drain(), b"still here");
            assert!(!pane.counting());
            let closed = pane.terminal.paste_reply(ID).unwrap();
            pane.window().take(0);
            closed(&mut pane.terminal, "closed tab");
            assert!(other.drain().is_empty());
        }

        #[test]
        fn a_drop_claims_only_the_question_in_the_tile_that_accepted_it() {
            let mut pane = Prompt::new(None);
            let other = pane.another_tab();
            pane.read(QUESTION);
            let (_, bounds, position) = mouse_link_point();
            pane.tab().pane.lock().unwrap().bounds.set(bounds);
            pane.window().tiled = true;
            pane.window().select(1);
            let offer = olo_kit::DropOffer { types: vec!["text/uri-list".into()], copy: true, ..Default::default() };
            let dropped = |t: &Terminal, offer: &olo_kit::DropOffer, data: &[u8]| {
                let (_, accepted) = t.accept_drop(ID, offer, position).unwrap();
                olo_kit::Dropped { target: accepted.target, mime: accepted.mime, data: data.to_vec(), action: accepted.action, position, types: offer.types.clone(), from_us: false }
            };
            let stale = dropped(&pane.terminal, &offer, b"file:///work/stale\r\n");
            pane.window().tiled = false;
            assert!(pane.terminal.accept_drop(ID, &offer, position).is_none());
            pane.window().tabs[1].pane.lock().unwrap().bounds.set(bounds);
            pane.terminal.dropped(&mut Cx, ID, stale);
            assert!(other.drain().is_empty() && pane.sent.drain().is_empty());
            assert!(pane.counting());
            pane.window().tiled = true;
            pane.window().tabs[1].pane.lock().unwrap().bounds.set(Bounds { origin: point(px(720.0), px(0.0)), ..bounds });
            let files = dropped(&pane.terminal, &offer, b"file:///work/Field%20notes.txt\r\n");
            pane.terminal.dropped(&mut Cx, ID, files);
            assert_eq!(pane.sent.drain(), b"'/work/Field notes.txt' ");
            assert!(!pane.counting());
            pane.terminal.typed_text(&mut Cx, ID, "x");
            assert_eq!(pane.sent.drain(), b"x");
            assert!(other.drain().is_empty());
        }

        #[test]
        fn dropped_text_claims_the_question() {
            let mut pane = Prompt::new(None);
            pane.read(QUESTION);
            let (_, bounds, position) = mouse_link_point();
            pane.tab().pane.lock().unwrap().bounds.set(bounds);
            let offer = olo_kit::DropOffer { types: vec!["text/plain".into()], copy: true, ..Default::default() };
            let (_, accepted) = pane.terminal.accept_drop(ID, &offer, position).unwrap();
            let text = olo_kit::Dropped { target: accepted.target, mime: accepted.mime, data: b"x".to_vec(), action: accepted.action, position, types: offer.types, from_us: false };
            pane.terminal.dropped(&mut Cx, ID, text);
            assert_eq!(pane.sent.drain(), b"x");
            assert!(!pane.counting(), "the person dropped text into the chooser");
        }

        #[test]
        fn a_new_choice_cancels_the_old_deadline_but_a_redraw_does_not() {
            let partial = QUESTION.replace(" Esc to cancel", "   3.");
            let mut pane = Prompt::new(None);
            pane.read(QUESTION);
            let due = pane.tab().auto_approve.as_ref().unwrap().pending.as_ref().unwrap().due;
            pane.read(QUESTION);
            assert_eq!(pane.tab().auto_approve.as_ref().unwrap().pending.as_ref().unwrap().due, due);
            pane.read(&partial);
            assert!(!pane.counting());
            pane.read(QUESTION);
            assert!(pane.counting());
            for screen in [&partial[..], QUESTION] {
                let mut moved = Prompt::new(None);
                moved.read(QUESTION);
                moved.read(&partial);
                moved.read(&screen.replace("❯ 1.", "  1.").replace("  2.", "❯ 2."));
                moved.read(QUESTION);
                assert!(!moved.counting(), "the person selected No on {screen}");
            }
        }

        #[test]
        fn changed_answers_pause_only_the_question_that_changed() {
            let pair = QUESTION.replace(" Esc to cancel\r\n", "");
            let third = format!("{pair}   3. No, cancel\r\n");
            let partial = format!("{pair}   3.\r\n");
            let relabel = pair.replace("2. No", "2. No, cancel");
            let permanent = pair.replace("1. Yes", "1. Yes, and don’t ask again");
            let next = pair.replace("Bash(ls)", "Bash(pwd)");
            for (redraw, changed, eligible) in [(None, &third, true), (None, &relabel, true), (Some(&partial), &third, true), (None, &permanent, false)] {
                let mut pane = Prompt::new(None);
                pane.read_as(&pair, true);
                assert!(pane.counting(), "a complete pair needs no footer");
                if let Some(rows) = redraw {
                    pane.read_as(rows, false);
                }
                pane.read_as(changed, eligible);
                assert!(!pane.counting(), "restarted with {changed}");
                pane.read_as(&pair, true);
                assert!(!pane.counting(), "restored old answers after {changed}");
                pane.read_as(&next, true);
                assert!(pane.counting(), "a new command inherited the previous pause");
            }
        }

        #[test]
        fn a_changed_list_seen_at_the_deadline_stays_paused_after_redraw() {
            let mut pane = Prompt::new(None);
            pane.read(QUESTION);
            let changed = QUESTION.replace("2. No", "2. No, cancel");
            let Some(Win::Term(win)) = pane.terminal.windows.get_mut(&ID) else { unreachable!() };
            let tab = &mut win.tabs[0];
            pane.feed.feed(&mut tab.session.term.lock(), &tab.session.shared, format!("\x1b[2J\x1b[H{changed}").as_bytes(), &mut Vec::new());
            let pending = tab.auto_approve.as_mut().unwrap().pending.as_mut().unwrap();
            pending.due = std::time::Instant::now();
            let key = pending.key;
            assert_eq!(pane.terminal.auto_approve_tick(&mut Cx, SHELL, key, |_| Some(Agent::Claude)), None);
            assert!(pane.sent.drain().is_empty());
            pane.read(QUESTION);
            assert!(!pane.counting());
            pane.read(REST);
            pane.read(QUESTION);
            assert!(pane.counting());
        }

        #[test]
        fn moving_the_mark_and_back_claims_the_question() {
            let no = QUESTION.replace("❯ 1.", "  1.").replace("  2.", "❯ 2.");
            for gap in [None, Some(""), Some(PARTIAL)] {
                let mut pane = Prompt::new(None);
                pane.read(QUESTION);
                if let Some(rows) = gap {
                    pane.read(rows);
                }
                pane.read(&no);
                pane.read(QUESTION);
                assert!(!pane.counting(), "lost the changed selection after {gap:?}");
                pane.read(REST);
                pane.read(QUESTION);
                assert!(pane.counting());
            }
        }

        #[test]
        fn a_mark_in_a_partial_redraw_belongs_to_its_question() {
            let no = QUESTION.replace("❯ 1.", "  1.").replace("  2.", "❯ 2.").replace(" Esc to cancel", "   3.");
            for (command, eligible) in [("ls", false), ("pwd", true)] {
                let mut pane = Prompt::new(None);
                pane.read(QUESTION);
                pane.read("");
                pane.read(&no);
                pane.read("");
                pane.read_as(&QUESTION.replace("Bash(ls)", &format!("Bash({command})")), true);
                assert_eq!(pane.counting(), eligible);
            }
        }

        #[test]
        fn input_during_a_blank_redraw_keeps_the_question_paused() {
            for input in ["", "x"] {
                let mut pane = Prompt::new(None);
                pane.read(QUESTION);
                pane.read("");
                pane.terminal.typed_text(&mut Cx, ID, input);
                assert_eq!(pane.sent.drain(), input.as_bytes());
                pane.read(QUESTION);
                assert_eq!(pane.counting(), input.is_empty());
            }
        }

        #[test]
        fn a_blank_can_hide_terminals_own_move_to_yes() {
            let first = QUESTION.replace("1. Yes", "1. Yes, and don't ask again for this command").replace("2. No", "2. Yes\r\n   3. No");
            let second = first.replace("❯ 1.", "  1.").replace("  2.", "❯ 2.");
            let due = |pane: &mut Prompt| {
                let pending = pane.window().tabs[0].auto_approve.as_mut().unwrap().pending.as_mut().unwrap();
                pending.due = std::time::Instant::now();
                let key = pending.key;
                let _ = pane.terminal.auto_approve_tick(&mut Cx, SHELL, key, |_| Some(Agent::Claude));
                pane.sent.drain()
            };
            let mut pane = Prompt::new(None);
            pane.read_as(&first, true);
            assert_eq!(due(&mut pane), b"\x1b[B");
            pane.read("");
            pane.read(&first.replace(" Esc to cancel", "   4."));
            pane.read_as(&second, true);
            assert_eq!(due(&mut pane), b"\r");
            pane.read(QUESTION);
            assert!(pane.counting(), "the completed answer carried into another question");
        }

        #[test]
        fn redrawing_the_command_does_not_move_the_mark() {
            let mut pane = Prompt::new(None);
            pane.read(QUESTION);
            // The command has not finished drawing between its dashed
            // lines. The same two choices and the original mark remain.
            pane.read("Claude Code\r\n Bash command\r\n╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌\r\n   ls\r\n Do you want to proceed?\r\n ❯ 1. Yes\r\n   2. No\r\n Esc to cancel\r\n");
            assert!(!pane.counting(), "the preview was incomplete");
            pane.read(QUESTION);
            assert!(pane.counting(), "redrawing the command counted as user input");
        }
    }

    #[test]
    fn a_tall_question_at_the_foot_of_a_sixty_row_tab_can_be_approved() {
        use crate::agent::{self, Agent, State};

        let (link, sent) = Link::test_recording();
        let size = Size { cols: 90, rows: 60 };
        let session = Session::start(olo_kit_base::Proxy::new(|_| {}), &link, size, (8, 16), Scheme::light(), Start::Spawn { command: None, cwd: None });
        let mut feed = crate::io::Feeder::default();
        let question = format!(
            "\x1b[23;1H Bash command\r\n   ls\r\n Do you want to proceed?\r\n ❯ 1. Yes\r\n   2. Yes, and don't ask again for:\r\n{}   3. No, and tell Claude what to do differently\r\n{}\r\n Esc to cancel · Tab to amend",
            "     allow this line of the quoted script\r\n".repeat(16),
            "     more lines of the quoted script\r\n".repeat(14)
        );
        feed.feed(&mut session.term.lock(), &session.shared, question.as_bytes(), &mut Vec::new());
        let screen = agent::screen_text(Agent::Claude, &session.term.lock());
        assert_eq!(agent::classify(Agent::Claude, &screen), State::Blocked);
        let ask = agent::approvable_for(Agent::Claude, &screen).expect("the question 35 rows above the footer");
        assert_eq!(ask.question, "Do you want to proceed?");
        let shell = session.id;
        let mut tab = Tab::new(session);
        tab.auto_approve = Some(crate::AutoApprove { pending: None, drawing: None, choices: None, approved: 0, theirs: None, unseen: None });
        let mut terminal = terminal_for_undo(link);
        terminal.windows.insert(WindowId(100), Win::Term(Box::new(TermWin::new(vec![tab], 0, None, Vec::new()))));
        terminal.auto_approve_asking(&mut Cx, agent::Asking(shell, agent::Approval::Question(ask)));
        let Some(Win::Term(window)) = terminal.windows.get(&WindowId(100)) else { unreachable!() };
        assert_eq!(window.tabs[0].auto_approve.as_ref().unwrap().pending.as_ref().unwrap().question, "Do you want to proceed?");
        assert!(sent.drain().is_empty(), "the question must wait its turn");
    }

    /// An agent at the start of its session can leave the rest of a tall tab
    /// blank. Those were the rows Terminal read, so it saw no question there.
    #[test]
    fn a_question_at_the_top_of_a_tall_tab_is_seen() {
        use crate::agent::{self, Agent, State};

        let (link, _sent) = Link::test_recording();
        let size = Size { cols: 150, rows: 70 };
        let session = Session::start(olo_kit_base::Proxy::new(|_| {}), &link, size, (8, 16), Scheme::light(), Start::Spawn { command: None, cwd: None });
        let recorded = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../crates/agent-screen/tests/fixtures/claude-2.1.358-command-tall-pane.txt");
        let screen = std::fs::read_to_string(recorded).unwrap().trim_end().replace('\n', "\r\n");
        crate::io::Feeder::default().feed(&mut session.term.lock(), &session.shared, screen.as_bytes(), &mut Vec::new());
        let (screen, state) = agent::activity(Agent::Claude, &session.term.lock());
        assert_eq!(state, State::Blocked);
        assert!(matches!(agent::Approval::read(Agent::Claude, &screen, state), agent::Approval::Question(_)));
    }

    /// The top of a question taller than its tab is in the scrollback, and
    /// Auto Approve reads on into it. Where it can't see the whole question,
    /// the tab says that the answer is the person's, until they type. Both
    /// show at once when Auto Approve is turned on under such a question.
    #[test]
    fn a_tab_counts_down_on_a_tall_question_and_says_when_it_cannot_see_all_of_one() {
        use crate::agent::{self, Agent, State};
        use alacritty_terminal::event::WindowSize;
        use olo_kit::lint;
        use std::time::Instant;

        if !in_terminal_window_test() {
            return;
        }
        let _lint = lint::Lint::new();
        let link = Link::test_offline();
        let mut terminal = terminal_for_undo(link.clone());
        terminal.remembering = true;
        crate::ui::set_terminal(terminal);
        let until = |what: &str, ready: &dyn Fn() -> bool| {
            let end = Instant::now() + lint::DRAWN_GUARD;
            while !ready() {
                assert!(Instant::now() < end, "hit the hang guard waiting for {what}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };

        // Terminal knows an agent by the name of the program in front. This
        // one only sleeps, and the test writes the screen.
        let program = Path::new(&std::env::var_os("HOME").unwrap()).join("claude");
        std::fs::write(&program, "/usr/bin/sleep 60\nread -r line\n").unwrap();
        let command = ["/bin/sh".into(), "-c".into(), format!("set -m; /bin/sh '{}'; read -r line", program.display())];
        let pty = crate::pty::Pty::spawn(Some(&command), None, None, WindowSize { num_cols: 100, num_lines: 40, cell_width: 8, cell_height: 16 }, &[]).unwrap();
        let session = Session::start(olo_kit::proxy(), &link, Size { cols: 100, rows: 40 }, (8, 16), Scheme::light(), Start::Spawn { command: None, cwd: None });
        let (shell, shared, term) = (session.id, session.shared.clone(), session.term.clone());
        shared.pid.store(pty.pid, Ordering::Relaxed);
        *shared.pty.lock().unwrap() = Some(pty.master);
        until("the program to start", &|| shared.foreground().filter(|&p| p != pty.pid).and_then(agent::which) == Some(Agent::Claude));

        let mut tab = Tab::new(session);
        tab.agent = Some((Agent::Claude, State::Blocked));
        let id = Cx.open_window(crate::ui::WindowOptions::new("Terminal", 1100, 700));
        let window = Cx.test_window(id);
        crate::ui::terminal().windows.insert(id, Win::Term(Box::new(TermWin::new(vec![tab], 0, None, Vec::new()))));
        Cx.redraw(id);

        let recorded = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../crates/agent-screen/tests/fixtures/claude-2.1.358-command-main-screen.txt");
        let tall = std::fs::read_to_string(recorded).unwrap();
        let row = tall.lines().find(|row| row.starts_with(" │ ")).expect("a row of the command");
        // (More rows than it reads.)
        let longer = tall.replacen(row, &[row; 400].join("\n"), 1);
        for (screen, says) in [(&tall, "Auto Approve answers Yes in "), (&longer, "Auto Approve can’t see all of this question, so it’s yours to answer.")] {
            link.test_output(shell, "\x1b[2J\x1b[3J\x1b[H");
            until("an empty screen", &|| agent::visible_text(&term.lock()).trim().is_empty());
            link.test_output(shell, &screen.trim_end().replace('\n', "\r\n"));
            until("the question", &|| agent::visible_text(&term.lock()).contains("tab to amend"));
            let shown = |there: bool| {
                lint::until_drawn(&window, says, move |_, cx| {
                    let nodes = cx.agent_nodes();
                    nodes.iter().any(|n| n.role == "Status" && n.name.as_ref().is_some_and(|name| name.as_str().starts_with(says))) == there
                });
            };
            crate::ui::terminal().set_auto_approve(&mut Cx, shell, true);
            shown(true);
            crate::ui::terminal().typed_text(&mut Cx, id, "x");
            shown(false);
            crate::ui::terminal().set_auto_approve(&mut Cx, shell, false);
        }
        Cx.close_window(id);
    }

    /// A program can take more than a moment to draw what it is sent, and
    /// something else can have the keyboard by then. The message still
    /// gets its Return once it stands alone in the field, and none
    /// before, nor after the person typed. Codex reads a Return right
    /// behind the text as a line break and can lose one, so it comes a
    /// moment later, and again while the message is still there.
    #[test]
    fn keep_it_going_presses_return_once_its_message_shows() {
        use crate::agent::{Agent, State};
        use olo_kit::lint;

        let home = crate::test_dir::new("terminal-return-");
        if lint::own_program_with("view::tests::keep_it_going_presses_return_once_its_message_shows", |cmd| {
            cmd.env_clear().env("OLO_HEADLESS", "1");
            for var in ["HOME", "TMPDIR", "XDG_RUNTIME_DIR", "XDG_STATE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME"] {
                cmd.env(var, home.path());
            }
            if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
                cmd.env("LD_LIBRARY_PATH", path);
            }
        })
        .is_some()
        {
            return;
        }
        let (tx, timers) = mpsc::channel();
        let ended = lint::program_that_ends(move |app| {
            olo_kit::stay_resident();
            olo_kit::message_handler(app, move |message, _| {
                if let Ok(timer) = message.downcast::<crate::ui::Later>() {
                    tx.send(timer).unwrap();
                }
            });
        });
        let rule = "─".repeat(40);
        let field = |text: &str| format!("{rule}\r\n❯ {text}\r\n{rule}\r\n  ? for shortcuts");
        let says = "2 checks remain";
        let draft = format!("  1 to review · 2 to send · 0 to dismiss\r\n{}", field(says));
        let chooser = "Do you want to proceed?\r\n ❯ 1. Yes\r\n   2. No\r\n Esc to cancel".to_owned();
        for (next, typed) in [(draft, ""), (chooser, ""), (field("my new draft"), ""), (format!("Which project?\r\n{}", field("")), ""), (field(""), "my key"), (field(""), "")] {
            let (link, sent) = Link::test_recording();
            let size = Size { cols: 90, rows: 40 };
            let session = Session::start(olo_kit_base::Proxy::new(|_| {}), &link, size, (8, 16), Scheme::light(), Start::Spawn { command: None, cwd: None });
            let shell = session.id;
            let mut feed = crate::io::Feeder::default();
            feed.feed(&mut session.term.lock(), &session.shared, field("").as_bytes(), &mut Vec::new());
            let mut tab = Tab::new(session);
            tab.agent = Some((Agent::Claude, State::Idle));
            tab.keep_going = Some(crate::KeepGoing { since: std::time::Instant::now() - crate::keep_going_quiet(), said: None, unsent: None, _timer: crate::ui::Timer::none() });
            let mut terminal = terminal_for_undo(link);
            terminal.remembering = true;
            terminal.keep_going_says = says.into();
            terminal.windows.insert(WindowId(100), Win::Term(Box::new(TermWin::new(vec![tab], 0, None, Vec::new()))));
            terminal.keep_going_turn(&mut Cx, shell);
            assert_eq!(sent.drain(), says.as_bytes());
            let wait_and_look = |terminal: &mut Terminal| {
                let mut timer = timers.recv_timeout(Duration::from_secs(3)).expect("another look");
                (timer.then)(terminal, &mut Cx);
                (timer.wait, sent.drain())
            };
            let look = |terminal: &mut Terminal| wait_and_look(terminal).1;
            let Some(Win::Term(window)) = terminal.windows.get(&WindowId(100)) else { unreachable!() };
            let session = &window.tabs[0].session;
            let (term, shared) = (session.term.clone(), session.shared.clone());
            let mut draw = |screen: &str| feed.feed(&mut term.lock(), &shared, format!("\x1b[2J\x1b[H{screen}").as_bytes(), &mut Vec::new());
            draw(&next);
            // A key may be waiting at the terminal before any echo.
            text(session, typed);
            assert_eq!(sent.drain(), typed.as_bytes());
            assert!(look(&mut terminal).is_empty(), "{next}");
            if !typed.is_empty() {
                continue;
            }
            draw(&field(says));
            let drawing = term.lock();
            assert!(look(&mut terminal).is_empty(), "the screen was being drawn");
            drop(drawing);
            assert!(look(&mut terminal).is_empty(), "right behind the text");
            let (wait, keys) = wait_and_look(&mut terminal);
            assert!(wait >= Duration::from_millis(150) && keys == b"\r", "{keys:?} {wait:?} after {next}");
            // That Return was read as a line break.
            draw(&field(&format!("{says}\r\n")));
            let (wait, keys) = wait_and_look(&mut terminal);
            assert!(wait >= Duration::from_secs(1) && keys == b"\r", "{keys:?} {wait:?} the second time");
            draw(&field(""));
            assert!(look(&mut terminal).is_empty(), "the agent has it");

            // An agent that hangs for longer shows the message in the end.
            let Some(Win::Term(window)) = terminal.windows.get_mut(&WindowId(100)) else { unreachable!() };
            let k = window.tabs[0].keep_going.as_mut().unwrap();
            (k.said, k.since) = (None, std::time::Instant::now() - crate::keep_going_quiet());
            terminal.keep_going_turn(&mut Cx, shell);
            assert_eq!(sent.drain(), says.as_bytes());
            for _ in 0..crate::KEEP_GOING_LOOKS {
                assert!(look(&mut terminal).is_empty());
            }
            assert!(timers.try_recv().is_err(), "it still looks, with nothing happening");
            draw(&field(says));
            terminal.keep_going_activity(&mut Cx, shell);
            assert!(look(&mut terminal).is_empty());
            assert_eq!(look(&mut terminal), b"\r", "late");
            let Some(Win::Term(window)) = terminal.windows.get_mut(&WindowId(100)) else { unreachable!() };
            window.tabs[0].agent = Some((Agent::Claude, State::Working));
            assert!(look(&mut terminal).is_empty(), "the agent is at work on it");
            terminal.keep_going_activity(&mut Cx, shell);
            assert!(timers.try_recv().is_err(), "nothing is left to send");
        }
        olo_kit::quit();
        ended.recv_timeout(Duration::from_secs(3)).unwrap();
    }

    #[test]
    fn keep_it_going_leaves_drafts_alone_and_can_type_over_a_faint_hint() {
        use crate::agent::{Agent, State};

        let rule = "─".repeat(40);
        let claude = |field: &str| format!("{rule}\r\n❯ {field}\r\n{rule}\r\n  ? for shortcuts");
        let keys = "  1 to review · 2 to send · 0 to dismiss";
        let run = |agent, screen: &str| {
            let (link, sent) = Link::test_recording();
            let size = Size { cols: 80, rows: 31 };
            let session = Session::start(olo_kit_base::Proxy::new(|_| {}), &link, size, (8, 16), Scheme::light(), Start::Spawn { command: None, cwd: None });
            let shell = session.id;
            crate::io::Feeder::default().feed(&mut session.term.lock(), &session.shared, screen.as_bytes(), &mut Vec::new());
            if agent == Agent::Codex {
                assert_eq!(crate::agent::activity(agent, &session.term.lock()).1, State::Idle);
            }
            let mut tab = Tab::new(session);
            tab.agent = Some((agent, State::Idle));
            tab.keep_going = Some(crate::KeepGoing { since: std::time::Instant::now() - crate::keep_going_quiet(), said: None, unsent: None, _timer: crate::ui::Timer::none() });
            let mut terminal = terminal_for_undo(link);
            terminal.keep_going_says = "2 checks remain".into();
            terminal.windows.insert(WindowId(100), Win::Term(Box::new(TermWin::new(vec![tab], 0, None, Vec::new()))));
            terminal.keep_going_turn(&mut Cx, shell);
            sent.drain()
        };
        let agy = |field: &str| format!("\x1b[28;1H{rule}\r\n> {field}\r\n{rule}\r\n? for shortcuts        accept-edits · gemini-4-neon");
        let waits = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../crates/agent-screen/tests/fixtures/claude-2.1.358-limit-wait-narrow.txt")).unwrap();
        let sent = [
            run(Agent::Antigravity, &agy("Plan mode")),
            run(Agent::Claude, &claude("\x1b[2mReview the change\x1b[22m")),
            run(Agent::Antigravity, &agy("Draft for later")),
            run(Agent::Claude, &format!("\r\n{}", claude("Review the change"))),
            run(Agent::Claude, &format!("{keys}\r\n{}", claude(""))),
            run(Agent::Codex, &format!("\x1b[27;1H{rule}\r\n› Explain this line\r\n  • Working (12s • esc to interrupt)\r\n{rule}\r\n  GPT-5.5 default · /work")),
            run(Agent::Claude, &waits.trim_end().replace('\n', "\r\n")),
        ];
        assert_eq!(sent, [b"2 checks remain".to_vec(), b"2 checks remain".to_vec(), vec![], vec![], vec![], vec![], vec![]]);
    }

    fn terminal_for_undo(link: Link) -> Terminal {
        Terminal {
            link,
            windows: Default::default(),
            session_agreed: None,
            link_press_shell: None,
            history: Default::default(),
            closing_as: Default::default(),
            detaching_as: None,
            settings: Default::default(),
            font: Fonts::default(),
            metrics: None,
            look: olo_kit::theme::palette(),
            search: Default::default(),
            respawn: false,
            front: None,
            saved_groups: Default::default(),
            agents: crate::agent::Watcher::test_offline(),
            git: crate::git::Watcher::test_offline(),
            worktrees: Default::default(),
            branches: Default::default(),
            prs: Default::default(),
            worktrees_at: Default::default(),
            keep_going_says: String::new(),
            tint_tabs: false,
            look_chosen: None,
            look_changes: 0,
            look_waiting: None,
            notifier: olo_kit_base::notify::Notifier::unconnected(),
            waiting_said: Vec::new(),
            waiting_made_of: 0,
            notes: Default::default(),
            remembered: None,
            remembering: false,
            retitling: false,
            agent_context: None,
            agent_snapshot: None,
            sudo_approved: Default::default(),
        }
    }

    #[derive(Clone, Copy)]
    enum UndoPathPress {
        Close,
        RejoinDestination,
        RejoinSource,
    }

    fn undo_during_path_press(action: UndoPathPress, earlier: bool, exists: bool) -> (Option<links::Target>, bool) {
        let (a, link, a_drawn) = mouse_link_session();
        let (b, b_drawn) = mouse_link_session_on(&link);
        let (a_shell, b_shell) = (a.id, b.id);
        let (main, detached) = (WindowId(1), WindowId(2));
        let press_moved_tab = matches!(action, UndoPathPress::RejoinSource);
        let (pressed, press_window) = if press_moved_tab {
            print_link_row(&b, &link, &b_drawn, "src/example.rs");
            (b_shell, detached)
        } else {
            print_link_row(&a, &link, &a_drawn, "src/example.rs");
            (a_shell, main)
        };
        let mut tabs = vec![Tab::new(a)];
        if earlier {
            tabs.insert(0, Tab::new(mouse_link_session_on(&link).0));
        }
        let mut terminal = terminal_for_undo(link);
        let mut cx = Cx;
        match action {
            UndoPathPress::Close => {
                tabs.insert(0, Tab::new(b));
                let active = tabs.len() - 1;
                terminal.windows.insert(main, Win::Term(Box::new(TermWin::new(tabs, active, None, Vec::new()))));
                terminal.close_tab(&mut cx, main, b_shell);
            }
            UndoPathPress::RejoinDestination | UndoPathPress::RejoinSource => {
                let active = tabs.len() - 1;
                terminal.windows.insert(main, Win::Term(Box::new(TermWin::new(tabs, active, None, Vec::new()))));
                terminal.windows.insert(detached, Win::Term(Box::new(TermWin::new(vec![Tab::new(b)], 0, None, Vec::new()))));
                terminal.detached(TabStep::Detached { shell: b_shell, from: main, at: 0, group: None });
            }
        }
        let Some(Win::Term(window)) = terminal.windows.get_mut(&press_window) else { panic!("missing original window") };
        let tab = window.tab_mut();
        assert_eq!(tab.session.id, pressed);
        let (metrics, bounds, position) = mouse_link_point();
        let command = Mods { command: true, ..Default::default() };
        let left = olo_kit::MouseButton::Left;
        let mut out = Output { paste: false, context_menu: None, open: None };
        tab.mouse.down(&tab.session, (&metrics, bounds, (position, PaintedRows::default())), left, 1, command, &mut out);
        let lookup = tab.mouse.next_link_lookup(&tab.session).unwrap();
        tab.mouse.up(&tab.session, &metrics, bounds, position, left, command);

        terminal.undo_redo(&mut cx, false);
        assert!(!terminal.windows.contains_key(&detached));
        let Some(Win::Term(window)) = terminal.windows.get_mut(&main) else { panic!("missing Undo destination") };
        assert_eq!(window.active, 0);
        assert_ne!(window.tab().session.id, a_shell);
        if !press_moved_tab {
            let step = olo_kit::tab_step(&olo_kit::Keystroke::parse("ctrl-shift-tab").unwrap());
            window.select((window.active as i32 + step).rem_euclid(window.tabs.len() as i32) as usize);
        }
        let tab = window.tab_mut();
        assert_eq!(tab.session.id, pressed);
        let resolved = lookup.resolve(|| Some("/work".into()), |_| exists);
        (tab.mouse.link_resolved(&tab.session, resolved), tab.mouse.last_click.is_some())
    }

    #[test]
    fn terminal_undo_close_tab_cancels_a_delayed_path_press() {
        for earlier in [false, true] {
            let results = [true, false].map(|exists| undo_during_path_press(UndoPathPress::Close, earlier, exists));
            assert_eq!(results, [(None, false), (None, false)], "Undo Close Tab left a delayed path press active");
        }
    }

    #[test]
    fn terminal_undo_detach_cancels_the_destination_tabs_delayed_path_press() {
        for earlier in [false, true] {
            let results = [true, false].map(|exists| undo_during_path_press(UndoPathPress::RejoinDestination, earlier, exists));
            assert_eq!(results, [(None, false), (None, false)], "Undo Detach left the destination tab's delayed path press active");
        }
    }

    #[test]
    fn terminal_undo_detach_cancels_the_moved_tabs_delayed_path_press() {
        let results = [true, false].map(|exists| undo_during_path_press(UndoPathPress::RejoinSource, false, exists));
        assert_eq!(results, [(None, false), (None, false)], "Undo Detach carried a delayed path press into the other window");
    }

    #[test]
    fn terminal_missed_path_press_preserves_newer_hover() {
        let (session, link, drawn) = mouse_link_session();
        let (metrics, bounds, position) = mouse_link_point();
        let next_row = point(position.x, position.y + px(metrics.cell.1));
        let command = Mods { command: true, ..Default::default() };
        let left = olo_kit::MouseButton::Left;
        let found = ["https://example.org/b", "src/other.rs"].map(|next| {
            print_link_row(&session, &link, &drawn, &format!("src/missing.rs\r\n\x1b[2K{next}"));
            let mut mouse = Mouse::default();
            let mut out = Output { paste: false, context_menu: None, open: None };
            mouse.down(&session, (&metrics, bounds, (position, PaintedRows::default())), left, 1, command, &mut out);
            let miss = mouse.next_link_lookup(&session).unwrap().resolve(|| Some("/work".into()), |_| false);
            mouse.up(&session, &metrics, bounds, position, left, command);
            mouse.hover_at(&session, &metrics, bounds, (next_row, PaintedRows::default()), true);
            assert!(mouse.link_resolved(&session, miss).is_none());
            assert!(mouse.last_click.is_some(), "a miss stopped delivering the original press");
            if let Some(probe) = mouse.next_link_lookup(&session) {
                mouse.link_resolved(&session, probe.resolve(|| Some("/work".into()), |_| true));
            }
            mouse.hover.and_then(|hover| hover.target)
        });
        assert_eq!(
            found,
            [Some(links::Target::Url("https://example.org/b".into())), Some(links::Target::Path("/work/src/other.rs".into(), None))],
            "a missed press cleared a newer URL hover or queued path hover"
        );
    }

    #[test]
    fn terminal_delayed_path_click_is_cancelled_by_subrow_scroll() {
        let (session, link, drawn) = mouse_link_session();
        let (metrics, bounds, position) = mouse_link_point();
        let command = Mods { command: true, ..Default::default() };
        let left = olo_kit::MouseButton::Left;
        print_link_row(&session, &link, &drawn, "\r\n\r\n\r\n\r\n\x1b[Hsrc/example.rs");
        assert!(session.term.lock().grid().history_size() > 0);
        let mut opened = Vec::new();
        for round_trip in [false, true] {
            session.scroll(Scroll::Bottom);
            let mut mouse = Mouse::default();
            let pane = Pane::default();
            let mut out = Output { paste: false, context_menu: None, open: None };
            mouse.down(&session, (&metrics, bounds, (position, PaintedRows::default())), left, 1, command, &mut out);
            let lookup = mouse.next_link_lookup(&session).unwrap();
            mouse.up(&session, &metrics, bounds, position, left, command);
            let scroll = (olo_kit::ScrollKind::Fingers, olo_kit::TouchPhase::Moved);
            mouse.wheel(&session, &pane, &metrics, bounds, position, 10.0, scroll, Mods::default());
            assert_eq!(scroll_position(&session), (10.0, 0));
            if round_trip {
                mouse.wheel(&session, &pane, &metrics, bounds, position, -10.0, scroll, Mods::default());
                assert_eq!(scroll_position(&session), (0.0, 0));
            }
            let resolved = lookup.resolve(|| Some("/work".into()), |_| true);
            opened.push(mouse.link_resolved(&session, resolved));
        }
        assert_eq!(opened, [None, None], "a delayed path opened after sub-row scrolling or a scroll round trip");
    }

    fn link_grid(cols: usize, rows: &[&str]) -> alacritty_terminal::Term<alacritty_terminal::event::VoidListener> {
        use alacritty_terminal::{Term, event::VoidListener, term::Config, vte::ansi::Handler as _};

        let mut term = Term::new(Config::default(), &Size { cols, rows: rows.len() + 1 }, VoidListener);
        for (i, row) in rows.iter().enumerate() {
            if i != 0 {
                term.carriage_return();
                term.linefeed();
            }
            for c in row.chars() {
                term.input(c);
            }
        }
        term
    }

    #[test]
    fn terminal_printed_uris_need_neither_a_directory_nor_a_path_probe() {
        let mut found = Vec::new();
        for text in ["https://example.org/a", "file:///work/notes.txt"] {
            let term = link_grid(40, &[text]);
            let point = LinkPoint { at: Point::new(Line(0), Column(4)), generation: 0, offset: 0 };
            let LinkAt::Ready(hover) = find_link(&term, point) else { panic!("an explicit printed URI requested a path probe") };
            found.push(hover.target);
        }
        assert_eq!(found, [Some(links::Target::Url("https://example.org/a".into())), Some(links::Target::File("/work/notes.txt".into()))]);
    }

    #[test]
    fn terminal_wrapped_path_takes_precedence_over_single_row_web_link() {
        let prefix = "abcdefghijklmnop/dir/";
        let suffix = "www.example.org";
        let term = link_grid(prefix.len() + 2, &[prefix, suffix]);
        let point = LinkPoint { at: Point::new(Line(1), Column(5)), generation: 0, offset: 0 };
        let path = Path::new("/work").join(format!("{prefix}{suffix}"));
        let (targets, cells): (Vec<_>, Vec<_>) = [true, false]
            .map(|present| {
                let hover = match find_link(&term, point) {
                    LinkAt::Ready(hover) => hover,
                    LinkAt::Bare(paths) => PathLookup { id: 0, paths }.resolve(|| Some("/work".into()), |p| present && p == path).hover,
                };
                (hover.target, hover.cells)
            })
            .into_iter()
            .unzip();
        assert_eq!(targets, [Some(links::Target::Path(path, None)), Some(links::Target::Url(format!("https://{suffix}")))], "a single-row URI displaced a wrapped bare path");
        assert!(cells[0].iter().any(|p| p.line == Line(0)));
        assert!(cells[1].iter().all(|p| p.line == Line(1)));
    }

    #[test]
    fn terminal_file_uri_covers_both_cells_of_a_wide_glyph() {
        let mut missed = Vec::new();
        for (width, row, col) in [(40, 0, 13), (15, 0, 13), (14, 1, 0)] {
            let term = link_grid(width, &["file:///work/猫.txt"]);
            let glyph = Point::new(Line(row), Column(col));
            let spacer = Point::new(Line(row), Column(col + 1));
            assert!(term.grid()[glyph].flags.contains(Flags::WIDE_CHAR));
            assert!(term.grid()[spacer].flags.contains(Flags::WIDE_CHAR_SPACER));
            for at in [glyph, spacer] {
                let point = LinkPoint { at, generation: 0, offset: 0 };
                let LinkAt::Ready(hover) = find_link(&term, point) else { panic!("a file URI requested a path probe") };
                if hover.target != Some(links::Target::File("/work/猫.txt".into())) || !hover.cells.contains(&glyph) || !hover.cells.contains(&spacer) {
                    missed.push((width, at, hover.target, hover.cells));
                }
            }
        }
        assert!(missed.is_empty(), "a wide file link missed a glyph cell or changed the target: {missed:?}");
    }

    #[test]
    fn printed_file_names_keep_combining_marks_in_logical_and_broken_rows() {
        let base = Path::new("/work");
        let marked = base.join("Cafe\u{301}猫.txt");
        let plain = base.join("Cafe猫.txt");
        let exists = |path: &Path| path == marked || path == plain;
        let accent = Point::new(Line(0), Column("file:/work/Caf".len()));
        let mut found = Vec::new();
        let mut counts = Vec::new();
        for wrapped in [false, true] {
            let (text, hovered, points) = if wrapped {
                let term = link_grid(20, &["file:/work/Cafe\u{301}猫", "  .txt"]);
                assert_eq!(term.grid()[accent].zerowidth(), Some(['\u{301}'].as_slice()));
                let broken = broken_line(&term, Point::new(Line(1), Column(3))).unwrap();
                (broken.text, broken.hovered, broken.points)
            } else {
                let term = link_grid(30, &["file:/work/Cafe\u{301}猫.txt"]);
                assert_eq!(term.grid()[accent].zerowidth(), Some(['\u{301}'].as_slice()));
                let (text, points) = logical_line(&term, accent);
                let hovered = points.iter().position(|p| *p == accent).unwrap();
                (text, hovered, points)
            };
            found.push(links::find(&text, hovered, base, exists).and_then(|link| link.target));
            counts.push(points.iter().filter(|&&p| p == accent).count());
        }
        assert_eq!((found, counts), (vec![Some(links::Target::File(marked)); 2], vec![2, 2]));
    }

    #[test]
    fn a_directional_character_stored_on_a_cell_reaches_uri_validation() {
        let term = link_grid(48, &["file://localhos\u{202e}t/work/notes.txt"]);
        let at = Point::new(Line(0), Column("file://localho".len()));
        assert_eq!(term.grid()[at].zerowidth(), Some(['\u{202e}'].as_slice()));
        let (text, points) = logical_line(&term, at);
        let hovered = points.iter().position(|p| *p == at).unwrap();
        let link = links::find(&text, hovered, Path::new("/work"), |_| false).unwrap();
        assert_eq!(link.target, None);
    }

    #[test]
    fn guessed_joins_leave_independent_urls_and_keep_rejected_file_links_inactive() {
        let cases = [
            (24, ["The result is available", "https://example.org/a"], 8, Some(links::Target::Url("https://example.org/a".into()))),
            (24, ["file://files.invalid", "  /work/notes.txt"], 8, None),
            (24, ["file://files.invalid/O'", "  Brien.txt"], 4, None),
            (24, ["file://files.invalid/", "  https://docs.invalid/a"], 8, None),
            (18, ["x-file:///work/", "  notes.txt"], 4, None),
            (24, ["The scheme is called x-", "https://example.org/a"], 8, None),
        ];
        let errors: Vec<_> = cases
            .into_iter()
            .filter_map(|(cols, rows, col, expected)| {
                let term = link_grid(cols, &rows);
                let found = hover_in_joined_grid(&term, 1, col);
                let cell_count = expected.as_ref().map_or(0, |_| rows[1].len());
                let expected_cells: Vec<_> = (0..cell_count).map(|col| Point::new(Line(1), Column(col))).collect();
                (found.target != expected || found.cells != expected_cells).then_some((rows, found.target, found.cells, expected))
            })
            .collect();
        assert!(errors.is_empty(), "{errors:#?}");
    }

    fn hover_in_joined_grid(term: &alacritty_terminal::Term<alacritty_terminal::event::VoidListener>, row: i32, col: usize) -> Hover {
        let at = Point::new(Line(row), Column(col));
        assert!(broken_line(term, at).is_some(), "expected a guessed row continuation at {at:?}");
        match find_link(term, LinkPoint { at, generation: 0, offset: 0 }) {
            LinkAt::Ready(hover) => hover,
            LinkAt::Bare(paths) => PathLookup { id: 0, paths }.resolve(|| Some("/work".into()), |_| true).hover,
        }
    }

    #[test]
    fn links_after_a_prose_row_keep_their_continuations_and_file_authority() {
        let mut errors = Vec::new();
        let pieces = ["The result is available", "https://example.org/pro", "  jects/42"];
        let term = link_grid(24, &pieces);
        let expected = Some(links::Target::Url("https://example.org/projects/42".into()));
        let cells: Vec<_> = (0..pieces[1].len()).map(|c| Point::new(Line(1), Column(c))).chain((2..pieces[2].len()).map(|c| Point::new(Line(2), Column(c)))).collect();
        for (row, col) in [(1, 9), (2, 4)] {
            let found = hover_in_joined_grid(&term, row, col);
            if found.target != expected || found.cells != cells {
                errors.push((row, found.target, found.cells, expected.clone()));
            }
        }
        let local = ["The result is available", "file:///work/notes.txt"];
        let term = link_grid(24, &local);
        let expected = Some(links::Target::File("/work/notes.txt".into()));
        let cells: Vec<_> = (0..local[1].len()).map(|c| Point::new(Line(1), Column(c))).collect();
        let found = hover_in_joined_grid(&term, 1, 9);
        if found.target != expected || found.cells != cells {
            errors.push((1, found.target, found.cells, expected));
        }
        let term = link_grid(24, &["The result is available", "file://files.invalid/work/notes.txt"]);
        for (row, col) in [(1, 9), (2, 4)] {
            let found = hover_in_joined_grid(&term, row, col);
            if found.target.is_some() || !found.cells.is_empty() {
                errors.push((row, found.target, found.cells, None));
            }
        }
        assert!(errors.is_empty(), "{errors:#?}");
    }

    #[test]
    fn independent_uri_after_two_words_keeps_its_own_row() {
        let first = "The result is available";
        let uri = "https://example.org/a";
        let expected = [Some(links::Target::Url(uri.into())), None];
        let mut found_targets = Vec::new();
        let mut found_cells = Vec::new();
        for word in ["abcdef1234567890abcdef", "abcdef1234567890abcde-"] {
            let term = link_grid(24, &[first, word, uri]);
            let found = hover_in_joined_grid(&term, 2, 9);
            found_targets.push(found.target);
            found_cells.push(found.cells);
        }
        let cells: Vec<_> = (0..uri.len()).map(|col| Point::new(Line(2), Column(col))).collect();
        assert_eq!((found_targets, found_cells), (expected.to_vec(), vec![cells, Vec::new()]));
    }

    #[test]
    fn quoted_links_end_at_hard_rows_and_keep_apostrophe_continuations() {
        let mut errors = Vec::new();
        for (uri, target) in [("'file:///work/notes.txt'", links::Target::File("/work/notes.txt".into())), ("'https://example.org/a'", links::Target::Url("https://example.org/a".into()))] {
            for after in ["Done", "'Done'"] {
                let term = link_grid(25, &[uri, after]);
                let found = hover_in_joined_grid(&term, 0, 8);
                let cells: Vec<_> = (1..uri.len() - 1).map(|c| Point::new(Line(0), Column(c))).collect();
                if found.target.as_ref() != Some(&target) || found.cells != cells {
                    errors.push(([uri, after], 0, found.target, found.cells));
                }
                let found = hover_in_joined_grid(&term, 1, 2);
                if found.target.is_some() || !found.cells.is_empty() {
                    errors.push(([uri, after], 1, found.target, found.cells));
                }
            }
        }
        for rows in [["file://files.invalid/O'", "  Brien.txt"], ["'file://files.invalid/O'", "  Brien.txt'"]] {
            let term = link_grid(25, &rows);
            for (row, col) in [(0, 8), (1, 4)] {
                let found = hover_in_joined_grid(&term, row, col);
                if found.target.is_some() || !found.cells.is_empty() {
                    errors.push((rows, row, found.target, found.cells));
                }
            }
        }
        let local = ["'file:///work/O'", "  Brien.txt'"];
        let term = link_grid(19, &local);
        let target = Some(links::Target::File("/work/O'Brien.txt".into()));
        let cells: Vec<_> = (1..local[0].len()).map(|c| Point::new(Line(0), Column(c))).chain((2..local[1].len() - 1).map(|c| Point::new(Line(1), Column(c)))).collect();
        for (row, col) in [(0, 8), (1, 4)] {
            let found = hover_in_joined_grid(&term, row, col);
            if found.target != target || found.cells != cells {
                errors.push((local, row, found.target, found.cells));
            }
        }
        assert!(errors.is_empty(), "{errors:#?}");
    }

    #[test]
    fn quoted_links_before_a_period_at_the_row_edge_end_at_the_quote() {
        let file = ("'file:///work/notes.txt'.", links::Target::File("/work/notes.txt".into()));
        let web = ("'https://one.invalid/a'.", links::Target::Url("https://one.invalid/a".into()));
        let cases = [(26, &file, "Done"), (26, &file, "'Done'"), (25, &web, "Next")];
        let mut errors = Vec::new();
        for (cols, (uri, target), after) in cases {
            let uri = *uri;
            let term = link_grid(cols, &[uri, after]);
            let found = hover_in_joined_grid(&term, 0, 8);
            let cells: Vec<_> = (1..uri.len() - 2).map(|col| Point::new(Line(0), Column(col))).collect();
            if found.target.as_ref() != Some(target) || found.cells != cells {
                errors.push(([uri, after], 0, found.target, found.cells));
            }
            let found = hover_in_joined_grid(&term, 1, 2);
            if found.target.is_some() || !found.cells.is_empty() {
                errors.push(([uri, after], 1, found.target, found.cells));
            }
        }
        let local = ["'file:///work/James'.", "  txt'"];
        let term = link_grid(23, &local);
        let target = Some(links::Target::File("/work/James'.txt".into()));
        let cells: Vec<_> = (1..local[0].len()).map(|c| Point::new(Line(0), Column(c))).chain((2..local[1].len() - 1).map(|c| Point::new(Line(1), Column(c)))).collect();
        for (row, col) in [(0, 8), (1, 3)] {
            let found = hover_in_joined_grid(&term, row, col);
            if found.target != target || found.cells != cells {
                errors.push((local, row, found.target, found.cells));
            }
        }
        assert!(errors.is_empty(), "{errors:#?}");
    }

    #[test]
    fn a_tabs_cell_draws_nothing() {
        assert!(draws_nothing('\t') && draws_nothing(' ') && draws_nothing('\0') && draws_nothing('\u{7f}'));
        assert!(!draws_nothing('a') && !draws_nothing('─') && !draws_nothing('界'));
    }

    /// What asking it of every cell of a full screen costs (240 × 67,
    /// a 4K window's worth), against asking only for a space or an empty
    /// cell as before. Build the test with `jato dev test --profile release
    /// -p olo-terminal --no-run`. From the package directory, run the
    /// reported test binary with `draws_nothing_cost --ignored --nocapture`.
    #[test]
    #[ignore]
    fn draws_nothing_cost() {
        let screen: Vec<char> = "~/src/olo $ ls -la\tDocuments  Pictures\t界 ─ ".chars().cycle().take(240 * 67).collect();
        let time = |f: &dyn Fn(char) -> bool| {
            let t = std::time::Instant::now();
            let mut n = 0usize;
            for _ in 0..1000 {
                n += std::hint::black_box(&screen).iter().filter(|&&c| f(std::hint::black_box(c))).count();
            }
            (t.elapsed().as_secs_f64() * 1e6 / 1000.0, n)
        };
        let (before, _) = time(&|c| c == ' ' || c == '\0');
        let (after, _) = time(&draws_nothing);
        println!("a screen of {} cells: {before:.1} µs before, {after:.1} µs after", screen.len());
    }

    fn k(name: &str, shift: bool, ctrl: bool, alt: bool) -> Key<'_> {
        Key { name, shift, ctrl, alt }
    }

    #[test]
    fn option_arrows_move_by_word() {
        assert_eq!(key_bytes(k("left", false, false, true), TermMode::empty()).unwrap(), b"\x1bb");
        assert_eq!(key_bytes(k("right", false, false, true), TermMode::empty()).unwrap(), b"\x1bf");
        // Under the kitty protocol, the protocol's.
        assert_eq!(key_bytes(k("left", false, false, true), TermMode::KITTY_KEYBOARD_PROTOCOL).unwrap(), b"\x1b[1;3D");
    }

    #[test]
    fn ctrl_underscore_is_the_shells() {
        // Ctrl+Shift+- (a keystroke names it "_") is Ctrl+_, readline's undo.
        assert_eq!(key_bytes(k("-", true, true, false), TermMode::empty()).unwrap(), vec![0x1f]);
        assert_eq!(key_bytes(k("2", true, true, false), TermMode::empty()).unwrap(), vec![0]);
        assert_eq!(key_bytes(k("c", false, true, false), TermMode::empty()).unwrap(), vec![3]);
    }

    #[test]
    fn alt_letters_are_escaped() {
        assert_eq!(key_bytes(k("b", false, false, true), TermMode::empty()).unwrap(), b"\x1bb");
        assert_eq!(key_bytes(k("b", true, false, true), TermMode::empty()).unwrap(), b"\x1bB");
        assert_eq!(key_bytes(k("b", false, false, false), TermMode::empty()), None);
    }
}
