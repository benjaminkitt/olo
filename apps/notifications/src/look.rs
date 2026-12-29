//! What a notification shows, laid out the same on screen and in the
//! history's cards: its picture (square; round for a message, from
//! someone; large for something playing), the title, a line with its
//! badge and subtitle, the body (in a balloon for a message), a little
//! table of its fields, a large picture under it all, and a progress bar.
//! An error's title starts with a small stop sign, as a BAlert's would;
//! the app's colour is only in its badge, its tile and its bar.
//! [`lay`] measures (so a stack or a grid can be arranged first),
//! [`paint`] draws.
//!
//! The large picture is shown whole, so that what it is of can be told
//! (`pictures::shown`: a screenshot fitted whole, never cut to fill its
//! place; a few pixels as blocks; a strip from its start, its far end
//! fading out), a texture pixel to a device pixel inside a frame of one
//! line on whole device pixels. Where it is a file that can be dragged
//! out (`NoteLook::dragged`), [`Painted::image`] says where it is.

use olo_kit::{
    BorderStyle, Bounds, Corners, Font, FontStyle, FontWeight, Hsla, Painter, Pixels, Point, RenderImage, SharedString, TextAlign, TextRun, UnderlineStyle, WindowCx, WrappedLine, agent, fill,
    linear_color_stop, linear_gradient, outline, point, px, size, style, theme, widgets,
};
use olo_kit_base::metrics as m;
use olo_protocol::{NoteLook, NoteStyle};
use olo_theme::Rgba;

use crate::{
    markup::Span,
    pictures::{self, Cut, Shape, Shown, Source},
};

/// Between the picture and the text, and between blocks.
const GAP: f32 = 8.0;
/// Around the body inside a message's balloon.
const BALLOON_PAD: (f32, f32) = (7.0, 4.0);
/// A field's label, at most this much of the width.
const LABEL_SHARE: f32 = 0.4;
/// A progress bar's height.
const BAR: f32 = 10.0;
/// The stop sign before an error's title, and the room it takes.
const MARK: f32 = 12.0;
pub const MARK_ROOM: f32 = MARK + 4.0;
/// A strip's cut end goes out into the face's ground over this much (its
/// frame open there: closed, its edge said "the picture stops here"
/// where the fading says "it goes on"). Short: over 24 points, its lines
/// fading one by one read as a fault in the drawing.
const FADE: f32 = 12.0;
/// A large picture whose size isn't known is laid out as a screen's.
const SCREEN: (u32, u32) = (1280, 800);

/// What a note shows.
pub struct Face<'a> {
    pub title: &'a str,
    pub body: &'a [Span],
    pub look: &'a NoteLook,
    pub progress: Option<f32>,
    pub picture: Option<Source>,
    /// It reports a failure: its title starts with a stop sign.
    pub failed: bool,
    /// The pointer is over its large picture, which can be dragged out
    /// (its frame lights, in the keyboard's colour: it can be taken
    /// hold of).
    pub lit: bool,
}

/// Colours for a face on its background.
#[derive(Clone, PartialEq)]
pub struct Ink {
    pub text: Hsla,
    /// The body.
    pub soft: Hsla,
    /// Labels, the subtitle.
    pub dim: Hsla,
    pub link: Hsla,
    /// A message's balloon, and its edge.
    pub balloon: Hsla,
    pub balloon_edge: Hsla,
    /// The app's colour (for its badge and bar).
    pub accent: Option<Rgba>,
    /// What the face is drawn on (a strip's cut end fades into it).
    pub paper: Hsla,
}

/// How much room a face has.
#[derive(Clone, Copy)]
pub struct Room {
    pub width: f32,
    pub title_rows: usize,
    pub body_rows: usize,
    /// Kept clear at the title's right (for a close box).
    pub title_reserve: f32,
    /// A standard picture's side.
    pub picture: f32,
    /// The large picture's greatest height.
    pub image_max: f32,
    pub fields_max: usize,
    /// A large picture narrower than the room starts where the text does
    /// (a card in the list, wide, its picture on the text's edge); else
    /// it's centred (a banner's, a phone-shaped one in its middle).
    pub image_start: bool,
    /// The large picture shown in a sunken well as wide as the room (a
    /// card in the list): every picture, wide, tall or a strip, one block
    /// across the card, itself fitted and centred in it.
    pub well: bool,
}

/// A well's height at least (a strip in it), and its bevel and the gap
/// inside it round its picture (points): the picture's frame 4 points
/// clear of the bevel's inner line at least, as the layout review holds
/// lines to (`LINE_ROOM`: a point and a half or three points from it,
/// the two read as one, crowded), at every scale as it falls on device
/// pixels (at 6, 1.25× put it a hair under 4); 8, so that the ring round a
/// lit picture (3 points) clears the bevel by 4 (a picture 104 points at
/// most in a 120-point well).
const WELL_LEAST: f32 = 20.0;
const WELL_IN: f32 = 8.0;
/// Between the words over a large picture and it (their box: what's
/// seen, from the words' lowest letters to the picture, is 8 points).
const IMAGE_GAP: f32 = 4.0;

/// Text wraps at a width rounded down to a multiple of this: as a window
/// is resized live, text then breaks into lines again (laid out anew)
/// every few points rather than every frame. It is left-aligned, so where
/// its letters go doesn't change.
const WRAP_STEP: f32 = 8.0;

fn wrap_width(width: f32) -> f32 {
    ((width / WRAP_STEP).floor() * WRAP_STEP).max(10.0)
}

