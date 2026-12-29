use crate::{FontId, GlyphId, Pixels, PlatformTextSystem, Point, SharedString, Size, point, px};
use parking_lot::{Mutex, RwLock, RwLockUpgradableReadGuard};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use std::{
    borrow::Borrow,
    hash::{Hash, Hasher},
    sync::Arc,
};

use super::{LineWrapper, line_wrapper::Break};

/// Keep a grouped number, decimal or percentage whole before an ellipsis.
/// A unit joined by a no-break space belongs to the number too.
/// Plain digits in a name keep the usual character cut.
pub fn before_number(text: &str, cut: usize) -> usize {
    let space = ['\u{a0}', '\u{202f}'];
    let separator = |c: char| matches!(c, '.' | ',' | '\u{a0}' | '\u{202f}');
    let part = |c: char| c.is_ascii_digit() || separator(c);
    let left = &text[..cut];
    // The cut can be in the unit itself, as in “120 M…”.
    let stem = left.trim_end_matches(char::is_alphabetic);
    if stem.len() < cut && !stem.ends_with(space) {
        return cut;
    }
    let prefix = stem.trim_end_matches(part);
    let rest = &text[prefix.len()..];
    if !rest.starts_with(|c: char| c.is_ascii_digit()) || prefix.ends_with(char::is_alphanumeric) {
        return cut;
    }
    let tail = rest.trim_start_matches(part);
    let digits = rest[..rest.len() - tail.len()].trim_end_matches(separator);
    let suffix = &rest[digits.len()..];
    let unit = suffix.strip_prefix(space).unwrap_or(suffix);
    let joined = if unit.starts_with('%') {
        1
    } else if unit.len() < suffix.len() {
        unit.len() - unit.trim_start_matches(char::is_alphabetic).len()
    } else {
        0
    };
    let inside = cut < prefix.len() + digits.len();
    if (joined > 0 && cut < text.len() - unit.len() + joined) || (inside && digits.contains(separator) && !suffix.starts_with(char::is_alphabetic)) {
        prefix.trim_end_matches(['-', '−', '+']).len()
    } else {
        cut
    }
}

/// A laid out and styled line of text
#[derive(Default, Debug)]
pub struct LineLayout {
    /// The font size for this line
    pub font_size: Pixels,
    /// The width of the line
    pub width: Pixels,
    /// The ascent of the line
    pub ascent: Pixels,
    /// The descent of the line
    pub descent: Pixels,
    /// The shaped runs that make up this line
    pub runs: Vec<ShapedRun>,
    pub(crate) bidi: Option<Arc<super::BidiLayout>>,
    /// The length of the line in utf-8 bytes
    pub len: usize,
    /// Olo: its glyphs as last painted, kept with it: drawn again (the
    /// same text, a frame later) it is its sprites moved, not an atlas
    /// lookup and a scene insert a glyph (`Window::paint_glyph_run`).
    pub painted: PaintedGlyphs,
}

/// Olo: a line's glyphs as last painted ([`LineLayout::painted`]).
#[derive(Default)]
pub struct PaintedGlyphs(pub(crate) Mutex<crate::GlyphRun>);

impl std::fmt::Debug for PaintedGlyphs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PaintedGlyphs")
    }
}

/// A run of text that has been shaped .
#[derive(Debug, Clone)]
pub struct ShapedRun {
    /// The font id for this run
    pub font_id: FontId,
    /// Olo: its size (the line's, unless the run had its own).
    pub font_size: Pixels,
    /// The glyphs that make up this run
    pub glyphs: Vec<ShapedGlyph>,
}

/// A single glyph, ready to paint.
#[derive(Clone, Debug)]
pub struct ShapedGlyph {
    /// The ID for this glyph, as determined by the text system.
    pub id: GlyphId,

    /// The position of this glyph in its containing line.
    pub position: Point<Pixels>,

    /// The index of this glyph in the original text.
    pub index: usize,

    /// Whether this glyph is an emoji
    pub is_emoji: bool,
}

impl LineLayout {
    /// The index for the character at the given x coordinate
    pub fn index_for_x(&self, x: Pixels) -> Option<usize> {
        if x >= self.width {
            None
        } else if let Some(bidi) = &self.bidi {
            Some(bidi.hit(x, 0..self.len, false))
        } else {
            for run in self.runs.iter().rev() {
                for glyph in run.glyphs.iter().rev() {
                    if glyph.position.x <= x {
                        return Some(glyph.index);
                    }
                }
            }
            Some(0)
        }
    }

    /// Return the nearest insertion point as a UTF-8 byte offset.
    pub fn closest_index_for_x(&self, x: Pixels) -> usize {
        if let Some(bidi) = &self.bidi {
            return bidi.hit(x, 0..self.len, true);
        }
        if x >= self.width {
            return self.len;
        }
        let mut prev_index = 0;
        let mut prev_x = px(0.);
        let mut cluster = None;
        let mut ordered = true;
        for run in &self.runs {
            for glyph in &run.glyphs {
                // Marks at the same byte offset have no caret of their own.
                if ordered && cluster == Some(glyph.index) {
                    continue;
                }
                if glyph.position.x >= x {
                    return if glyph.position.x - x < x - prev_x { glyph.index } else { prev_index };
                }
                ordered &= glyph.index >= prev_index;
                cluster = Some(glyph.index);
                prev_index = glyph.index;
                prev_x = glyph.position.x;
            }
        }
        // The line width supplies the missing right boundary only when
        // byte offsets advance in the same direction as the glyphs.
        if ordered && x - prev_x <= self.width - x { prev_index } else { self.len }
    }

