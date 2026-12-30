//! Text and grouping: BStringView (a line of text, or a paragraph) and
//! BBox (an etched frame with its label set into the top edge).

use olo_interface::{
    AnyElement, Bounds, ClickEvent, Element, FontWeight, Hsla, InteractiveElement as _, IntoElement, Painter, ParentElement, Pixels, SharedString, Styled as _, WindowCx, canvas, div, point, px,
};
use olo_kit_base::metrics as m;
use smallvec::SmallVec;

use crate::{agent, style, theme, widgets::banner::WARNING_AMBER};

/// BStringView: a line of plain text, its capitals centred in a control's
/// height (so it lines up with the controls beside it).
pub struct StringView {
    text: SharedString,
    dim: bool,
    bold: bool,
    mono: bool,
    color: Option<Hsla>,
    height: f32,
    rise: f32,
    wrap: bool,
    cut: bool,
    cut_words: bool,
    /// Cut as a file's name ([`StringView::name`]).
    name: bool,
    /// Cut, set against its right edge ([`StringView::right`]), or centred
    /// ([`StringView::centred`]).
    right: bool,
    centred: bool,
    size: f32,
    /// The size of the text it sits beside, whose baseline it's drawn on.
    beside: Option<f32>,
    /// On a paragraph's line this tall ([`StringView::line`]).
    line: Option<f32>,
    /// Not told to agents as a label of its own ([`StringView::unlabelled`]).
    unlabelled: bool,
    /// A paragraph of at most this many lines ([`StringView::lines`]).
    lines: Option<usize>,
    /// [`StringView::secret`].
    secret: bool,
}

impl StringView {
    pub fn new(text: impl Into<SharedString>) -> StringView {
        Self::from_text(crate::words::of(text))
    }

    /// Show private text without sending it to the translation audit,
    /// agent tree, tips or text cache. Translate static labels separately.
    pub fn private_lines(text: impl Into<SharedString>, lines: usize) -> StringView {
        Self::from_text(text.into()).lines(lines).secret()
    }

    fn from_text(text: SharedString) -> StringView {
        StringView {
            text,
            dim: false,
            bold: false,
            mono: false,
            color: None,
            height: m::CONTROL_HEIGHT,
            rise: 0.0,
            wrap: false,
            cut: false,
            cut_words: false,
            name: false,
            right: false,
            centred: false,
            size: style::PLAIN_SIZE,
            beside: None,
            line: None,
            unlabelled: false,
            lines: None,
            secret: false,
        }
    }

    /// On the baseline of a line of `size` points centred in the same
    /// height (the text beside it in its row, in another size: a table's
    /// small column names on its heading's line). Centred itself, smaller
    /// text sits higher than the larger beside it (a point at 13 against
    /// 11: the layout review's "near-level").
    pub fn beside(mut self, size: f32) -> Self {
        self.beside = Some(size);
        self
    }

    /// `points` tall, its words where a paragraph's line that tall has
    /// them (`style::paragraph_baseline`): a label beside a paragraph (a
    /// value that may wrap, set `points` lower than its row's top as the
    /// label is), on its first line at every scale. Centred, About Olo's
    /// labels stood a point below their values at 1× and 2× (level at
    /// 1.5×). [`LinkButton::line`](super::LinkButton::line) for a link. Smaller words than the
    /// paragraph's say its size too ([`Self::beside`]), and stand on its baseline.
    pub fn line(mut self, points: f32) -> Self {
        self.line = Some(points);
        self.height = points;
        self
    }

    /// In the small size (a table's column names, a scale's ends).
    pub fn small(mut self, on: bool) -> Self {
        self.size = if on { style::SMALL_SIZE } else { style::PLAIN_SIZE };
        self
    }

    /// At `points` (a full-screen view's title, `style::TITLE_SIZE`); a
    /// line of it is centred in a row of its own height
    /// (`style::line_row`) unless [`Self::height`] says another.
    pub fn size(mut self, points: f32) -> Self {
        self.size = points;
        self.height = self.height.max(style::line_row(points));
        self
    }

    /// A paragraph of at most `lines` lines ([`Self::wrap`] otherwise): past them its last
    /// line ends where a word does, with "…", and its whole is in a tip and is what agents
    /// read. Words that grow with what they say (all that a folder's settings bring, under
    /// an agent's name), which mustn't push the rest of a window away.
    pub fn lines(mut self, lines: usize) -> Self {
        self.wrap = true;
        self.lines = Some(lines.max(1));
        self
    }

    /// A paragraph: wrapped to the width it's given, as tall as it takes.
    pub fn wrap(mut self, on: bool) -> Self {
        self.wrap = on;
        self
    }

    /// One line as wide as it's given (not as its text), cut short with
    /// "…" when that's too narrow, its whole in a tip (and to agents): a
    /// path that changes as work goes on, which mustn't make its window
    /// taller or wider.
    pub fn cut(mut self, on: bool) -> Self {
        self.cut = on;
        self
    }

    /// [`Self::cut`] for a sentence (a reason, a status): cut where a
    /// word ends, never inside one, nor leaving a bracket open
    /// (`style::fit_words`).
    pub fn cut_words(mut self, on: bool) -> Self {
        self.cut = on;
        self.cut_words = on;
        self
    }

    /// [`Self::cut`] for a file's name: cut in its stem's middle with its
    /// extension whole ("the-release-notes-fo…agent.tar.gz",
    /// `style::label_fit_name`), never parting a letter from its marks, its
    /// whole in a tip (and to agents). What tells one file from the next is
    /// the end of its stem and its kind, which a cut at the end loses (BeOS:
    /// `BFont::TruncateString`, `B_TRUNCATE_MIDDLE`; Tracker's names).
    pub fn name(mut self, on: bool) -> Self {
        self.cut = on;
        self.name = on;
        self
    }

    /// [`Self::cut`], set against its right edge rather than its left: a
    /// status at the right end of a bar, which, cut short, still ends
    /// where an uncut one would (left-aligned, a cut one stopped short of
    /// the bar's margin).
    pub fn right(mut self, on: bool) -> Self {
        self.right = on;
        self
    }

    /// [`Self::cut`], centred in its width: a title alone in a well. (In
    /// a box that shrinks to what it holds, a cut one is given no width
    /// and says only "…": give it the box's.)
    pub fn centred(mut self, on: bool) -> Self {
        self.centred = on;
        self
    }

    /// The row it's centred in (a control's height unless said: a
    /// note's `LABEL_ROW`).
    pub fn height(mut self, h: f32) -> Self {
        self.height = h;
        self
    }

    /// Lift the first line into the margin above an alert's title.
    pub(super) fn raised(mut self, points: f32) -> Self {
        self.rise = points;
        self
    }

    /// Secondary text (status, hints), in the disabled text's colour.
    pub fn dim(mut self, on: bool) -> Self {
        self.dim = on;
        self
    }

    pub fn bold(mut self, on: bool) -> Self {
        self.bold = on;
        self
    }

    /// In the fixed-width font: what is typed or run as it stands (a
    /// command, a path, a key's fingerprint), told from the words about
    /// it. Give it `style::MONO_SIZE` beside plain text, or the size of
    /// the small text it is among.
    pub fn mono(mut self, on: bool) -> Self {
        self.mono = on;
        self
    }

