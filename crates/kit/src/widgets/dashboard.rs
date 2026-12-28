//! Dashboards (Activity Monitor's sections; any app's overview): cards
//! on the card gutter, each with a title, a figure at
//! its right ("12.3%") and a quiet caption under the title, then what it
//! shows: a [`Graph`](super::Graph) (`.plain()`, without its well),
//! [`Facts`] (label: value rows), a [`legend`](super::legend), a
//! [`meter`] of parts of a whole. [`flow`] places cards in as many
//! columns as fit, for a dashboard laid out by hand; in a flex row that
//! wraps, a card with `flex_basis` half the row and a `min_w` goes two
//! abreast when there's room, and cards side by side are as tall as the
//! tallest. Agents read each card's title as a heading and its facts as
//! labels; a clickable card is a button named by its title.
//!
//! ```ignore
//! Card::new("cpu", "CPU").figure("12%").caption("12 cores, 2.4 GHz").child(Graph::live("cpu", series, clock).plain())
//! ```

use std::rc::Rc;

use olo_interface::{
    Bounds, Element, FontWeight, Hsla, InteractiveElement as _, IntoElement, MouseButton, Painter, ParentElement, Pixels, SharedString, Styled as _, WindowCx, agent, canvas, control_canvas, div,
    point, px, size,
};
use olo_kit_base::metrics as m;
use smallvec::SmallVec;

use crate::{review, style, theme};

/// Between cards, and round them on the gutter.
pub const GAP: f32 = 10.0;
/// The title's row.
pub const TITLE_ROW: f32 = 20.0;
/// The caption's row.
pub const CAPTION_ROW: f32 = 16.0;
/// A figure's size: bigger than a title, for reading across a room.
pub const FIGURE_SIZE: f32 = 18.0;
pub use super::charts::FACT_ROW;

/// The gutter cards stand on.
pub fn gutter(p: &olo_theme::Palette) -> olo_theme::Rgba {
    style::card_paper(p).0
}

/// How far a card's content is from its top.
fn head(caption: bool) -> f32 {
    m::CARD_INSET + TITLE_ROW + if caption { CAPTION_ROW } else { 0.0 } + m::TIGHT
}

type ClickFn = Rc<dyn Fn(&(), &mut WindowCx)>;

/// A card: its paper and head drawn behind what it holds (its children,
/// top to bottom, inside its inset).
pub struct Card {
    id: SharedString,
    title: SharedString,
    title_icon: Option<&'static str>,
    figure: Option<SharedString>,
    caption: Option<SharedString>,
    whole_title: bool,
    selected: bool,
    figure_ink: Option<Hsla>,
    on_click: Option<ClickFn>,
    children: SmallVec<[Element; 2]>,
}

impl Card {
    pub fn new(id: impl Into<SharedString>, title: impl Into<SharedString>) -> Card {
        // (Its title in the language chosen: a literal looked up.)
        Card {
            id: id.into(),
            title: crate::words::of(title),
            title_icon: None,
            figure: None,
            caption: None,
            whole_title: false,
            selected: false,
            figure_ink: None,
            on_click: None,
            children: SmallVec::new(),
        }
    }

    /// Show the resource beside its title when the whole title and
    /// figure fit. The drawing lines up with the graph’s left edge.
    pub fn title_icon(mut self, icon: &'static str) -> Self {
        self.title_icon = Some(icon);
        self
    }

    pub fn figure(mut self, figure: impl Into<SharedString>) -> Self {
        self.figure = Some(figure.into());
        self
    }

    pub fn caption(mut self, caption: impl Into<SharedString>) -> Self {
        let caption = crate::words::of(caption);
        self.caption = (!caption.is_empty()).then_some(caption);
        self
    }

    pub fn selected(mut self, on: bool) -> Self {
        self.selected = on;
        self
    }

    /// The figure in a colour of its own (the palette's `warning` or
    /// `failure`, for a card that needs attention); a selected card's is
    /// its text's.
    pub fn figure_ink(mut self, ink: Hsla) -> Self {
        self.figure_ink = Some(ink);
        self
    }