    /// The x position of the character at the given index
    pub fn x_for_index(&self, index: usize) -> Pixels {
        if let Some(bidi) = &self.bidi {
            return bidi.caret(index, false);
        }
        for run in &self.runs {
            for glyph in &run.glyphs {
                if glyph.index >= index {
                    return glyph.position.x;
                }
            }
        }
        self.width
    }

    /// The corresponding Font at the given index
    pub fn font_id_for_index(&self, index: usize) -> Option<FontId> {
        for run in &self.runs {
            for glyph in &run.glyphs {
                if glyph.index >= index {
                    return Some(run.font_id);
                }
            }
        }
        None
    }

    #[cfg(test)]
    pub(crate) fn compute_wrap_boundaries(&self, text: &str, wrap_width: Pixels, max_lines: Option<usize>) -> WrapBoundaries {
        self.wrap_boundaries_from(text, wrap_width, max_lines, None).0
    }

    /// Olo: the lines from the one that begins at glyph `start` on, as
    /// wrapping would set them were a line to
    /// begin there (a paragraph's rest set again after a word moved down
    /// a line, `WrappedLine::keep_lone_letters_down`).
    pub(crate) fn wrap_boundaries_after(&self, text: &str, wrap_width: Pixels, start: WrapBoundary) -> WrapBoundaries {
        self.wrap_boundaries_from(text, wrap_width, None, Some(start)).0
    }

    /// The starts of the rows that fit, and the start of the first row
    /// beyond the limit, if there is one.
    fn wrap_boundaries_from(&self, text: &str, wrap_width: Pixels, max_lines: Option<usize>, start: Option<WrapBoundary>) -> (WrapBoundaries, Option<WrapBoundary>) {
        let mut boundaries = SmallVec::new();
        let mut first_non_whitespace_ix = None;
        let mut last_candidate_ix = None;
        let mut last_candidate_x = px(0.);
        // Olo: just after a no-break space, a place to break only as a
        // last resort (`LineWrapper::opportunity`): there rather than
        // inside a word („Immer schw / eben lassen“ in a third of the
        // screen), unless what it joins is wider than a line
        // (`free_glue`): then as at a space. Found at the first one met:
        // text without one (nearly all) pays nothing for them.
        let mut free: Option<SmallVec<[WrapBoundary; 4]>> = None;
        let mut glue: Option<(WrapBoundary, Pixels)> = None;
        // Olo: after the last `/`, `?`, `&` or `=` of a word wider than a
        // line (`LineWrapper::breaks_inside`).
        let mut soft: Option<(WrapBoundary, Pixels)> = None;
        let mut last_boundary = WrapBoundary { run_ix: 0, glyph_ix: 0 };
        let mut last_boundary_x = px(0.);
        let mut prev_ch = '\0';
        // Olo: the last character that wasn't a space nor a joiner
        // (`LineWrapper::breaks_between`).
        let mut word_ch = '\0';
        let mut glyphs = self.glyph_chars(text).peekable();
        // (A line begun at `start`: what's before it was set already, and
        // what comes next is read as after its own neighbours.)
        if let Some(start) = start {
            let index = self.runs.get(start.run_ix).and_then(|r| r.glyphs.get(start.glyph_ix)).map_or(0, |g| g.index);
            let before = text.get(..index).unwrap_or_default();
            prev_ch = before.chars().next_back().unwrap_or('\0');
            word_ch = before.chars().rev().find(|c| *c != ' ' && !LineWrapper::joins(*c)).unwrap_or('\0');
            while glyphs.peek().is_some_and(|(b, ..)| *b < start) {
                glyphs.next();
            }
            if let Some(&(_, _, x)) = glyphs.peek() {
                (last_boundary, last_boundary_x, first_non_whitespace_ix) = (start, x, Some(start));
            }
        }

        while let Some((boundary, ch, x)) = glyphs.next() {
            if ch == '\n' {
                continue;
            }

            // Here is very similar to `LineWrapper::wrap_line` to determine text wrapping,
            // but there are some differences, so we have to duplicate the code here.
            match LineWrapper::opportunity(prev_ch, word_ch, ch, first_non_whitespace_ix.is_some()) {
                Some(Break::Here) => {
                    last_candidate_ix = Some(boundary);
                    last_candidate_x = x;
                }
                Some(Break::Joined) if free.get_or_insert_with(|| self.free_glue(text, wrap_width)).contains(&boundary) => {
                    last_candidate_ix = Some(boundary);
                    last_candidate_x = x;
                }
                Some(_) => glue = Some((boundary, x)),
                None if LineWrapper::breaks_inside(prev_ch, ch) && first_non_whitespace_ix.is_some() => soft = Some((boundary, x)),
                None => {}
            }

            if ch != ' ' && first_non_whitespace_ix.is_none() {
                first_non_whitespace_ix = Some(boundary);
            }

            let next_x = glyphs.peek().map_or(self.width, |(_, _, x)| *x);
            let width = next_x - last_boundary_x;
            // Olo: a space after a word hangs past the edge (see
            // `LineWrapper::wrap_line`).
            let hangs = ch == ' ' && first_non_whitespace_ix.is_some();

            if width > wrap_width && boundary > last_boundary && !hangs {
                let next = last_candidate_ix
                    .take()
                    .map(|at| (at, last_candidate_x))
                    .or_else(|| glue.filter(|(at, _)| *at > last_boundary))
                    .or_else(|| soft.filter(|(at, _)| *at > last_boundary))
                    .unwrap_or((boundary, x));
                if max_lines.is_some_and(|limit| boundaries.len() + 1 >= limit) {
                    return (boundaries, Some(next.0));
                }
                (last_boundary, last_boundary_x) = next;
                boundaries.push(last_boundary);
            }
            prev_ch = ch;
            if ch != ' ' && !LineWrapper::joins(ch) {
                word_ch = ch;
            }
        }

        (boundaries, None)
    }

