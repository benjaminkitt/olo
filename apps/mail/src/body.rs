//! A message's words laid out to read (the engine's blocks, `rich`):
//! paragraphs at a reading size, headings larger and bold, list items
//! after their mark, preformatted text in the fixed-width face, rules
//! across, and what it quotes in from the left behind a bar, quieter,
//! deeper quotes further in. Links (the message's own, and the web and
//! mail addresses written out in plain text, `olo_kit::links`) are in
//! the look's link colour; a click opens one. Laid out once for a
//! width and kept ([`Laid`]); painted each frame. Which byte is under a
//! point, and where a range of the text is, for a selection.

use std::ops::Range;

use olo_kit::{Bounds, FontWeight, Hsla, Painter, Pixels, Point, TextRun, para::Para, point, px, size, style};
use olo_mail::rich::{Block, Kind};

/// The words' size: a little larger than a control's, to read.
pub const SIZE: f32 = 13.0;
/// A heading's.
pub const HEADING: f32 = 14.0;
/// How far in each depth of quote goes, and the bar's place in it.
const QUOTE_IN: f32 = 14.0;
/// A list item's text, after its mark.
const ITEM_IN: f32 = 16.0;

/// A block laid out.
pub struct Laid1 {
    /// Its top, and its text's left (in from the quote bars and marks).
    pub y: f32,
    pub x: f32,
    pub para: Option<Para>,
    pub kind: Kind,
    pub quote: u8,
    pub mark: Option<Para>,
    /// Its links: byte ranges of its text, and where each goes.
    pub links: Vec<(Range<usize>, String)>,
    /// Where its text starts in the whole text.
    pub start: usize,
    pub len: usize,
}

/// A message's blocks laid out for a width.
pub struct Laid {
    pub width: f32,
    pub h: f32,
    pub blocks: Vec<Laid1>,
    /// Every block's words, a line between (what Copy copies).
    pub text: String,
}

/// The links written out in `text` (the web, mail addresses), where a
/// block has none of its own there.
fn found_links(text: &str) -> Vec<(Range<usize>, String)> {
    olo_kit::links::find_with_policy(text, olo_kit::links::Policy::WebAndMail).into_iter().map(|l| (l.range, l.target)).collect()
}

/// A link's colour in the message: the look's link blue, and in dark a
/// lighter one, 7:1 on the page (at the 4.5:1 of code's, links read dim
/// among the words: Neon's look).
pub fn link_ink(p: &olo_theme::Palette) -> olo_theme::Rgba {
    let blue = p.syntax(olo_theme::Syntax::Link);
    if p.is_dark() { olo_theme::readable(blue, p.document_background, 7.0) } else { blue }
}

/// Between one item of a list and the next (a paragraph's is 8).
const ITEM_GAP: f32 = 2.0;

/// `blocks` laid out `width` wide, coloured from the palette `p`.
pub fn lay(blocks: &[Block], width: f32, p: &olo_theme::Palette) -> Laid {
    let ink = style::c(p.document_text);
    let quiet = style::secondary_text(p);
    let link = style::c(link_ink(p));
    let mut y = 0.0;
    let mut out: Vec<Laid1> = Vec::new();
    let mut text = String::new();
    let gap = (SIZE * 0.6).round();
    for (i, b) in blocks.iter().enumerate() {
        if i > 0 && !b.continuation {
            // (Inside a list, an item a line's pitch under the one before,
            // 20 points: at a paragraph's, 26, the bullets fell apart:
            // Opus's look.)
            let in_list = b.kind == Kind::Item && blocks[i - 1].kind == Kind::Item && blocks[i - 1].quote == b.quote;
            y += if b.kind == Kind::Heading {
                gap * 1.5
            } else if in_list {
                ITEM_GAP
            } else {
                gap
            };
            text.push('\n');
        }
        let x = f32::from(b.quote) * QUOTE_IN + if b.kind == Kind::Item { ITEM_IN } else { 0.0 };
        let start = text.len();
        if b.kind == Kind::Rule {
            out.push(Laid1 { y, x, para: None, kind: b.kind, quote: b.quote, mark: None, links: Vec::new(), start, len: 0 });
            y += 1.0;
            continue;
        }
        let size = if b.kind == Kind::Heading { HEADING } else { SIZE };
        let color = if b.quote > 0 { quiet } else { ink };
        let mut words = String::new();
        let mut runs: Vec<TextRun> = Vec::new();
        let mut links: Vec<(Range<usize>, String)> = Vec::new();
        for r in &b.runs {
            let at = words.len();
            words.push_str(&r.text);
            let weight = if b.kind == Kind::Heading {
                FontWeight::SEMIBOLD
            } else if r.bold {
                FontWeight::BOLD
            } else {
                FontWeight::NORMAL
            };
            let mut font = if b.kind == Kind::Pre { style::mono_font(weight) } else { style::ui_font(weight) };
            if r.italic {
                font.style = olo_kit::FontStyle::Italic;
            }
            let target = r.link.as_ref().filter(|url| olo_kit::links::Policy::WebAndMail.allows(url));
            let c = if target.is_some() { link } else { color };
            runs.push(TextRun { len: r.text.len(), font, color: c, background_color: None, underline: None, strikethrough: None, size: None });
            if let Some(url) = target {
                links.push((at..at + r.text.len(), url.clone()));
            }
        }
        // (Addresses written out, not linked by the message: links too.)
        for (range, url) in found_links(&words) {
            if !links.iter().any(|(r, _)| r.start < range.end && range.start < r.end) {
                recolour(&mut runs, range.clone(), link);
                links.push((range, url));
            }
        }
        let para = Para::new(&words, size, &runs, (width - x).max(40.0), None);
        let mark = (b.kind == Kind::Item && !b.mark.is_empty()).then(|| Para::plain(&b.mark, SIZE, style::ui_font(FontWeight::NORMAL), color, ITEM_IN, Some(1)));
        let h = para.h;
        text.push_str(&words);
        out.push(Laid1 { y, x, para: Some(para), kind: b.kind, quote: b.quote, mark, links, start, len: words.len() });
        y += h;
    }
    Laid { width, h: y.ceil(), blocks: out, text }
}

