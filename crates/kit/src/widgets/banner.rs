//! A banner: news to be seen at once, not read in a status line ("This
//! step is done"): a box across its column tinted for what it says
//! (green, red), a large round mark (a check, a cross), a bold title, a
//! line under it, and on its right what to do next (a `KeyHint`, a
//! button). For views whose outcome matters more than a mark beside a
//! sentence says: the palm trainer's finished step. Agents read it as a
//! "Status" node named by its title, its line the value.
//!
//! Of what is to be known rather than an outcome, a note (the panel's
//! own quiet colours, the "info" icon) or a warning (true amber, the
//! "warning" icon, its title in the warning's ink: never told by the
//! colour alone). [`Banner::inline`] is one among other content (a
//! pin's callout): its words at the text's size, wrapped whole, as tall
//! as they take.

use olo_interface::{Bounds, Element, Hsla, IntoElement, Painter, ParentElement as _, PathBuilder, Pixels, SharedString, Styled as _, agent, canvas, div, point, px};
use olo_kit_base::metrics as m;
use olo_theme::Rgba;

use crate::{icons, style, theme, widgets::StringView};

/// What a banner (or a mark) says: it went well, or it didn't; or a note,
/// or a warning.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tone {
    Success,
    Failure,
    Note,
    Warning,
}

/// True amber: a warning's frame (its title in the palette's warning ink,
/// made readable on its fill), and the fill of the warning's triangle
/// ([`warning_mark`](super::warning_mark)). One colour in every look, light
/// and dark: the palette's `warning` is another, an ink each look makes to
/// be read as text on its panels.
pub const WARNING_AMBER: Rgba = [0xE3, 0xA0, 0x08, 0xFF];

impl Tone {
    fn ink(self, p: &olo_theme::Palette) -> Hsla {
        style::c(match self {
            Tone::Success => p.success,
            Tone::Failure => p.failure,
            Tone::Warning => WARNING_AMBER,
            Tone::Note => p.shade(p.panel_background, 1.22),
        })
    }

    /// The fill of a note's and a warning's banner, and of an inline one of
    /// any tone: the panel lifted a step, lighter in either look, neutral,
    /// the tone said by its frame, its mark and (a warning's) its title's
    /// ink. (A tint of amber or red on the panel read khaki and pink; the
    /// panel a shade darker sank into it by night. A success's and a
    /// failure's banner across a view keep their tint, as they always were.)
    pub fn fill(self, p: &olo_theme::Palette) -> Rgba {
        let lift = if p.mode == olo_theme::ThemeMode::Dark { 0.06 } else { 0.4 };
        olo_theme::mix(p.panel_background, olo_theme::WHITE, lift)
    }

    /// The ink of its title on [`Self::fill`]: the warning's for a warning,
    /// else the panel's text; readable on it (4.5:1) either way.
    pub fn title_ink(self, p: &olo_theme::Palette) -> Rgba {
        let base = if self == Tone::Warning { p.warning } else { p.panel_text };
        olo_theme::readable(base, self.fill(p), 4.5)
    }

    /// The ink of its words under the title, on [`Self::fill`].
    pub fn words_ink(self, p: &olo_theme::Palette) -> Rgba {
        olo_theme::readable(p.panel_text, self.fill(p), 4.5)
    }

    /// The colour of a quiet note's rule ([`Banner::quiet`]): neutral slate for a note and
    /// a success ([`crate::style::neutral_bar`]), a warning's amber, and a failure's red made
    /// readable on the panel. Never health's green or a link's blue, which mean something
    /// else beside it.
    pub fn rule_ink(self, p: &olo_theme::Palette) -> Rgba {
        match self {
            Tone::Note | Tone::Success => crate::style::neutral_bar_rgba(p),
            Tone::Warning => WARNING_AMBER,
            Tone::Failure => olo_theme::readable(p.failure, p.panel_background, 3.0),
        }
    }

    /// The icon a note's and a warning's mark is (alerts' own).
    fn icon(self) -> Option<&'static str> {
        match self {
            Tone::Note => Some("info"),
            Tone::Warning => Some("warning"),
            Tone::Success | Tone::Failure => None,
        }
    }
}