    /// It takes clicks (lifts under the pointer): a way into more.
    pub fn on_click(mut self, f: impl Fn(&(), &mut WindowCx) + 'static) -> Self {
        self.on_click = Some(Rc::new(f));
        self
    }

    /// How tall a card is with `content` of this height under its head.
    pub fn height(content: f32, caption: bool) -> f32 {
        head(caption) + content + m::CARD_INSET
    }

    /// Room for the whole title beside the figure, with the card's insets.
    pub fn title_width(&self) -> f32 {
        let bold = style::ui_font(FontWeight::BOLD);
        let title = style::text_width(self.title.clone(), style::PLAIN_SIZE, bold.clone());
        let figure = self.figure.as_ref().map_or(px(0.0), |f| style::text_width(f.clone(), FIGURE_SIZE, bold) + px(m::SPACING));
        f32::from(title + figure).ceil() + 2.0 * m::CARD_INSET
    }

    /// Review the title as a label that needs to show whole.
    pub fn whole_title(mut self) -> Self {
        self.whole_title = true;
        self
    }
}

impl ParentElement for Card {
    fn extend(&mut self, elements: impl IntoIterator<Item = Element>) {
        self.children.extend(elements);
    }
}

const TITLE_ICON: f32 = 16.;

fn title_icon_offset(title: Pixels, room: Pixels) -> Option<Pixels> {
    let gap = px(TITLE_ICON + m::TIGHT);
    (title + gap <= room).then_some(gap)
}

impl IntoElement for Card {
    fn into_element(self) -> Element {
        let Card { id, title, title_icon, figure, caption, whole_title, selected, figure_ink, on_click, children } = self;
        let has_caption = caption.is_some();
        // The inks: the card's, or the selection's.
        let inks = move |p: &olo_theme::Palette| {
            if selected {
                let text = style::c(p.list_selected_item_text);
                (text, text.opacity(150.0 / 255.0))
            } else {
                let ink = style::card_ink(p);
                (ink.text, ink.dim)
            }
        };
        // Its paper: one that takes clicks lifts under the pointer (it
        // alone is drawn again), and is a button to agents.
        let paper = match on_click {
            Some(click) => {
                let (title, figure) = (title.clone(), figure.clone());
                control_canvas(move |g, b, state| {
                    let p = theme::palette();
                    style::card(g, b, &p, state.hovered, selected);
                    review::own_grid(g, b);
                    g.agent(agent::Node { value: figure.clone(), ..agent::Node::button(title.clone(), b) });
                })
                .id(id)
                .on_mouse_down(MouseButton::Left, move |_, cx| click(&(), cx))
            }
            None => canvas(move |g, b| {
                let p = theme::palette();
                style::card(g, b, &p, false, selected);
                // A card is laid out by itself, not level with the one
                // beside it.
                review::own_grid(g, b);
            }),
        }
        .paint_key(style::key((&title, &figure, selected)))
        .absolute()
        .inset_0();
        // The head: laid out with what's under it, so its title starts
        // where they do on whatever device pixel layout puts them.
        let head_h = head(has_caption) - m::CARD_INSET;
        let head_key = style::key((&title, title_icon, &figure, &caption, selected, style::ink_key(figure_ink), whole_title));
        let head = canvas(move |g, inner| {
            let p = theme::palette();
            let (ink, dim) = inks(&p);
            let (bold, plain) = (style::ui_font(FontWeight::BOLD), style::ui_font(FontWeight::NORMAL));
            let title_mid = inner.top() + px(TITLE_ROW / 2.0);
            let figure_w = figure.as_ref().map_or(0.0, |f| f32::from(style::text_width(f.clone(), FIGURE_SIZE, bold.clone())) + m::SPACING);
            let room = (inner.size.width - px(figure_w)).max(px(0.0));
            let mut offset = px(0.);
            if let Some(icon) = title_icon
                && let Some(space) = title_icon_offset(style::text_width(title.clone(), style::PLAIN_SIZE, bold.clone()), room)
                && caption.as_ref().is_none_or(|cap| style::text_width(cap.clone(), style::SMALL_SIZE, plain.clone()) + space <= inner.size.width)
            {
                let y = style::baseline_at(g, title_mid, style::PLAIN_SIZE) - px(style::PLAIN_SIZE * style::CAP_HEIGHT / 2.);
                let rect = style::snap_centred(g, point(inner.left() + px(TITLE_ICON / 2.), y), TITLE_ICON, TITLE_ICON);
                if crate::icons::paint(g, rect, icon) {
                    offset = space;
                }
            }
            let left = inner.left() + offset;
            let room = room - offset;
            let t = style::label_fit(g, left, title_mid, style::Align::Left, title.clone(), style::PLAIN_SIZE, bold.clone(), ink, room);
            if whole_title && review::recording(g) && style::text_width(title.clone(), style::PLAIN_SIZE, bold.clone()) > room {
                review::cut_name(g, t, &title);
            }
            g.agent(agent::Node { role: "Heading", name: Some(title.clone()), value: figure.clone(), bounds: t, enabled: true, ..Default::default() });
            if let Some(f) = &figure {
                let fink = figure_ink.filter(|_| !selected).unwrap_or(ink);
                let baseline = style::baseline_at(g, title_mid, style::PLAIN_SIZE);
                style::label_on_baseline(g, inner.right(), baseline, style::Align::Right, f.clone(), FIGURE_SIZE, bold.clone(), fink);
            }
            if let Some(cap) = &caption {
                let r = style::label_fit(g, left, inner.top() + px(TITLE_ROW + CAPTION_ROW / 2.0), style::Align::Left, cap.clone(), style::SMALL_SIZE, plain.clone(), dim, inner.size.width - offset);
                g.agent(agent::Node::label(cap.clone(), r));
            }
        })
        .paint_key(head_key)
        .w_full()
        .h(px(head_h))
        .flex_shrink_0();
        // (It grows to fill its place: cards side by side are as tall
        // as the tallest.)
        div().relative().flex().flex_col().flex_grow().min_h(px(Card::height(0.0, has_caption))).p(px(m::CARD_INSET)).child(paper).child(head).children(children)
    }
}