    /// A colour of its own (from the palette: an error in `failure`).
    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }

    /// Not told to agents as a label of its own: what holds it says what it
    /// is (an inline error's words are its "Error"'s name: said twice, a
    /// query by name found both, Astra's review, 2026-11-29).
    pub fn unlabelled(mut self) -> Self {
        self.unlabelled = true;
        self
    }

    /// Words with a shown secret in them ([`Self::lines`]' alone): drawn as
    /// `style::label_secret_fit` draws a line, with nothing of them kept, in
    /// a tip or told to agents. What holds them says what may be read.
    pub fn secret(mut self) -> Self {
        self.secret = true;
        self.unlabelled = true;
        self
    }
}

impl StringView {
    /// How many lines its words take wrapped to `width` points, in its own size and font, as
    /// [`Self::lines`] draws them: for what keeps room for every one of them (a column that
    /// counts what is set in it), and for `lines` itself where none may be cut, in whatever
    /// language its words are.
    pub fn lines_at(&self, width: f32) -> usize {
        paragraph_rows(&self.text, self.size, &self.font(), width.max(1.0)).len().max(1)
    }

    /// The font it is drawn in.
    fn font(&self) -> olo_interface::Font {
        let weight = if self.bold { FontWeight::BOLD } else { FontWeight::NORMAL };
        if self.mono { style::mono_font(weight) } else { style::ui_font(weight) }
    }
}

impl IntoElement for StringView {
    fn into_element(self) -> Element {
        let rise = self.rise;
        let words = self.words();
        if rise == 0.0 { words } else { words.mt(px(-rise)) }
    }
}

impl StringView {
    fn words(self) -> Element {
        let weight = if self.bold { FontWeight::BOLD } else { FontWeight::NORMAL };
        let (mono, font) = (self.mono, self.font());
        if self.wrap
            && let Some(most) = self.lines
        {
            let align = if self.centred {
                style::Align::Center
            } else if self.right {
                style::Align::Right
            } else {
                style::Align::Left
            };
            return bounded_paragraph(self.text, most, self.size, font, (self.dim, self.color, self.bold, mono, align), !self.unlabelled, self.secret);
        }
        if self.wrap {
            let p = theme::palette();
            let ink = self.color.unwrap_or_else(|| if self.dim { style::secondary_text(&p) } else { style::c(p.panel_text) });
            let mut d = div().w_full().line_height(olo_interface::relative(style::LINE_HEIGHT)).font_weight(weight).text_color(ink);
            // (The window's own size unless small: nothing else changes.)
            if self.size != style::PLAIN_SIZE {
                d = d.text_size(px(self.size));
            }
            if mono {
                d = d.font_family(style::MONO_FONT);
            }
            // (With what Find looks for in it, the same words, marked.)
            let words = match crate::found::now().filter(|f| !f.ranges(&self.text).is_empty()) {
                Some(found) => {
                    let run = olo_interface::TextRun { len: self.text.len(), font, color: ink, background_color: None, underline: None, strikethrough: None, size: None };
                    let runs = found.behind(&self.text, vec![run]);
                    olo_interface::styled_text(self.text, runs)
                }
                None => self.text.into_element(),
            };
            // (Its text node is what says it: told so there.)
            return d.child(if self.unlabelled { words.unlabelled() } else { words });
        }
        let size = self.size;
        let said = !self.unlabelled;
        let found = crate::found::now();
        if self.cut {
            let (text, dim, color, beside, words, name, right, centred, line) = (self.text, self.dim, self.color, self.beside, self.cut_words, self.name, self.right, self.centred, self.line);
            let key = style::key((&text, dim, style::ink_key(color), size.to_bits(), self.bold, mono, beside.map(f32::to_bits), words, (name, right, centred, line.map(f32::to_bits), &found)));
            return canvas(move |g, b| {
                let p = theme::palette();
                let ink = color.unwrap_or_else(|| if dim { style::secondary_text(&p) } else { style::c(p.panel_text) });
                let (x, align) = if centred {
                    (b.center().x, style::Align::Center)
                } else if right {
                    (b.right(), style::Align::Right)
                } else {
                    (b.left(), style::Align::Left)
                };
                // (On the line of what it's beside, cut or not: a cut
                // status beside a title sat half a point off it.)
                // (Beside one, at a word too: Olo Agent Armada's facts on its head's one
                // line read "session ne…".)
                // (On a paragraph's line, or on the line of what it is beside, or centred.)
                let baseline = match (line, beside) {
                    (Some(h), of) => Some(style::paragraph_baseline(g, b.top(), h, of.unwrap_or(size), font.clone())),
                    (None, Some(of)) => Some(style::baseline_at(g, b.center().y, of)),
                    (None, None) => None,
                };
                let centre = baseline.map_or(b.center().y, |at| at - px(size * style::CAP_HEIGHT / 2.0));
                let r = crate::found::marking(found.clone(), || {
                    if name {
                        style::label_fit_name(g, x, centre, align, text.clone(), size, font.clone(), ink, b.size.width)
                    } else if words {
                        style::label_fit_words(g, x, centre, align, text.clone(), size, font.clone(), ink, b.size.width)
                    } else {
                        style::label_fit(g, x, centre, align, text.clone(), size, font.clone(), ink, b.size.width)
                    }
                });
                if said {
                    g.agent(agent::Node::label(text.clone(), r));
                }
            })
            .paint_key(key)
            .w_full()
            .min_w_0()
            .h(px(self.height));
        }
        let whole = style::text_width(self.text.clone(), size, font.clone());
        let w = style::rounded_label_width(f32::from(whole));
        let (text, dim, color, height, beside, line) = (self.text, self.dim, self.color, self.height, self.beside, self.line);
        let key = style::key((&text, dim, style::ink_key(color), size.to_bits(), self.bold, mono, beside.map(f32::to_bits), line.map(f32::to_bits), &found));
        canvas(move |g, b| {
            let p = theme::palette();
            let ink = color.unwrap_or_else(|| if dim { style::secondary_text(&p) } else { style::c(p.panel_text) });
            // (Its words inside its box at every scale: `style::left_in`.)
            let x = style::left_in(g, b.left(), b.right(), whole);
            let r = crate::found::marking(found.clone(), || match (line, beside) {
                (Some(h), of) => style::label_on_baseline(g, x, style::paragraph_baseline(g, b.top(), h, of.unwrap_or(size), font.clone()), style::Align::Left, text.clone(), size, font.clone(), ink),
                (None, Some(of)) => style::label_on_baseline(g, x, style::baseline_at(g, b.center().y, of), style::Align::Left, text.clone(), size, font.clone(), ink),
                (None, None) => style::label(g, x, b.center().y, style::Align::Left, text.clone(), size, font.clone(), ink),
            });
            if said {
                g.agent(agent::Node::label(text.clone(), r));
            }
        })
        .paint_key(key)
        .w(px(w))
        .h(px(height))
        .flex_shrink_0()
    }
}

/// Where `text` breaks into lines `width` wide at `size`: each line's bytes.
pub(crate) fn paragraph_rows(text: &str, size: f32, font: &olo_interface::Font, width: f32) -> Vec<std::ops::Range<usize>> {
    let mut wrapper = olo_interface::text_system().line_wrapper(font.clone(), px(size));
    let mut rows = Vec::new();
    let mut start = 0;
    for b in wrapper.wrap_line(&[olo_interface::LineFragment::text(text)], px(width.max(1.0))) {
        rows.push(start..b.ix);
        start = b.ix;
    }
    rows.push(start..text.len());
    rows
}