/// Text laid out: wrapped to a width and cut short (with "…") at a
/// number of rows; each row a whole number of device pixels tall, so
/// every one's baseline is on a pixel once the first is.
#[derive(Clone)]
pub struct Text {
    lines: Vec<WrappedLine>,
    line_height: Pixels,
    /// Room before its first row (a stop sign's).
    lead: Pixels,
    /// The widest row, and all the rows.
    pub width: f32,
    pub height: f32,
    /// What it says (as laid out: cut short, after `lead`).
    pub text: SharedString,
}

/// A run of `len` bytes in `font`, `color`.
pub fn run(len: usize, font: Font, color: Hsla) -> TextRun {
    TextRun { len, font, color, background_color: None, underline: None, strikethrough: None, size: None }
}

/// Plain text: one run.
pub fn text(cx: &WindowCx, s: &str, size: f32, font: Font, color: Hsla, width: f32, rows: usize) -> Text {
    lay_runs(cx, SharedString::new(s), vec![run(s.len(), font, color)], size, width, rows)
}

/// The rows' height for text of `size`, on the device grid.
pub fn line_height(cx: &WindowCx, size: f32) -> Pixels {
    let s = cx.scale_factor();
    px((size * style::LINE_HEIGHT * s).round() / s)
}

/// `s` in `runs` (covering it), wrapped to `width` and at most `rows`
/// rows, cut short with "…" in the last run's look. (Shared as it's
/// given: a text that fits is shaped and kept without a copy, a card laid
/// out again for each width of a resize.)
pub fn lay_runs(cx: &WindowCx, s: SharedString, runs: Vec<TextRun>, size: f32, width: f32, rows: usize) -> Text {
    let (lh, width, rows) = (line_height(cx, size), wrap_width(width), rows.max(1));
    let shape = |cx: &WindowCx, s: SharedString, runs: &[TextRun]| -> Vec<WrappedLine> {
        cx.text_system().shape_text(s, px(size), runs, Some(px(width)), None).map(|l| l.into_iter().collect()).unwrap_or_default()
    };
    let count = |lines: &[WrappedLine]| lines.iter().map(|l| l.wrap_boundaries.len() + 1).sum::<usize>();
    let mut lines = shape(cx, s.clone(), &runs);
    let mut shown = s.clone();
    if count(&lines) > rows {
        // Where the last row that fits ends, then back a character at a
        // time until it fits with "…".
        let mut end = s.len();
        let (mut row, mut offset) = (0, 0);
        'find: for line in &lines {
            for b in &line.wrap_boundaries {
                row += 1;
                if row == rows {
                    end = offset + line.unwrapped_layout.runs[b.run_ix].glyphs[b.glyph_ix].index;
                    break 'find;
                }
            }
            row += 1;
            if row == rows {
                end = offset + line.len();
                break;
            }
            offset += line.len() + 1;
        }
        let mut cut = s[..end].trim_end().to_owned();
        loop {
            let candidate: SharedString = format!("{cut}…").into();
            let mut cut_runs = cut_runs(&runs, cut.len());
            if let Some(last) = cut_runs.last_mut() {
                last.len += "…".len();
            }
            let laid = shape(cx, candidate.clone(), &cut_runs);
            if count(&laid) <= rows || cut.is_empty() {
                lines = laid;
                shown = candidate;
                break;
            }
            cut.pop();
            let trimmed = cut.trim_end().len();
            cut.truncate(trimmed);
        }
    }
    let rows_n = count(&lines);
    let widest = lines.iter().map(|l| f32::from(l.size(lh).width)).fold(0.0, f32::max);
    Text { lines, line_height: lh, lead: px(0.0), width: widest.ceil(), height: f32::from(lh) * rows_n as f32, text: shown }
}

/// As [`lay_runs`], `lead` before the first row (which is that much
/// narrower), as a typesetter indents a paragraph: that row is laid out
/// to its own width, the rest beneath it to the whole width.
fn lay_led(cx: &WindowCx, s: SharedString, runs: Vec<TextRun>, size: f32, width: f32, rows: usize, lead: f32) -> Text {
    let narrow = (width - lead).max(10.0);
    // Where the first row ends at the narrower width.
    let end = cx
        .text_system()
        .shape_text(s.clone(), px(size), &runs, Some(px(wrap_width(narrow))), None)
        .ok()
        .and_then(|lines| {
            let l = lines.into_iter().next()?;
            Some(l.wrap_boundaries.first().map_or(l.len(), |b| l.unwrapped_layout.runs[b.run_ix].glyphs[b.glyph_ix].index))
        })
        .unwrap_or(s.len());
    let rest_at = end + s[end..].len() - s[end..].trim_start().len();
    let mut first = if rows <= 1 || rest_at >= s.len() {
        lay_runs(cx, s, runs, size, narrow, 1)
    } else {
        let head = SharedString::new(s[..end].trim_end());
        let mut first = lay_runs(cx, head.clone(), cut_runs(&runs, head.len()), size, narrow, 1);
        let rest_runs = tail_runs(&runs, rest_at);
        let rest = lay_runs(cx, SharedString::new(&s[rest_at..]), rest_runs, size, width, rows - 1);
        first.lines.extend(rest.lines);
        first.width = (first.width + lead).max(rest.width) - lead;
        first.height += rest.height;
        first.text = format!("{} {}", first.text, rest.text).into();
        first
    };
    first.lead = px(lead);
    first.width += lead;
    first
}