    pub(crate) fn glyph(&self, boundary: WrapBoundary) -> &ShapedGlyph {
        &self.runs[boundary.run_ix].glyphs[boundary.glyph_ix]
    }

    /// Each glyph's place among the runs, its character, and where it is.
    fn glyph_chars<'a>(&'a self, text: &'a str) -> impl Iterator<Item = (WrapBoundary, char, Pixels)> + 'a {
        self.runs.iter().enumerate().flat_map(move |(run_ix, run)| {
            run.glyphs.iter().enumerate().map(move |(glyph_ix, glyph)| {
                let character = text[glyph.index..].chars().next().unwrap();
                let boundary = WrapBoundary { run_ix, glyph_ix };
                (boundary, character, self.wrap_x(boundary))
            })
        })
    }

    /// Olo: the places just after a no-break space where a line may break
    /// as after a space (`LineWrapper::free_glue`, which this keeps in
    /// step with): inside words they join that are wider than
    /// `wrap_width` all together.
    fn free_glue(&self, text: &str, wrap_width: Pixels) -> SmallVec<[WrapBoundary; 4]> {
        let (mut free, mut unit) = (SmallVec::new(), SmallVec::<[WrapBoundary; 4]>::new());
        let (mut start_x, mut end_x) = (px(0.), px(0.));
        let (mut prev_ch, mut word_ch, mut started) = ('\0', '\0', false);
        let mut close = |unit: &mut SmallVec<[WrapBoundary; 4]>, start_x: Pixels, end_x: Pixels| {
            if end_x - start_x > wrap_width {
                free.extend(unit.iter().copied());
            }
            unit.clear();
        };
        let mut glyphs = self.glyph_chars(text).peekable();
        while let Some((boundary, ch, x)) = glyphs.next() {
            if ch == '\n' {
                continue;
            }
            match LineWrapper::opportunity(prev_ch, word_ch, ch, started) {
                Some(Break::Joined) => unit.push(boundary),
                Some(Break::Here) => {
                    close(&mut unit, start_x, end_x);
                    start_x = x;
                }
                Some(Break::LastResort) | None => {}
            }
            started |= ch != ' ';
            if ch != ' ' {
                end_x = glyphs.peek().map_or(self.width, |(_, _, x)| *x);
            }
            prev_ch = ch;
            if ch != ' ' && !LineWrapper::joins(ch) {
                word_ch = ch;
            }
        }
        close(&mut unit, start_x, end_x);
        free
    }
}

/// A line of text that has been wrapped to fit a given width
#[derive(Default, Debug)]
pub struct WrappedLineLayout {
    /// The line layout, pre-wrapping.
    pub unwrapped_layout: Arc<LineLayout>,

    /// The boundaries at which the line was wrapped
    pub wrap_boundaries: WrapBoundaries,

    /// The width of the line, if it was wrapped
    pub wrap_width: Option<Pixels>,

    /// Where the displayed text ends before its synthetic ellipsis.
    /// The underlying layout holds only the glyphs that will be painted.
    pub(crate) clipped_end_x: Option<Pixels>,
}

/// Text lent for a look in the cache (`layout_line`): made a
/// [`SharedString`], a copy, only when its layout turns out new.
pub(crate) struct Lent<'a>(pub(crate) &'a str);

impl AsRef<str> for Lent<'_> {
    fn as_ref(&self) -> &str {
        self.0
    }
}

impl From<Lent<'_>> for SharedString {
    fn from(lent: Lent<'_>) -> Self {
        SharedString::new(lent.0)
    }
}

/// Where a wrapped line breaks: three kept in the layout itself (a
/// paragraph of up to four rows, as most are), more on the heap. With
/// one, as GPUI had, every paragraph of three rows or more grew its
/// list twice as it was wrapped (a history of 200 notifications laid
/// out for a new width: 430 allocations for it).
pub type WrapBoundaries = SmallVec<[WrapBoundary; 3]>;