/// `runs` with bytes `range` in `color` (split where they must be).
fn recolour(runs: &mut Vec<TextRun>, range: Range<usize>, color: Hsla) {
    let mut out: Vec<TextRun> = Vec::with_capacity(runs.len() + 2);
    let mut at = 0;
    for r in runs.drain(..) {
        let (a, b) = (at, at + r.len);
        at = b;
        let (lo, hi) = (range.start.clamp(a, b), range.end.clamp(a, b));
        if lo >= hi {
            out.push(r);
            continue;
        }
        if lo > a {
            out.push(TextRun { len: lo - a, ..r.clone() });
        }
        out.push(TextRun { len: hi - lo, color, ..r.clone() });
        if b > hi {
            out.push(TextRun { len: b - hi, ..r });
        }
    }
    *runs = out;
}

/// `laid` painted with its top left at `at`; `selected` (bytes of its
/// whole text) behind its words.
pub fn paint(laid: &Laid, g: &mut Painter, at: Point<Pixels>, p: &olo_theme::Palette, selected: Option<Range<usize>>, focused: bool) {
    let bar = style::c(olo_theme::mix(p.document_background, p.panel_text, 0.22));
    let rule = style::c(olo_theme::mix(p.document_background, p.panel_text, 0.16));
    let line = style::hairline(g);
    for b in &laid.blocks {
        let top = at.y + px(b.y);
        // Its quotes' bars, a line down each depth at its left.
        if let Some(para) = &b.para {
            for d in 0..b.quote {
                let x = style::snap_coord(g, at.x + px(f32::from(d) * QUOTE_IN + 2.0));
                style::fill_rect(g, Bounds { origin: point(x, top), size: size(line * 2.0, px(para.h)) }, bar);
            }
        }
        if b.kind == Kind::Rule {
            style::hline(g, at.x + px(b.x), at.x + px(laid.width), style::snap_coord(g, top), rule);
            continue;
        }
        let origin = point(at.x + px(b.x), top);
        if let (Some(sel), Some(para)) = (&selected, &b.para) {
            let (lo, hi) = (sel.start.max(b.start), sel.end.min(b.start + b.len));
            if lo < hi {
                for r in para.rects_of(lo - b.start..hi - b.start) {
                    style::fill_rect(g, Bounds { origin: origin + r.origin, size: r.size }, style::selection_behind(p, focused));
                }
            }
        }
        if let Some(mark) = &b.mark {
            mark.paint(g, point(origin.x - px(ITEM_IN), top));
        }
        if let Some(para) = &b.para {
            para.paint(g, origin);
        }
    }
}

/// The block and its byte under `q` (from the drawing's top left).
fn hit(laid: &Laid, q: Point<Pixels>) -> Option<(usize, usize)> {
    let (x, y) = (f32::from(q.x), f32::from(q.y));
    for (i, b) in laid.blocks.iter().enumerate() {
        let Some(para) = &b.para else { continue };
        if y >= b.y && y < b.y + para.h {
            return para.index_at(point(px(x - b.x), px(y - b.y))).map(|at| (i, at));
        }
    }
    None
}