/// `runs` covering what follows the first `from` bytes.
fn tail_runs(runs: &[TextRun], from: usize) -> Vec<TextRun> {
    let mut out = Vec::new();
    let mut at = 0;
    for r in runs {
        let (start, end) = (at, at + r.len);
        at = end;
        if end > from {
            out.push(TextRun { len: end - start.max(from), ..r.clone() });
        }
    }
    out
}

/// `runs` covering only the first `len` bytes.
fn cut_runs(runs: &[TextRun], len: usize) -> Vec<TextRun> {
    let mut out = Vec::new();
    let mut at = 0;
    for r in runs {
        if at >= len {
            break;
        }
        out.push(TextRun { len: r.len.min(len - at), ..r.clone() });
        at += r.len;
    }
    out
}

impl Text {
    /// Where its first row's baseline is, for a top at `top`.
    pub fn baseline(&self, top: Pixels) -> Pixels {
        let Some(l) = self.lines.first() else { return top + self.line_height };
        let (a, d) = (l.unwrapped_layout.ascent, l.unwrapped_layout.descent);
        top + (self.line_height - a - d) / 2.0 + a
    }

    /// The width of its first row (from its left, its lead and all).
    pub fn first_row_width(&self) -> f32 {
        let Some(l) = self.lines.first() else { return 0.0 };
        f32::from(self.lead)
            + match l.wrap_boundaries.first() {
                Some(b) => f32::from(l.unwrapped_layout.runs[b.run_ix].glyphs[b.glyph_ix].position.x),
                None => f32::from(l.unwrapped_layout.width),
            }
    }

    /// Draw it with its top left at `at` (on the device grid).
    pub fn paint(&self, g: &mut Painter, at: Point<Pixels>) {
        let at = point(style::snap_coord(g, at.x), style::snap_coord(g, at.y));
        let mut y = at.y;
        for (i, line) in self.lines.iter().enumerate() {
            // (The lead is whole points; snapped, so the first row's
            // letters stay on the grid at any scale.)
            let x = if i == 0 { style::snap_coord(g, at.x + self.lead) } else { at.x };
            let _ = line.paint(point(x, y), self.line_height, TextAlign::Left, None, g);
            y += self.line_height * (line.wrap_boundaries.len() + 1) as f32;
        }
    }

    /// Where the bytes `range` of it are, row by row, painted at `at`
    /// (as [`Text::paint`] puts it: what of them is cut off isn't).
    pub fn rects_of(&self, g: &Painter, range: std::ops::Range<usize>, at: Point<Pixels>) -> Vec<Bounds<Pixels>> {
        let at = point(style::snap_coord(g, at.x), style::snap_coord(g, at.y));
        let (mut rects, mut y, mut offset) = (Vec::new(), at.y, 0);
        for (i, line) in self.lines.iter().enumerate() {
            let x = if i == 0 { style::snap_coord(g, at.x + self.lead) } else { at.x };
            let layout = &line.unwrapped_layout;
            // Each row's bytes: from the line's start or a wrap, to the
            // next wrap or the line's end.
            let wraps = line.wrap_boundaries.iter().map(|b| layout.runs[b.run_ix].glyphs[b.glyph_ix].index);
            let starts = std::iter::once(0).chain(wraps.clone());
            for (row, (from, to)) in starts.zip(wraps.chain([line.len()])).enumerate() {
                let (s, e) = (range.start.saturating_sub(offset).max(from), range.end.saturating_sub(offset).min(to));
                if s < e {
                    let left = layout.x_for_index(from);
                    let (x0, x1) = (layout.x_for_index(s) - left, layout.x_for_index(e) - left);
                    rects.push(Bounds::new(point(x + x0, y + self.line_height * row as f32), size(x1 - x0, self.line_height)));
                }
            }
            y += self.line_height * (line.wrap_boundaries.len() + 1) as f32;
            offset += line.len() + 1;
        }
        rects
    }

    /// The byte of it under `pos` (its top left at the origin).
    pub fn index_at(&self, pos: Point<Pixels>) -> Option<usize> {
        let (mut y, mut offset) = (px(0.0), 0);
        for (i, line) in self.lines.iter().enumerate() {
            let h = self.line_height * (line.wrap_boundaries.len() + 1) as f32;
            let lead = if i == 0 { self.lead } else { px(0.0) };
            if pos.y >= y && pos.y < y + h {
                return line.index_for_position(point(pos.x - lead, pos.y - y), self.line_height).ok().map(|i| offset + i);
            }
            y += h;
            offset += line.len() + 1;
        }
        None
    }
}

/// A title in `font`, a stop sign's room before it if `failed`.
#[allow(clippy::too_many_arguments)]
pub fn title(cx: &WindowCx, s: &str, failed: bool, size: f32, font: Font, color: Hsla, width: f32, rows: usize) -> Text {
    let runs = vec![run(s.len(), font, color)];
    let s = SharedString::new(s);
    if failed { lay_led(cx, s, runs, size, width, rows, MARK_ROOM) } else { lay_runs(cx, s, runs, size, width, rows) }
}

/// The body with its markup (bold, italics, underlines, links).
pub fn body(cx: &WindowCx, spans: &[Span], ink: &Ink, width: f32, rows: usize) -> Text {
    body_in(cx, spans, ink.soft, style::PLAIN_SIZE, ink, width, rows)
}