/// A boundary at which a line was wrapped
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct WrapBoundary {
    /// The index in the run just before the line was wrapped
    pub run_ix: usize,
    /// The index of the glyph just before the line was wrapped
    pub glyph_ix: usize,
}

impl WrappedLineLayout {
    /// The length of the underlying text, in utf8 bytes.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.unwrapped_layout.len
    }

    /// Whether the last row or the paragraphs after it were cut.
    pub fn is_clipped(&self) -> bool {
        self.clipped_end_x.is_some()
    }

    /// The width of this line, in pixels, whether or not it was wrapped.
    pub fn width(&self) -> Pixels {
        let line = &self.unwrapped_layout;
        if !self.is_clipped() {
            return self.wrap_width.unwrap_or(Pixels::MAX).min(line.width);
        }
        let mut left = px(0.0);
        self.wrap_boundaries
            .iter()
            .map(|&at| line.wrap_x(at))
            .chain([line.width])
            .fold(px(0.0), |width, right| {
                let row = right - left;
                left = right;
                width.max(row)
            })
            .min(self.wrap_width.unwrap_or(Pixels::MAX))
    }

    /// The size of the whole wrapped text, for the given line_height.
    /// can span multiple lines if there are multiple wrap boundaries.
    pub fn size(&self, line_height: Pixels) -> Size<Pixels> {
        Size { width: self.width(), height: line_height * (self.wrap_boundaries.len() + 1) }
    }

    /// The ascent of a line in this layout
    pub fn ascent(&self) -> Pixels {
        self.unwrapped_layout.ascent
    }

    /// The descent of a line in this layout
    pub fn descent(&self) -> Pixels {
        self.unwrapped_layout.descent
    }

    /// The wrap boundaries in this layout
    pub fn wrap_boundaries(&self) -> &[WrapBoundary] {
        &self.wrap_boundaries
    }

    /// The font size of this layout
    pub fn font_size(&self) -> Pixels {
        self.unwrapped_layout.font_size
    }

    /// The runs in this layout, sans wrapping
    pub fn runs(&self) -> &[ShapedRun] {
        &self.unwrapped_layout.runs
    }

    /// The index corresponding to a given position in this layout for the given line height.
    ///
    /// See also [`Self::closest_index_for_position`].
    pub fn index_for_position(&self, position: Point<Pixels>, line_height: Pixels) -> Result<usize, usize> {
        self._index_for_position(position, line_height, false)
    }

    /// The closest index to a given position in this layout for the given line height.
    ///
    /// Closest means the character boundary closest to the given position.
    ///
    /// See also [`LineLayout::closest_index_for_x`].
    pub fn closest_index_for_position(&self, position: Point<Pixels>, line_height: Pixels) -> Result<usize, usize> {
        self._index_for_position(position, line_height, true)
    }

    fn _index_for_position(&self, mut position: Point<Pixels>, line_height: Pixels, closest: bool) -> Result<usize, usize> {
        let wrapped_line_ix = (position.y / line_height) as usize;

        let wrapped_line_start_index;
        let wrapped_line_start_x;
        if wrapped_line_ix > 0 {
            let Some(line_start_boundary) = self.wrap_boundaries.get(wrapped_line_ix - 1) else {
                return Err(0);
            };
            let run = &self.unwrapped_layout.runs[line_start_boundary.run_ix];
            let glyph = &run.glyphs[line_start_boundary.glyph_ix];
            wrapped_line_start_index = glyph.index;
            wrapped_line_start_x = self.unwrapped_layout.wrap_x(*line_start_boundary);
        } else {
            wrapped_line_start_index = 0;
            wrapped_line_start_x = Pixels::ZERO;
        };

        let wrapped_line_end_index;
        let wrapped_line_end_x;
        if wrapped_line_ix < self.wrap_boundaries.len() {
            let next_wrap_boundary_ix = wrapped_line_ix;
            let next_wrap_boundary = self.wrap_boundaries[next_wrap_boundary_ix];
            let run = &self.unwrapped_layout.runs[next_wrap_boundary.run_ix];
            let glyph = &run.glyphs[next_wrap_boundary.glyph_ix];
            wrapped_line_end_index = glyph.index;
            wrapped_line_end_x = self.unwrapped_layout.wrap_x(next_wrap_boundary);
        } else {
            wrapped_line_end_index = self.unwrapped_layout.len;
            wrapped_line_end_x = self.clipped_end_x.unwrap_or(self.unwrapped_layout.width);
        };

        let mut position_in_unwrapped_line = position;
        position_in_unwrapped_line.x += wrapped_line_start_x;
        if let Some(bidi) = &self.unwrapped_layout.bidi {
            let x = position_in_unwrapped_line.x;
            let mut visible = wrapped_line_start_x..wrapped_line_end_x;
            if bidi.is_rtl() && self.is_clipped() && wrapped_line_ix == self.wrap_boundaries.len() {
                // The ellipsis takes up the left end of the last row.
                visible.start += self.unwrapped_layout.width - visible.end;
                visible.end = self.unwrapped_layout.width;
            }
            let outside = !visible.contains(&x);
            let at = bidi.hit(x, wrapped_line_start_index..wrapped_line_end_index, closest || outside);
            return if outside { Err(at) } else { Ok(at) };
        }
        if position_in_unwrapped_line.x < wrapped_line_start_x {
            Err(wrapped_line_start_index)
        } else if position_in_unwrapped_line.x >= wrapped_line_end_x {
            Err(wrapped_line_end_index)
        } else {
            if closest { Ok(self.unwrapped_layout.closest_index_for_x(position_in_unwrapped_line.x)) } else { Ok(self.unwrapped_layout.index_for_x(position_in_unwrapped_line.x).unwrap()) }
        }
    }

    /// Returns the pixel position for the given byte index.
    pub fn position_for_index(&self, index: usize, line_height: Pixels) -> Option<Point<Pixels>> {
        let mut line_start_ix = 0;
        let mut line_end_indices = self
            .wrap_boundaries
            .iter()
            .map(|wrap_boundary| {
                let run = &self.unwrapped_layout.runs[wrap_boundary.run_ix];
                let glyph = &run.glyphs[wrap_boundary.glyph_ix];
                glyph.index
            })
            .chain([self.len()])
            .enumerate();
        for (ix, line_end_ix) in line_end_indices {
            let line_y = ix as f32 * line_height;
            if index < line_start_ix {
                break;
            } else if index > line_end_ix {
                line_start_ix = line_end_ix;
                continue;
            } else {
                let line_start_x = self.unwrapped_layout.logical_x_for_index(line_start_ix);
                let x = self.unwrapped_layout.bidi.as_ref().map_or_else(|| self.unwrapped_layout.x_for_index(index), |bidi| bidi.caret(index, index == line_end_ix)) - line_start_x;
                return Some(point(x, line_y));
            }
        }

        None
    }
}