/// A round mark `d` points across centred in `b`: a white check on green
/// for success, a cross on red for failure; a note's and a warning's, the
/// alerts' "info" and "warning" icons.
pub fn verdict_mark(g: &mut Painter, b: Bounds<Pixels>, tone: Tone, d: f32, p: &olo_theme::Palette) {
    let c = b.center();
    if let Some(icon) = tone.icon() {
        icons::paint(g, Bounds::centered_at(c, olo_interface::size(px(d), px(d))), icon);
        return;
    }
    let mut disc = PathBuilder::fill();
    for k in 0..=48 {
        let t = k as f32 / 48.0 * std::f32::consts::TAU;
        let pt = point(c.x + px(d / 2.0 * t.cos()), c.y + px(d / 2.0 * t.sin()));
        if k == 0 { disc.move_to(pt) } else { disc.line_to(pt) }
    }
    disc.close();
    if let Ok(path) = disc.build() {
        g.paint_path(path, tone.ink(p));
    }
    let mut path = PathBuilder::stroke(px((d / 8.0).max(1.5)));
    let k = d / 2.0;
    if tone == Tone::Success {
        path.move_to(point(c.x - px(k * 0.45), c.y + px(k * 0.02)));
        path.line_to(point(c.x - px(k * 0.12), c.y + px(k * 0.36)));
        path.line_to(point(c.x + px(k * 0.48), c.y - px(k * 0.34)));
    } else {
        path.move_to(point(c.x - px(k * 0.36), c.y - px(k * 0.36)));
        path.line_to(point(c.x + px(k * 0.36), c.y + px(k * 0.36)));
        path.move_to(point(c.x + px(k * 0.36), c.y - px(k * 0.36)));
        path.line_to(point(c.x - px(k * 0.36), c.y + px(k * 0.36)));
    }
    if let Ok(path) = path.build() {
        g.paint_path(path, olo_interface::white());
    }
}

/// A banner's box in `b`: tinted for `tone`, or (None) a quiet one of the
/// panel's own colours, for what stands in the banner's place until it
/// comes (the palm trainer's line on the last touch), so nothing moves
/// when it does.
pub fn banner_back(g: &mut Painter, b: Bounds<Pixels>, tone: Option<Tone>, p: &olo_theme::Palette) {
    match tone {
        // (Opaque, as its words' ink is made readable on it.)
        Some(tone @ (Tone::Note | Tone::Warning)) => {
            style::fill_rect(g, b, style::c(tone.fill(p)));
            style::frame_rect(g, b, tone.ink(p));
        }
        Some(tone) => {
            let ink = tone.ink(p);
            style::fill_rect(g, b, ink.opacity(0.16));
            style::frame_rect(g, b, ink);
        }
        None => {
            style::fill_rect(g, b, style::shade(p, p.panel_background, 1.04));
            style::frame_rect(g, b, style::shade(p, p.panel_background, 1.22));
        }
    }
}

/// The banner's mark, across; an inline one's.
const MARK: f32 = 32.0;
const INLINE_MARK: f32 = 24.0;

/// A banner's height: its title's line and its own, inset.
pub fn banner_height() -> f32 {
    style::line_row(style::TITLE_SIZE) + m::TIGHT + style::line_row(style::LEAD_SIZE) + m::SPACING * 3.0
}

pub struct Banner {
    tone: Tone,
    title: SharedString,
    detail: SharedString,
    trailing: Option<Element>,
    inline: bool,
    /// Without its fill and frame ([`Banner::quiet`]).
    quiet: bool,
    /// Its title and words as their owner draws them ([`Banner::drawn`]).
    drawn: (Option<Element>, Option<Element>),
}

/// A quiet note's rule, across, and the room after it.
const QUIET_RULE: f32 = 3.0;
const QUIET_GAP: f32 = 9.0;
/// How far a note's words are under its title.
const QUIET_UNDER: f32 = 2.0;

impl Banner {
    /// How far in from its left a quiet one's words begin ([`Banner::quiet`]).
    pub const QUIET_INSET: f32 = QUIET_RULE + QUIET_GAP;

    pub fn new(tone: Tone, title: impl Into<SharedString>, detail: impl Into<SharedString>) -> Banner {
        Banner { tone, title: crate::words::of(title), detail: crate::words::of(detail), trailing: None, inline: false, quiet: false, drawn: (None, None) }
    }

    /// One among other content (a pin's callout), not news across a view:
    /// its title and words at the text's own size, wrapped whole (never
    /// wider than it is given), its mark smaller, as tall as the words
    /// take. A title may be empty: the words alone. Words given as they
    /// are (an app's own are translated by it).
    pub fn inline(tone: Tone, title: impl Into<SharedString>, detail: impl Into<SharedString>) -> Banner {
        Banner { tone, title: title.into(), detail: detail.into(), trailing: None, inline: true, quiet: false, drawn: (None, None) }
    }