/// Draw up to `most` lines. Agents can read the full label when `said`
/// is set. A secret stays out of the text cache, tips and agent tree.
fn bounded_paragraph(text: SharedString, most: usize, size: f32, font: olo_interface::Font, look: (bool, Option<Hsla>, bool, bool, style::Align), said: bool, secret: bool) -> Element {
    let (dim, color, bold, mono, align) = look;
    let line_h = size * style::LINE_HEIGHT;
    let found = crate::found::now();
    let key = style::key((&text, dim, style::ink_key(color), size.to_bits(), bold, mono, most, align as u8, said, secret, &found));
    let (measured, measured_font) = (text.clone(), font.clone());
    canvas(move |g, b| {
        let p = theme::palette();
        let ink = color.unwrap_or_else(|| if dim { style::secondary_text(&p) } else { style::c(p.panel_text) });
        let rows = paragraph_rows(&text, size, &font, f32::from(b.size.width));
        let shown = rows.len().min(most);
        let x = match align {
            style::Align::Left => b.left(),
            style::Align::Right => b.right(),
            style::Align::Center => b.center().x,
        };
        let mut at: Option<Bounds<Pixels>> = None;
        for (i, row) in rows.iter().take(shown).enumerate() {
            let baseline = style::paragraph_baseline(g, b.top() + px(i as f32 * line_h), line_h, size, font.clone());
            if secret {
                let cut = i + 1 == shown && rows.len() > most;
                let (piece, room) = if cut { (&text[row.start..], b.size.width) } else { (&text[row.clone()], Pixels::MAX) };
                style::label_secret_fit(g, x, baseline - px(size * style::CAP_HEIGHT / 2.0), align, piece.trim().to_owned(), size, font.clone(), ink, room);
                continue;
            }
            // (Its last line, where more follow: the rest, cut where a word ends.)
            let piece: SharedString = if i + 1 == shown && rows.len() > most {
                style::fit_words(g, SharedString::from(text[row.start..].trim().to_owned()), size, &font, b.size.width)
            } else {
                SharedString::from(text[row.clone()].trim().to_owned())
            };
            let r = crate::found::marking(found.clone(), || style::label_on_baseline(g, x, baseline, align, piece, size, font.clone(), ink));
            at = Some(at.map_or(r, |a| a.union(&r)));
        }
        if said && let Some(at) = at {
            g.agent(agent::Node::label(text.clone(), at));
            if rows.len() > most {
                g.note_cut(text.clone(), at);
            }
        }
    })
    .paint_key(key)
    .w_full()
    .min_w_0()
    .measured(move |known, available, _| {
        let width = known.width.map(f32::from).unwrap_or_else(|| match available.width {
            olo_interface::AvailableSpace::Definite(w) => f32::from(w),
            // (Measuring it would keep it laid out: it is as wide as it is given.)
            _ if secret => 0.0,
            olo_interface::AvailableSpace::MinContent => measured.split_whitespace().map(|w| f32::from(style::text_width(w.to_owned(), size, measured_font.clone()))).fold(0.0, f32::max).ceil(),
            olo_interface::AvailableSpace::MaxContent => f32::from(style::text_width(measured.clone(), size, measured_font.clone())).ceil(),
        });
        let rows = paragraph_rows(&measured, size, &measured_font, width).len().clamp(1, most);
        olo_interface::size(px(width), px((rows as f32 * line_h).ceil()))
    })
}

/// A bold section heading, as in preference panels.
pub fn heading(text: impl Into<SharedString>) -> StringView {
    StringView::new(text).bold(true).height(m::LABEL_ROW)
}

/// The room between an inline error's mark and its words.
const ERROR_GAP: f32 = 5.0;
/// An inline error's mark's room across.
const ERROR_MARK: f32 = 12.0;

/// What's wrong with what was just typed or chosen, said where it was:
/// the error's mark ([`error_mark`]: a disc in the error's red with a
/// white "!", the red the field it's about is ringed in; an amber
/// triangle beside red words and a red ring said two things at once:
/// Opus's look, 2026-11-29; Olo's isometric icon, with its depth and
/// shadow, was a smudge at 1×, its "!" barely there: Opus's and Neon's
/// looks, 2026-11-28), on the first line's baseline, then the words in
/// the error ink, wrapping
/// under themselves where they're long. One look for every app's inline error
/// (Find's, Viewer's and DeskCalc's each said theirs their own way:
/// "Define one inline error style: text in the error colour … after a
/// 12pt version of Olo's warning triangle. Clear it as soon as the input
/// changes", Opus 5.5's look at the QA fixes, 2026-11-28): the app shows
/// it while it's so, and takes it away as what it's about changes.
/// Agents read the whole row, mark and words, as one "Error" with the
/// words as its name.
pub fn inline_error(text: impl Into<SharedString>) -> Element {
    error_row(text, true)
}

/// Draw the same error when its owner omits the whole control from the agent tree.
pub fn inline_error_unlabelled(text: impl Into<SharedString>) -> Element {
    error_row(text, false)
}

fn error_row(text: impl Into<SharedString>, labelled: bool) -> Element {
    let text: SharedString = crate::words::of(text);
    let line = style::PLAIN_SIZE * style::LINE_HEIGHT;
    let mark = canvas(move |g, b| {
        let baseline = style::paragraph_baseline(g, b.top(), line, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL));
        error_mark(g, b.left(), baseline);
    })
    .paint_key(style::key("inline-error-mark"))
    .w(px(ERROR_MARK))
    .h(px(line))
    .flex_shrink_0();
    let p = theme::palette();
    let row = div().flex().flex_row().items_start().gap(px(ERROR_GAP));
    let row = if labelled { row.agent("Error", text.clone()) } else { row };
    row.child(mark).child(div().flex_1().min_w_0().child(StringView::new(text).color(style::c(olo_theme::readable(p.failure, p.panel_background, 4.5))).wrap(true).unlabelled())).into_element()
}

/// A warning in place, built as [`inline_error`] is: the amber triangle
/// ([`warning_mark`]) on the first line's baseline, then the words in the
/// panel's own ink, wrapping under themselves. For what a choice will
/// cost, said while it can still be changed (a Save panel's format that
/// loses some of the document). Agents read the row as one "Warning"
/// with the words as its name.
pub fn inline_warning(text: impl Into<SharedString>) -> Element {
    let text: SharedString = crate::words::of(text);
    let said = text.clone();
    let line = style::PLAIN_SIZE * style::LINE_HEIGHT;
    let mark = canvas(move |g, b| {
        let baseline = style::paragraph_baseline(g, b.top(), line, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL));
        warning_mark(g, b.left(), baseline);
    })
    .paint_key(style::key("inline-warning-mark"))
    .w(px(ERROR_MARK))
    .h(px(line))
    .flex_shrink_0();
    div().flex().flex_row().items_start().gap(px(ERROR_GAP)).agent("Warning", said).child(mark).child(div().flex_1().min_w_0().child(StringView::new(text).wrap(true).unlabelled())).into_element()
}