/// How far facts' values stand from their labels' left: the widest
/// label and a gap (to line a control up with the values).
pub fn facts_label_width<'a>(labels: impl IntoIterator<Item = &'a str>) -> f32 {
    let font = style::ui_font(FontWeight::NORMAL);
    labels.into_iter().map(|l| style::text_width_app(l, style::PLAIN_SIZE, &font)).fold(0.0, f32::max).ceil() + m::LABEL_GAP
}

pub fn facts_height(rows: usize) -> f32 {
    rows as f32 * FACT_ROW
}

/// Rows of label and value, the labels quiet in a column as wide as the
/// widest, values after them (cut short with "…" where they don't fit;
/// agents read all of each), [`FACT_ROW`] apart: on a card, in its ink.
pub struct Facts {
    rows: Rc<[(SharedString, SharedString)]>,
    colors: Option<(Hsla, Hsla)>,
    label_w: Option<f32>,
    row: Option<f32>,
    /// Where a value doesn't fit beside its label, every label over its
    /// value (`stack_when_narrow`).
    stack: bool,
}

impl Facts {
    pub fn new(rows: impl Into<Rc<[(SharedString, SharedString)]>>) -> Facts {
        // (Each label in the language chosen: a literal looked up.)
        let rows: Rc<[(SharedString, SharedString)]> = rows.into();
        let rows = rows.iter().map(|(label, value)| (crate::words::of(label.clone()), value.clone())).collect();
        Facts { rows, colors: None, label_w: None, row: None, stack: false }
    }