    /// An inline one without its fill, its frame or its mark: a rule 3 points wide down its
    /// left in the tone's colour ([`Tone::rule_ink`]), and [`Banner::QUIET_INSET`] in from its left
    /// its title in bold and its words under it, in the panel's ink. A note among a pin's
    /// blocks that shouldn't stand out as a box.
    pub fn quiet(mut self, on: bool) -> Self {
        self.quiet = on;
        self
    }

    /// An inline one's title and words as their owner draws them (words with links in them,
    /// in [`Tone::title_ink`] and [`Tone::words_ink`] on [`Tone::fill`], or in the panel's
    /// ink where it is quiet): its title and detail are still what agents read of it.
    pub fn drawn(mut self, title: Option<Element>, detail: Option<Element>) -> Self {
        self.drawn = (title, detail);
        self
    }

    /// What goes on its right: what to do next.
    pub fn trailing(mut self, e: impl IntoElement) -> Self {
        self.trailing = Some(e.into_element());
        self
    }
}

impl IntoElement for Banner {
    fn into_element(self) -> Element {
        if self.inline && self.quiet {
            return self.quiet_element();
        }
        if self.inline {
            return self.inline_element();
        }
        let (tone, title, detail) = (self.tone, self.title, self.detail);
        let (name, value) = (title.clone(), detail.clone());
        let back = canvas(move |g, b| {
            let p = theme::palette();
            banner_back(g, b, Some(tone), &p);
            g.agent(agent::Node { role: "Status", name: Some(name.clone()), value: Some(value.clone()), bounds: b, enabled: true, ..Default::default() });
        })
        .paint_key(style::key((tone, &title, &detail)))
        .absolute()
        .inset_0();
        let mark = canvas(move |g, b| verdict_mark(g, b, tone, MARK, &theme::palette())).paint_key(style::key(tone)).w(px(MARK)).h(px(MARK)).flex_shrink_0();
        let p = theme::palette();
        // (A note's and a warning's words in their own inks; a success's and a failure's as
        // they were.)
        let (title_view, detail_view) = (
            StringView::new(title).bold(true).size(style::TITLE_SIZE).height(style::line_row(style::TITLE_SIZE)),
            StringView::new(detail).size(style::LEAD_SIZE).height(style::line_row(style::LEAD_SIZE)),
        );
        let (title_view, detail_view) = match tone {
            Tone::Note | Tone::Warning => (title_view.color(style::c(tone.title_ink(&p))), detail_view.color(style::c(tone.words_ink(&p)))),
            Tone::Success | Tone::Failure => (title_view, detail_view),
        };
        let words = div().flex().flex_col().gap(px(m::TIGHT)).flex_1().min_w_0().child(title_view).child(detail_view);
        let mut row = div().flex().flex_row().items_center().gap(px(m::SPACING * 2.0)).px(px(m::SPACING * 2.0)).size_full().child(mark).child(words);
        if let Some(t) = self.trailing {
            row = row.child(div().flex_shrink_0().child(t));
        }
        div().relative().w_full().h(px(banner_height())).child(back).child(row)
    }
}

impl Banner {
    fn inline_element(self) -> Element {
        let (tone, title, detail) = (self.tone, self.title, self.detail);
        let (name, value) = if title.is_empty() { (detail.clone(), SharedString::default()) } else { (title.clone(), detail.clone()) };
        let back = canvas(move |g, b| {
            let p = theme::palette();
            // (Opaque in every tone: set on whatever holds it (a pin's box, not the panel),
            // its words' inks are made readable on this fill.)
            style::fill_rect(g, b, style::c(tone.fill(&p)));
            style::frame_rect(g, b, tone.ink(&p));
            g.agent(agent::Node { role: "Status", name: Some(name.clone()), value: (!value.is_empty()).then(|| value.clone()), bounds: b, enabled: true, ..Default::default() });
        })
        .paint_key(style::key(("inline-banner", tone, &title, &detail)))
        .absolute()
        .inset_0();
        // (Its mark level with the first line's words: centred on that line.)
        let line = style::line_row(style::PLAIN_SIZE);
        let mark =
            canvas(move |g, b| verdict_mark(g, b, tone, INLINE_MARK, &theme::palette())).paint_key(style::key(("inline-mark", tone))).w(px(INLINE_MARK)).h(px(INLINE_MARK.max(line))).flex_shrink_0();
        let p = theme::palette();
        let mut words = div().flex().flex_col().gap(px(m::TIGHT)).flex_1().min_w_0().pt(px(((INLINE_MARK - line) / 2.0).max(0.0)));
        let (drawn_title, drawn_detail) = self.drawn;
        if !title.is_empty() {
            words = words.child(drawn_title.unwrap_or_else(|| StringView::new(title).bold(true).wrap(true).color(style::c(tone.title_ink(&p))).into_element()));
        }
        if !detail.is_empty() {
            words = words.child(drawn_detail.unwrap_or_else(|| StringView::new(detail).wrap(true).color(style::c(tone.words_ink(&p))).into_element()));
        }
        let mut row = div().flex().flex_row().items_start().gap(px(m::SPACING)).w_full().p(px(m::SPACING)).child(mark).child(words);
        if let Some(t) = self.trailing {
            row = row.child(div().flex_shrink_0().child(t));
        }
        div().relative().w_full().child(back).child(row)
    }