/// A body in `color` at `size` (links in the link colour all the same):
/// what's said of a file under its name ("1280 × 800 · 41 KB") is the
/// detail it is, in the labels' ink and size, below the name.
pub fn body_in(cx: &WindowCx, spans: &[Span], color: Hsla, size: f32, ink: &Ink, width: f32, rows: usize) -> Text {
    let mut s = String::new();
    let mut runs = Vec::new();
    for sp in spans {
        if sp.text.is_empty() {
            continue;
        }
        let weight = if sp.bold { FontWeight::BOLD } else { FontWeight::NORMAL };
        let mut font = style::ui_font(weight);
        if sp.italic {
            font.style = FontStyle::Italic;
        }
        let color = if sp.link.is_some() { ink.link } else { color };
        let mut r = run(sp.text.len(), font, color);
        if sp.underline || sp.link.is_some() {
            r.underline = Some(UnderlineStyle { thickness: px(1.0), color: Some(color), wavy: false });
        }
        s.push_str(&sp.text);
        runs.push(r);
    }
    lay_runs(cx, s.into(), runs, size, width, rows)
}

/// The link at byte `at` of a body made of `spans`.
pub fn link_at(spans: &[Span], at: usize) -> Option<String> {
    let mut start = 0;
    for s in spans {
        let n = s.text.len();
        if at >= start && at < start + n {
            return s.link.clone();
        }
        start += n;
    }
    None
}

/// A face measured for its room.
#[derive(Clone)]
pub struct Laid {
    picture: f32,
    round: bool,
    title: Text,
    /// Its title (a file's name) cut short to its one line: the whole of
    /// it is its tip (`title_at`).
    pub title_cut: bool,
    badge: Option<f32>,
    subtitle: Option<Text>,
    body: Option<Text>,
    balloon: bool,
    fields: Vec<(Text, Text)>,
    label_w: f32,
    image: Option<Large>,
    /// Where the large picture's frame begins, down from the face's top.
    image_top: f32,
    /// Whether it starts where the text does (`Room::image_start`).
    image_start: bool,
    /// The sunken well it's shown in, as wide as the face: its height
    /// (`Room::well`).
    well: Option<f32>,
    pub height: f32,
}

impl Laid {
    /// Where its large picture's frame is drawn (near enough: before it's
    /// put on the device grid), the face's top left at `at`, `width`
    /// wide: for what takes hold of it where the drawing is kept.
    pub fn image_at(&self, at: Point<Pixels>, width: f32) -> Option<Bounds<Pixels>> {
        let (fw, fh) = self.image?.frame;
        Some(Bounds::new(point(at.x + px(self.image_in(width, fw)), at.y + px(self.image_top + self.image_down(fh))), size(px(fw), px(fh))))
    }

    /// Where its title is, the face's top left at `at` (its tip's place
    /// when it was cut short).
    pub fn title_at(&self, at: Point<Pixels>) -> Bounds<Pixels> {
        let x = if self.picture > 0.0 { self.picture + GAP } else { 0.0 };
        Bounds::new(point(at.x + px(x), at.y), size(px(self.title.width), px(self.title.height)))
    }

    /// How far in from the face's left its large picture's frame, `fw`
    /// wide, begins in a face `width` wide: centred in its well, if it
    /// has one.
    fn image_in(&self, width: f32, fw: f32) -> f32 {
        if self.image_start && self.well.is_none() { 0.0 } else { ((width - fw) / 2.0).max(0.0) }
    }

    /// How far down from the top of its place its frame, `fh` tall, is:
    /// centred in its well, if it has one.
    fn image_down(&self, fh: f32) -> f32 {
        self.well.map_or(0.0, |h| ((h - fh) / 2.0).max(0.0))
    }
}

/// A large picture laid out: how it's shown at the scale laid out for,
/// and its frame's size (points: the picture's device pixels and a line
/// each side, on whole device pixels).
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Large {
    pub shown: Shown,
    pub frame: (f32, f32),
}

/// The large picture of one `w` × `h` pixels in `room` at `scale`.
pub fn large(w: u32, h: u32, scale: f32, room: &Room) -> Large {
    let lines = pictures::frame_lines(scale);
    let shown = pictures::shown(w, h, scale, room.width, room.image_max, lines);
    Large { shown, frame: ((shown.pixels.0 + lines) as f32 / scale, (shown.pixels.1 + lines) as f32 / scale) }
}