    /// Its rows `height` apart, where they would be [`FACT_ROW`]: under
    /// a wrapped paragraph in boxes set side by side, as far apart as
    /// the paragraph's lines (`style::PLAIN_SIZE * style::LINE_HEIGHT`),
    /// so two boxes with as many lines and rows between them, however
    /// shared out, are as tall as each other and their neighbours'
    /// edges meet. With two steps, three lines and two rows came 1.5
    /// points taller than two lines and three rows, and the boxes under
    /// them started that far apart: a miss that reads as a mistake
    /// (both looks at Preferences' Kernel tab, 2026-11-20).
    pub fn row_height(mut self, height: f32) -> Self {
        self.row = Some(height);
        self
    }

    /// Its values `width` from its labels' left, where its own widest
    /// label would put them nearer: several of them one under another
    /// (a column of boxes, each with its facts) have their values in one
    /// line, given the widest of all their labels
    /// (`facts_label_width`, of the labels as shown: `words::of` each).
    /// Each sized by its own, values a pixel or two apart in
    /// neighbouring boxes read as a mistake (both looks at Preferences'
    /// Kernel tab, 2026-11-20).
    pub fn label_width(mut self, width: f32) -> Self {
        self.label_w = Some(width);
        self
    }

    /// On a panel rather than a card: its labels' colour and its values'
    /// (the panel's disabled text and its text).
    pub fn colors(mut self, label: Hsla, value: Hsla) -> Self {
        self.colors = Some((label, value));
        self
    }

    /// Where it's too narrow for a value beside its label (a card in a
    /// third of a screen), each label over its value, the value wrapping
    /// onto more lines where one is too short, rather than cut: its
    /// values are the data ("labels are never cut but values are, even
    /// though the values are the data": Opus 5.5; "let long values wrap
    /// onto a second line … so nothing truncates": Gemini 4 Neon, Speed
    /// Test in a third, 2026-11-28). All its rows at once, so they read as
    /// one list; as tall as that takes, at the width it's given
    /// ([`facts_layout`] says how tall before it's drawn).
    pub fn stack_when_narrow(mut self) -> Self {
        self.stack = true;
        self
    }
}

/// How facts are set at a width: beside their labels, or each value under
/// its label in lines (each value's lines, as byte ranges of it).
#[derive(Debug, Clone, PartialEq)]
pub enum FactsLayout {
    Beside,
    Stacked(Vec<Vec<std::ops::Range<usize>>>),
}

/// Stacked, how much nearer its label a value's first line is than a
/// row: none, a label, its value's first line and the lines it wraps
/// onto all a row apart (two points nearer, the wrapped line read as
/// another fact: Opus's look, 2026-11-29); and the room before each
/// label after the first (one fact apart from the next): as one list,
/// "912.4 Mb/s" belonged as much to "Latency" under it as to "Download"
/// over it (Opus's and Neon's looks, 2026-11-28).
pub const STACKED_PAIR: f32 = 0.0;
pub const STACKED_GAP: f32 = 8.0;

impl FactsLayout {
    /// How many lines it takes: a row each beside, a label's and its
    /// value's lines each stacked.
    pub fn lines(&self, rows: usize) -> usize {
        match self {
            FactsLayout::Beside => rows,
            FactsLayout::Stacked(values) => values.iter().map(|v| 1 + v.len().max(1)).sum(),
        }
    }

    /// How tall it is with rows `row` apart (and `inset` over and under):
    /// stacked, each value [`STACKED_PAIR`] nearer its label and
    /// [`STACKED_GAP`] before each fact after the first.
    pub fn height(&self, rows: usize, row: f32, inset: f32) -> f32 {
        let facts = match self {
            FactsLayout::Beside => rows as f32 * row,
            FactsLayout::Stacked(values) => values.iter().enumerate().map(|(i, v)| if i > 0 { STACKED_GAP } else { 0.0 } + row - STACKED_PAIR + v.len().max(1) as f32 * row).sum(),
        };
        facts + 2.0 * inset
    }
}