/// A limit on visible rows. A hard line after this paragraph needs an
/// ellipsis if this paragraph fills all the remaining rows.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct WrapLimit {
    rows: usize,
    following: bool,
}

pub(crate) struct LineLayoutCache {
    previous_frame: Mutex<FrameCache>,
    current_frame: RwLock<FrameCache>,
    /// Olo: shaped lines no frame has used for a while, kept up to
    /// [`AGED_GLYPHS`] glyphs, the least lately used going first. Upstream
    /// kept only what the last frame used: text not drawn every frame
    /// (cards off screen, rows scrolled away) was shaped again each time
    /// it was laid out, and a window being resized laid out every card
    /// of Notifications' history afresh, shaping all, each frame (35–47
    /// ms). Locked after the frames' (`current_frame`, `previous_frame`).
    aged: Mutex<Aged>,
    platform_text_system: Arc<dyn PlatformTextSystem>,
}

/// How many glyphs of shaped lines [`LineLayoutCache::aged`] keeps (a
/// few megabytes).
const AGED_GLYPHS: usize = 150_000;

#[derive(Default)]
struct Aged {
    lines: FxHashMap<Arc<CacheKey>, (Arc<LineLayout>, u64)>,
    /// Glyphs kept, and the frames so far (for the least lately used).
    glyphs: usize,
    frame: u64,
}

impl Aged {
    fn glyphs(line: &LineLayout) -> usize {
        line.runs.iter().map(|r| r.glyphs.len()).sum::<usize>() + 1
    }

    fn take(&mut self, key: &dyn AsCacheKeyRef) -> Option<(Arc<CacheKey>, Arc<LineLayout>)> {
        let (key, (line, _)) = self.lines.remove_entry(key)?;
        self.glyphs -= Self::glyphs(&line);
        Some((key, line))
    }

    /// Keeps lines a frame no longer uses, then lets the least lately
    /// used go until it's within its glyphs.
    fn keep(&mut self, lines: impl Iterator<Item = (Arc<CacheKey>, Arc<LineLayout>)>) {
        self.frame += 1;
        for (key, line) in lines {
            // (What it last painted goes, unless something holds it still
            // (a wrapped line drawn from it): not drawn now, and sprites
            // are most of a painted line's memory.)
            if Arc::strong_count(&line) == 1 {
                *line.painted.0.lock() = Default::default();
            }
            self.glyphs += Self::glyphs(&line);
            if let Some((old, _)) = self.lines.insert(key, (line, self.frame)) {
                self.glyphs -= Self::glyphs(&old);
            }
        }
        if self.glyphs > AGED_GLYPHS {
            let mut by_age: Vec<(u64, Arc<CacheKey>)> = self.lines.iter().map(|(k, (_, f))| (*f, k.clone())).collect();
            by_age.sort_by_key(|(f, _)| *f);
            for (_, key) in by_age {
                if self.glyphs <= AGED_GLYPHS * 3 / 4 {
                    break;
                }
                if let Some((line, _)) = self.lines.remove(&key) {
                    self.glyphs -= Self::glyphs(&line);
                }
            }
        }
    }
}

#[derive(Default)]
struct FrameCache {
    lines: FxHashMap<Arc<CacheKey>, Arc<LineLayout>>,
    wrapped_lines: FxHashMap<Arc<CacheKey>, Arc<WrappedLineLayout>>,
    used_lines: Vec<Arc<CacheKey>>,
    used_wrapped_lines: Vec<Arc<CacheKey>>,
}

