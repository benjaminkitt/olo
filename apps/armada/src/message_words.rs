//! A message's words as the app draws them, beside the message bar and in Activity's preview:
//! paragraphs with their line breaks as typed, lists, `code`, code blocks and web links. Any
//! other markup shows as it was typed. A long one shows its first lines, and the rest where it
//! is once asked for.

use std::ops::Range;

use olo_armada_proto::message_words::{DEEPEST, Piece, on_one_line, pieces};
use olo_armada_proto::pin_view::links::{self, Target};
use olo_armada_proto::pin_view::shown;
use olo_kit::widgets::{LinkKind, LinkLook, LinkText, StringView, Words, WordsLink, link_text, words_rows};

use super::*;

/// The most lines a message shows until the rest is asked for.
pub(crate) const MOST_LINES: usize = 12;
/// The widest a line of words is, so that it stays readable in a wide window.
pub(crate) const WIDEST: f32 = 640.0;
/// Between two blocks. A list's items are on consecutive lines.
const BETWEEN: f32 = m::TIGHT;
/// The middle of an item's bullet, and where its words are.
const BULLET_AT: f32 = 5.0;
const ITEM_WORDS: f32 = 12.0;
/// From an item's number to its words.
const AFTER_NUMBER: f32 = 5.0;
/// Inside a code block's ground.
const CODE_INSET: (f32, f32) = (m::SPACING / 1.5, m::TIGHT);
/// How far in the words of "Show 36 More Lines" are, after its latch.
const MORE_WORDS: f32 = 14.0;
/// The most links one message has. The rest show as written.
const MOST_LINKS: usize = 200;

/// A piece of a message.
#[derive(Clone, Debug, Default, PartialEq)]
struct Block {
    words: Words,
    /// How many lists it is in, and the number it has in the last one, as typed.
    depth: usize,
    item: Option<Option<String>>,
    code: bool,
}

impl Block {
    fn is_item(&self) -> bool {
        self.item.is_some()
    }
}

/// `raw` in blocks.
fn blocks_of(raw: &str) -> Vec<Block> {
    let mut left = MOST_LINKS;
    let block = |p: Piece| {
        let words = if p.code { Words { text: shown(&p.words, MOST_CHARACTERS, true).0, ..Words::default() } } else { words_of(&p.words, &mut left) };
        Block { words, depth: p.depth, item: p.item, code: p.code }
    };
    pieces(raw).into_iter().map(block).collect()
}

/// More characters than a message has.
const MOST_CHARACTERS: usize = 1 << 24;

/// A paragraph's words: its web links and its `code` found, spending of the links it may
/// still have. A link isn't looked for in code.
fn words_of(raw: &str, left: &mut usize) -> Words {
    let mut out = Words::default();
    let mut plain = 0;
    let mut at = 0;
    while let Some(tick) = raw[at..].find('`').map(|i| at + i) {
        let run = raw[tick..].bytes().take_while(|b| *b == b'`').count();
        let (inside, mark) = (tick + run, &raw[tick..tick + run]);
        // (Closed by a run as long.)
        let mut end = None;
        let mut from = inside;
        while let Some(next) = raw[from..].find('`').map(|i| from + i) {
            let len = raw[next..].bytes().take_while(|b| *b == b'`').count();
            if len == mark.len() {
                end = Some(next);
                break;
            }
            from = next + len;
        }
        // (In the words of a link, `[`refund.rs`](https://…)`: the link's.)
        let in_link = raw[..tick].ends_with('[') && end.is_some_and(|end| raw[end + run..].starts_with("]("));
        let Some(end) = end.filter(|_| !in_link) else {
            at = end.map_or(inside, |end| end + run);
            continue;
        };
        with_links(&raw[plain..tick], left, &mut out);
        let code = raw[inside..end].strip_prefix(' ').and_then(|s| s.strip_suffix(' ')).filter(|s| !s.trim().is_empty()).unwrap_or(&raw[inside..end]);
        let start = out.text.len();
        out.text.push_str(&shown(code, MOST_CHARACTERS, false).0);
        out.code.push(start..out.text.len());
        (at, plain) = (end + run, end + run);
    }
    with_links(&raw[plain..], left, &mut out);
    out
}