/// Measure `face` for `room`.
pub fn lay(cx: &WindowCx, face: &Face, ink: &Ink, room: &Room) -> Laid {
    let look = face.look;
    let picture = match (face.picture.is_some(), look.style) {
        (false, _) => 0.0,
        (true, NoteStyle::Message) => room.picture.max(32.0),
        (true, NoteStyle::Media) => 48.0,
        (true, NoteStyle::Standard) => room.picture,
    };
    let text_x = if picture > 0.0 { picture + GAP } else { 0.0 };
    let text_w = room.width - text_x;
    let bold = style::ui_font(FontWeight::BOLD);
    let small = style::ui_font(FontWeight::NORMAL);
    // (One about a file, its picture shown large: what's said under its
    // name is the file's details, quieter than the name.)
    let about_file = look.file.is_some() && look.image.is_some() && look.style == NoteStyle::Standard;
    // Use the width the first row will actually get. If we fit the
    // name before rounding down, the wrapper can drop its extension.
    let title_width = text_w - room.title_reserve;
    let name = about_file.then(|| {
        let line = wrap_width(title_width - if face.failed { MARK_ROOM } else { 0.0 });
        style::fit_name_width(&style::one_line(face.title), style::PLAIN_SIZE, bold.clone(), line).0
    });
    let shown = name.as_ref().map_or(face.title, SharedString::as_str);
    let title_cut = shown != face.title;
    let title = title(cx, shown, face.failed, style::PLAIN_SIZE, bold, ink.text, title_width, if about_file { 1 } else { room.title_rows });
    let badge = look.badge.as_deref().filter(|b| !b.trim().is_empty()).map(|b| style::pill_width(b, style::DETAIL_SIZE, &small).min(text_w));
    let subtitle_w = text_w - badge.map_or(0.0, |w| w + 5.0);
    let subtitle = look.subtitle.as_deref().filter(|s| !s.trim().is_empty()).map(|s| text(cx, s, style::DETAIL_SIZE, small.clone(), ink.dim, subtitle_w, 1));
    let has_body = face.body.iter().any(|s| !s.text.trim().is_empty());
    let balloon = has_body && look.style == NoteStyle::Message;
    let body_w = if balloon { text_w - 2.0 * BALLOON_PAD.0 } else { text_w };
    let body = has_body.then(|| if about_file { body_in(cx, face.body, ink.dim, style::DETAIL_SIZE, ink, body_w, room.body_rows) } else { body(cx, face.body, ink, body_w, room.body_rows) });
    let fields: Vec<(String, String)> = look.fields.iter().take(room.fields_max).cloned().collect();
    let label_w = fields.iter().map(|(l, _)| f32::from(style::text_width(l.clone(), style::DETAIL_SIZE, small.clone()))).fold(0.0, f32::max).min(text_w * LABEL_SHARE).ceil();
    let fields: Vec<(Text, Text)> = fields
        .iter()
        .map(|(l, v)| (text(cx, l, style::DETAIL_SIZE, small.clone(), ink.dim, label_w + WRAP_STEP, 1), text(cx, v, style::DETAIL_SIZE, small.clone(), ink.text, text_w - label_w - 6.0, 2)))
        .collect();
    // The column beside the picture.
    let mut column = title.height;
    if badge.is_some() || subtitle.is_some() {
        column += 2.0 + style::pill_height(style::DETAIL_SIZE);
    }
    if let Some(b) = &body {
        column += body_gap(about_file, balloon) + b.height + if balloon { 2.0 * BALLOON_PAD.1 } else { 0.0 };
    }
    if !fields.is_empty() {
        column += m::TIGHT + fields.iter().map(|(l, v)| l.height.max(v.height) + 1.0).sum::<f32>();
    }
    if face.progress.is_some() {
        column += m::TIGHT + BAR;
    }
    let mut height = column.max(picture);
    // (In a well, the picture fitted inside its bevel and a point round it.)
    let inside = if room.well { Room { width: room.width - 2.0 * WELL_IN, image_max: room.image_max - 2.0 * WELL_IN, ..*room } } else { *room };
    let image = look.image.as_ref().map(|_| {
        let (w, h) = look.image_size.filter(|(w, h)| *w > 0 && *h > 0).unwrap_or(SCREEN);
        large(w, h, cx.scale_factor(), &inside)
    });
    let image_top = height + IMAGE_GAP;
    let well = image.filter(|_| room.well).map(|l| (l.frame.1 + 2.0 * WELL_IN).clamp(WELL_LEAST, room.image_max));
    if let Some(l) = image {
        height += IMAGE_GAP + well.unwrap_or(l.frame.1);
    }
    Laid {
        picture,
        round: look.style == NoteStyle::Message,
        title,
        title_cut,
        badge,
        subtitle,
        body,
        balloon,
        fields,
        label_w,
        image,
        image_top,
        image_start: room.image_start,
        well,
        height: height.ceil(),
    }
}

/// Between a title and what's said under it: a file's details right
/// under its name, the two read as one (equal gaps made name, details
/// and picture three things); a message's words a little under it; a
/// chat's balloon, its own gap.
fn body_gap(about_file: bool, balloon: bool) -> f32 {
    if about_file {
        0.0
    } else if balloon {
        m::TIGHT
    } else {
        2.0
    }
}

/// A stop sign before the first row of `title` (laid out by [`title`]
/// with `failed`) drawn with its top left at `at`, level with its
/// capitals.
pub fn paint_stop(g: &mut Painter, title: &Text, at: Point<Pixels>, size: f32) {
    let middle = title.baseline(style::snap_coord(g, at.y)) - px(size * style::CAP_HEIGHT / 2.0);
    let r = Bounds::centered_at(point(at.x + px(MARK / 2.0), middle), olo_kit::size(px(MARK), px(MARK)));
    style::stop_mark(g, r, &theme::palette());
    agent::record(g, agent::Node { role: "Image", name: Some("Error".into()), bounds: r, enabled: true, ..Default::default() });
}

/// Where the body went, for finding links under the pointer, and where
/// its links are (each row of each); and where its large picture is,
/// where it can be dragged out as its file.
pub struct Painted {
    pub body: Option<(Point<Pixels>, Text)>,
    pub links: Vec<Bounds<Pixels>>,
    /// The large picture's frame, where a press on it drags out its file
    /// (`NoteLook::dragged`).
    pub image: Option<Bounds<Pixels>>,
}