/// The widths `rows` can be laid out at, their values `label_w` from their
/// labels' left: the narrowest (stacked, each label and each value's
/// longest word whole), and the widest it needs (each value beside its
/// label). What a parent sized by its content asks of it, not the room's
/// whole width (it said a million points: Astra's and Neon's reviews,
/// 2026-11-28).
pub fn facts_widths(rows: &[(SharedString, SharedString)], label_w: f32) -> (f32, f32) {
    let font = style::ui_font(FontWeight::NORMAL);
    let width = |t: &str| style::text_width_app(t, style::PLAIN_SIZE, &font);
    let least = rows.iter().flat_map(|(l, v)| std::iter::once(width(l)).chain(v.split_whitespace().map(width))).fold(0.0, f32::max).ceil();
    let most = rows.iter().map(|(_, v)| width(v)).fold(0.0, f32::max).ceil() + label_w;
    (least, most.max(least))
}

/// How `rows` of facts are set `width` wide, their values `label_w` from
/// their labels' left: beside them where every value fits there; else
/// stacked, each value wrapped to `width`.
pub fn facts_layout(rows: &[(SharedString, SharedString)], label_w: f32, width: f32) -> FactsLayout {
    let font = style::ui_font(FontWeight::NORMAL);
    let fits = rows.iter().all(|(_, v)| f32::from(style::text_width(v.clone(), style::PLAIN_SIZE, font.clone())) <= width - label_w);
    if fits {
        return FactsLayout::Beside;
    }
    let mut wrapper = olo_interface::text_system().line_wrapper(font, px(style::PLAIN_SIZE));
    FactsLayout::Stacked(
        rows.iter()
            .map(|(_, v)| {
                let mut lines = Vec::new();
                let mut start = 0;
                for b in wrapper.wrap_line(&[olo_interface::LineFragment::text(v)], px(width.max(1.0))) {
                    lines.push(start..b.ix);
                    start = b.ix;
                }
                lines.push(start..v.len());
                lines
            })
            .collect(),
    )
}