/// `raw` added to `out`, its web links found.
fn with_links(raw: &str, left: &mut usize, out: &mut Words) {
    let found = links::linked(raw, MOST_CHARACTERS, true, left, &|target| matches!(target, Target::Web { .. }));
    let mut sites = found.sites.iter().peekable();
    let mut at = 0;
    for link in &found.links {
        // (The words up to it, the host said after the last one in them.)
        words_between(&found.text, at..link.range.start, &mut sites, out);
        at = link.range.end;
        let words = &found.text[link.range.clone()];
        // (Code as a link's words, [`refund.rs`](https://…): in its face, without its marks.)
        let code = words.strip_prefix('`').and_then(|w| w.strip_suffix('`')).filter(|w| !link.written && !w.is_empty());
        let start = out.text.len();
        out.text.push_str(code.unwrap_or(words));
        let range = start..out.text.len();
        if code.is_some() {
            out.code.push(range.clone());
        }
        let Target::Web { opens, written, host, idn } = &link.target else { continue };
        out.links.push(WordsLink { range, target: opens.clone().into(), tip: pins::web_tip(written, host, *idn).into(), kind: LinkKind::Web, written: link.written });
    }
    words_between(&found.text, at..found.text.len(), &mut sites, out);
}

/// `text`'s bytes `at`, no link among them, added to `out` with the hosts said in them.
fn words_between<'a>(text: &str, at: Range<usize>, sites: &mut std::iter::Peekable<impl Iterator<Item = &'a Range<usize>>>, out: &mut Words) {
    let by = out.text.len();
    out.text.push_str(&text[at.clone()]);
    while let Some(site) = sites.next_if(|s| s.end <= at.end) {
        out.quiet.push(site.start - at.start + by..site.end - at.start + by);
    }
}

/// The first `to` bytes of `words`.
fn first_of(words: &Words, to: usize) -> Words {
    let text = words.text[..to].trim_end().to_owned();
    let to = text.len();
    let cut = |ranges: &[Range<usize>]| ranges.iter().filter(|r| r.start < to).map(|r| r.start..r.end.min(to)).collect();
    let links = words.links.iter().filter(|l| l.range.start < to).map(|l| WordsLink { range: l.range.start..l.range.end.min(to), written: l.written && l.range.end <= to, ..l.clone() }).collect();
    Words { links, quiet: cut(&words.quiet), code: cut(&words.code), text }
}

/// A message's first words, on one line: what stands for it where it isn't shown whole. (Of
/// its first few hundred characters, no more is read.)
pub(crate) fn first_words(raw: &str) -> String {
    const READ: usize = 1200;
    let start = raw.trim_start();
    let end = start.char_indices().nth(READ).map_or(start.len(), |(i, _)| i);
    on_one_line(blocks_of(&start[..end]).iter().map(|b| &b.words.text)).chars().take(400).collect()
}

/// What a [`MessageWords`] tells its owner.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum MessageWordsEvent {
    /// The rest of it shows from now on.
    Unfolded,
}

pub(crate) enum MessageWordsMsg {
    Unfold,
}

/// One message's words.
pub(crate) struct MessageWords {
    id: SharedString,
    raw: String,
    blocks: Vec<Block>,
    width: f32,
    surface: olo_theme::Rgba,
    ink: Hsla,
    scroll: Option<olo_kit::ScrollHandle>,
    /// Its first lines alone.
    folded: bool,
    /// The blocks with links or code in them, each drawn by a view of its own.
    linked: Vec<Option<Child<LinkText>>>,
    /// Each block's lines, for the width they were counted at.
    rows: Option<(u64, Vec<Vec<usize>>)>,
}