/// An error's mark for beside text: a disc in the error's red (as a
/// field with an error is ringed: `TextControl::error`), a white "!" on
/// it, [`ERROR_MARK`] across at most, its foot on `baseline` and its top a
/// point and a half over the capitals, on whole device pixels at any
/// scale (`inline_error`).
pub fn error_mark(g: &mut Painter, left: Pixels, baseline: Pixels) {
    let s = g.scale_factor();
    let p = theme::palette();
    let red = olo_theme::readable(p.failure, p.panel_background, 3.0);
    // (An even number of pixels across, so the "!" is in its middle.)
    let d = (((style::PLAIN_SIZE * style::CAP_HEIGHT + 1.5) * s / 2.0).round() * 2.0).min((ERROR_MARK * s).floor());
    let x0 = (f32::from(left) * s).round() + ((ERROR_MARK * s).round() - d / 2.0 * 2.0).max(0.0).div_euclid(2.0).floor();
    let y1 = (f32::from(baseline) * s).round();
    let y0 = y1 - d;
    let at = |x: f32, y: f32| point(px(x / s), px(y / s));
    let disc = Bounds::from_corners(at(x0, y0), at(x0 + d, y1));
    g.paint_quad(olo_interface::fill(disc, style::c(red)).corner_radii(px(d / 2.0 / s)));
    // The "!": a stem and a dot, as wide as a stroke of the text beside.
    let stem = ((1.5 * s).round().max(1.0) / 2.0).ceil() * 2.0;
    let sx = x0 + (d - stem) / 2.0;
    let (top, bottom, dot) = ((y0 + d * 0.22).round(), (y0 + d * 0.6).round(), (y0 + d * 0.7).round());
    let ink = style::ink_on(red);
    style::fill_rect(g, Bounds::from_corners(at(sx, top), at(sx + stem, bottom)), ink);
    style::fill_rect(g, Bounds::from_corners(at(sx, dot), at(sx + stem, dot + stem)), ink);
}

/// The "!" on the warning's amber ([`WARNING_AMBER`]), dark in both looks.
const WARNING_INK: [u8; 4] = [0x1F, 0x1A, 0x10, 0xFF];

/// A flat warning triangle for beside text: [`ERROR_MARK`] across, its
/// base on `baseline` and its top a point and a half over the capitals,
/// amber with a dark "!", every edge and stroke on whole device pixels at
/// any scale (`inline_error`).
pub fn warning_mark(g: &mut Painter, left: Pixels, baseline: Pixels) {
    let s = g.scale_factor();
    let w = (ERROR_MARK * s).round();
    let h = ((style::PLAIN_SIZE * style::CAP_HEIGHT + 1.5) * s).round();
    let x0 = (f32::from(left) * s).round();
    let y1 = (f32::from(baseline) * s).round();
    let (y0, mid) = (y1 - h, x0 + w / 2.0);
    let at = |x: f32, y: f32| point(px(x / s), px(y / s));
    let mut path = olo_interface::PathBuilder::fill();
    path.add_polygon(&[at(mid, y0), at(x0 + w, y1), at(x0, y1)], true);
    if let Ok(path) = path.build() {
        g.paint_path(path, style::c(WARNING_AMBER));
    }
    // The "!": a stem and a dot, as wide as a stroke of the text beside.
    let stem = (1.5 * s).round().max(1.0);
    let sx = (mid - stem / 2.0).round();
    let (top, bottom, dot) = ((y0 + h * 0.36).round(), (y0 + h * 0.7).round(), (y0 + h * 0.8).round());
    let ink = style::c(WARNING_INK);
    style::fill_rect(g, Bounds::from_corners(at(sx, top), at(sx + stem, bottom)), ink);
    style::fill_rect(g, Bounds::from_corners(at(sx, dot), at(sx + stem, (dot + stem).min(y1 - 1.0))), ink);
}

/// A caution under a choice: a 12-point amber triangle with a "!", for
/// the check box column ([`m::MARK_SIZE`] wide), centred on the first
/// line of a note in the small size beside it, so the warning's colour
/// is on the mark and the words stay calm (Preferences ▸ Rex's "Give your
/// SSH keys only to a host you trust…", and Olo Agent Armada's under Edit
/// Host's SSH keys). Agents read the words beside it.
pub fn caution_mark() -> Element {
    let h = style::line_row(style::SMALL_SIZE);
    canvas(move |g, b| {
        let p = theme::palette();
        let fill_ink = style::c(olo_theme::readable(p.warning, p.panel_background, 3.0));
        let ex_ink = if p.mode == olo_theme::ThemeMode::Dark { style::c(p.document_background) } else { olo_interface::white() };
        let base = style::baseline_at(g, b.center().y, style::SMALL_SIZE);
        let cy = base - px(style::SMALL_SIZE * style::CAP_HEIGHT / 2.0) + px(1.0);
        let cx = b.left() + px(m::MARK_SIZE / 2.0);
        let mut tri = olo_interface::PathBuilder::fill();
        tri.move_to(point(cx, cy - px(5.2)));
        tri.line_to(point(cx + px(5.6), cy + px(4.6)));
        tri.line_to(point(cx - px(5.6), cy + px(4.6)));
        tri.close();
        if let Ok(path) = tri.build() {
            g.paint_path(path, fill_ink);
        }
        let s = g.scale_factor();
        let sw = px((style::line_pixels(s) * 1.35) / s);
        let mut bang = olo_interface::PathBuilder::stroke(sw);
        bang.move_to(point(cx, cy - px(2.0)));
        bang.line_to(point(cx, cy + px(1.2)));
        if let Ok(path) = bang.build() {
            g.paint_path(path, ex_ink);
        }
        let dot = style::snap_centred(g, point(cx, cy + px(2.9)), 1.4, 1.4);
        style::fill_rect(g, dot, ex_ink);
    })
    .paint_key(style::key("caution-mark"))
    .w(px(m::MARK_SIZE))
    .h(px(h))
    .flex_shrink_0()
    .into_element()
}

/// A short tag in a pill, saying what kind a thing is (Olo Doctor's
/// Critical, Problem, Recommended, Suggestion): bold, in the detail
/// size, black or white on its colour (`fill`, from the palette's hues),
/// else quiet (grey: what's set aside). As wide as its word, centred in
/// a row `LABEL_ROW` tall, or on the capitals of the first line of a
/// paragraph beside it ([`Self::beside_paragraph`]: a title that may
/// wrap). Agents read it as a label.
pub struct Tag {
    text: SharedString,
    fill: Option<olo_theme::Rgba>,
    height: f32,
    /// Where its middle is, from its top.
    middle: f32,
}

impl Tag {
    pub fn new(text: impl Into<SharedString>) -> Tag {
        Tag { text: crate::words::of(text), fill: None, height: m::LABEL_ROW, middle: m::LABEL_ROW / 2.0 }
    }

    /// Level with the first line of a wrapped paragraph of `size` text
    /// beside it, tops aligned (`items_start`): centred on its capitals
    /// ([`style::paragraph_caps_middle`]), not in its line's height,
    /// half a point lower at 12 points.
    pub fn beside_paragraph(mut self, size: f32) -> Self {
        self.height = style::line_row(size);
        self.middle = style::paragraph_caps_middle(size);
        self
    }

    /// Its colour (else quiet).
    pub fn fill(mut self, rgba: olo_theme::Rgba) -> Self {
        self.fill = Some(rgba);
        self
    }

    /// The row it's centred in.
    pub fn height(mut self, h: f32) -> Self {
        self.height = h;
        self.middle = h / 2.0;
        self
    }
}

impl IntoElement for Tag {
    fn into_element(self) -> Element {
        let font = style::ui_font(FontWeight::BOLD);
        let w = style::tag_width(&self.text, style::DETAIL_SIZE, &font);
        let (text, fill, middle) = (self.text, self.fill, self.middle);
        let key = style::key((&text, fill, middle.to_bits()));
        canvas(move |g, b| {
            let p = theme::palette();
            let (paint, ink) = match fill {
                Some(f) => (f, p.ink_on(f)),
                None => (olo_theme::mix(p.document_background, p.document_text, 0.13), olo_theme::mix(p.document_background, p.document_text, 0.62)),
            };
            let ink = olo_theme::readable(ink, paint, 4.5);
            let r = style::tag(g, b.left(), b.top() + px(middle), &text, style::DETAIL_SIZE, font.clone(), style::c(paint), style::c(ink));
            g.agent(agent::Node::label(text.clone(), r));
        })
        .paint_key(key)
        .w(px(w))
        .h(px(self.height))
        .flex_shrink_0()
    }
}