impl LineLayoutCache {
    pub fn new(platform_text_system: Arc<dyn PlatformTextSystem>) -> Self {
        Self { previous_frame: Mutex::default(), current_frame: RwLock::default(), aged: Mutex::default(), platform_text_system }
    }

    /// [`WindowTextSystem::keeps_text`](crate::WindowTextSystem::keeps_text).
    #[cfg(any(test, feature = "test-support"))]
    pub fn keeps_text(&self, text: &str) -> bool {
        let holds = |frame: &FrameCache| frame.lines.keys().chain(frame.wrapped_lines.keys()).any(|key| key.text.contains(text));
        holds(&self.current_frame.read()) || holds(&self.previous_frame.lock()) || self.aged.lock().lines.keys().any(|key| key.text.contains(text)) || self.platform_text_system.keeps_text(text)
    }

    pub fn finish_frame(&self) {
        let mut curr_frame = self.current_frame.write();
        let mut prev_frame = self.previous_frame.lock();
        std::mem::swap(&mut *prev_frame, &mut *curr_frame);
        // (Lines the frame before last used and this one didn't: aged,
        // not gone.)
        if !curr_frame.lines.is_empty() {
            self.aged.lock().keep(curr_frame.lines.drain());
        }
        curr_frame.lines.clear();
        curr_frame.wrapped_lines.clear();
        curr_frame.used_lines.clear();
        curr_frame.used_wrapped_lines.clear();
    }

    pub fn layout_wrapped_line<Text>(&self, text: Text, font_size: Pixels, runs: &[FontRun], wrap_width: Option<Pixels>, max_lines: Option<usize>, following: bool) -> Arc<WrappedLineLayout>
    where
        Text: AsRef<str>,
        SharedString: From<Text>,
    {
        // (Its rows at most are in the key: a layout cut to two rows had been
        // handed to whoever asked for the same text uncut, and the other way
        // round.)
        let limit = max_lines.map(|rows| WrapLimit { rows, following });
        let key = &CacheKeyRef { text: text.as_ref(), font_size, runs, wrap_width, force_width: None, limit } as &dyn AsCacheKeyRef;

        let current_frame = self.current_frame.upgradable_read();
        if let Some(layout) = current_frame.wrapped_lines.get(key) {
            return layout.clone();
        }

        let previous_frame_entry = self.previous_frame.lock().wrapped_lines.remove_entry(key);
        if let Some((key, layout)) = previous_frame_entry {
            let mut current_frame = RwLockUpgradableReadGuard::upgrade(current_frame);
            current_frame.wrapped_lines.insert(key.clone(), layout.clone());
            current_frame.used_wrapped_lines.push(key);
            layout
        } else {
            drop(current_frame);
            let text = SharedString::from(text);
            let unwrapped_layout = self.layout_line::<&SharedString>(&text, font_size, runs, None);
            let (wrap_boundaries, omitted) = wrap_width.map(|width| unwrapped_layout.wrap_boundaries_from(&text, width, max_lines, None)).unwrap_or_default();
            let mut layout = WrappedLineLayout { unwrapped_layout, wrap_boundaries, wrap_width, clipped_end_x: None };
            if omitted.is_some() || limit.is_some_and(|limit| limit.following && layout.wrap_boundaries.len() + 1 == limit.rows) {
                self.clip_with_ellipsis(&mut layout, &text, omitted, runs);
            } else if !layout.wrap_boundaries.is_empty() && let Some(bidi) = &layout.unwrapped_layout.bidi {
                let line = &layout.unwrapped_layout;
                let mut runs = line.runs.clone();
                let bidi = Some(bidi.wrapped(&mut runs, &layout.wrap_boundaries, line.width, None));
                layout.unwrapped_layout = Arc::new(LineLayout { font_size, width: line.width, ascent: line.ascent, descent: line.descent, len: line.len, runs, bidi, painted: Default::default() });
            }
            let layout = Arc::new(layout);
            let key = Arc::new(CacheKey { text, font_size, runs: SmallVec::from(runs), wrap_width, force_width: None, limit });

            let mut current_frame = self.current_frame.write();
            current_frame.wrapped_lines.insert(key.clone(), layout.clone());
            current_frame.used_wrapped_lines.push(key);

            layout
        }
    }