/// Where the link under `q` goes, if one is.
pub fn link_at(laid: &Laid, q: Point<Pixels>) -> Option<String> {
    let (i, at) = hit(laid, q)?;
    laid.blocks[i].links.iter().find(|(r, _)| r.contains(&at)).map(|(_, url)| url.clone())
}

/// The byte of the whole text nearest `q` (above the first block: its
/// start; past the last, the end).
pub fn index_at(laid: &Laid, q: Point<Pixels>) -> usize {
    let y = f32::from(q.y);
    if let Some((i, at)) = hit(laid, q) {
        return laid.blocks[i].start + at;
    }
    // Between blocks, or beside a line's end: the nearest edge.
    for b in &laid.blocks {
        let h = b.para.as_ref().map_or(1.0, |p| p.h);
        if y < b.y {
            return b.start;
        }
        if y < b.y + h {
            return if f32::from(q.x) < b.x { b.start } else { b.start + b.len };
        }
    }
    laid.text.len()
}

/// The word around byte `at` of the whole text.
pub fn word_at(text: &str, at: usize) -> Range<usize> {
    let at = at.min(text.len());
    let is_word = |c: char| c.is_alphanumeric() || c == '\'' || c == '’';
    let start = text[..at].char_indices().rev().take_while(|(_, c)| is_word(*c)).last().map_or(at, |(i, _)| i);
    let end = text[at..].char_indices().take_while(|(_, c)| is_word(*c)).last().map_or(at, |(i, c)| at + i + c.len_utf8());
    start..end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_only_offers_web_and_mail_links() {
        let written = "HTTPS://news.example/story file:///fixture/report.txt webcal://example.test/feed mailto:desk@example.test";
        let links: Vec<_> = found_links(written).into_iter().map(|(_, target)| target).collect();
        assert_eq!(links, ["HTTPS://news.example/story", "mailto:desk@example.test"]);
    }

    #[test]
    fn copying_a_long_paragraph_keeps_only_the_original_line_breaks() {
        let text = format!("{}last line", "On the water. ".repeat(320));
        let palette = olo_theme::looks::palette(olo_theme::looks::THEMES[0].id, olo_theme::ThemeMode::Light);
        for blocks in [olo_mail::rich::from_html(&format!("<p>{text}</p>")), olo_mail::rich::from_text(&text)] {
            let laid = lay(&blocks, 440.0, &palette);
            assert_eq!(laid.text, text);
        }
    }

    #[test]
    fn html_mail_links_can_put_the_recipient_in_the_query() {
        let blocks = olo_mail::rich::from_html(r#"<p><a href="mailto:?to=desk@example.org">Write</a> and <a href="file:///fixture/report.txt">Read</a></p>"#);
        let palette = olo_theme::looks::palette(olo_theme::looks::THEMES[0].id, olo_theme::ThemeMode::Light);
        let laid = lay(&blocks, 440.0, &palette);
        assert_eq!(laid.text, "Write and Read");
        assert_eq!(laid.blocks[0].links, [(0..5, "mailto:?to=desk@example.org".into())]);
    }

    #[test]
    fn words_and_runs() {
        assert_eq!(word_at("hello there world", 8), 6..11);
        assert_eq!(word_at("hello", 0), 0..5);
        assert_eq!(word_at("a  b", 2), 2..2);
        let font = style::ui_font(FontWeight::NORMAL);
        let red = style::c([255, 0, 0, 255]);
        let blue = style::c([0, 0, 255, 255]);
        let mut runs = vec![TextRun { len: 10, font: font.clone(), color: red, background_color: None, underline: None, strikethrough: None, size: None }];
        recolour(&mut runs, 3..6, blue);
        assert_eq!(runs.iter().map(|r| (r.len, r.color == blue)).collect::<Vec<_>>(), [(3, false), (3, true), (4, false)]);
    }

    /// A link in a message reads at 7:1 on the page in every dark look,
    /// and is still its look's blue in light.
    #[test]
    fn links_read_in_dark() {
        for t in olo_theme::looks::THEMES {
            let dark = olo_theme::looks::palette(t.id, olo_theme::ThemeMode::Dark);
            let ratio = olo_theme::contrast(link_ink(&dark), dark.document_background);
            assert!(ratio >= 6.95, "{}: links at {ratio:.2}:1 in dark", t.id);
            let light = olo_theme::looks::palette(t.id, olo_theme::ThemeMode::Light);
            assert_eq!(link_ink(&light), light.syntax(olo_theme::Syntax::Link), "{}", t.id);
        }
    }
}