impl IntoElement for Facts {
    fn into_element(self) -> Element {
        let Facts { rows, colors, label_w, row, stack } = self;
        // (Rows a fraction of a point apart, as a paragraph's lines are,
        // have a point over and a point under them: a row's text is set
        // on whole pixels, and the first's or the last's would stand a
        // fraction past its row, cut by the element's own edge, as the
        // layout review said. And the height isn't rounded: two columns
        // of boxes with as many rows and lines between them are then
        // exactly as tall as each other.)
        let inset = if row.is_some() { 1.0 } else { 0.0 };
        let row = row.unwrap_or(FACT_ROW);
        let h = rows.len() as f32 * row + 2.0 * inset;
        let key = style::key((&rows, colors.map(|(label, value)| (style::ink_key(Some(label)), style::ink_key(Some(value)))), label_w.map(f32::to_bits), row.to_bits(), stack));
        let measured_rows = rows.clone();
        let facts = canvas(move |g, b| {
            let p = theme::palette();
            let (dim, text) = colors.unwrap_or_else(|| {
                let ink = style::card_ink(&p);
                (ink.dim, ink.text)
            });
            let font = style::ui_font(FontWeight::NORMAL);
            let own = facts_label_width(rows.iter().map(|(l, _)| l.as_ref()));
            let label_w = px(label_w.map_or(own, |w| w.max(own)));
            let layout = if stack { facts_layout(&rows, f32::from(label_w), f32::from(b.size.width)) } else { FactsLayout::Beside };
            g.with_content_mask(Some(olo_interface::ContentMask { bounds: b }), |g| match &layout {
                FactsLayout::Beside => {
                    for (i, (label, value)) in rows.iter().enumerate() {
                        let mid = b.top() + px(inset + i as f32 * row + row / 2.0);
                        let l = style::label(g, b.left(), mid, style::Align::Left, label.clone(), style::PLAIN_SIZE, font.clone(), dim);
                        let v = style::label_fit(g, b.left() + label_w, mid, style::Align::Left, value.clone(), style::PLAIN_SIZE, font.clone(), text, (b.size.width - label_w).max(px(0.0)));
                        g.agent(agent::Node { value: Some(value.clone()), ..agent::Node::label(label.clone(), l.union(&v)) });
                    }
                }
                // Each label, then its value's lines under it at its left,
                // the first a little nearer it, and a gap before the next
                // label (`STACKED_PAIR`, `STACKED_GAP`).
                FactsLayout::Stacked(values) => {
                    let mut top = inset;
                    for (i, ((label, value), lines)) in rows.iter().zip(values).enumerate() {
                        if i > 0 {
                            top += STACKED_GAP;
                        }
                        let mid = |y: f32| b.top() + px(y + row / 2.0);
                        let mut at = style::label(g, b.left(), mid(top), style::Align::Left, label.clone(), style::PLAIN_SIZE, font.clone(), dim);
                        top += row - STACKED_PAIR;
                        for range in lines {
                            let piece = SharedString::from(value[range.clone()].trim().to_owned());
                            at = at.union(&style::label_fit(g, b.left(), mid(top), style::Align::Left, piece, style::PLAIN_SIZE, font.clone(), text, b.size.width));
                            top += row;
                        }
                        g.agent(agent::Node { value: Some(value.clone()), ..agent::Node::label(label.clone(), at) });
                    }
                }
            });
        })
        .paint_key(key)
        .w_full()
        .flex_shrink_0();
        if !stack {
            return facts.h(px(h));
        }
        facts.measured(move |known, available, _| {
            let own = facts_label_width(measured_rows.iter().map(|(l, _)| l.as_ref()));
            let label_w = label_w.map_or(own, |w| w.max(own));
            // (Asked how wide it is, not given a width: its own widths,
            // `facts_widths`.)
            let (least, most) = facts_widths(&measured_rows, label_w);
            let width = known.width.map(f32::from).unwrap_or(match available.width {
                olo_interface::AvailableSpace::Definite(w) => f32::from(w),
                olo_interface::AvailableSpace::MinContent => least,
                olo_interface::AvailableSpace::MaxContent => most,
            });
            let height = facts_layout(&measured_rows, label_w, width).height(measured_rows.len(), row, inset);
            olo_interface::size(px(width), px(height))
        })
    }
}

/// A bar of parts of a whole (memory: used, cached, free), each in its
/// colour, the rest the well's; rounded at the ends.
pub fn meter(g: &mut Painter, r: Bounds<Pixels>, parts: &[(Hsla, f64)], total: f64) {
    let p = theme::palette();
    let ink = style::card_ink(&p);
    let r = style::snap(g, r);
    let radius = px(3.0);
    g.paint_quad(olo_interface::fill(r, ink.well).corner_radii(radius));
    if total <= 0.0 {
        return;
    }
    let s = g.scale_factor();
    let mut x = r.left();
    let mut sum = 0.0;
    for (color, v) in parts {
        sum += v.max(0.0);
        let end = px(((f32::from(r.left()) + (sum / total).clamp(0.0, 1.0) as f32 * f32::from(r.size.width)) * s).round() / s);
        if end > x {
            // The bar's ends are round; so are a part's that are its.
            let (left, right) = (if x <= r.left() { radius } else { px(0.0) }, if end >= r.right() - px(0.5 / s) { radius } else { px(0.0) });
            let corners = olo_interface::Corners { top_left: left, bottom_left: left, top_right: right, bottom_right: right };
            g.paint_quad(olo_interface::fill(Bounds::from_corners(point(x, r.top()), point(end, r.bottom())), *color).corner_radii(corners));
        }
        x = end;
    }
}

/// How many cards go across `width` (points), each at least `min_width`
/// wide and [`GAP`] apart: at most `max_columns`, at least one. A grid
/// of cards (`grid_cols`) takes this, so its cards reflow in a window a
/// third of a screen wide rather than being cut (CLAUDE.md, "Every
/// tiling layout").
pub fn across(width: f32, min_width: f32, max_columns: usize) -> usize {
    (((width + GAP) / (min_width + GAP)).floor() as usize).clamp(1, max_columns.max(1))
}