    /// Keep the glyphs through the last allowed row. Add a synthetic
    /// ellipsis after them, with an index outside the source text.
    fn clip_with_ellipsis(&self, wrapped: &mut WrappedLineLayout, text: &str, omitted: Option<WrapBoundary>, fonts: &[FontRun]) {
        let line = &wrapped.unwrapped_layout;
        let start = wrapped.wrap_boundaries.last().copied().unwrap_or(WrapBoundary { run_ix: 0, glyph_ix: 0 });
        let start_x = if wrapped.wrap_boundaries.is_empty() { px(0.0) } else { line.wrap_x(start) };
        let end = omitted.unwrap_or(WrapBoundary { run_ix: line.runs.len(), glyph_ix: 0 });
        let end_x = omitted.map_or(line.width, |at| line.wrap_x(at));
        let font = line.runs.get(start.run_ix).map(|run| FontRun { len: 3, font_id: run.font_id, size: Some(run.font_size) }).or_else(|| fonts.first().map(|font| FontRun { len: 3, ..*font }));
        let room = wrapped.wrap_width.unwrap_or(Pixels::MAX);
        let ellipsis = font.map(|font| self.layout_line(Lent("…"), line.font_size, &[font], None)).filter(|mark| mark.width <= room && !mark.runs.is_empty());
        let available = start_x + (room - ellipsis.as_ref().map_or(px(0.0), |mark| mark.width));
        // Stop between glyph clusters so a mark or a ligature is kept whole.
        let (mut keep, mut x) = if end_x <= available {
            (end, end_x)
        } else {
            line.runs
                .iter()
                .enumerate()
                .skip(start.run_ix)
                .flat_map(|(run_ix, run)| run.glyphs.iter().enumerate().map(move |(glyph_ix, glyph)| (WrapBoundary { run_ix, glyph_ix }, glyph)))
                .skip_while(|(at, _)| *at < start)
                .take_while(|(at, _)| *at < end)
                .scan(None, |previous, (at, glyph)| {
                    let fresh_cluster = *previous != Some(glyph.index);
                    *previous = Some(glyph.index);
                    Some((at, line.wrap_x(at), fresh_cluster))
                })
                .filter(|&(_, _, fresh)| fresh)
                .take_while(|&(_, x, _)| x <= available)
                .map(|(at, x, _)| (at, x))
                .last()
                .unwrap_or((start, start_x))
        };

        let cut = if keep.run_ix < line.runs.len() { before_number(text, line.glyph(keep).index) } else { text.len() };
        // Spaces can hang at a wrap. The ellipsis follows the last
        // visible character, without carrying those spaces with it.
        while keep > start {
            let previous = if keep.glyph_ix > 0 {
                WrapBoundary { run_ix: keep.run_ix, glyph_ix: keep.glyph_ix - 1 }
            } else {
                let Some((run_ix, run)) = line.runs[..keep.run_ix].iter().enumerate().rfind(|(_, run)| !run.glyphs.is_empty()) else { break };
                WrapBoundary { run_ix, glyph_ix: run.glyphs.len() - 1 }
            };
            let glyph = line.glyph(previous);
            if glyph.index < cut && !text[glyph.index..].chars().next().is_some_and(char::is_whitespace) {
                break;
            }
            keep = previous;
            x = line.wrap_x(previous);
        }

        let mut kept = line.runs[..keep.run_ix].to_vec();
        if keep.glyph_ix > 0 {
            let run = &line.runs[keep.run_ix];
            kept.push(ShapedRun { font_id: run.font_id, font_size: run.font_size, glyphs: run.glyphs[..keep.glyph_ix].to_vec() });
        }
        // If this row contains only the ellipsis, its first glyph has
        // moved to a different run.
        if keep == start && !wrapped.wrap_boundaries.is_empty() {
            wrapped.wrap_boundaries.pop();
            if ellipsis.is_some() {
                wrapped.wrap_boundaries.push(WrapBoundary { run_ix: kept.len(), glyph_ix: 0 });
            }
        }
        let width = ellipsis.as_ref().map_or(x, |mark| x + mark.width);
        if let Some(mark) = ellipsis {
            kept.extend(mark.runs.iter().cloned().map(|mut run| {
                for glyph in &mut run.glyphs {
                    glyph.position.x += x;
                    glyph.index = line.len;
                }
                run
            }));
        }
        wrapped.clipped_end_x = Some(x);
        let bidi = line.bidi.as_ref().map(|b| b.wrapped(&mut kept, &wrapped.wrap_boundaries, width, Some((line.len, x))));
        wrapped.unwrapped_layout = Arc::new(LineLayout { font_size: line.font_size, width, ascent: line.ascent, descent: line.descent, runs: kept, len: line.len, bidi, painted: Default::default() });
    }

    pub fn layout_line<Text>(&self, text: Text, font_size: Pixels, runs: &[FontRun], force_width: Option<Pixels>) -> Arc<LineLayout>
    where
        Text: AsRef<str>,
        SharedString: From<Text>,
    {
        let key = &CacheKeyRef { text: text.as_ref(), font_size, runs, wrap_width: None, force_width, limit: None } as &dyn AsCacheKeyRef;

        let current_frame = self.current_frame.upgradable_read();
        if let Some(layout) = current_frame.lines.get(key) {
            return layout.clone();
        }

        let mut current_frame = RwLockUpgradableReadGuard::upgrade(current_frame);
        let kept = self.previous_frame.lock().lines.remove_entry(key).or_else(|| self.aged.lock().take(key));
        if let Some((key, layout)) = kept {
            current_frame.lines.insert(key.clone(), layout.clone());
            current_frame.used_lines.push(key);
            layout
        } else {
            let text = SharedString::from(text);
            let shaping = crate::stats::frame_phases().then(std::time::Instant::now);
            let mut layout = self.platform_text_system.layout_line(&text, font_size, runs);
            if let Some(t) = shaping {
                crate::stats::FRAME_WORK.note(&crate::stats::FRAME_WORK.shaped, t);
            }

            if let Some(force_width) = force_width && layout.bidi.is_none() {
                let mut glyph_pos = 0;
                for run in layout.runs.iter_mut() {
                    for glyph in run.glyphs.iter_mut() {
                        if (glyph.position.x - glyph_pos * force_width).abs() > px(1.) {
                            glyph.position.x = glyph_pos * force_width;
                        }
                        glyph_pos += 1;
                    }
                }
            }

            let key = Arc::new(CacheKey { text, font_size, runs: SmallVec::from(runs), wrap_width: None, force_width, limit: None });
            let layout = Arc::new(layout);
            current_frame.lines.insert(key.clone(), layout.clone());
            current_frame.used_lines.push(key);
            layout
        }
    }
}