    fn quiet_element(self) -> Element {
        let (tone, title, detail) = (self.tone, self.title, self.detail);
        let (name, value) = if title.is_empty() { (detail.clone(), SharedString::default()) } else { (title.clone(), detail.clone()) };
        // (Its rule down its whole height, on whole device pixels; what it is to agents.)
        let back = canvas(move |g, b| {
            let p = theme::palette();
            let rule = style::snap(g, Bounds::from_corners(b.origin, point(b.left() + px(QUIET_RULE), b.bottom())));
            style::fill_rect(g, rule, style::c(tone.rule_ink(&p)));
            g.agent(agent::Node { role: "Status", name: Some(name.clone()), value: (!value.is_empty()).then(|| value.clone()), bounds: b, enabled: true, ..Default::default() });
        })
        .paint_key(style::key(("quiet-banner", tone, &title, &detail)))
        .absolute()
        .inset_0();
        let mut words = div().flex().flex_col().gap(px(QUIET_UNDER)).flex_1().min_w_0();
        let (drawn_title, drawn_detail) = self.drawn;
        if !title.is_empty() {
            words = words.child(drawn_title.unwrap_or_else(|| StringView::new(title).bold(true).wrap(true).into_element()));
        }
        if !detail.is_empty() {
            words = words.child(drawn_detail.unwrap_or_else(|| StringView::new(detail).wrap(true).into_element()));
        }
        let mut row = div().flex().flex_row().items_start().gap(px(m::SPACING)).w_full().py(px(1.0)).pl(px(Self::QUIET_INSET)).child(words);
        if let Some(t) = self.trailing {
            row = row.child(div().flex_shrink_0().child(t));
        }
        div().relative().w_full().child(back).child(row)
    }
}

/// A question asked in place, beside what it is about (a list's Remove
/// Account, confirmed under the list): BeOS's alert set into the view.
/// `tone`'s 32-point mark (a note's "info", a warning's "warning", a
/// failure's "stop": the alerts' own icons), a bold title, the
/// consequence under it, and `actions` (a [`button_row`](super::button_row),
/// the safe answer the default) on the right under them, on the panel
/// lifted a step ([`Tone::fill`]) in a 1-point frame of the tone's ink.
/// Its words wrap: it is as tall as they take. An empty line in `detail`
/// parts two paragraphs (a single line end stays a line break). Agents
/// read it as an "Alert" named by its title, the whole of `detail` its
/// value.
pub fn alert_card(tone: Tone, title: impl Into<SharedString>, detail: impl Into<SharedString>, actions: Element) -> Element {
    card(tone, title.into(), detail.into(), Some(actions), None)
}

/// Keep the Save panel's buttons in view. A question may contain a
/// whole path, longer than a tip can show. Let the text scroll then.
pub(crate) fn panel_card(tone: Tone, title: SharedString, detail: SharedString, actions: Element, room: (f32, f32), scroll: &mut Option<olo_interface::ScrollHandle>) -> Element {
    let width = (room.0 - 3.0 * m::SPACING - MARK).max(1.0);
    let height = (room.1 - 2.0 * m::SPACING - 2.0 * m::TIGHT - m::CONTROL_HEIGHT).max(MARK);
    let heading = StringView::new(title.clone()).bold(true).lines_at(width);
    let paragraphs: f32 = detail.split("\n\n").map(|text| m::TIGHT + crate::tip::paragraph_height(text, width)).sum();
    let overflow = if (heading as f32 * style::PLAIN_SIZE * style::LINE_HEIGHT).ceil() + paragraphs > height {
        Some((scroll.get_or_insert_default().clone(), height))
    } else {
        *scroll = None;
        None
    };
    card(tone, title, detail, Some(actions), overflow)
}