/// A ring round `frame` (on whole device pixels), outside it: a point's
/// gap in `ground`, then two points of `color`, on whole device pixels
/// at every scale.
fn paint_halo(g: &mut Painter, frame: Bounds<Pixels>, ground: Hsla, color: Hsla) {
    let s = g.scale_factor();
    let device = |pt: f32| px((pt * s).round().max(1.0) / s);
    let (gap, line) = (device(1.0), device(2.0));
    let ring = |g: &mut Painter, r: Bounds<Pixels>, w: Pixels, c: Hsla| {
        g.paint_quad(fill(Bounds::new(r.origin, size(r.size.width, w)), c));
        g.paint_quad(fill(Bounds::new(point(r.left(), r.bottom() - w), size(r.size.width, w)), c));
        g.paint_quad(fill(Bounds::new(point(r.left(), r.top() + w), size(w, r.size.height - w - w)), c));
        g.paint_quad(fill(Bounds::new(point(r.right() - w, r.top() + w), size(w, r.size.height - w - w)), c));
    };
    let grow = |r: Bounds<Pixels>, by: Pixels| Bounds::new(point(r.left() - by, r.top() - by), size(r.size.width + by + by, r.size.height + by + by));
    ring(g, grow(frame, gap), gap, ground);
    ring(g, grow(frame, gap + line), line, color);
}

/// How wide a close box's × is (points): the banners', the History's
/// rows' and cards'.
pub const CLOSE: f32 = 8.0;

/// A close box's ×, `CLOSE` points across, centred on `centre` (on whole
/// device pixels), its lines a point wide at every scale: two device
/// pixels at 2×. (Drawn a device pixel at a time at whole scales and as
/// lines at others, it was a hairline at 2× and twice as heavy at 1.5×.)
pub fn close_cross(g: &mut Painter, centre: Point<Pixels>, color: Hsla) {
    let r = style::snap_centred(g, centre, CLOSE, CLOSE);
    // (Its ends half a line in from the box's corners: what's drawn ends
    // at the box's edges.)
    let k = px(0.35);
    g.paint_segment(point(r.left() + k, r.top() + k), point(r.right() - k, r.bottom() - k), px(1.0), false, color);
    g.paint_segment(point(r.right() - k, r.top() + k), point(r.left() + k, r.bottom() - k), px(1.0), false, color);
}