/// A run of text with a single font.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct FontRun {
    pub(crate) len: usize,
    pub(crate) font_id: FontId,
    /// Olo: its own size, else the line's.
    pub(crate) size: Option<Pixels>,
}

trait AsCacheKeyRef {
    fn as_cache_key_ref(&self) -> CacheKeyRef<'_>;
}

#[derive(Clone, Debug, Eq)]
struct CacheKey {
    text: SharedString,
    font_size: Pixels,
    runs: SmallVec<[FontRun; 1]>,
    wrap_width: Option<Pixels>,
    force_width: Option<Pixels>,
    limit: Option<WrapLimit>,
}

#[derive(Copy, Clone, PartialEq, Eq, Hash)]
struct CacheKeyRef<'a> {
    text: &'a str,
    font_size: Pixels,
    runs: &'a [FontRun],
    wrap_width: Option<Pixels>,
    force_width: Option<Pixels>,
    limit: Option<WrapLimit>,
}

impl PartialEq for dyn AsCacheKeyRef + '_ {
    fn eq(&self, other: &dyn AsCacheKeyRef) -> bool {
        self.as_cache_key_ref() == other.as_cache_key_ref()
    }
}

impl Eq for dyn AsCacheKeyRef + '_ {}

impl Hash for dyn AsCacheKeyRef + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_cache_key_ref().hash(state)
    }
}

impl AsCacheKeyRef for CacheKey {
    fn as_cache_key_ref(&self) -> CacheKeyRef<'_> {
        CacheKeyRef { text: &self.text, font_size: self.font_size, runs: self.runs.as_slice(), wrap_width: self.wrap_width, force_width: self.force_width, limit: self.limit }
    }
}

impl PartialEq for CacheKey {
    fn eq(&self, other: &Self) -> bool {
        self.as_cache_key_ref().eq(&other.as_cache_key_ref())
    }
}

impl Hash for CacheKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_cache_key_ref().hash(state);
    }
}

impl<'a> Borrow<dyn AsCacheKeyRef + 'a> for Arc<CacheKey> {
    fn borrow(&self) -> &(dyn AsCacheKeyRef + 'a) {
        self.as_ref() as &dyn AsCacheKeyRef
    }
}

impl AsCacheKeyRef for CacheKeyRef<'_> {
    fn as_cache_key_ref(&self) -> CacheKeyRef<'_> {
        *self
    }
}

#[cfg(test)]
mod caret_tests {
    use super::*;
    use crate::NoopTextSystem;

    #[test]
    fn the_final_cluster_splits_at_its_midpoint() {
        let fonts = NoopTextSystem::new();
        let empty = fonts.layout_line("", px(10.), &[]);
        assert_eq!(empty.closest_index_for_x(px(-1.)), 0);
        assert_eq!(empty.closest_index_for_x(px(1.)), 0);
        for (text, start) in [("é", 0), ("é猫", 2), ("é ", 2), ("12", 1)] {
            let line = fonts.layout_line(text, px(10.), &[]);
            let midpoint = (line.x_for_index(start) + line.width) * 0.5;
            assert_eq!(line.closest_index_for_x(midpoint), start, "{text:?}");
            assert_eq!(line.closest_index_for_x(midpoint + px(0.1)), text.len(), "{text:?}");
            assert_eq!(line.closest_index_for_x(line.width), text.len(), "{text:?}");
        }
    }

    #[test]
    fn the_last_midpoint_respects_marks_and_leaves_reversed_runs_alone() {
        let fonts = NoopTextSystem::new();
        let mut line = fonts.layout_line("אב", px(10.), &[]);
        // A right-to-left run has decreasing byte offsets at increasing x.
        line.runs[0].glyphs[0].index = 2;
        line.runs[0].glyphs[1].index = 0;
        assert_eq!(line.closest_index_for_x(px(0.)), 0);
        assert_eq!(line.closest_index_for_x(line.width * 0.6), line.len);
        assert_eq!(line.x_for_index(0), px(0.));
        assert_eq!(line.x_for_index(line.len), line.width);
        let mut line = fonts.layout_line("ab\u{301}", px(10.), &[]);
        line.runs[0].glyphs[2].index = 1;
        assert_eq!(line.closest_index_for_x(line.width * 0.75), line.len);
        let mut marked = fonts.layout_line("a\u{301}\u{323}", px(10.), &[]);
        for glyph in &mut marked.runs[0].glyphs {
            glyph.index = 0;
        }
        assert_eq!(marked.closest_index_for_x(marked.width * 0.4), 0);
        assert_eq!(marked.closest_index_for_x(marked.width * 0.6), marked.len);
    }
}