impl MessageWords {
    /// `id` tells its links from the window's others. `folds`: a long one shows its first
    /// lines until the rest is asked for.
    pub(crate) fn new(id: impl Into<SharedString>, folds: bool, scroll: Option<&olo_kit::ScrollHandle>) -> MessageWords {
        let p = theme::palette();
        MessageWords {
            id: id.into(),
            raw: String::new(),
            blocks: Vec::new(),
            width: 0.0,
            surface: p.document_background,
            ink: style::c(p.document_text),
            scroll: scroll.cloned(),
            folded: folds,
            linked: Vec::new(),
            rows: None,
        }
    }

    /// Its words, how wide they are drawn and what is under them, told each time its owner
    /// draws.
    pub(crate) fn set(&mut self, raw: &str, width: f32, surface: olo_theme::Rgba, cx: &mut Cx<Self>) {
        let (width, ink) = (width.clamp(1.0, WIDEST), style::c(theme::palette().document_text));
        if self.raw == raw && self.width == width && self.surface == surface && self.ink == ink {
            return;
        }
        if self.raw != raw {
            self.raw = raw.to_owned();
            self.blocks = blocks_of(raw);
            self.linked = self.blocks.iter().map(|_| None).collect();
            self.rows = None;
        }
        (self.width, self.surface, self.ink) = (width, surface, ink);
        cx.invalidate();
    }

    /// Where each block's words are, from the left.
    fn places(&self) -> Vec<f32> {
        let mut at = [0.0_f32; DEEPEST + 1];
        // (A list's numbers are in one column, as wide as its widest.)
        let wide = |depth: usize| {
            let widest = self.blocks.iter().filter(|b| b.depth == depth).filter_map(|b| b.item.as_ref()?.as_deref()).map(text_width).fold(0.0, f32::max);
            if widest > 0.0 { (widest + AFTER_NUMBER).ceil().max(ITEM_WORDS) } else { ITEM_WORDS }
        };
        for depth in 1..=DEEPEST {
            at[depth] = at[depth - 1] + if self.blocks.iter().any(|b| b.depth == depth) { wide(depth) } else { ITEM_WORDS };
        }
        self.blocks.iter().map(|b| at[b.depth.min(DEEPEST)]).collect()
    }

    fn look(&self, block: &Block, at: f32) -> LinkLook {
        let inset = if block.code { 2.0 * CODE_INSET.0 } else { 0.0 };
        LinkLook { mono: block.code, ink: Some(self.ink), surface: Some(self.surface), width: (self.width - at - inset).max(1.0), unlabelled: true, ..LinkLook::default() }
    }

    /// Each block's lines at the width there is now, counted once.
    fn rows(&mut self, places: &[f32]) -> Vec<Vec<usize>> {
        let key = style::key(("message-rows", self.width.to_bits(), &self.raw));
        if let Some((k, rows)) = &self.rows
            && *k == key
        {
            return rows.clone();
        }
        let rows: Vec<Vec<usize>> = self.blocks.iter().zip(places).map(|(b, at)| words_rows(&b.words, &self.look(b, *at))).collect();
        self.rows = Some((key, rows.clone()));
        rows
    }
}

fn text_width(text: &str) -> f32 {
    f32::from(style::text_width(SharedString::from(text.to_owned()), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL)))
}

impl View for MessageWords {
    type Message = MessageWordsMsg;