/// A groove across the width it's given: a dark line over a light one,
/// in a row six points tall.
pub struct Separator;

/// A [`Separator`].
pub fn separator() -> Separator {
    Separator
}

impl IntoElement for Separator {
    fn into_element(self) -> Element {
        canvas(|g, b| {
            crate::review::separator(g, b);
            let p = theme::palette();
            let y = style::snap_coord(g, b.center().y);
            style::hline_above(g, b.left(), b.right(), y, style::shade(&p, p.panel_background, 1.2));
            style::hline(g, b.left(), b.right(), y, style::c(p.shine));
        })
        .paint_key(1)
        .w_full()
        .h(px(6.0))
        .flex_shrink_0()
    }
}

/// BBox: what it holds in an etched frame, its label (bold) set into the
/// frame's top line. Its rows are `metrics::STACK` apart.
pub struct BBox {
    label: Option<SharedString>,
    width: Option<f32>,
    action: Option<(SharedString, OnAction)>,
    grow: bool,
    children: SmallVec<[AnyElement; 4]>,
    /// Its label is a disclosure latch's (`folds`): its id, whether it's
    /// open, and what hears it turned.
    fold: Option<(SharedString, bool, OnFold)>,
    /// What gives its latch the keyboard ([`BBox::latch_focus`]).
    latch_focus: Option<olo_interface::FocusHandle>,
    /// A dot after its label (`marked`): what it says, and its ink.
    mark: Option<(SharedString, olo_theme::Rgba)>,
    /// How its label is set ([`BBox::lead`], [`BBox::quiet`]).
    look: BoxLook,
    /// What stands before its label ([`BBox::chip`], [`BBox::checked`]).
    before: BeforeLabel,
    /// Tighter inside ([`BBox::compact`]).
    compact: bool,
    /// Folded to one line ([`BBox::line`]): what stands at its right end, and how wide.
    line: Option<Option<(AnyElement, f32)>>,
}

/// How a box's label is set.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
enum BoxLook {
    /// Bold, in the plain size.
    #[default]
    Standard,
    /// Bold, larger, its row taller ([`BBox::lead`]).
    Lead,
    /// Regular, in the secondary ink ([`BBox::quiet`]).
    Quiet,
}

impl BoxLook {
    /// Its label's size and weight, and its row's height.
    fn set(self) -> (f32, FontWeight, f32) {
        match self {
            BoxLook::Standard => (style::PLAIN_SIZE, FontWeight::BOLD, m::LABEL_ROW),
            BoxLook::Lead => (LEAD_SIZE, FontWeight::BOLD, LEAD_ROW),
            BoxLook::Quiet => (style::PLAIN_SIZE, FontWeight::NORMAL, m::LABEL_ROW),
        }
    }

    fn ink(self, p: &olo_theme::Palette) -> Hsla {
        if self == BoxLook::Quiet { style::secondary_text(p) } else { style::c(p.panel_text) }
    }
}

/// A lead box's label and its row ([`BBox::lead`]).
const LEAD_SIZE: f32 = 15.0;
const LEAD_ROW: f32 = 20.0;

/// A box's chip ([`BBox::chip`]).
const BOX_CHIP: f32 = 10.0;

/// The room a box's check takes before its label, its gap in it ([`BBox::checked`]).
const BOX_CHECK: f32 = 12.0;

/// What stands before a box's label, in its gap of the top line: a chip's colour and its
/// name, then a check and what it says.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
struct BeforeLabel {
    chip: Option<(olo_theme::Rgba, SharedString)>,
    check: Option<SharedString>,
}

impl BeforeLabel {
    fn width(&self) -> f32 {
        self.chip.as_ref().map_or(0.0, |_| BOX_CHIP + m::MARK_GAP) + self.check.as_ref().map_or(0.0, |_| BOX_CHECK)
    }

    /// Drawn from `x`, centred on `y`.
    fn paint(&self, g: &mut Painter, x: Pixels, y: Pixels, p: &olo_theme::Palette) {
        let mut x = x;
        if let Some((colour, name)) = &self.chip {
            let r = style::snap_centred(g, point(x + px(BOX_CHIP / 2.0), y), BOX_CHIP, BOX_CHIP);
            style::paint_swatch(g, r, style::c(*colour), p);
            g.agent(agent::Node::label(name.clone(), r));
            x += px(BOX_CHIP + m::MARK_GAP);
        }
        if let Some(said) = &self.check {
            let r = Bounds::centered_at(point(x + px(4.0), y), olo_interface::size(px(8.0), px(6.5)));
            style::check_mark(g, r, style::secondary_text(p));
            g.agent(agent::Node { role: "Status", name: Some(said.clone()), bounds: r, enabled: true, ..Default::default() });
        }
    }
}

/// A compact box's insets over and under what it holds, and between its rows ([`BBox::compact`]).
const COMPACT_INSET: f32 = 10.0;

/// What hears a box's latch turned ([`BBox::folds`]).
type OnFold = std::rc::Rc<dyn Fn(&bool, &mut WindowCx)>;

/// The room a box's latch takes before its label ([`BBox::folds`]).
const BOX_LATCH: f32 = 12.0;

/// How far across a box's mark is ([`BBox::marked`]): as a list's new
/// item's.
const BOX_MARK: f32 = 6.0;

impl BBox {
    pub fn new(label: impl Into<SharedString>) -> BBox {
        BBox { label: Some(crate::words::of(label)), ..BBox::plain() }
    }

    /// Without a label.
    pub fn plain() -> BBox {
        BBox {
            label: None,
            width: None,
            action: None,
            grow: false,
            children: SmallVec::new(),
            fold: None,
            latch_focus: None,
            mark: None,
            look: BoxLook::Standard,
            before: BeforeLabel::default(),
            compact: false,
            line: None,
        }
    }

    /// Its label 15 points and bold, in a row 20 points tall: the box that leads what is
    /// around it (Agent Armada's pin set `--emphasis strong`). Folded to a line
    /// ([`Self::line`]) its label is as any other's, so a column of lines is evenly spaced.
    pub fn lead(mut self) -> Self {
        self.look = BoxLook::Lead;
        self
    }

    /// Its label regular, in the secondary ink: a box that steps back (a pin set
    /// `--emphasis quiet`).
    pub fn quiet(mut self) -> Self {
        self.look = BoxLook::Quiet;
        self
    }

    /// A swatch chip of `colour`, 10 points square, before its label (after a latch),
    /// as a project's chip in its pop-up: what the box belongs to, never a state (a pin's
    /// hue). Agents read it as a label named `name`.
    pub fn chip(mut self, colour: olo_theme::Rgba, name: impl Into<SharedString>) -> Self {
        self.before.chip = Some((colour, name.into()));
        self
    }

    /// A check in the secondary ink before its label (after a chip): what it holds is
    /// finished with (a pin resolved). Agents read it as a "Status" named `said`.
    pub fn checked(mut self, said: impl Into<SharedString>) -> Self {
        self.before.check = Some(said.into());
        self
    }

    /// Tighter inside: 10 points over and under what it holds, and its rows
    /// `metrics::TIGHT` apart (a pin set `--density compact`, its text a size smaller).
    pub fn compact(mut self, on: bool) -> Self {
        self.compact = on;
        self
    }