/// [`alert_card`] with nothing to press (an import stopped part-way, with
/// no undo backup to show): no button row, its words ending a margin
/// (`m::SPACING`) above its lower edge.
pub fn alert_card_plain(tone: Tone, title: impl Into<SharedString>, detail: impl Into<SharedString>) -> Element {
    card(tone, title.into(), detail.into(), None, None)
}

fn card(tone: Tone, title: SharedString, detail: SharedString, actions: Option<Element>, overflow: Option<(olo_interface::ScrollHandle, f32)>) -> Element {
    let (name, value) = (title.clone(), detail.clone());
    let back = canvas(move |g, b| {
        let p = theme::palette();
        style::fill_rect(g, b, style::c(tone.fill(&p)));
        style::frame_rect(g, b, tone.ink(&p));
        // The mark shares the title's top inset. Wrapping the detail or
        // adding a row of buttons below it leaves the mark in place.
        let side = px(MARK + 2. * m::SPACING);
        crate::review::band(g, Bounds::new(b.origin, olo_interface::size(side, side)));
        g.agent(agent::Node { role: "Alert", name: Some(name.clone()), value: Some(value.clone()), bounds: b, enabled: true, ..Default::default() });
    })
    .paint_key(style::key(("alert-card", tone, &title, &detail)))
    .absolute()
    .inset_0();
    // (A failure's is the alerts' stop icon here, never the banner's cross.)
    let mark = canvas(move |g, b| match tone {
        Tone::Failure => _ = icons::paint(g, Bounds::centered_at(b.center(), olo_interface::size(px(MARK), px(MARK))), "stop"),
        _ => verdict_mark(g, b, tone, MARK, &theme::palette()),
    })
    .paint_key(style::key(("alert-card-mark", tone)))
    .w(px(MARK))
    .h(px(MARK))
    .flex_shrink_0();
    let p = theme::palette();
    let ink = style::c(tone.words_ink(&p));
    let column = || div().flex().flex_col().gap(px(m::TIGHT)).min_w_0();
    let mut words = column().child(StringView::new(title).bold(true).wrap(true).color(style::c(tone.title_ink(&p))));
    if detail.contains("\n\n") {
        for paragraph in detail.split("\n\n") {
            words = words.child(StringView::new(paragraph.to_string()).wrap(true).color(ink));
        }
    } else {
        words = words.child(StringView::new(detail).wrap(true).color(ink));
    }
    if let Some((scroll, height)) = overflow {
        let text = super::ScrollView::new(&scroll).border(false).vertical_bar_gap(m::TIGHT).child(words.w_full());
        words = column().child(div().w_full().h(px(height)).child(text));
    }
    words = words.flex_1();
    if let Some(actions) = actions {
        words = words.child(div().pt(px(m::TIGHT)).w_full().child(actions));
    }
    let row = div().flex().flex_row().items_start().gap(px(m::SPACING)).w_full().p(px(m::SPACING)).child(mark).child(words);
    div().relative().w_full().child(back).child(row).into_element()
}

/// What a box over a terminal is drawn on, as large as the box. Agents
/// read it as a Status that says `name`.
fn raised_back(name: SharedString) -> Element {
    let key = style::key(&name);
    canvas(move |g, b| {
        let p = theme::palette();
        // (Edged as a button is, a line round it and a bevel inside: the
        // bevel alone hardly showed in dark.)
        style::fill_rect(g, b, style::c(p.panel_background));
        style::frame_rect(g, b, style::shade(&p, p.panel_background, 1.6));
        style::bevel(g, style::inset(g, b, 1.0), style::c(p.shine), style::shade(&p, p.panel_background, 1.2));
        g.agent(agent::Node { role: "Status", name: Some(name.clone()), bounds: b, enabled: true, ..Default::default() });
    })
    .paint_key(key)
    .absolute()
    .inset_0()
}