    fn message(&mut self, message: MessageWordsMsg, cx: &mut Cx<Self>) {
        let MessageWordsMsg::Unfold = message;
        self.folded = false;
        cx.emit(MessageWordsEvent::Unfolded);
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let places = self.places();
        let mut left = usize::MAX;
        let mut more = 0;
        let rows = if self.folded { self.rows(&places) } else { Vec::new() };
        let lines: usize = rows.iter().map(Vec::len).sum();
        if lines > MOST_LINES {
            (left, more) = (MOST_LINES, lines - MOST_LINES);
        }
        let mut col = div().flex().flex_col().w(px(self.width));
        for i in 0..self.blocks.len() {
            if left == 0 {
                break;
            }
            let block = &self.blocks[i];
            let words = match rows.get(i) {
                Some(rows) if rows.len() > left => first_of(&block.words, rows[left]),
                _ => block.words.clone(),
            };
            left -= rows.get(i).map_or(0, Vec::len).min(left);
            let gap = if i == 0 || (block.is_item() && self.blocks[i - 1].is_item()) { 0.0 } else { BETWEEN };
            let look = self.look(block, places[i]);
            let drawn = if words.links.is_empty() && words.code.is_empty() {
                StringView::new(words.text).mono(block.code).color(self.ink).wrap(true).unlabelled().into_element()
            } else {
                let view = match &self.linked[i] {
                    Some(view) => view,
                    None => {
                        let view = link_text(cx, format!("{} words {i}", self.id));
                        if let Some(scroll) = self.scroll.clone() {
                            view.update(cx, |v, _| v.reveal_in(&scroll));
                        }
                        self.linked[i].insert(view)
                    }
                };
                view.update(cx, |v, cx| v.set(words, look, cx));
                view.element()
            };
            let mut row = div().relative().w_full().pl(px(places[i])).mt(px(gap));
            if block.code {
                // (Its ground is the panel's own colour, drawn faintly on the well.)
                let ground = olo_theme::mix(self.surface, p.panel_background, 0.55);
                row = row.child(div().w_full().px(px(CODE_INSET.0)).py(px(CODE_INSET.1)).bg(style::c(ground)).child(drawn));
            } else {
                row = row.child(drawn);
            }
            if let Some(number) = &block.item {
                row = row.child(item_mark(number.clone(), places[i], self.ink));
            }
            col = col.child(row);
        }
        if more > 0 {
            let label = olo_kit::words::count(more as u64, "Show 1 More Line", "Show {n} More Lines");
            col = col.child(div().mt(px(BETWEEN)).child(more_link(label, self.surface).on_click(cx.msg_with(|_| MessageWordsMsg::Unfold))));
        }
        col.into_element()
    }
}

/// An item's bullet, or its number, before its words at `words_at`, on their first line.
fn item_mark(number: Option<String>, words_at: f32, ink: Hsla) -> Element {
    let line = style::PLAIN_SIZE * style::LINE_HEIGHT;
    let key = style::key(("message-item", &number, style::ink_key(Some(ink))));
    let (left, w) = if number.is_some() { (0.0, words_at) } else { (words_at - ITEM_WORDS, ITEM_WORDS) };
    canvas(move |g, b| match &number {
        Some(number) => {
            let font = style::ui_font(FontWeight::NORMAL);
            let baseline = style::paragraph_baseline(g, b.top(), line, style::PLAIN_SIZE, font.clone());
            style::label_on_baseline(g, b.right() - px(AFTER_NUMBER), baseline, style::Align::Right, number.clone(), style::PLAIN_SIZE, font, ink);
        }
        None => style::dot(g, point(b.left() + px(BULLET_AT), b.center().y), 4.0, ink),
    })
    .paint_key(key)
    .absolute()
    .left(px(left))
    .top(px(0.0))
    .w(px(w))
    .h(px(line))
    .into_element()
}

/// A link with a latch before its words that opens what it says in place.
fn more_link(label: String, surface: olo_theme::Rgba) -> olo_kit::widgets::Control {
    let w = (MORE_WORDS + text_width(&label)).ceil();
    let shown = label.clone();
    olo_kit::widgets::control("show more lines", w, m::LABEL_ROW, move |g, b, state| {
        let p = theme::palette();
        let ink = style::link_ink(&p, surface);
        let latch = Bounds::new(b.origin, size(px(m::TIGHT + 2.0), b.size.height));
        style::latch(g, latch, false, ink);
        let r = style::label(g, b.left() + px(MORE_WORDS), b.center().y, style::Align::Left, shown.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), ink);
        if state.hovered || state.focused {
            let line = if state.focused { style::c(p.keyboard_navigation) } else { ink };
            style::hline(g, r.left(), r.right(), r.bottom() - px(1.0), line);
        }
    })
    .look((&label, surface))
    .pointing()
    .focusable()
    .agent("Button", label, None)
}