    /// Folded to one line, its label's row: its latch and label, its mark, then its top
    /// line alone, one etched rule, running to `trailing` at its right end (a few quiet
    /// words: a folded pin's comments or its age), which is `width` wide. What it holds
    /// isn't drawn. With [`Self::folds`], its latch opens it again.
    pub fn line(mut self, trailing: Option<(AnyElement, f32)>) -> Self {
        self.line = Some(trailing);
        self
    }

    /// Its label opens and closes it: a disclosure latch before it, in
    /// the gap of the top line, which a click (Space, with the keyboard
    /// on it) turns, `on_toggle` hearing whether it's open now. Whoever
    /// shows the box keeps whether it is, and gives it what it holds
    /// closed (a line saying what's in it, or nothing): the box draws
    /// what it's given. `id` stays while the label changes. (Agent
    /// Armada's pins: one closed is its title and a line.)
    pub fn folds(mut self, id: impl Into<SharedString>, open: bool, on_toggle: impl Fn(&bool, &mut WindowCx) + 'static) -> Self {
        self.fold = Some((id.into(), open, std::rc::Rc::new(on_toggle)));
        self
    }

    /// The handle that gives its latch the keyboard ([`Self::folds`]; a link followed to a
    /// pin).
    pub fn latch_focus(mut self, handle: &olo_interface::FocusHandle) -> Self {
        self.latch_focus = Some(handle.clone());
        self
    }

    /// A dot after its label, in the gap of the top line, of `ink`: what
    /// it holds is news to the person ("New since you last looked",
    /// "Changed since you last looked": Agent Armada's pins, in the slate
    /// of what is new, as a list's new item). Agents read it as a "Status" node named `said`.
    /// None where its label is.
    pub fn marked(mut self, said: impl Into<SharedString>, ink: olo_theme::Rgba) -> Self {
        self.mark = Some((said.into(), ink));
        self
    }

    /// A `LinkButton` at the right end of its top line, for what's in it
    /// (Preferences' Reset: this box's settings back to their defaults).
    pub fn action(mut self, label: impl Into<SharedString>, on_click: impl Fn(&ClickEvent, &mut WindowCx) + 'static) -> Self {
        self.action = Some((crate::words::of(label), std::rc::Rc::new(on_click)));
        self
    }

    /// What it holds is `w` wide (the frame, its insets wider).
    pub fn content_width(mut self, w: f32) -> Self {
        self.width = Some(w);
        self
    }

    /// It takes the height its column has spare (a window's designed
    /// height less the rest), and may be shorter than what it holds
    /// needs: for a box with a list in it (a `flex_1().min_h_0()` scroll
    /// view), which shows as much as that room allows and scrolls the
    /// rest ("Windows fit what they show": the list, nothing else).
    pub fn grow(mut self) -> Self {
        self.grow = true;
        self
    }
}