/// A word about what a terminal shows, over it in the panel of
/// [`countdown_box`] and with nothing to press: `lead` (a mark) beside
/// `text`, which wraps to `width` points where it is given. Clicks and
/// the wheel go to the terminal beneath.
pub(super) fn note_box(lead: Element, text: SharedString, width: Option<f32>) -> Element {
    let back = raised_back(text.clone());
    let words = match width {
        Some(width) => div().w(px(width)).child(StringView::new(text).wrap(true)).into_element(),
        None => StringView::new(text).into_element(),
    };
    div().relative().flex().flex_row().items_center().gap(px(m::MARK_GAP)).p(px(m::TIGHT)).child(back).child(lead).child(words).into_element()
}

/// The app updates this countdown as it approaches a decision. The
/// raised panel shows `lead` (a mark), `text` ("Yes in 12 s") and a Stop
/// button. Stop moves below the words when space runs short. Agents
/// read the countdown as a Status and Stop as a button.
pub fn countdown_box(lead: Option<Element>, text: SharedString, id: SharedString, on_stop: impl Fn(&olo_interface::ClickEvent, &mut olo_interface::WindowCx) + 'static) -> Element {
    countdown_box_about(lead, text, None, None, id, on_stop)
}

/// [`countdown_box`], with what it will answer on a line of its own
/// under its words (`about`: the words, and the most points they may
/// take, cut where a word ends past that), small and dim: a countdown
/// whose question nothing on the screen shows (Olo Agent Armada's over a
/// request its harness's hook holds, its box not drawn yet). Agents read
/// both in its Status's name. Set over a grid of rows (a terminal's),
/// `row` is a row's height: the box is then whole rows tall, its parts
/// centred in it (padded a little less or more than its own), so set on
/// a row's top it covers whole rows and cuts none at its edges.
pub fn countdown_box_about(
    lead: Option<Element>,
    text: SharedString,
    about: Option<(SharedString, f32)>,
    row: Option<f32>,
    id: SharedString,
    on_stop: impl Fn(&olo_interface::ClickEvent, &mut olo_interface::WindowCx) + 'static,
) -> Element {
    let name: SharedString = match &about {
        Some((about, _)) => format!("{text}: {about}").into(),
        None => text.clone(),
    };
    let back = raised_back(name);
    // A single line and its button share one height and baseline.
    // With a second line, center the small button beside both lines.
    let stop = crate::widgets::Button::new("Stop").id(id).on_click(on_stop);
    let stop = if about.is_some() { stop.small() } else { stop.min_width(0.0) };
    let mut words = div().flex().flex_row().items_center().gap(px(m::MARK_GAP));
    if let Some(lead) = lead {
        words = words.child(lead);
    }
    let words = words.child(StringView::new(text));
    // Stop fits inside the height of the words and any detail below them.
    let parts = m::CONTROL_HEIGHT + if about.is_some() { m::LABEL_ROW } else { 0.0 };
    let words = match about {
        // (As wide as its words, to its most: a cut line is given its width.)
        Some((about, most)) => {
            let width = f32::from(style::text_width(about.clone(), style::SMALL_SIZE, style::ui_font(olo_interface::FontWeight::NORMAL))).ceil().min(most);
            div().flex().flex_col().child(words).child(div().w(px(width)).child(StringView::new(about).small(true).dim(true).cut_words(true).height(m::LABEL_ROW))).into_element()
        }
        None => words.flex_shrink_0().into_element(),
    };
    // A program behind the countdown can act on a single mouse press.
    use olo_interface::InteractiveElement as _;
    let panel = div().relative().occlude().flex().flex_row().items_center().gap(px(m::LABEL_GAP)).child(back).child(words).child(stop);
    match row.filter(|r| *r >= 1.0) {
        // (The fewest rows that leave its parts 4 points at least above and below.)
        Some(row) => panel.px(px(m::TIGHT)).h(px(((parts + 8.0) / row).ceil() * row)).into_element(),
        // Keep the decision and its time together when Stop needs a second line.
        None => panel.min_w_0().flex_wrap().justify_end().gap_y(px(m::TIGHT)).p(px(m::TIGHT)).into_element(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pressing_stop_does_not_also_click_the_terminal() {
        crate::test_language::in_language("ru", countdown_clicks);
    }

    fn countdown_clicks() {
        use crate::lint::{DRAWN_GUARD, Lint, drawn, until_drawn};
        use crate::widgets::agent_marks::{auto_answer_said, auto_approve_in_pane};
        use olo_interface::{Cx, InteractiveElement as _, MouseButton, View};
        use std::sync::mpsc;

        struct Pane(mpsc::Sender<&'static str>);
        impl View for Pane {
            type Message = ();
            fn body(&mut self, cx: &mut Cx<Self>) -> Element {
                let (down, up, stop) = (self.0.clone(), self.0.clone(), self.0.clone());
                let terminal = div().size_full().on_mouse_down(MouseButton::Left, move |_, _| down.send("press").unwrap()).on_mouse_up(MouseButton::Left, move |_, _| up.send("release").unwrap());
                let timer = auto_approve_in_pane(15, f32::from(cx.viewport_size().width), "stop", move |_, _| stop.send("stop").unwrap());
                div().relative().size_full().child(terminal).child(timer)
            }
        }

        let _lint = Lint::new();
        let (tx, rx) = mpsc::channel();
        let window = crate::open_window(crate::WindowOptions::new("Countdown", 460., 200.), move |_| Pane(tx));
        let words = auto_answer_said(15, true, true);
        for scale in [1.25, 1.5, 1.75, 2., 1.] {
            drawn(&window, move |cx| cx.set_headless_scale(scale));
            until_drawn(&window, "the countdown to take the display scale", move |_, cx| cx.scale_factor() == scale && !cx.resize_pending() && !cx.commit_held());
            let lines = drawn(&window, crate::review::drawn_lines);
            let baseline = |text: &str| {
                let (_, y, _) = lines.iter().find(|(s, ..)| s == text).unwrap_or_else(|| panic!("missing {text} in {lines:?}"));
                (y * scale).round() as i32
            };
            assert_eq!(baseline(&words), baseline(crate::words::tr("Stop")), "at {scale}×");
        }
        // At Terminal's minimum width, the old box cut off the start of “Да”.
        drawn(&window, |cx| cx.resize_window(olo_interface::size(px(200.), px(200.))));
        until_drawn(&window, "the narrow terminal", |_, cx| cx.viewport_size().width == px(200.) && !cx.resize_pending() && !cx.commit_held());
        let nodes = drawn(&window, |cx| crate::agent::tree(cx).nodes);
        let timer = nodes.iter().find(|n| n.role == "Status" && n.name.as_deref() == Some(words.as_str())).unwrap();
        let stop = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(crate::words::tr("Stop"))).unwrap();
        let answer = nodes.iter().find(|n| n.role == "Label" && n.name.as_deref() == timer.name.as_deref()).unwrap();
        assert!(answer.x >= timer.x && answer.x + answer.width <= timer.x + timer.width && answer.y + answer.height <= stop.y, "{answer:?} beside {stop:?}");
        assert!(timer.x >= m::SPACING && timer.x + timer.width <= 200. - m::SPACING, "{timer:?}");
        assert!(stop.x >= timer.x && stop.x + stop.width <= timer.x + timer.width && stop.y + stop.height <= timer.y + timer.height, "{stop:?} in {timer:?}");
        for at in [point(px(stop.x + stop.width / 2.), px(stop.y + stop.height / 2.)), point(px(15.), px(150.))] {
            drawn(&window, move |cx| cx.headless_click(at)).recv_timeout(DRAWN_GUARD).unwrap();
        }
        drawn(&window, |_| ());
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), ["stop", "press", "release"]);
        window.close();
    }

    /// It lies over a question that the person is to read and answer. In
    /// a narrow pane its words stay inside it, and a click or a turn of
    /// the wheel on it is the program's.
    #[test]
    fn a_note_over_a_terminal_fits_the_pane_and_takes_no_click() {
        use crate::lint::{DRAWN_GUARD, Lint, drawn, until_drawn};
        use crate::widgets::agent_marks::auto_approve_unseen_in_pane;
        use olo_interface::{Cx, InteractiveElement as _, MouseButton, View};
        use std::sync::mpsc;

        struct Pane(mpsc::Sender<()>, bool);
        impl View for Pane {
            type Message = ();
            fn body(&mut self, cx: &mut Cx<Self>) -> Element {
                let pressed = self.0.clone();
                let terminal = div().size_full().on_mouse_down(MouseButton::Left, move |_, _| pressed.send(()).unwrap());
                div().relative().size_full().child(terminal).child(auto_approve_unseen_in_pane(f32::from(cx.viewport_size().width), self.1))
            }
        }

        let _lint = Lint::new();
        let part = [(700., "Auto Approve can’t see all of this question, so it’s yours to answer."), (400., "Too long for Auto Approve"), (200., "Too long for Auto Approve")];
        let edit = [
            (700., "Auto Approve can’t see this edit, so it’s yours to answer. Ctrl+A shows it."),
            (430., "Auto Approve can’t see this edit, so it’s yours to answer."),
            (200., "Auto Approve can’t see this edit"),
        ];
        for (of_an_edit, notes) in [(false, part), (true, edit)] {
            let (tx, rx) = mpsc::channel();
            let window = crate::open_window(crate::WindowOptions::new("Note", 700., 200.), move |_| Pane(tx, of_an_edit));
            for (width, says) in notes {
                drawn(&window, move |cx| cx.resize_window(olo_interface::size(px(width), px(200.))));
                until_drawn(&window, "the pane's width", move |_, cx| cx.viewport_size().width == px(width) && !cx.resize_pending() && !cx.commit_held());
                let nodes = drawn(&window, |cx| crate::agent::tree(cx).nodes);
                let said = |status: bool| nodes.iter().find(|n| (n.role == "Status") == status && n.name.as_deref() == Some(says)).unwrap_or_else(|| panic!("“{says}” at {width}: {nodes:?}"));
                let (note, words) = (said(true), said(false));
                assert!(note.x >= m::SPACING && note.x + note.width <= width - m::SPACING, "at {width}: {note:?}");
                assert!(words.x > note.x && words.x + words.width <= note.x + note.width && words.y >= note.y && words.y + words.height <= note.y + note.height, "at {width}: {words:?} in {note:?}");
                let middle = point(px(note.x + note.width / 2.), px(note.y + note.height / 2.));
                drawn(&window, move |cx| cx.headless_click(middle)).recv_timeout(DRAWN_GUARD).unwrap();
                drawn(&window, |_| ());
                assert_eq!(rx.try_iter().count(), 1, "the terminal's click at {width}");
            }
            window.close();
        }
    }

    #[test]
    fn an_alerts_icon_is_judged_beside_the_words_above_its_actions() {
        use crate::{
            lint,
            widgets::{Button, button_row},
        };
        use olo_interface::{Cx, View};
        use olo_kit_base::layout_review::{Parts, review};

        struct Warning;
        impl View for Warning {
            type Message = ();
            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                let actions = button_row().child(Button::new("OK"));
                div().flex().flex_col().w_full().child(alert_card(Tone::Warning, "Temporary files", "The temporary folder setting was refused.", actions))
            }
        }

        let _lint = lint::Lint::new();
        let window = crate::open_window(crate::WindowOptions::new("Warning", 570., 160.), |_| Warning);
        for scale in [1., 1.25, 1.5, 1.75, 2.] {
            lint::drawn(&window, move |cx| cx.set_headless_scale(scale));
            lint::until_drawn(&window, "the warning icon", move |_, cx| cx.scale_factor() == scale && icons::bitmap("warning", (MARK * scale).round() as u32).is_some());
            let mut card = lint::drawn(&window, crate::review::drawn_parts);
            let off = |p: &Parts| review(p, 570., 160., scale).into_iter().filter(|f| f.kind == "off-centre").count();
            let normal = off(&card);
            // Move only the icon in the recorded picture.
            let icon = card.icons.iter_mut().find(|i| i.whole && i.rect.height() == MARK).expect("complete warning icon");
            icon.rect.min.y += 4.;
            icon.rect.max.y += 4.;
            assert_eq!((normal, off(&card)), (0, 1), "warning icon at {scale}×");
        }
        window.close();
    }

    /// A banner's words read on its own fill in every look the kit is checked in (light,
    /// dark, night), whatever its tone (a note's and a warning's, and every tone's set
    /// inline): 4.5:1 at least (`olo_theme::contrast`), and the warning's title is in a
    /// warning's ink, not the panel's. (Fault: amber words on an amber tint, or a note's
    /// grey on its grey, too faint to read.)
    #[test]
    fn a_notes_and_a_warnings_words_read_on_their_fill() {
        for (look, p) in crate::lint::looks() {
            for tone in [Tone::Note, Tone::Warning, Tone::Success, Tone::Failure] {
                let fill = tone.fill(&p);
                for (what, ink) in [("title", tone.title_ink(&p)), ("words", tone.words_ink(&p))] {
                    let ratio = olo_theme::contrast(ink, fill);
                    assert!(ratio >= 4.5, "{look}: a {tone:?}'s {what} {} on {} is {ratio:.2}:1", olo_theme::to_hex(ink), olo_theme::to_hex(fill));
                }
            }
            assert_ne!(Tone::Warning.title_ink(&p), Tone::Warning.words_ink(&p), "{look}: a warning's title isn't in a warning's ink");
        }
    }
}