/// Places for `n` cards in `area`: as many columns of at least
/// `min_width` as fit (at most `max_columns`), `height` tall, [`GAP`]
/// apart.
pub fn flow(area: Bounds<Pixels>, n: usize, min_width: f32, max_columns: usize, height: f32) -> Vec<Bounds<Pixels>> {
    let width = f32::from(area.size.width);
    let cols = across(width, min_width, max_columns);
    let w = ((width - GAP * (cols - 1) as f32) / cols as f32).floor();
    (0..n)
        .map(|i| {
            let (col, row) = (i % cols, i / cols);
            let x = area.left() + px(col as f32 * (w + GAP));
            // The last column takes what rounding left.
            let w = if col == cols - 1 { area.right() - x } else { px(w) };
            Bounds { origin: point(x, area.top() + px(row as f32 * (height + GAP))), size: size(w, px(height)) }
        })
        .collect()
}

/// How many rows [`flow`] makes.
pub fn flow_rows(width: f32, n: usize, min_width: f32, max_columns: usize) -> usize {
    let cols = across(width, min_width, max_columns);
    n.div_ceil(cols)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_title_drawing_yields_to_the_figure_without_changing_card_width() {
        let card = Card::new("bandwidth", "Network").figure("533 KB/s");
        let width = card.title_width();
        assert_eq!(card.title_icon("network").title_width(), width);
        for title in [px(20.), px(97.5), px(186.)] {
            let room = title + px(m::TIGHT + TITLE_ICON);
            assert_eq!(title_icon_offset(title, room), Some(px(TITLE_ICON + m::TIGHT)));
            assert_eq!(title_icon_offset(title, room - px(0.5)), None);
        }
    }

    /// Stacked facts asked for their width by a parent sized by its
    /// content say their own (the narrowest: a label or a value's word
    /// whole; the widest: each value beside its label), not the room's;
    /// and stacked, a label and its value's lines a row apart, a gap
    /// before the next fact.
    #[test]
    fn facts_say_their_own_widths_and_stack_in_pairs() {
        let rows: Vec<(SharedString, SharedString)> = vec![("Download".into(), "912.4 Mb/s".into()), ("Server".into(), "speed.example.net".into())];
        let label_w = facts_label_width(rows.iter().map(|(l, _)| l.as_ref()));
        let (least, most) = facts_widths(&rows, label_w);
        assert!(least > 0.0 && least <= most && most < 400.0, "{least} {most}");
        assert_eq!(facts_layout(&rows, label_w, most), FactsLayout::Beside);
        let stacked = facts_layout(&rows, label_w, least);
        assert!(matches!(stacked, FactsLayout::Stacked(ref v) if v.iter().all(|lines| lines.len() == 1)), "{stacked:?}");
        // (18 + 18) + (8 + 18 + 18).
        assert_eq!(stacked.height(rows.len(), 18.0, 0.0), 80.0);
        assert_eq!(FactsLayout::Beside.height(rows.len(), 18.0, 1.0), 38.0);
    }

    #[test]
    fn flows_into_columns() {
        let area = Bounds { origin: point(px(0.0), px(0.0)), size: size(px(620.0), px(1000.0)) };
        let r = flow(area, 5, 200.0, 3, 100.0);
        assert_eq!(r.len(), 5);
        // Three columns of 200 fit in 620 with the gaps (610: two).
        assert_eq!(r[2].right(), px(620.0));
        assert_eq!(r[3].top(), px(110.0));
        assert_eq!(flow_rows(620.0, 5, 200.0, 3), 2);
        assert_eq!(flow_rows(610.0, 5, 200.0, 3), 3);
        assert_eq!(flow_rows(300.0, 5, 200.0, 3), 5);
    }
}