impl ParentElement for BBox {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl IntoElement for BBox {
    fn into_element(self) -> Element {
        let titled = self.label.is_some() || self.action.is_some();
        let look = if self.line.is_some() && self.look == BoxLook::Lead { BoxLook::Standard } else { self.look };
        let (label_size, label_weight, label_row) = look.set();
        let label_h = if titled { label_row } else { 0.0 };
        let pad = m::BOX_INSET;
        let (pad_y, rows) = if self.compact { (COMPACT_INSET, m::TIGHT) } else { (pad, m::STACK) };
        // (Under its label as far as its rows are from each other.)
        let content_top = if titled { label_h + rows } else { pad_y };
        // (A latch before a label that folds the box: the gap in the
        // top line is for both, and the latch draws the label.)
        let latch_w = if self.fold.is_some() { BOX_LATCH + m::MARK_GAP } else { 0.0 };
        // (A chip and a check before the label, after the latch: in the same gap.)
        let before = if self.label.is_some() { self.before.clone() } else { BeforeLabel::default() };
        let before_w = before.width();
        let found = crate::found::now();
        let lined = self.line.is_some();
        let trailing_w = self.line.as_ref().and_then(|t| t.as_ref().map(|(_, w)| *w));
        // (A mark after the label, in the same gap of the top line.)
        let mark = self.mark.clone().filter(|_| self.label.is_some());
        let mark_w = if mark.is_some() { m::MARK_GAP + BOX_MARK } else { 0.0 };
        let action_w = self.action.as_ref().map(|(l, _)| super::link_button_width(l));
        // (What the action takes of the top line: it, the gap round it, and a gap's worth of
        // line between it and the label's.)
        let action_room = action_w.map_or(0.0, |w| w + 8.0 + m::MARK_GAP);
        let label = self.label.clone().filter(|_| self.fold.is_none());
        let latched = self.label.clone().filter(|_| self.fold.is_some());
        let group = self.label.clone();
        let key = style::key((&self.label, self.fold.is_some(), action_w.map(f32::to_bits), &mark, look, &before, self.compact, lined, trailing_w.map(f32::to_bits), &found));
        let (before_drawn, found_drawn) = (before.clone(), found.clone());
        let frame = canvas(move |g, b| {
            let p = theme::palette();
            // The frame's top line runs through the middle of the
            // label's row.
            let top = px((label_h / 2.0).floor());
            let frame = Bounds::from_corners(point(b.left(), b.top() + top), b.bottom_right());
            let ink = look.ink(&p);
            let font = style::ui_font(label_weight);
            // (Folded to a line: the label, its mark, and one etched rule from them to what
            // stands at the right end. Nothing round it.)
            if lined {
                let room = px((f32::from(b.size.width) - 2.0 * pad - latch_w - before_w - mark_w - trailing_w.map_or(0.0, |w| w + 8.0)).max(0.0));
                let words_w = match &label {
                    Some(l) => {
                        before_drawn.paint(g, b.left() + px(pad), b.top() + px(label_h / 2.0), &p);
                        let words = crate::found::marking(found_drawn.clone(), || {
                            style::label_fit(g, b.left() + px(pad + before_w), b.top() + px(label_h / 2.0), style::Align::Left, l.clone(), label_size, font.clone(), ink, room)
                        });
                        f32::from(words.size.width).ceil() + before_w
                    }
                    None => f32::from(style::text_width(style::fit(g, latched.clone().unwrap_or_default(), label_size, &font, room), label_size, font.clone())).ceil() + latch_w + before_w,
                };
                let y = b.top() + top;
                let from = b.left() + px(pad + words_w + mark_w + 4.0);
                let to = b.right() - px(pad + trailing_w.map_or(-4.0, |w| w + 4.0));
                if to > from {
                    let dark = style::shade(&p, p.panel_background, 1.22);
                    let y = style::snap_coord(g, y);
                    style::hline(g, from, to, y, dark);
                    style::hline(g, from, to, y + style::hairline(g), style::c(p.shine));
                }
                if let Some((said, dot)) = &mark {
                    let centre = point(b.left() + px(pad + words_w + m::MARK_GAP + BOX_MARK / 2.0), b.top() + px(label_h / 2.0));
                    style::dot(g, centre, BOX_MARK, style::c(*dot));
                    let r = Bounds::centered_at(centre, olo_interface::size(px(BOX_MARK), px(BOX_MARK)));
                    g.agent(crate::agent::Node { role: "Status", name: Some(said.clone()), bounds: r, enabled: true, ..Default::default() });
                }
                if let Some(l) = &group {
                    g.agent(crate::agent::Node { role: "Group", name: Some(l.clone()), bounds: b, enabled: true, ..Default::default() });
                }
                return;
            }
            // (What's in it must fit inside the frame's inset: on the
            // device pixels layout puts its children on, which it
            // rounds to; unrounded, a child flush with the inset read
            // as a point past it at 1.25× and 1.75×. The inset, 14
            // points, is a half pixel there, and layout puts a child
            // either side of one: the box gets the outer side. Rounded
            // as it came, 605.2 × 1.25 = 756.49994 went in, and
            // DiskBackup's Key button read as 1.6 points out.)
            let s = g.scale_factor();
            let out = |v: Pixels, outward: f32| px((f32::from(v) * s + outward * 0.01).round() / s);
            crate::review::holding_box(g, Bounds::from_corners(point(out(frame.left() + px(pad), -1.0), frame.top()), point(out(frame.right() - px(pad), 1.0), out(frame.bottom() - px(pad_y), 1.0))));
            // (Its words cut with "…", whole in a tip and in its group's name, where the top
            // line hasn't room for them beside its latch, its mark and its action: a label
            // never runs past its box into what is beside it. The latch cuts its own to the
            // same room: the line its control is given, below.)
            let room = px((f32::from(b.size.width) - 2.0 * pad - latch_w - before_w - mark_w - action_room).max(0.0));
            let words_w = match (&label, &latched) {
                (Some(l), _) => {
                    before_drawn.paint(g, b.left() + px(pad), b.top() + px(label_h / 2.0), &p);
                    let words = crate::found::marking(found_drawn.clone(), || {
                        style::label_fit(g, b.left() + px(pad + before_w), b.top() + px(label_h / 2.0), style::Align::Left, l.clone(), label_size, font.clone(), ink, room)
                    });
                    Some(f32::from(words.size.width).ceil() + before_w)
                }
                (None, Some(l)) => Some(f32::from(style::text_width(style::fit(g, l.clone(), label_size, &font, room), label_size, font)).ceil() + latch_w + before_w),
                (None, None) => None,
            };
            // (Gaps in the top line for the label and the action, as
            // far from them as from the frame's inset.)
            let gaps =
                [words_w.map(|w| (frame.left() + px(pad - 4.0), frame.left() + px(pad + w + mark_w + 4.0))), action_w.map(|w| (frame.right() - px(pad + w + 4.0), frame.right() - px(pad - 4.0)))];
            etched(g, frame, &p, &gaps);
            if let (Some((said, ink)), Some(w)) = (&mark, words_w) {
                let centre = point(b.left() + px(pad + w + m::MARK_GAP + BOX_MARK / 2.0), b.top() + px(label_h / 2.0));
                style::dot(g, centre, BOX_MARK, style::c(*ink));
                let r = Bounds::centered_at(centre, olo_interface::size(px(BOX_MARK), px(BOX_MARK)));
                g.agent(crate::agent::Node { role: "Status", name: Some(said.clone()), bounds: r, enabled: true, ..Default::default() });
            }
            // What the controls in it are about, for agents (and the
            // settings the palette finds: Preferences' index).
            if let Some(l) = &group {
                g.agent(crate::agent::Node { role: "Group", name: Some(l.clone()), bounds: b, enabled: true, ..Default::default() });
            }
        })
        .paint_key(key)
        .absolute()
        .inset_0();
        let mut b = div().relative();
        if self.grow {
            b = b.flex_1().min_h_0();
        }
        if let Some(w) = self.width {
            b = b.w(px(w + 2.0 * pad));
        }
        let latch = match (self.fold, &self.label) {
            (Some((id, open, on_toggle)), Some(l)) => {
                let whole = f32::from(style::text_width(l.clone(), label_size, style::ui_font(label_weight))).ceil();
                let (l, w) = (l.clone(), whole + latch_w + before_w);
                let named = l.clone();
                let key = style::key((&self.label, open, look, &before, &found));
                let mut c = super::control(id, w, label_h, move |g, r, s| {
                    let p = theme::palette();
                    let ink = if s.pressed { style::c(p.keyboard_navigation) } else { look.ink(&p) };
                    style::latch(g, Bounds::centered_at(point(r.left() + px(BOX_LATCH / 2.0), r.center().y), olo_interface::size(px(BOX_LATCH), px(BOX_LATCH))), open, ink);
                    before.paint(g, r.left() + px(latch_w), r.center().y, &p);
                    let room = px((f32::from(r.size.width) - latch_w - before_w).max(0.0));
                    let text = crate::found::marking(found.clone(), || {
                        style::label_fit(g, r.left() + px(latch_w + before_w), r.center().y, style::Align::Left, l.clone(), label_size, style::ui_font(label_weight), ink, room)
                    });
                    if s.focused {
                        super::buttons::focus_underline(g, text, &p);
                    }
                })
                .look(key)
                .shrinks()
                .focusable()
                .agent("DisclosureTriangle", named, Some(open));
                let next = !open;
                c = c.on_click(move |_, cx| on_toggle(&next, cx));
                // (As wide as its words, or the top line's room for them where that is less.)
                let end = if lined { trailing_w.map_or(0.0, |w| w + 8.0) } else { action_room };
                let c = match &self.latch_focus {
                    Some(handle) => c.into_element().track_focus(handle),
                    None => c.into_element(),
                };
                Some(div().absolute().top_0().left(px(pad)).right(px(pad + mark_w + end)).child(c))
            }
            _ => None,
        };
        let action = self.action.map(|(l, f)| {
            let id = SharedString::from(format!("{}-{l}", self.label.as_ref().map_or("box", |s| s.as_ref())));
            div().absolute().top_0().right(px(pad)).child(super::LinkButton::new(l).id(id).on_click(move |event, cx| f(event, cx)))
        });
        if let Some(trailing) = self.line {
            // (Its label's row alone: what it holds isn't drawn.)
            let trailing = trailing.map(|(e, w)| div().absolute().top_0().right(px(pad)).w(px(w)).h(px(label_h)).flex().items_center().justify_end().child(e));
            return b.h(px(label_h)).flex_shrink_0().child(frame).children(latch).children(trailing);
        }
        b.flex().flex_col().gap(px(rows)).pt(px(content_top)).px(px(pad)).pb(px(pad_y)).child(frame).children(latch).children(action).children(self.children)
    }
}

/// A heading over a group of what a page holds, set as the sidebar sets HOST and AGENTS:
/// a latch that folds the group, its name in small bold capitals in the secondary ink, and
/// what the group holds after it in the same size, plain ("7 pins", "6 pins · 2 changed").
/// [`GROUP_HEADING`] tall. Agent Armada's bands of pins and their Resolved. Agents read it
/// as a disclosure triangle named by its name, and the words after it as its status.
pub struct GroupHeading {
    id: SharedString,
    label: SharedString,
    words: SharedString,
    open: bool,
    on_toggle: OnFold,
}

/// How tall a [`GroupHeading`] is.
pub const GROUP_HEADING: f32 = 22.0;

/// A [`GroupHeading`] named `label` (the app's words, as shown), `open` or folded, with
/// `words` after it; `on_toggle` hears whether it is open now. `id` stays while its name
/// changes.
pub fn group_heading(id: impl Into<SharedString>, label: impl Into<SharedString>, words: impl Into<SharedString>, open: bool, on_toggle: impl Fn(&bool, &mut WindowCx) + 'static) -> GroupHeading {
    GroupHeading { id: id.into(), label: label.into(), words: words.into(), open, on_toggle: std::rc::Rc::new(on_toggle) }
}

/// From a heading's name to the words after it.
const GROUP_WORDS_GAP: f32 = 10.0;

impl IntoElement for GroupHeading {
    fn into_element(self) -> Element {
        let shown = self.label.to_uppercase();
        let bold = style::ui_font(FontWeight::BOLD);
        let plain = style::ui_font(FontWeight::NORMAL);
        let name_w = f32::from(style::text_width(shown.clone(), style::SMALL_SIZE, bold.clone())).ceil();
        // The label and the right edge snap separately. Allow a point for
        // rounding so “1 pin” beside Resolved still fits at 1.25×.
        let words_w = if self.words.is_empty() { 0.0 } else { GROUP_WORDS_GAP + f32::from(style::text_width(self.words.clone(), style::SMALL_SIZE, plain.clone())).ceil() + 1.0 };
        let w = BOX_LATCH + m::MARK_GAP + name_w + words_w;
        let (open, words, label) = (self.open, self.words.clone(), self.label.clone());
        let mut c = super::control(self.id.clone(), w, GROUP_HEADING, move |g, r, s| {
            let p = theme::palette();
            let ink = if s.pressed { style::c(p.keyboard_navigation) } else { style::secondary_text(&p) };
            style::latch(g, Bounds::centered_at(point(r.left() + px(BOX_LATCH / 2.0), r.center().y), olo_interface::size(px(BOX_LATCH), px(BOX_LATCH))), open, ink);
            let room = px((f32::from(r.size.width) - BOX_LATCH - m::MARK_GAP).max(0.0));
            let t = style::label_fit(g, r.left() + px(BOX_LATCH + m::MARK_GAP), r.center().y, style::Align::Left, shown.clone(), style::SMALL_SIZE, bold.clone(), ink, room);
            if !words.is_empty() && t.right() + px(GROUP_WORDS_GAP) < r.right() {
                let after = style::label_fit(
                    g,
                    t.right() + px(GROUP_WORDS_GAP),
                    r.center().y,
                    style::Align::Left,
                    words.clone(),
                    style::SMALL_SIZE,
                    plain.clone(),
                    style::secondary_text(&p),
                    r.right() - t.right() - px(GROUP_WORDS_GAP),
                );
                g.agent(agent::Node { role: "Status", name: Some(words.clone()), bounds: after, enabled: true, ..Default::default() });
            }
            if s.focused {
                super::buttons::focus_underline(g, t, &p);
            }
        })
        .look((&self.label, &self.words, open))
        .shrinks()
        .focusable()
        .agent("DisclosureTriangle", label, Some(open));
        let (next, on_toggle) = (!open, self.on_toggle);
        c = c.on_click(move |_, cx| on_toggle(&next, cx));
        div().h(px(GROUP_HEADING)).flex().items_center().min_w_0().flex_shrink_0().child(c.into_element()).into_element()
    }
}

/// The etched rectangle: a dark line, then a light one a line in, on
/// device pixels at any scale; `gaps` leave room in the top line.
fn etched(g: &mut Painter, frame: Bounds<Pixels>, p: &olo_theme::Palette, gaps: &[Option<(Pixels, Pixels)>]) {
    let dark = style::shade(p, p.panel_background, 1.22);
    let light = style::c(p.shine);
    let (f, i1, i2) = (style::inset(g, frame, 0.0), style::inset(g, frame, 1.0), style::inset(g, frame, 2.0));
    let top = |g: &mut Painter, y: Pixels, color: Hsla| {
        // (Left to right, between the gaps.)
        let mut x = f.left();
        for &(a, b) in gaps.iter().flatten() {
            style::hline(g, x, a, y, color);
            x = b;
        }
        style::hline(g, x, f.right(), y, color);
    };
    top(g, f.top(), dark);
    top(g, i1.top(), light);
    style::hline_above(g, f.left(), f.right(), i1.bottom(), dark);
    style::hline_above(g, f.left(), f.right(), f.bottom(), light);
    style::vline(g, f.left(), f.top(), i1.bottom(), dark);
    style::vline(g, i1.left(), i1.top(), i2.bottom(), light);
    style::vline_left_of(g, i1.right(), f.top(), i1.bottom(), dark);
    style::vline_left_of(g, f.right(), f.top(), f.bottom(), light);
}

/// What a view shows while it has nothing to show (no chat chosen, an
/// integration not set up): an icon (32 points) over a line in the
/// disabled text's colour, a smaller detail under it, and a button,
/// centred in what it's given.
pub struct EmptyState {
    text: SharedString,
    icon: Option<SharedString>,
    detail: Option<SharedString>,
    action: Option<(SharedString, OnAction)>,
    compact: bool,
}

type OnAction = std::rc::Rc<dyn Fn(&ClickEvent, &mut WindowCx)>;

impl EmptyState {
    pub fn new(text: impl Into<SharedString>) -> EmptyState {
        EmptyState { text: crate::words::of(text), icon: None, detail: None, action: None, compact: false }
    }