/// `m:ss` (or `h:mm:ss`).
pub fn length(seconds: u32) -> String {
    let s = seconds;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

/// The badge a recording's picture has: a play mark and how long it
/// plays ("▶ 0:04"), 9 points bold in white on a ground 60% black, in
/// its lower left corner 4 points in (`inner`: the picture inside its
/// frame); none on a picture too small for it. The mark drawn, not a
/// glyph (the interface's face has none): on whole device pixels.
fn paint_length(g: &mut Painter, inner: Bounds<Pixels>, seconds: u32) {
    const SIZE: f32 = 9.0;
    const MARK: f32 = 5.0;
    const PAD: (f32, f32) = (3.0, 1.5);
    let said = length(seconds);
    let font = style::ui_font(FontWeight::BOLD);
    let tw = f32::from(style::text_width(said.clone(), SIZE, font.clone())).ceil();
    let (w, h) = (PAD.0 + MARK + 3.0 + tw + PAD.0, (SIZE * style::LINE_HEIGHT).round() + 2.0 * PAD.1);
    if w + 8.0 > f32::from(inner.size.width) || h + 8.0 > f32::from(inner.size.height) {
        return;
    }
    let r = style::snap(g, Bounds::new(point(inner.left() + px(4.0), inner.bottom() - px(4.0 + h)), size(px(w), px(h))));
    g.paint_quad(fill(r, Hsla { h: 0.0, s: 0.0, l: 0.0, a: 0.6 }));
    let white = Hsla { h: 0.0, s: 0.0, l: 1.0, a: 1.0 };
    // (A point over the box's middle: digits have no descenders, and
    // centred as a line they sat low, more ground over them than under.)
    let middle = r.center().y - px(1.0);
    let left = style::snap_coord(g, r.left() + px(PAD.0));
    let mut mark = olo_kit::PathBuilder::fill();
    mark.move_to(point(left, middle - px(3.5)));
    mark.line_to(point(left + px(MARK), middle));
    mark.line_to(point(left, middle + px(3.5)));
    mark.close();
    if let Ok(mark) = mark.build() {
        g.paint_path(mark, white);
    }
    style::label(g, left + px(MARK + 3.0), middle, style::Align::Left, said.clone(), SIZE, font, white);
    agent::record(g, agent::Node::label(format!("Plays for {said}"), r));
}

/// A large picture's source: its file as the note came.
pub fn large_source(look: &NoteLook) -> Option<Source> {
    look.image.as_deref().map(|p| Source::Large(p.into(), look.image_id))
}

/// `img` drawn at its own size centred in `r`, from a whole device pixel.
fn centred(g: &mut Painter, r: Bounds<Pixels>, img: std::sync::Arc<RenderImage>) {
    let s = g.scale_factor();
    let d = img.size(0);
    let (w, h) = (d.width.0 as f32 / s, d.height.0 as f32 / s);
    let at = style::snap_centred(g, r.center(), w, h);
    let _ = g.paint_image(at, Corners::default(), img, 0, false);
}

/// The device pixels a place takes.
pub fn device(g: &Painter, r: Bounds<Pixels>) -> (u32, u32) {
    let s = g.scale_factor();
    ((f32::from(r.size.width) * s).round() as u32, (f32::from(r.size.height) * s).round() as u32)
}

/// Draw `face`, laid out as `laid`, with its top left at `at`.
#[allow(clippy::too_many_arguments)]
pub fn paint(g: &mut Painter, face: &Face, laid: &Laid, ink: &Ink, at: Point<Pixels>, width: f32) -> Painted {
    let text_x = at.x + px(if laid.picture > 0.0 { laid.picture + GAP } else { 0.0 });
    let text_w = f32::from(at.x - text_x) + width;
    // The picture.
    if laid.picture > 0.0
        && let Some(src) = &face.picture
    {
        let r = style::snap(g, Bounds::new(at, size(px(laid.picture), px(laid.picture))));
        let media = face.look.style == NoteStyle::Media;
        let shape = if laid.round || media { Shape::Cover } else { Shape::Fit };
        if let Some(img) = pictures::get(g, src, device(g, r), shape) {
            if laid.round {
                let _ = g.paint_image(r, Corners::all(r.size.width / 2.0), img, 0, false);
                g.paint_quad(outline(r, ink.balloon_edge, BorderStyle::Solid).corner_radii(r.size.width / 2.0).border_widths(style::hairline(g)));
            } else if media {
                let _ = g.paint_image(r, Corners::all(px(4.0)), img, 0, false);
            } else {
                centred(g, r, img);
            }
        }
    }
    let mut y = at.y;
    let title_at = point(text_x, y);
    laid.title.paint(g, title_at);
    let title_r = Bounds::new(title_at, size(px(laid.title.width), px(laid.title.height)));
    agent::record(g, agent::Node::label(face.title.to_owned(), title_r));
    if face.failed {
        paint_stop(g, &laid.title, title_at, style::PLAIN_SIZE);
    }
    y += px(laid.title.height);
    // The badge and subtitle.
    if laid.badge.is_some() || laid.subtitle.is_some() {
        let h = style::pill_height(style::DETAIL_SIZE);
        let cy = y + px(2.0 + h / 2.0);
        let mut x = text_x;
        if let (Some(w), Some(b)) = (laid.badge, face.look.badge.as_deref()) {
            let fill = ink.accent.map(style::c).unwrap_or(ink.dim);
            let on = ink.accent.map_or_else(|| style::c([255, 255, 255, 255]), style::ink_on);
            let r = style::pill(g, x, cy, b, style::DETAIL_SIZE, style::ui_font(FontWeight::NORMAL), fill, on);
            x += px(w.max(f32::from(r.size.width)) + 5.0);
        }
        if let Some(t) = &laid.subtitle {
            let top = style::snap_coord(g, cy - px(t.height / 2.0));
            t.paint(g, point(x, top));
            agent::record(g, agent::Node::label(t.text.clone(), Bounds::new(point(x, top), size(px(t.width), px(t.height)))));
        }
        y += px(2.0 + h);
    }
    // The body, in a balloon for a message.
    let mut painted = Painted { body: None, links: Vec::new(), image: None };
    if let Some(b) = &laid.body {
        let about_file = face.look.file.is_some() && face.look.image.is_some() && face.look.style == NoteStyle::Standard;
        y += px(body_gap(about_file, laid.balloon));
        let origin = if laid.balloon {
            let r = style::snap(g, Bounds::new(point(text_x, y), size(px((b.width + 2.0 * BALLOON_PAD.0).min(text_w)), px(b.height + 2.0 * BALLOON_PAD.1))));
            // Its corner by the sender's picture is the speaker's.
            let corners = Corners { top_left: px(2.0), top_right: px(9.0), bottom_right: px(9.0), bottom_left: px(9.0) };
            g.paint_quad(fill(r, ink.balloon).corner_radii(corners).border_widths(style::hairline(g)).border_color(ink.balloon_edge));
            y += px(2.0 * BALLOON_PAD.1);
            r.origin + point(px(BALLOON_PAD.0), px(BALLOON_PAD.1))
        } else {
            point(text_x, y)
        };
        let origin = point(style::snap_coord(g, origin.x), style::snap_coord(g, origin.y));
        b.paint(g, origin);
        let all: String = face.body.iter().map(|s| s.text.as_str()).collect();
        agent::record(g, agent::Node::label(all, Bounds::new(origin, size(px(b.width), px(b.height)))));
        // (Bytes counted as `link_at` counts them.)
        let mut start = 0;
        for s in face.body {
            if s.link.is_some() {
                painted.links.extend(b.rects_of(g, start..start + s.text.len(), origin));
            }
            start += s.text.len();
        }
        painted.body = Some((origin, b.clone()));
        y += px(b.height);
    }
    // The fields, as a little table.
    if !laid.fields.is_empty() {
        y += px(m::TIGHT);
        for ((l, v), (label, value)) in laid.fields.iter().zip(&face.look.fields) {
            let h = l.height.max(v.height);
            l.paint(g, point(text_x + px(laid.label_w - l.width), y));
            let vr = Bounds::new(point(text_x + px(laid.label_w + 6.0), y), size(px(v.width), px(v.height)));
            v.paint(g, vr.origin);
            agent::record(g, agent::Node::label(format!("{label}: {value}"), vr));
            y += px(h + 1.0);
        }
    }
    if let Some(f) = face.progress {
        y += px(m::TIGHT);
        let p = theme::palette();
        widgets::level_bar(g, Bounds::new(point(text_x, y), size(px(text_w), px(BAR))), f, ink.accent.map(style::c), &p);
        y += px(BAR);
    }
    // The large picture, under it all: whole (never cut to fill its
    // place), a texture pixel to a device pixel, in a frame of one line
    // on whole device pixels round exactly its pixels, centred.
    if let (Some(l), Some(src), Some(path)) = (laid.image, large_source(face.look), face.look.image.as_deref()) {
        let place = (at.y + px(laid.picture)).max(y) + px(IMAGE_GAP);
        let p = theme::palette();
        // In a well (a card in the list): a sunken well as wide as the
        // face, the picture fitted and centred in it; what a strip fades
        // into, its ground.
        let ground = match laid.well {
            Some(h) => {
                let well = style::snap(g, Bounds::new(point(at.x, place), size(px(width), px(h))));
                // (Darker than the card it's sunk in, in both looks: in the
                // light one, the panel a step darker, never a text field's
                // white, which outshone the picture it holds.)
                let fill_with = if p.mode == olo_theme::ThemeMode::Dark { style::c(p.document_background) } else { style::tint(p.panel_background, 1.147) };
                g.paint_quad(fill(well, fill_with));
                style::sunken(g, well, &p, false);
                fill_with
            }
            None => ink.paper,
        };
        let (fw, fh) = l.frame;
        let left = at.x + px(laid.image_in(width, fw));
        let top = place + px(laid.image_down(fh));
        let frame = Bounds::new(point(style::snap_coord(g, left), style::snap_coord(g, top)), size(px(fw), px(fh)));
        let inner = style::inset(g, frame, 1.0);
        match pictures::get(g, &src, l.shown.pixels, Shape::Shown(l.shown)) {
            Some(img) => {
                let _ = g.paint_image(inner, Corners::default(), img, 0, false);
            }
            // Still loading (or gone): its place.
            None => style::fill_rect(g, inner, ink.balloon),
        }
        let dragged = face.look.dragged();
        // Its edge, so a picture as pale (or dark) as the note doesn't run
        // into it.
        style::frame_rect(g, frame, ink.balloon_edge);
        // While the pointer is over one that can be taken hold of and
        // dragged out: a ring round it, outside it, a gap of the ground
        // and two points of the keyboard's blue (on its own edge, a line
        // of blue was lost on a picture of the blue desktop).
        if face.lit && dragged.is_some() {
            paint_halo(g, frame, ground, style::c(p.keyboard_navigation));
        }
        // A strip's far end fades out into the face's ground inside its
        // frame, the frame drawn whole over it: a picture cut short, there
        // being more of it (the fade over the frame's line too, it read as
        // a progress bar).
        let clear = Hsla { a: 0.0, ..ground };
        match l.shown.cut {
            Cut::Right => {
                let fade = px(FADE.min(fw / 2.0));
                g.paint_quad(fill(
                    Bounds::new(point(inner.right() - fade, inner.origin.y), size(fade, inner.size.height)),
                    linear_gradient(90.0, linear_color_stop(clear, 0.0), linear_color_stop(ground, 1.0)),
                ));
                style::frame_rect(g, frame, ink.balloon_edge);
            }
            Cut::Bottom => {
                let fade = px(FADE.min(fh / 2.0));
                g.paint_quad(fill(
                    Bounds::new(point(inner.origin.x, inner.bottom() - fade), size(inner.size.width, fade)),
                    linear_gradient(180.0, linear_color_stop(clear, 0.0), linear_color_stop(ground, 1.0)),
                ));
                style::frame_rect(g, frame, ink.balloon_edge);
            }
            Cut::None => {}
        }
        // A recording's length, on its picture as a player says it.
        if let Some(seconds) = face.look.length {
            paint_length(g, inner, seconds);
        }
        let name = |p: &str| p.rsplit('/').next().unwrap_or(p).to_owned();
        // (To an agent: what it is, and, where it can be, that it drags
        // out as its file.)
        let said = match dragged {
            Some((file, _)) => format!("Picture: {} (drag it out as the file)", name(file)),
            None => format!("Picture: {}", name(path)),
        };
        agent::record(g, agent::Node { role: "Image", name: Some(said.into()), bounds: frame, enabled: true, ..Default::default() });
        painted.image = dragged.map(|_| frame);
    }
    painted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_titles_keep_the_extension_in_banners_and_resized_history_cards() {
        use olo_kit::lint::{Lint, drawn};
        crate::tests::with_banners(|_| {
            let _program = Lint::new();
            let n = crate::Notifications::load(olo_kit::Proxy::new(|_| {}));
            let shared = std::sync::Arc::new(olo_sync::Mutex::new(n));
            let window = olo_kit::open_window(olo_kit::WindowOptions::new("Banner", crate::WIDTH, 280.), move |cx| crate::banners::Banners::new(shared, cx));
            let lost = drawn(&window, |cx| {
                let c = style::c(theme::palette().panel_text);
                let ink = Ink { text: c, soft: c, dim: c, link: c, balloon: c, balloon_edge: c, accent: None, paper: c };
                let mut lost = Vec::new();
                for name in ["Screen Recording 2026-11-30 19.47.22.mp4", "Screenshot of the December meeting.png", "Presentation\nrecording with captions.gif"] {
                    let look = NoteLook { file: Some(name.into()), image: Some(name.into()), ..Default::default() };
                    let face = Face { title: name, body: &[], look: &look, progress: None, picture: None, failed: false, lit: false };
                    // Include the banner's 152 pt line, a group with a
                    // close box and the widths between as History resizes.
                    for width in 136..=152 {
                        let room = Room { width: width as f32, title_rows: 2, body_rows: 1, title_reserve: 0., picture: 24., image_max: 120., fields_max: 4, image_start: false, well: false };
                        let laid = lay(cx, &face, &ink, &room);
                        let shown = &laid.title.text;
                        if !shown.ends_with(&name[name.rfind('.').unwrap()..]) || shown.matches('…').count() != 1 {
                            lost.push((width, shown.to_string()));
                        }
                    }
                }
                lost
            });
            window.close();
            assert!(lost.is_empty(), "A second cut hid the extension at {lost:?}");
        });
    }
}