    /// For a short room (a window at its least height, or a third of a
    /// screen high): no icon, and its button closer, so all of it fits.
    /// Its whole height is about 157 points with a button and a detail
    /// of three lines; compact, about 107. (Calendar at its least, 220
    /// points high, cut the foot of its Add an Account… button: QA,
    /// 2026-11-28.)
    pub fn compact(mut self, compact: bool) -> Self {
        self.compact = compact;
        self
    }

    pub fn icon(mut self, name: impl Into<SharedString>) -> Self {
        self.icon = Some(name.into());
        self
    }

    /// A line or two more, smaller, under the text.
    pub fn detail(mut self, detail: impl Into<SharedString>) -> Self {
        self.detail = Some(crate::words::of(detail));
        self
    }

    /// A button under it all ("Open Integrations…").
    pub fn action(mut self, label: impl Into<SharedString>, on_click: impl Fn(&ClickEvent, &mut WindowCx) + 'static) -> Self {
        self.action = Some((crate::words::of(label), std::rc::Rc::new(on_click)));
        self
    }
}

impl IntoElement for EmptyState {
    fn into_element(self) -> Element {
        let p = crate::theme::palette();
        let icon = self.icon.clone();
        // (As wide as it's given, 320 points at most, its lines wrapped
        // to that: one line each, a pane a third of a screen wide cut its
        // detail off.)
        let mut col = div().w_full().max_w(px(320.0)).flex().flex_col().items_center().gap(px(m::TIGHT)).text_color(style::secondary_text(&p));
        if let Some(name) = icon.filter(|_| !self.compact) {
            col = col.child(
                canvas({
                    let name = name.clone();
                    move |g, b| {
                        crate::icons::paint(g, b, &name);
                    }
                })
                .paint_key(style::key(&name))
                .w(px(32.0))
                .h(px(32.0))
                .mb(px(m::SPACING - m::TIGHT)),
            );
        }
        // (Its line is what the view says: in the text's own colour,
        // semibold; its detail under it in the secondary colour. Both
        // were the disabled colour, and a view with nothing in it looked
        // turned off; then its line secondary, barely brighter than its
        // detail, and in dark the whole still looked off: Opus's review,
        // 2026-11-28.)
        col = col
            .child(div().w_full().text_center().text_color(style::c(p.panel_text)).font_weight(FontWeight::SEMIBOLD).line_height(olo_interface::relative(style::LINE_HEIGHT)).child(self.text.clone()));
        if let Some(d) = self.detail.clone() {
            col = col.child(div().w_full().text_center().text_size(px(style::DETAIL_SIZE)).line_height(olo_interface::relative(style::LINE_HEIGHT)).child(d));
        }
        if let Some((label, f)) = self.action {
            let above = if self.compact { 0.0 } else { m::SPACING * 1.5 - m::TIGHT };
            col = col.child(div().mt(px(above)).child(super::Button::new(label).on_click(move |event, cx| f(event, cx))));
        }
        div().size_full().flex().items_center().justify_center().px(px(m::SPACING)).child(col)
    }
}
