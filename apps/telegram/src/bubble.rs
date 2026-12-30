//! A message, laid out and painted: a balloon (ours on the right in a
//! tint of the keyboard's blue, theirs on the left on the card colour),
//! with who sent it in a group, what it forwards or answers, its picture
//! or file, its text (bold, italic, code, links, spoilers; emoji in
//! colour, as the kit draws them), its time (edited, read ticks,
//! views) and reactions under it. Stickers and a few emoji alone stand on
//! the background with no balloon; service messages are a pill in the
//! middle. Laying out is done once per message and width (`Laid`, cached
//! by the view); painting reads it.

use std::sync::Arc;

pub use olo_kit::para::{Line, Para, line, line_height};
pub use olo_kit::person::{color as peer_color, picture as avatar};
use olo_kit::{
    BorderStyle, Bounds, Corners, Font, FontStyle, FontWeight, Hsla, Painter, PathBuilder, Pixels, Point, RenderImage, StrikethroughStyle, TextAlign, TextRun, UnderlineStyle, hsla, point, px, quad,
    rgb, size,
    style::{self, Align},
    transparent_black, white,
};
use olo_tg::{Entity, EntityKind, Media, Message, Pending};

/// Message text's size.
pub const TEXT: f32 = 13.0;
/// The time and other small print.
pub const META: f32 = 10.5;
/// Inside a balloon.
pub const PAD: (f32, f32) = (10.0, 6.0);
pub const RADIUS: f32 = 12.0;
/// A corner where the balloon joins the next of the same sender's.
pub const JOINED: f32 = 4.0;
/// The widest a balloon gets.
pub const MAX_WIDTH: f32 = 460.0;
/// A sender's picture beside their balloons in a group.
pub const AVATAR: f32 = 32.0;
/// A sticker's box.
pub const STICKER: f32 = 168.0;
const REACTION_H: f32 = 24.0;

/// A rectangle in points (laid out from a message's top left).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct R {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl R {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> R {
        R { x, y, w, h }
    }

    pub fn right(&self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }

    pub fn at(&self, o: Point<Pixels>) -> Bounds<Pixels> {
        Bounds { origin: point(o.x + px(self.x), o.y + px(self.y)), size: size(px(self.w), px(self.h)) }
    }

    fn shift(self, dx: f32) -> R {
        R { x: self.x + dx, ..self }
    }
}

/// The colours of a conversation.
#[derive(Clone)]
pub struct Look {
    pub ground: Hsla,
    pub theirs: Hsla,
    pub theirs_edge: Hsla,
    pub ours: Hsla,
    pub ours_edge: Hsla,
    pub text: Hsla,
    pub dim: Hsla,
    /// What's quiet on what the person sent (its time and ticks, a file's
    /// size, a poll's votes): at least 4.5 to 1 on its blue, which `dim`,
    /// made for an incoming bubble and the ground, isn't.
    pub ours_dim: Hsla,
    pub link: Hsla,
    pub accent: Hsla,
    pub pill: Hsla,
    pub pill_text: Hsla,
    pub dark: bool,
}

impl Look {
    pub fn of(p: &olo_kit::palette::Palette) -> Look {
        let ink = style::card_ink(p);
        let dark = p.mode == olo_kit::palette::ThemeMode::Dark;
        let (_, card) = style::card_paper(p);
        let ours = olo_kit::palette::mix(card, p.keyboard_navigation, if dark { 0.30 } else { 0.15 });
        let ours = olo_kit::palette::readable(ours, p.document_text, 4.5);
        let link = olo_kit::palette::mix(p.keyboard_navigation, p.document_text, if dark { 0.0 } else { 0.15 });
        Look {
            ground: ink.gutter,
            theirs: ink.card,
            theirs_edge: ink.edge,
            ours: style::c(ours),
            ours_edge: style::c(olo_kit::palette::mix(ours, p.keyboard_navigation, 0.35)),
            text: ink.text,
            dim: ink.dim,
            ours_dim: style::c(olo_kit::palette::readable(olo_kit::palette::mix(ours, p.document_text, if dark { 0.72 } else { 0.60 }), ours, 4.5)),
            link: style::c(link),
            accent: style::c(p.keyboard_navigation),
            pill: style::day_pill(p).0,
            pill_text: style::day_pill(p).1,
            dark,
        }
    }
}

/// The pill under a photo's time and a video's length, dark enough for
/// white words where the picture is white.
fn photo_pill() -> Hsla {
    hsla(0.0, 0.0, 0.0, 140.0 / 255.0)
}

/// How a message sits with its neighbours.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Place {
    /// The first of a run from one sender (shows their name).
    pub first: bool,
    /// The last of the run (shows their picture; full corners).
    pub last: bool,
    /// In a group or forum: names and pictures shown.
    pub many: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Shape {
    Bubble,
    /// A sticker or emoji alone: no balloon.
    Bare,
    Service,
}

/// What a part of a message does when clicked.
#[derive(Clone, Debug, PartialEq)]
pub enum Hit {
    Reply(i32),
    Media,
    Reaction(olo_tg::ReactionChoice),
    Link(String),
    Mention(String),
    MentionId(i64),
    Hashtag(String),
    Spoiler,
    Sender(i64),
}

pub fn font(weight: FontWeight) -> Font {
    style::ui_font(weight)
}

pub fn italic() -> Font {
    Font { style: FontStyle::Italic, ..style::ui_font(FontWeight::NORMAL) }
}

/// A message laid out at a width.
pub struct Laid {
    pub shape: Shape,
    /// Its whole height in the list (without the gap after it).
    pub height: f32,
    /// The balloon (or the bare thing), from the column's left.
    pub bubble: R,
    pub name: Option<(Line, (f32, f32))>,
    pub forward: Option<(Line, (f32, f32))>,
    /// The quote: its box, the name and the text.
    pub reply: Option<(R, Line, Line)>,
    pub media: Option<R>,
    /// File, voice and audio rows: their title and detail.
    pub media_text: Option<(Line, Line)>,
    /// A web page's preview: its bar and the site, title, description.
    pub page: Option<(R, Vec<Placed>)>,
    /// A poll: the question and kind, then each answer, its share and box.
    pub poll: Option<Poll>,
    pub text: Option<(Para, (f32, f32))>,
    pub meta: (Line, (f32, f32)),
    /// The time sits on the picture (no text under it).
    pub meta_over: bool,
    pub reactions: Vec<(R, Line, Line, olo_tg::ReactionChoice, bool)>,
    pub big_emoji: Option<(Line, (f32, f32))>,
    pub avatar: bool,
}

/// A paragraph and where it goes in the bubble.
pub type Placed = (Para, (f32, f32));

/// A poll laid out: the question, its kind and votes, where it heads the
/// bubble, then each answer (its text, its share as text, the share, its
/// row).
pub type Poll = (Para, Line, R, Vec<(Line, Line, f32, R)>);

/// The text with its formatting, as runs over it.
pub fn text_runs(m: &Message, look: &Look, revealed: bool) -> Vec<TextRun> {
    let text = &m.text;
    let mut cuts: Vec<usize> = vec![0, text.len()];
    for e in &m.entities {
        cuts.push(e.start.min(text.len()));
        cuts.push(e.end.min(text.len()));
    }
    cuts.sort_unstable();
    cuts.dedup();
    let mut runs = Vec::new();
    for w in cuts.windows(2) {
        let (a, b) = (w[0], w[1]);
        if a >= b || !text.is_char_boundary(a) || !text.is_char_boundary(b) {
            continue;
        }
        let mut run = TextRun { len: b - a, font: font(FontWeight::NORMAL), color: look.text, background_color: None, underline: None, strikethrough: None, size: None };
        let mut bold = false;
        for e in m.entities.iter().filter(|e| e.start <= a && e.end >= b) {
            match &e.kind {
                EntityKind::Bold => bold = true,
                EntityKind::Italic | EntityKind::Quote => run.font = italic(),
                EntityKind::Underline => run.underline = Some(UnderlineStyle { color: Some(look.text), thickness: px(1.0), wavy: false }),
                EntityKind::Strike => run.strikethrough = Some(StrikethroughStyle { color: Some(look.text), thickness: px(1.0) }),
                EntityKind::Code => {
                    run.font = style::mono_font(FontWeight::NORMAL);
                    run.background_color = Some(look.text.opacity(0.07));
                }
                // A block: one box behind its rows (`pre_boxes`).
                EntityKind::Pre(_) => run.font = style::mono_font(FontWeight::NORMAL),
                EntityKind::Spoiler if !revealed => {
                    run.color = transparent_black();
                    run.background_color = Some(look.dim);
                }
                k if k.is_link() => run.color = look.link,
                _ => {}
            }
        }
        if bold && run.font.family == font(FontWeight::NORMAL).family {
            run.font.weight = FontWeight::BOLD;
        }
        runs.push(run);
    }
    // (Runs cover every byte, joined where nothing changes.)
    let covered: usize = runs.iter().map(|r| r.len).sum();
    if covered < text.len() {
        runs.push(TextRun { len: text.len() - covered, font: font(FontWeight::NORMAL), color: look.text, background_color: None, underline: None, strikethrough: None, size: None });
    }
    runs
}

/// The time, "edited", views: as it reads at the bottom of a balloon.
fn meta_text(m: &Message, time: &str) -> String {
    let mut s = String::new();
    if let Some(v) = m.views {
        s.push_str(&short_count(v));
        s.push_str("  ");
    }
    if m.edited.is_some() {
        s.push_str("edited ");
    }
    s.push_str(time);
    s
}

/// "9.3K", "1.2M".
pub fn short_count(n: u32) -> String {
    match n {
        0..1000 => n.to_string(),
        1000..10_000 => format!("{:.1}K", n as f32 / 1000.0).replace(".0K", "K"),
        10_000..1_000_000 => format!("{}K", n / 1000),
        _ => format!("{:.1}M", n as f32 / 1e6).replace(".0M", "M"),
    }
}

/// Room after the time for the read ticks (ours).
const TICKS: f32 = 16.0;

/// The eye before a channel's view count is 10 pt wide, with 4 pt before the digits.
fn eye_space(m: &Message) -> f32 {
    if m.views.is_some() { 14.0 } else { 0.0 }
}

fn time_pill_width(m: &Message, text: &Line) -> f32 {
    eye_space(m) + text.w + 12.0 + if m.out { TICKS } else { 0.0 }
}

/// A message alone of one to three emoji, shown large.
fn big_emoji(m: &Message) -> bool {
    let t = m.text.trim();
    if m.media.is_some() || t.is_empty() || t.chars().count() > 24 {
        return false;
    }
    let found = olo_emoji::clusters(t);
    let covered: usize = found.iter().map(|r| r.len()).sum();
    !found.is_empty() && found.len() <= 3 && covered == t.chars().filter(|c| !c.is_whitespace()).map(char::len_utf8).sum::<usize>()
}

/// Lay out `m` for a column `col` wide.
#[allow(clippy::too_many_arguments)]
pub fn lay(m: &Message, place: Place, look: &Look, col: f32, time: &str, sender_name: Option<&str>, revealed: bool) -> Laid {
    let normal = font(FontWeight::NORMAL);
    let bold = font(FontWeight::BOLD);
    let ours = m.out;
    let quiet = if ours { look.ours_dim } else { look.dim };
    let left_room = if place.many && !ours { AVATAR + 8.0 } else { 0.0 };
    let max_w = (col - left_room - 48.0).clamp(120.0, MAX_WIDTH);
    let time_in = |ink: Hsla| line(&meta_text(m, time), META, normal.clone(), ink, None);
    let mut meta_g = time_in(quiet);
    let meta_w = eye_space(m) + meta_g.w + if ours { TICKS + 2.0 } else { 0.0 };
    let empty = |meta_g: Line| Laid {
        shape: Shape::Service,
        height: 0.0,
        bubble: R::default(),
        name: None,
        forward: None,
        reply: None,
        media: None,
        media_text: None,
        page: None,
        poll: None,
        text: None,
        meta: (meta_g, (0.0, 0.0)),
        meta_over: false,
        reactions: Vec::new(),
        big_emoji: None,
        avatar: false,
    };

    // A service message: a pill in the middle, plus any reactions below it.
    if let Some(s) = &m.service {
        let mut g = Para::plain(s, META + 0.5, normal.clone(), look.pill_text, (col - 80.0).max(100.0), None);
        g.align = TextAlign::Center;
        let (w, h) = (g.w + 20.0, g.h + 8.0);
        let r = R::new(col / 2.0 - w / 2.0, 0.0, w, h);
        let reactions = lay_reactions(m, look, 0.0, col, h + 4.0, (col - 40.0).max(120.0), Align::Center);
        let height = reactions.last().map_or(h, |r| r.0.bottom());
        return Laid { shape: Shape::Service, height, bubble: r, text: Some((g, (r.x + 10.0, 4.0))), reactions, ..empty(meta_g) };
    }

    let bare_sticker = matches!(m.media, Some(Media::Sticker { .. }) | Some(Media::Dice { .. })) && m.text.is_empty() && m.reply_to.is_none() && m.forwarded.is_none();
    if bare_sticker || big_emoji(m) {
        let (content, big) = if bare_sticker {
            let (w, h) = match m.media {
                Some(Media::Sticker { w, h, .. }) => (w.max(1) as f32, h.max(1) as f32),
                _ => (1.0, 1.0),
            };
            let k = (STICKER / w).min(STICKER / h);
            ((w * k, h * k), None)
        } else {
            let n = olo_emoji::clusters(m.text.trim()).len();
            let size = [48.0, 40.0, 32.0][n.clamp(1, 3) - 1];
            let g = line(m.text.trim(), size, normal.clone(), look.text, None);
            ((g.w, g.h), Some(g))
        };
        let meta_size = (time_pill_width(m, &meta_g), meta_g.h + 4.0);
        let h = content.1 + 4.0 + meta_size.1;
        let bw = content.0.max(meta_size.0);
        let x = if ours { col - bw } else { left_room };
        let bubble = R::new(x, 0.0, bw, h);
        let media = R::new(if ours { bubble.right() - content.0 } else { x }, 0.0, content.0, content.1);
        let meta_pos = (if ours { bubble.right() - meta_size.0 } else { x }, content.1 + 4.0);
        let reactions = lay_reactions(m, look, bubble.x, bubble.right(), h + 4.0, MAX_WIDTH.min((col - left_room).max(1.0)), if ours { Align::Right } else { Align::Left });
        let height = reactions.last().map_or(h, |r| r.0.bottom());
        return Laid {
            shape: Shape::Bare,
            height,
            bubble,
            media: big.is_none().then_some(media),
            meta: (time_in(look.pill_text), meta_pos),
            meta_over: true,
            reactions,
            big_emoji: big.map(|g| (g, (media.x, media.y))),
            avatar: place.many && !ours && place.last,
            ..empty(line("", META, normal.clone(), look.dim, None))
        };
    }

    // A balloon: its parts top to bottom, at widths up to `inner`.
    let (pad_x, pad_y) = PAD;
    let inner = max_w - 2.0 * pad_x;
    let mut y = pad_y;
    let mut width: f32 = 0.0;
    let name = (place.many && !ours && place.first)
        .then(|| {
            sender_name.map(|n| {
                let ink = peer_color(m.from.as_ref().map_or(0, |f| f.id), look.dark).1;
                line(n, META + 1.0, bold.clone(), ink, Some(inner))
            })
        })
        .flatten()
        .map(|g| {
            let p = (pad_x, y);
            y += g.h + 2.0;
            width = width.max(g.w);
            (g, p)
        });
    let forward = m.forwarded.as_ref().map(|f| {
        let g = line(&olo_kit::tr!("Forwarded from {}", f), META + 0.5, bold.clone(), look.link, Some(inner));
        let p = (pad_x, y);
        y += g.h + 3.0;
        width = width.max(g.w);
        (g, p)
    });
    let reply = m.reply_to.as_ref().map(|r| {
        let who = r.from.clone().unwrap_or_else(|| "Message".into());
        let ng = line(&who, META + 0.5, bold.clone(), look.link, Some(inner - 12.0));
        let tg = line(r.text.as_deref().unwrap_or("…"), META + 1.0, normal.clone(), look.text, Some(inner - 12.0));
        let w = ng.w.max(tg.w) + 14.0;
        let h = ng.h + tg.h + 8.0;
        let rect = R::new(pad_x, y, w, h);
        y += h + 5.0;
        width = width.max(w);
        (rect, ng, tg)
    });

    // Media.
    let mut media = None;
    let mut media_text = None;
    let mut page = None;
    let mut poll = None;
    let mut photo_top = false;
    match &m.media {
        Some(Media::Photo { w, h, .. }) | Some(Media::Video { w, h, .. }) => {
            let (w, h) = ((*w).max(1) as f32, (*h).max(1) as f32);
            let round = matches!(m.media, Some(Media::Video { round: true, .. }));
            let most = if round { (220.0, 220.0) } else { (max_w.min(400.0), 360.0) };
            let k = (most.0 / w).min(most.1 / h);
            let sz = ((w * k).max(140.0).min(most.0), (h * k).max(80.0).min(most.1));
            // A picture opens the balloon edge to edge when it leads.
            if name.is_none() && forward.is_none() && reply.is_none() {
                photo_top = true;
                media = Some(R::new(0.0, 0.0, sz.0, sz.1));
                y = sz.1 + pad_y;
            } else {
                media = Some(R::new(pad_x, y, sz.0, sz.1));
                y += sz.1 + pad_y;
            }
            width = width.max(sz.0 - if photo_top { 2.0 * pad_x } else { 0.0 });
        }
        Some(Media::Voice { duration, .. }) => {
            let r = R::new(pad_x, y, inner.min(240.0), 40.0);
            media_text = Some((line("", META, normal.clone(), look.text, None), line(&olo_tg::clock(*duration), META, normal.clone(), quiet, None)));
            media = Some(r);
            y += r.h + 4.0;
            width = width.max(r.w);
        }
        Some(Media::Audio { size: bytes, .. }) | Some(Media::File { size: bytes, .. }) => {
            let label = m.media.as_ref().map(Media::label).unwrap_or_default();
            let detail = match &m.media {
                Some(Media::Audio { duration, .. }) => format!("{} · {}", olo_tg::clock(*duration), olo_tg::bytes(*bytes)),
                _ => olo_tg::bytes(*bytes),
            };
            let tg = line(&label, TEXT - 0.5, bold.clone(), look.text, Some(inner - 52.0));
            let dg = line(&detail, META, normal.clone(), quiet, Some(inner - 52.0));
            let w = 52.0 + tg.w.max(dg.w);
            let r = R::new(pad_x, y, w.min(inner), 42.0);
            media_text = Some((tg, dg));
            media = Some(r);
            y += r.h + 4.0;
            width = width.max(r.w);
        }
        Some(Media::WebPage { site, title, description, .. }) => {
            // After the text: laid out below, once the text is.
            page = Some((site.clone(), title.clone(), description.clone()));
        }
        Some(Media::Poll { question, answers, voters, closed, quiz }) => {
            let qg = Para::plain(question, TEXT, bold.clone(), look.text, inner, None);
            let total: u32 = answers.iter().map(|a| a.1).sum::<u32>().max(1);
            let kind = format!("{}{} · {} votes", if *closed { "Final results · " } else { "" }, if *quiz { "Quiz" } else { "Poll" }, voters);
            let kg = line(&kind, META, normal.clone(), quiet, Some(inner));
            let head = R::new(pad_x, y, inner, qg.h);
            let mut py = y + qg.h + 4.0 + kg.h + 6.0;
            let mut rows = Vec::new();
            for (text, votes) in answers {
                let share = *votes as f32 / total as f32;
                let tg = line(text, TEXT - 0.5, normal.clone(), look.text, Some(inner - 44.0));
                let pg = line(&format!("{:.0}%", share * 100.0), META + 0.5, bold.clone(), look.text, Some(40.0));
                let row = R::new(pad_x, py, inner.min(300.0), tg.h + 10.0);
                py = row.bottom() + 4.0;
                rows.push((tg, pg, share, row));
            }
            y = py + 2.0;
            width = width.max(inner.min(300.0));
            poll = Some((qg, kg, head, rows));
        }
        Some(other) if !matches!(other, Media::Sticker { .. }) => {
            let (label, detail) = match other {
                Media::Location { title, address, lat, lon } => {
                    (format!("📍 {}", title.clone().unwrap_or_else(|| "Location".into())), address.clone().unwrap_or_else(|| format!("{lat:.5}, {lon:.5}")))
                }
                Media::Contact { name, phone } => (format!("👤 {name}"), phone.clone()),
                Media::Dice { emoji, value } => (emoji.clone(), format!("rolled {value}")),
                other => (other.label(), String::new()),
            };
            let tg = line(&label, TEXT - 0.5, bold.clone(), look.text, Some(inner));
            let dg = line(&detail, META, normal.clone(), quiet, Some(inner));
            let r = R::new(pad_x, y, tg.w.max(dg.w).min(inner), tg.h + dg.h + 2.0);
            media_text = Some((tg, dg));
            media = Some(r);
            y += r.h + 4.0;
            width = width.max(r.w);
        }
        Some(Media::Sticker { w, h, .. }) => {
            let (w, h) = ((*w).max(1) as f32, (*h).max(1) as f32);
            let k = (120.0 / w).min(120.0 / h);
            let r = R::new(pad_x, y, w * k, h * k);
            media = Some(r);
            y += r.h + 4.0;
            width = width.max(r.w);
        }
        _ => {}
    }

    // The text, with the time after its last line if there's room.
    let mut text = None;
    let mut meta_y;
    let mut meta_over = false;
    if !m.text.is_empty() {
        let g = Para::new(&m.text, TEXT, &text_runs(m, look, revealed), inner, None);
        let (last_w, last_base) = g.last_line();
        let fits_inline = last_w + 10.0 + meta_w <= inner;
        width = width.max(g.w);
        let top = y;
        y += g.h;
        if fits_inline {
            width = width.max(last_w + 10.0 + meta_w);
            // On the last line's baseline.
            meta_y = top + last_base - meta_g.baseline();
        } else {
            meta_y = y + 2.0;
            y += meta_g.h + 2.0;
        }
        text = Some((g, (pad_x, top)));
    } else if photo_top && page.is_none() && poll.is_none() {
        // The time on the picture itself.
        meta_over = true;
        meta_g = time_in(white());
        meta_y = y - pad_y - meta_g.h - 8.0;
        y -= pad_y;
    } else {
        width = width.max(meta_w);
        meta_y = y;
        y += meta_g.h;
    }

    // A web page's preview, under the text.
    let page = page.map(|(site, title, description)| {
        y += 6.0;
        let top = y;
        let mut parts = Vec::new();
        let x = pad_x + 10.0;
        let w = inner - 10.0;
        for (t, f, ink, rows, sz) in [(site, bold.clone(), look.link, 1, META + 0.5), (title, bold.clone(), look.text, 2, TEXT - 0.5), (description, normal.clone(), look.text, 4, TEXT - 1.0)] {
            let Some(t) = t else { continue };
            let g = Para::plain(&t, sz, f, ink, w, Some(rows));
            let h = g.h;
            width = width.max(g.w + 10.0);
            parts.push((g, (x, y)));
            y += h + 1.0;
        }
        let r = R::new(pad_x, top, 3.0, y - top);
        y += 4.0;
        meta_y = y;
        y += meta_g.h;
        (r, parts)
    });

    let w = (width + 2.0 * pad_x).max(meta_w + 2.0 * pad_x + 8.0).min(max_w);
    let w = match media {
        Some(r) if photo_top => w.max(r.w),
        _ => w,
    };
    let h = y + if meta_over { 0.0 } else { pad_y };
    let x = if ours { col - w } else { left_room };
    let bubble = R::new(x, 0.0, w, h);
    let meta_x = bubble.right() - pad_x - meta_w + eye_space(m) + if meta_over { -6.0 } else { 0.0 };
    let reactions = lay_reactions(m, look, bubble.x, bubble.right(), bubble.bottom() + 4.0, max_w, if ours { Align::Right } else { Align::Left });
    let height = reactions.last().map_or(bubble.bottom(), |r| r.0.bottom());
    let at = |p: (f32, f32)| (p.0 + x, p.1);
    Laid {
        shape: Shape::Bubble,
        height,
        bubble,
        name: name.map(|(g, p)| (g, at(p))),
        forward: forward.map(|(g, p)| (g, at(p))),
        reply: reply.map(|(r, a, b)| (r.shift(x), a, b)),
        media: media.map(|r| if photo_top { R::new(r.x + x, r.y, w, r.h) } else { r.shift(x) }),
        media_text,
        page: page.map(|(r, parts)| (r.shift(x), parts.into_iter().map(|(g, p)| (g, at(p))).collect())),
        poll: poll.map(|(q, k, head, rows)| (q, k, head.shift(x), rows.into_iter().map(|(a, b, s, r)| (a, b, s, r.shift(x))).collect())),
        text: text.map(|(g, p)| (g, at(p))),
        meta: (meta_g, (meta_x, meta_y)),
        meta_over,
        reactions,
        big_emoji: None,
        avatar: place.many && !ours && place.last,
    }
}

/// Ensure BMP emoji reaction strings from Telegram MTProto (which strips
/// `U+FE0F`, e.g. `"❤"` or `"❤‍🔥"`) request colour emoji presentation instead
/// of monochrome text glyphs or split ZWJ font runs.
pub(crate) fn reaction_display_emoji(emoji: &str) -> String {
    let chars: Vec<char> = emoji.chars().collect();
    let mut out = String::with_capacity(emoji.len() + 4);
    for (i, &c) in chars.iter().enumerate() {
        out.push(c);
        let at_start = i == 0 || chars[i - 1] == '\u{200D}';
        let next = chars.get(i + 1).copied();
        if at_start && c != '\u{FE0F}' && c != '\u{200D}' && next != Some('\u{FE0F}') && !olo_emoji::starts_emoji(c, next) {
            out.push('\u{FE0F}');
        }
    }
    out
}

fn lay_reactions(m: &Message, look: &Look, x: f32, right: f32, y: f32, max_w: f32, align: Align) -> Vec<(R, Line, Line, olo_tg::ReactionChoice, bool)> {
    let mut rows: Vec<Vec<(f32, Line, Line, olo_tg::ReactionChoice, bool)>> = Vec::new();
    let mut row_w = 0.0_f32;
    let avail = max_w.max(1.0);
    for r in &m.reactions {
        let g = line(&short_count(r.count), META + 0.5, font(FontWeight::BOLD), if r.mine { white() } else { look.link }, None);
        let display = reaction_display_emoji(&r.emoji);
        let e = line(&display, 13.0, font(FontWeight::NORMAL), look.text, None);
        // (Its emoji in from the chip's edge as the bubble's text is from
        // the bubble's, so they line up.)
        let w = PAD.0 + 18.0 + 4.0 + g.w + PAD.0;
        let gap = if rows.last().is_some_and(|row| !row.is_empty()) { 4.0 } else { 0.0 };
        if rows.is_empty() || (row_w + gap + w > avail && row_w > 0.0) {
            rows.push(Vec::new());
            row_w = 0.0;
        } else {
            row_w += gap;
        }
        rows.last_mut().unwrap().push((w, e, g, olo_tg::ReactionChoice::from_reaction(r), r.mine));
        row_w += w;
    }
    let mut out = Vec::new();
    let mut cy = y;
    for row in rows {
        let total_w: f32 = row.iter().map(|(w, ..)| *w).sum::<f32>() + 4.0 * row.len().saturating_sub(1) as f32;
        // Outgoing bubbles sit on the right edge: right-align each reaction
        // row to `bubble.right()` (clamped >= 0) so wide reaction rows on a
        // short "Hi" bubble never overflow off the right side of the pane.
        // Service messages centre their reaction pills under the pill.
        let mut cx = match align {
            Align::Left => x,
            Align::Right => (right - total_w).max(0.0),
            Align::Center => ((x + right - total_w) / 2.0).max(0.0),
        };
        for (w, e, g, choice, mine) in row {
            out.push((R::new(cx, cy, w, REACTION_H), e, g, choice, mine));
            cx += w + 4.0;
        }
        cy += REACTION_H + 4.0;
    }
    out
}

/// The balloon's corners: rounded fully, but a little where it joins
/// the next or previous of the same sender's.
fn corners(place: Place, ours: bool) -> Corners<Pixels> {
    let (r, j) = (px(RADIUS), px(JOINED));
    let (top, bottom) = (if place.first { r } else { j }, if place.last { r } else { j });
    if ours { Corners { top_left: r, top_right: top, bottom_left: r, bottom_right: bottom } } else { Corners { top_left: top, top_right: r, bottom_left: bottom, bottom_right: r } }
}

/// What the painter needs besides the layout.
pub struct Paint<'a> {
    pub look: &'a Look,
    pub place: Place,
    /// The message's picture, when it's here.
    pub picture: Option<Arc<RenderImage>>,
    /// The sender's picture (groups), when it's here.
    pub sender_pic: Option<Arc<RenderImage>>,
    /// How far a download or upload has got.
    pub progress: Option<f32>,
    /// Ours, read by them.
    pub read: bool,
    /// A voice message playing: how far.
    pub playing: Option<f32>,
    pub selected: bool,
}

fn fill(gr: &mut Painter, b: Bounds<Pixels>, radius: impl Into<Corners<Pixels>>, color: Hsla) {
    #[cfg(test)]
    if let Some(fills) = gr.ext::<Vec<Bounds<Pixels>>>() {
        fills.push(b);
    }
    gr.paint_quad(quad(b, radius.into(), color, px(0.0), transparent_black(), BorderStyle::Solid));
}

fn disc(gr: &mut Painter, c: Point<Pixels>, r: f32, color: Hsla) {
    gr.paint_sector(c, px(0.0), px(r), 0.0, std::f32::consts::TAU, color);
}

fn pt(o: Point<Pixels>, p: (f32, f32)) -> Point<Pixels> {
    point(o.x + px(p.0), o.y + px(p.1))
}

/// The areas of `laid`, painted with its top-left at `o`, that a click
/// acts on (the sender's picture and name, the quote, the media, a web
/// page's preview, the reactions), the topmost last.
fn areas(o: Point<Pixels>, m: &Message, laid: &Laid) -> Vec<(Bounds<Pixels>, Hit)> {
    let mut areas: Vec<(Bounds<Pixels>, Hit)> = Vec::new();
    if laid.shape == Shape::Service {
        if m.can_react() {
            for (r, _, _, emoji, _) in &laid.reactions {
                areas.push((r.at(o), Hit::Reaction(emoji.clone())));
            }
        }
        return areas;
    }
    // (A sticker or a picture alone has only itself and its reactions.)
    let whole = laid.shape == Shape::Bubble;
    if whole
        && laid.avatar
        && let Some(f) = &m.from
    {
        let bottom = laid.bubble.at(o).bottom();
        areas.push((Bounds { origin: point(o.x, bottom - px(AVATAR)), size: size(px(AVATAR), px(AVATAR)) }, Hit::Sender(f.id)));
    }
    if whole
        && let Some((g, p)) = &laid.name
        && let Some(f) = &m.from
    {
        areas.push((Bounds { origin: pt(o, *p), size: size(px(g.w), px(g.h)) }, Hit::Sender(f.id)));
    }
    if whole
        && let Some((r, ..)) = &laid.reply
        && let Some(rt) = &m.reply_to
    {
        areas.push((r.at(o), Hit::Reply(rt.id)));
    }
    if let Some(r) = laid.media {
        areas.push((r.at(o), Hit::Media));
    }
    if let Some((r, parts)) = &laid.page
        && let Some(Media::WebPage { url, .. }) = &m.media
    {
        let whole = parts.iter().fold(r.at(o), |w, (g, p)| w.union(&Bounds { origin: pt(o, *p), size: size(px(g.w), px(g.h)) }));
        areas.push((whole, Hit::Link(url.clone())));
    }
    if m.can_react() {
        for (r, _, _, emoji, _) in &laid.reactions {
            areas.push((r.at(o), Hit::Reaction(emoji.clone())));
        }
    }
    areas
}

/// What a click on text entity `e` of `m` does, if anything.
fn entity_hit(m: &Message, e: &Entity) -> Option<Hit> {
    let word = m.text.get(e.start..e.end).unwrap_or("").to_owned();
    match &e.kind {
        EntityKind::Url => Some(Hit::Link(word)),
        EntityKind::Email => Some(Hit::Link(format!("mailto:{word}"))),
        EntityKind::Phone => Some(Hit::Link(format!("tel:{word}"))),
        EntityKind::TextUrl(u) => Some(Hit::Link(u.clone())),
        EntityKind::Mention => Some(Hit::Mention(word)),
        EntityKind::MentionName(id) => Some(Hit::MentionId(*id)),
        EntityKind::Hashtag | EntityKind::Cashtag | EntityKind::BotCommand => Some(Hit::Hashtag(word)),
        EntityKind::Spoiler => Some(Hit::Spoiler),
        _ => None,
    }
}

/// Bounding box of the floating timestamp pill on a `Shape::Bare` sticker or
/// large-emoji message (shared between painting, pointer edges, and hit-testing).
pub fn bare_meta_rect(o: Point<Pixels>, m: &Message, laid: &Laid) -> Bounds<Pixels> {
    let (g, mp) = &laid.meta;
    Bounds { origin: pt(o, *mp), size: size(px(time_pill_width(m, g)), px(g.h + 4.0)) }
}

/// Give agents one visible target whose center hits the message.
/// A sticker or a service notice can scroll out while its time or
/// reactions are still on screen.
pub fn item_bounds(o: Point<Pixels>, m: &Message, laid: &Laid, viewport: Bounds<Pixels>) -> Option<Bounds<Pixels>> {
    let shown = |r: Bounds<Pixels>| viewport.intersects(&r).then(|| viewport.intersect(&r));
    let primary = match laid.shape {
        Shape::Bare => {
            if let Some(r) = laid.media {
                r.at(o)
            } else if let Some((g, p)) = &laid.big_emoji {
                Bounds { origin: pt(o, *p), size: size(px(g.w), px(g.h)) }
            } else {
                bare_meta_rect(o, m, laid)
            }
        }
        Shape::Bubble | Shape::Service => laid.bubble.at(o),
    };
    shown(primary).or_else(|| (laid.shape == Shape::Bare).then(|| bare_meta_rect(o, m, laid)).and_then(shown)).or_else(|| laid.reactions.iter().find_map(|(r, ..)| shown(r.at(o))))
}

/// Emit painted hit-region edges not already covered by [`hit_rects`] (which
/// registers `media`, links, and clickable reactions via cursor rects) so
/// `moves_matter_at_edges` wakes hover transitions without duplicate entries
/// or per-message allocations.
pub fn for_each_extra_pointer_edge(o: Point<Pixels>, m: &Message, laid: &Laid, mut emit: impl FnMut(Bounds<Pixels>)) {
    match laid.shape {
        Shape::Bare => {
            // `laid.media` is already registered by `hit_rects`; emit `big_emoji`
            // and `bare_meta_rect` (plus non-clickable reaction pills).
            if let Some((g, p)) = &laid.big_emoji {
                emit(Bounds { origin: pt(o, *p), size: size(px(g.w), px(g.h)) });
            }
            emit(bare_meta_rect(o, m, laid));
        }
        Shape::Bubble => {
            emit(laid.bubble.at(o));
            if laid.avatar && m.from.is_none() {
                emit(Bounds { origin: point(o.x, o.y + px(laid.bubble.bottom() - AVATAR)), size: size(px(AVATAR), px(AVATAR)) });
            }
        }
        Shape::Service => {
            emit(laid.bubble.at(o));
        }
    }
    if !m.can_react() {
        for (r, ..) in &laid.reactions {
            emit(r.at(o));
        }
    }
}

/// Whether `q` falls on the visible painted body of `laid` at `o`.
/// For `Shape::Bare` (stickers, dice, and standalone large emoji), tests only
/// the media/emoji rect, timestamp pill, and reaction pills so empty background
/// beside the timestamp pill does not open the menu or keep sticker playback
/// active.
pub fn contains(o: Point<Pixels>, m: &Message, laid: &Laid, q: Point<Pixels>) -> bool {
    match laid.shape {
        Shape::Bare => {
            laid.media.is_some_and(|r| r.at(o).contains(&q))
                || laid.big_emoji.as_ref().is_some_and(|(g, p)| Bounds { origin: pt(o, *p), size: size(px(g.w), px(g.h)) }.contains(&q))
                || bare_meta_rect(o, m, laid).contains(&q)
                || laid.reactions.iter().any(|(r, ..)| r.at(o).contains(&q))
        }
        Shape::Bubble | Shape::Service => laid.bubble.at(o).contains(&q) || laid.reactions.iter().any(|(r, ..)| r.at(o).contains(&q)),
    }
}

/// What clicking `q` does in `laid`, painted with its top-left at `o`:
/// a link or mention in the text, else the topmost area under it.
pub fn hit_at(o: Point<Pixels>, m: &Message, laid: &Laid, q: Point<Pixels>) -> Option<Hit> {
    if laid.shape == Shape::Bubble
        && let Some((g, p)) = &laid.text
    {
        let at = pt(o, *p);
        if let Some(byte) = g.index_at(point(q.x - at.x, q.y - at.y))
            && let Some(link) = m.entities.iter().find(|e| e.start <= byte && byte < e.end).and_then(|e| entity_hit(m, e))
        {
            return Some(link);
        }
    }
    areas(o, m, laid).iter().rev().find(|(r, _)| r.contains(&q)).map(|(_, h)| h.clone())
}

/// Where a click does something in `laid`, painted with its top-left at
/// `o` (each row of a link or mention in the text, and each of
/// [`hit_at`]'s areas): where the pointer is a hand.
pub fn hit_rects(o: Point<Pixels>, m: &Message, laid: &Laid) -> Vec<Bounds<Pixels>> {
    let mut rects: Vec<Bounds<Pixels>> = areas(o, m, laid).into_iter().map(|(r, _)| r).collect();
    if laid.shape == Shape::Bubble
        && let Some((g, p)) = &laid.text
    {
        let at = pt(o, *p);
        for e in m.entities.iter().filter(|e| entity_hit(m, e).is_some()) {
            rects.extend(g.rects_of(e.start..e.end).into_iter().map(|r| Bounds { origin: r.origin + at, size: r.size }));
        }
    }
    rects
}

/// Paint `laid` with its top-left at `o`.
pub fn paint(gr: &mut Painter, o: Point<Pixels>, m: &Message, laid: &Laid, pp: &Paint) {
    let look = pp.look;
    let bubble = laid.bubble.at(o);
    match laid.shape {
        Shape::Service => {
            let b = style::snap(gr, bubble);
            fill(gr, b, b.size.height / 2.0, look.pill);
            if let Some((g, p)) = &laid.text {
                g.paint(gr, pt(o, *p));
            }
            paint_reactions(gr, o, laid, look);
            return;
        }
        Shape::Bare => {
            if let Some(r) = laid.media {
                let r = r.at(o);
                match &pp.picture {
                    Some(img) => sticker_picture(gr, r, img),
                    None => {
                        let label = match &m.media {
                            Some(Media::Sticker { emoji, .. }) | Some(Media::Dice { emoji, .. }) => emoji.clone(),
                            _ => String::new(),
                        };
                        if label.is_empty() {
                            fill(gr, r, px(12.0), look.theirs.opacity(0.6));
                        } else {
                            let size = f32::from(r.size.width) * 0.5;
                            style::label(gr, r.center().x, r.center().y, Align::Center, label, size, font(FontWeight::NORMAL), look.text);
                        }
                    }
                }
            }
            if let Some((g, p)) = &laid.big_emoji {
                g.paint(gr, pt(o, *p));
            }
            let (g, _) = &laid.meta;
            let mr = style::snap(gr, bare_meta_rect(o, m, laid));
            fill(gr, mr, mr.size.height / 2.0, look.pill);
            let mp = point(mr.origin.x + px(6.0 + eye_space(m)), mr.origin.y + px(2.0));
            if m.views.is_some() {
                eye(gr, point(mp.x - px(9.0), mr.center().y), look.pill_text);
            }
            g.paint(gr, mp);
            if m.out {
                ticks(gr, point(mr.right() - px(6.0 + TICKS - 2.0), mr.center().y), pp.read, m.pending, look.pill_text);
            }
            paint_reactions(gr, o, laid, look);
            return;
        }
        Shape::Bubble => {}
    }

    // The sender's picture beside the last of their run.
    if laid.avatar
        && let Some(f) = &m.from
    {
        let r = Bounds { origin: point(o.x, bubble.bottom() - px(AVATAR)), size: size(px(AVATAR), px(AVATAR)) };
        avatar(gr, r, f.id, &f.name, pp.sender_pic.as_ref(), look.dark);
    }
    let (fill_c, edge) = if m.out { (look.ours, look.ours_edge) } else { (look.theirs, look.theirs_edge) };
    let corners = corners(pp.place, m.out);
    let br = style::snap(gr, bubble);
    // A soft lift, as a card's: a whole device pixel or two down.
    let s = gr.scale_factor();
    let lift = Bounds { origin: point(br.origin.x, br.origin.y + px(s.round().max(1.0) / s)), size: br.size };
    fill(gr, lift, corners, hsla(0.0, 0.0, 0.0, if look.dark { 50.0 } else { 14.0 } / 255.0));
    let face = if pp.selected { blend(fill_c, look.accent, 0.25) } else { fill_c };
    gr.paint_quad(quad(br, corners, face, style::hairline(gr), edge, BorderStyle::Solid));

    if let Some((g, p)) = &laid.name {
        g.paint(gr, pt(o, *p));
    }
    if let Some((g, p)) = &laid.forward {
        g.paint(gr, pt(o, *p));
    }
    if let Some((r, ng, tg)) = &laid.reply {
        let r = style::snap(gr, r.at(o));
        fill(gr, r, px(4.0), look.link.opacity(0.10));
        let bar = style::snap(gr, Bounds { origin: r.origin, size: size(px(3.0), r.size.height) });
        fill(gr, bar, Corners { top_left: px(4.0), bottom_left: px(4.0), top_right: px(0.0), bottom_right: px(0.0) }, look.link);
        ng.paint(gr, point(r.origin.x + px(9.0), r.origin.y + px(3.0)));
        tg.paint(gr, point(r.origin.x + px(9.0), r.origin.y + px(4.0 + ng.h)));
    }
    if let Some(r) = laid.media {
        let r = r.at(o);
        paint_media(gr, r, m, laid, pp, corners);
    }
    if let Some((r, parts)) = &laid.page {
        let rr = style::snap(gr, r.at(o));
        fill(gr, rr, px(1.5), look.link);
        for (g, p) in parts {
            g.paint(gr, pt(o, *p));
        }
    }
    if let Some((qg, kg, head, rows)) = &laid.poll {
        let h = head.at(o);
        qg.paint(gr, h.origin);
        kg.paint(gr, point(h.origin.x, h.origin.y + px(qg.h + 2.0)));
        for (a, b, share, r) in rows {
            let r = r.at(o);
            // The answer and its share on one baseline.
            let baseline = style::snap_coord(gr, r.origin.y + px(a.baseline()));
            a.paint(gr, point(r.origin.x + px(40.0), baseline - px(a.baseline())));
            b.paint(gr, point(r.origin.x + px(34.0 - b.w), baseline - px(b.baseline())));
            let bar = Bounds { origin: point(r.origin.x + px(40.0), r.bottom() - px(5.0)), size: size((r.size.width - px(40.0)) * share.max(0.02), px(3.0)) };
            fill(gr, style::snap(gr, bar), px(1.5), look.link);
        }
    }
    if let Some((g, p)) = &laid.text {
        let at = pt(o, *p);
        for e in m.entities.iter().filter(|e| matches!(e.kind, EntityKind::Pre(_))) {
            if let Some((top, bottom)) = g.rows_of(e.start..e.end) {
                let r = Bounds::from_corners(point(at.x - px(4.0), at.y + px(top - 2.0)), point(at.x + px(g.w + 4.0), at.y + px(bottom + 2.0)));
                fill(gr, style::snap(gr, r), px(6.0), look.text.opacity(0.06));
            }
        }
        g.paint(gr, at);
    }
    let (g, mp) = &laid.meta;
    let mp = pt(o, *mp);
    let mp = point(style::snap_coord(gr, mp.x), style::snap_coord(gr, mp.y));
    let ink = if laid.meta_over {
        white()
    } else if m.pending == Some((0, Pending::Failed)) {
        rgb(0xFF0000).into()
    } else if m.out {
        look.ours_dim
    } else {
        look.dim
    };
    if laid.meta_over {
        let mr = Bounds { origin: point(mp.x - px(6.0 + eye_space(m)), mp.y - px(2.0)), size: size(px(time_pill_width(m, g)), px(g.h + 4.0)) };
        let mr = style::snap(gr, mr);
        fill(gr, mr, mr.size.height / 2.0, photo_pill());
    }
    if m.views.is_some() {
        eye(gr, point(mp.x - px(9.0), mp.y + px(g.h / 2.0)), ink);
    }
    g.paint(gr, mp);
    if m.out {
        let tick_ink = if laid.meta_over {
            white()
        } else if pp.read {
            look.link
        } else {
            look.ours_dim
        };
        ticks(gr, point(mp.x + px(g.w + 3.0), mp.y + px(g.h / 2.0)), pp.read, m.pending, tick_ink);
    }
    paint_reactions(gr, o, laid, look);
}

/// `a` taken `t` of the way to `b`.
pub fn blend(a: Hsla, b: Hsla, t: f32) -> Hsla {
    let (a, b) = (a.to_rgb(), b.to_rgb());
    olo_kit::Rgba { r: a.r + (b.r - a.r) * t, g: a.g + (b.g - a.g) * t, b: a.b + (b.b - a.b) * t, a: a.a + (b.a - a.a) * t }.into()
}

fn paint_reactions(gr: &mut Painter, o: Point<Pixels>, laid: &Laid, look: &Look) {
    for (r, e, g, _, mine) in &laid.reactions {
        let r = style::snap(gr, r.at(o));
        let face = if *mine { look.accent } else { look.link.opacity(0.14) };
        fill(gr, r, r.size.height / 2.0, face);
        // The count centred in the chip by its figures, the emoji on
        // their middle (as a mark beside text is).
        let size_ = META + 0.5;
        let baseline = style::baseline_at(gr, r.center().y, size_);
        let caps = baseline - px(size_ * style::CAP_HEIGHT / 2.0);
        let ex = r.origin.x + px(PAD.0);
        e.paint(gr, point(ex, caps - px(e.h / 2.0)));
        g.paint(gr, point(ex + px(18.0 + 4.0), baseline - px(g.baseline())));
    }
}

fn triangle(gr: &mut Painter, pts: [(f32, f32); 3], c: Point<Pixels>, color: Hsla) {
    let mut path = PathBuilder::fill();
    path.move_to(point(c.x + px(pts[0].0), c.y + px(pts[0].1)));
    path.line_to(point(c.x + px(pts[1].0), c.y + px(pts[1].1)));
    path.line_to(point(c.x + px(pts[2].0), c.y + px(pts[2].1)));
    path.close();
    if let Ok(path) = path.build() {
        gr.paint_path(path, color);
    }
}

fn paint_media(gr: &mut Painter, r: Bounds<Pixels>, m: &Message, laid: &Laid, pp: &Paint, corners: Corners<Pixels>) {
    let look = pp.look;
    match &m.media {
        Some(Media::Photo { .. }) | Some(Media::Video { .. }) => {
            let round = matches!(m.media, Some(Media::Video { round: true, .. }));
            let leads = laid.name.is_none() && laid.forward.is_none() && laid.reply.is_none();
            let mut c = if leads { Corners { bottom_left: px(0.0), bottom_right: px(0.0), ..corners } } else { Corners::all(px(6.0)) };
            if leads && laid.text.is_none() && laid.page.is_none() {
                c = corners;
            }
            let rr = style::snap(gr, r);
            match &pp.picture {
                Some(img) if round => {
                    let _ = gr.paint_image(rr, Corners::all(rr.size.width / 2.0), img.clone(), 0, false);
                }
                Some(img) => {
                    // Filling the box, cut to it where its shape differs.
                    let s = img.size(0);
                    let (iw, ih) = (s.width.0.max(1) as f32, s.height.0.max(1) as f32);
                    let (bw, bh) = (f32::from(rr.size.width), f32::from(rr.size.height).max(1.0));
                    let k = (bw / bh) / (iw / ih);
                    if (k - 1.0).abs() < 0.02 {
                        let _ = gr.paint_image(rr, c, img.clone(), 0, false);
                    } else {
                        let (w, h) = if k > 1.0 { (bw, bw * ih / iw) } else { (bh * iw / ih, bh) };
                        let full = Bounds { origin: point(rr.center().x - px(w / 2.0), rr.center().y - px(h / 2.0)), size: size(px(w), px(h)) };
                        gr.with_content_mask(Some(olo_kit::ContentMask { bounds: rr }), |gr| {
                            let _ = gr.paint_image(full, Corners::default(), img.clone(), 0, false);
                        });
                    }
                }
                None => fill(gr, rr, if round { Corners::all(rr.size.width / 2.0) } else { c }, look.text.opacity(0.08)),
            }
            if let Some(Media::Video { duration, .. }) = &m.media {
                // A play button and the length.
                let cc = rr.center();
                disc(gr, cc, 22.0, hsla(0.0, 0.0, 0.0, 120.0 / 255.0));
                triangle(gr, [(-6.0, -9.0), (-6.0, 9.0), (10.0, 0.0)], cc, white());
                let g = line(&olo_tg::clock(*duration), META, font(FontWeight::NORMAL), white(), None);
                let tr = Bounds { origin: point(rr.origin.x + px(6.0), rr.origin.y + px(6.0)), size: size(px(g.w + 10.0), px(g.h + 4.0)) };
                fill(gr, tr, tr.size.height / 2.0, photo_pill());
                g.paint(gr, point(tr.origin.x + px(5.0), tr.origin.y + px(2.0)));
            }
            if let Some(f) = pp.progress {
                ring(gr, rr.center(), 20.0, f, white());
            }
        }
        Some(Media::Voice { waveform, duration, .. }) => {
            let c = point(r.origin.x + px(20.0), r.center().y);
            disc(gr, c, 18.0, look.accent);
            if pp.playing.is_some() {
                for dx in [-4.0, 4.0] {
                    fill(gr, Bounds { origin: point(c.x + px(dx - 2.0), c.y - px(6.5)), size: size(px(4.0), px(13.0)) }, px(1.0), white());
                }
            } else {
                triangle(gr, [(-5.0, -8.0), (-5.0, 8.0), (9.0, 0.0)], c, white());
            }
            if let Some(f) = pp.progress {
                ring(gr, c, 18.0, f, white());
            }
            // Count the bars at the same whole-pixel pitch we draw them
            // with. At 1.5× each three-point step takes five pixels.
            let (left, top, right) = (r.origin.x + px(46.0), r.origin.y + px(4.0), r.right());
            let wh = 20.0;
            let played = pp.playing.unwrap_or(0.0);
            let s = gr.scale_factor();
            let bottom = style::snap_coord(gr, top + px(wh));
            let (w, step) = ((2.0 * s).round(), (3.0 * s).round());
            let x0 = (f32::from(left) * s).round();
            let span = (f32::from(right) * s).round() - x0;
            let n = 1 + ((span - w) / step).max(0.0) as usize;
            for i in 0..n {
                let v = if waveform.is_empty() { 4 } else { waveform[i * waveform.len() / n] } as f32;
                let h = ((2.0 + v / 31.0 * wh).min(wh) * s).round().max(1.0) / s;
                let x = x0 + i as f32 * step;
                let ink = if (i as f32 / n as f32) < played { look.accent } else { look.accent.opacity(0.35) };
                fill(gr, Bounds::from_corners(point(px(x / s), bottom - px(h)), point(px((x + w) / s), bottom)), px(1.0), ink);
            }
            let t = match pp.playing {
                Some(f) => olo_tg::clock(f * duration),
                None => olo_tg::clock(*duration),
            };
            let g = line(&t, META, font(FontWeight::NORMAL), if m.out { look.ours_dim } else { look.dim }, None);
            g.paint(gr, point(left, bottom + px(3.0)));
        }
        Some(Media::Audio { .. }) | Some(Media::File { .. }) => {
            let ic = point(r.origin.x + px(21.0), r.origin.y + px(21.0));
            disc(gr, ic, 20.0, look.accent);
            match pp.progress {
                Some(f) => ring(gr, ic, 15.0, f, white()),
                None if matches!(m.media, Some(Media::Audio { .. })) => triangle(gr, [(-5.0, -8.0), (-5.0, 8.0), (9.0, 0.0)], ic, white()),
                None => document(gr, ic, white()),
            }
            if let Some((tg, dg)) = &laid.media_text {
                tg.paint(gr, point(r.origin.x + px(52.0), r.origin.y + px(3.0)));
                dg.paint(gr, point(r.origin.x + px(52.0), r.origin.y + px(5.0 + tg.h)));
            }
        }
        Some(Media::Sticker { .. }) => match &pp.picture {
            Some(img) => sticker_picture(gr, r, img),
            None => fill(gr, r, px(8.0), look.text.opacity(0.06)),
        },
        _ => {
            if let Some((tg, dg)) = &laid.media_text {
                tg.paint(gr, r.origin);
                dg.paint(gr, point(r.origin.x, r.origin.y + px(tg.h + 2.0)));
            }
        }
    }
}

/// A sticker's picture in its box `r`: an animated one's frame, drawn
/// for that box at the window's scale (`stickers.rs`), at whole device
/// pixels its own size, one to one; anything else fitted, its own shape
/// kept (a video sticker's file may not be the shape Telegram says).
fn sticker_picture(gr: &mut Painter, r: Bounds<Pixels>, img: &Arc<RenderImage>) {
    let px = img.size(0);
    let (iw, ih) = ((px.width.0 as f32).max(1.0), (px.height.0 as f32).max(1.0));
    let (w, h) = (f32::from(r.size.width), f32::from(r.size.height));
    let s = gr.scale_factor();
    let (dw, dh) = if (iw - w * s).abs() <= 1.0 && (ih - h * s).abs() <= 1.0 {
        (iw / s, ih / s)
    } else {
        let k = (w / iw).min(h / ih);
        (iw * k, ih * k)
    };
    let _ = gr.paint_image(style::snap_centred(gr, r.center(), dw, dh), Corners::default(), img.clone(), 0, false);
}

/// One tick (sent) or two (read); a clock while sending, "!" if it failed.
fn ticks(gr: &mut Painter, left_mid: Point<Pixels>, read: bool, pending: Option<(u64, Pending)>, ink: Hsla) {
    let at = |x: f32, y: f32| point(left_mid.x + px(x), left_mid.y + px(y));
    let w = px(1.3);
    match pending {
        Some((_, Pending::Sending)) => {
            let c = at(6.0, 0.0);
            gr.paint_sector(c, px(4.5 - 0.65), px(4.5 + 0.65), 0.0, std::f32::consts::TAU, ink);
            gr.paint_segment(c, at(6.0, -3.0), w, false, ink);
            gr.paint_segment(c, at(8.0, 0.0), w, false, ink);
        }
        Some((_, Pending::Failed)) => {
            let c = at(6.0, 0.0);
            disc(gr, c, 5.5, rgb(0xE53E3E).into());
            style::label(gr, c.x, c.y, Align::Center, "!", 9.0, font(FontWeight::BOLD), white());
        }
        None => {
            let mut path = PathBuilder::stroke(w);
            path.move_to(at(0.0, 0.0));
            path.line_to(at(3.0, 3.0));
            path.line_to(at(9.0, -3.5));
            if read {
                path.move_to(at(7.0, 3.0));
                path.line_to(at(13.0, -3.5));
            }
            if let Ok(path) = path.build() {
                gr.paint_path(path, ink);
            }
        }
    }
}

/// A small eye (a channel post's views), centred at `c`.
fn eye(gr: &mut Painter, c: Point<Pixels>, ink: Hsla) {
    let mut path = PathBuilder::stroke(px(1.0));
    for side in [-1.0f32, 1.0] {
        for i in 0..=12 {
            let t = i as f32 / 12.0 * std::f32::consts::PI;
            let q = point(c.x + px(-4.5 * t.cos()), c.y + px(-2.6 * t.sin() * side));
            if i == 0 { path.move_to(q) } else { path.line_to(q) }
        }
    }
    if let Ok(path) = path.build() {
        gr.paint_path(path, ink);
    }
    disc(gr, c, 1.4, ink);
}

/// A page with a folded corner (a file), centred at `c`: its edges whole
/// device pixels, each down the middle of its pixels so it's crisp.
fn document(gr: &mut Painter, c: Point<Pixels>, ink: Hsla) {
    let s = gr.scale_factor();
    let dev = (1.5 * s).round().max(1.0);
    let at = |v: f32| ((v * s - dev / 2.0).round() + dev / 2.0) / s;
    let (cx_, cy_) = (f32::from(c.x), f32::from(c.y));
    let (l, t, r, b) = (at(cx_ - 6.0), at(cy_ - 7.5), at(cx_ + 6.0), at(cy_ + 7.5));
    let fold = (4.0 * s).round() / s;
    let mut path = PathBuilder::stroke(px(dev / s));
    let p = |x: f32, y: f32| point(px(x), px(y));
    path.move_to(p(l, t));
    path.line_to(p(r - fold, t));
    path.line_to(p(r, t + fold));
    path.line_to(p(r, b));
    path.line_to(p(l, b));
    path.close();
    path.move_to(p(r - fold, t));
    path.line_to(p(r - fold, t + fold));
    path.line_to(p(r, t + fold));
    if let Ok(path) = path.build() {
        gr.paint_path(path, ink);
    }
}

/// A ring of progress round `c`, from 12 o'clock.
pub fn ring(gr: &mut Painter, c: Point<Pixels>, radius: f32, fraction: f32, ink: Hsla) {
    gr.paint_sector(c, px(radius - 1.0), px(radius + 1.0), 0.0, fraction.clamp(0.02, 1.0) * std::f32::consts::TAU, ink);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_voice_waveform_reaches_the_inset_without_leaving_the_bubble() {
        use olo_kit::{Cx, Element, Styled as _, View, WindowOptions, canvas, lint};

        struct Voice;
        impl View for Voice {
            type Message = ();
            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                canvas(|gr, _| {
                    let look = Look::of(&olo_kit::theme::palette());
                    let place = Place { first: true, last: true, many: false };
                    let m = Message { media: Some(Media::Voice { duration: 14., waveform: vec![16; 64], size: 23000 }), ..Default::default() };
                    let laid = lay(&m, place, &look, 306., "3:31 PM", None, true);
                    let style = Paint { look: &look, place, picture: None, sender_pic: None, progress: None, read: false, playing: None, selected: false };
                    paint(gr, point(px(17.), px(10.)), &m, &laid, &style);
                })
                .size_full()
            }
        }
        let _lint = lint::Lint::new();
        let window = olo_kit::open_window(WindowOptions::new("Voice", 352., 112.), |_| Voice);
        for scale in [1., 1.25, 1.5, 1.75, 2.] {
            lint::drawn(&window, move |cx| cx.set_headless_scale(scale));
            lint::settle(&window);
            let gap = lint::drawn(&window, move |cx| {
                assert_eq!(cx.scale_factor(), scale);
                let before = cx.set_paint_ext(Some(Box::new(Vec::<Bounds<Pixels>>::new())));
                cx.refresh();
                assert!(cx.flush_now());
                let fills = cx.set_paint_ext(before).unwrap().downcast::<Vec<Bounds<Pixels>>>().unwrap();
                let right = |bars| fills.iter().filter(|r| (r.size.width <= px(3.)) == bars).map(|r| f32::from(r.right())).reduce(f32::max).unwrap();
                right(false) - right(true)
            });
            assert!((PAD.0 - 0.5..=PAD.0 + 4.0).contains(&gap), "the final bar left {gap} points inside the bubble at {scale}×");
        }
        window.close();
    }

    /// Check the sent message as well as its time and ticks on the blue fill.
    #[test]
    fn the_time_on_ones_own_message_reads_in_every_look() {
        use olo_kit::palette::{ThemeMode, contrast, looks, mix};
        let rgba = |c: Hsla| {
            let c = olo_kit::Rgba::from(c);
            [c.r, c.g, c.b, c.a].map(|v| (v * 255.0).round() as u8)
        };
        let mut faults = Vec::new();
        for theme in looks::THEMES {
            for mode in [ThemeMode::Light, ThemeMode::Dark] {
                let look = Look::of(&looks::palette(theme.id, mode));
                let ground = rgba(look.ours);
                for (what, ink) in [("message", look.text), ("time", look.ours_dim)] {
                    let [r, g, b, a] = rgba(ink);
                    let reads = contrast(mix(ground, [r, g, b, 255], f32::from(a) / 255.0), ground);
                    if reads < 4.5 {
                        faults.push(format!("{} {mode:?} {what}: {reads:.2}", theme.id));
                    }
                }
            }
        }
        assert!(faults.is_empty(), "{}", faults.join("\n"));
    }

    /// A time that lies on a pill of its own takes the colour made for that
    /// pill, whoever sent it: under a sticker or a large emoji, and on a
    /// photo, in every look. (Fault: it took a card's quiet grey, 1.1 to 1
    /// on Classic's light pill, so a sticker's time couldn't be seen.)
    #[test]
    fn a_time_on_a_pill_takes_the_pills_colour() {
        use olo_kit::palette::{ThemeMode, looks};
        let sticker = Media::Sticker { emoji: "🚂".into(), animated: true, w: 512, h: 512 };
        let photo = Media::Photo { w: 800, h: 600, thumb: None };
        for theme in looks::THEMES {
            for mode in [ThemeMode::Light, ThemeMode::Dark] {
                let look = Look::of(&looks::palette(theme.id, mode));
                let over = [("a sticker", "", Some(sticker.clone()), look.pill_text), ("a large emoji", "🎉", None, look.pill_text), ("a photo", "", Some(photo.clone()), white())];
                for (what, text, media, ink) in over {
                    let wanted = line("8:35 PM", META, font(FontWeight::NORMAL), ink, None);
                    for out in [false, true] {
                        let m = Message { out, text: text.into(), media: media.clone(), ..Message::default() };
                        let laid = lay(&m, Place { first: true, last: true, many: false }, &look, 600.0, "8:35 PM", None, true);
                        assert!(laid.meta_over, "{what}'s time lies on a pill");
                        assert_eq!(format!("{:?}", laid.meta.0.shaped), format!("{:?}", wanted.shaped), "{what}'s time in {} {mode:?}, sent: {out}", theme.id);
                    }
                }
            }
        }
    }

    /// A photo's white time, and a video's white length, read at 4.5 to 1 on
    /// their pill where the picture is white. (Fault: 3.15 to 1 for the time.)
    #[test]
    fn a_photos_time_reads_on_a_white_photo() {
        use olo_kit::palette::{contrast, mix};
        let pill = olo_kit::Rgba::from(photo_pill());
        let photo = [255, 255, 255, 255];
        let ground = mix(photo, [pill.r, pill.g, pill.b, 1.0].map(|v| (v * 255.0).round() as u8), pill.a);
        let reads = contrast([255, 255, 255, 255], ground);
        assert!(reads >= 4.5, "{reads:.2} on {ground:?}");
    }

    #[test]
    fn channel_view_count_keeps_its_eye_clear_of_the_last_word() {
        let message = Message { text: "Morning update".into(), views: Some(18_204), ..Message::default() };
        let look = Look::of(&olo_kit::theme::palette());
        for col in [200., 440.] {
            let laid = lay(&message, Place { first: true, last: true, many: false }, &look, col, "8:35 PM", None, true);
            let (text, (x, y)) = laid.text.as_ref().unwrap();
            let (_, (count, top)) = laid.meta;
            // The eye is 10 pt wide and sits 4 pt before the number.
            let left = count - 14.;
            assert!(left >= laid.bubble.x + PAD.0, "view count outside its inset at {col}");
            if top < y + text.h {
                let edge = x + text.last_line().0;
                assert!(left - edge >= 9.5, "text ends at {edge}, eye starts at {left}");
            }
        }
    }

    #[test]
    fn a_link_preview_measures_and_hits_only_the_visible_rows() {
        let url = "https://example.org/garden";
        let hidden = "https://example.org/directions";
        let description = format!("{} Directions and hours: {hidden}", "North gate and gardens. ".repeat(12));
        let message = Message {
            media: Some(Media::WebPage { url: url.into(), site: None, title: None, description: Some(description.clone()), photo: false }),
            ..Message::default()
        };
        let look = Look::of(&olo_kit::theme::palette());
        let laid = lay(&message, Place { first: true, last: true, many: false }, &look, 240.0, "8:35 PM", None, true);
        let (_, parts) = laid.page.as_ref().expect("a link preview");
        let text = &parts[0].0;
        assert_eq!(text.h, text.lh * 4.0);
        let width = f32::from(text.lines[0].wrap_width.expect("the preview wraps"));
        assert!(text.w <= width.ceil(), "preview takes {} points in {width} points of room", text.w);
        let visible = description.find("North gate").unwrap();
        assert!(!text.rects_of(visible..visible + "North".len()).is_empty());
        let start = description.find(hidden).unwrap();
        assert!(text.rects_of(start..start + hidden.len()).is_empty(), "the omitted link has no hit region");

        let hits = areas(point(px(0.0), px(0.0)), &message, &laid);
        let (bounds, _) = hits.iter().find(|(_, hit)| matches!(hit, Hit::Link(target) if target == url)).expect("the preview is still clickable");
        assert!(bounds.right() <= px(laid.bubble.right()));
    }

    #[test]
    fn names_to_initials() {
        assert_eq!(short_count(18_204), "18K");
        assert_eq!(short_count(9_311), "9.3K");
        assert_eq!(short_count(2_000), "2K");
    }

    #[test]
    fn emoji_alone_is_big() {
        let m = |t: &str| Message { text: t.into(), ..Message::default() };
        assert!(big_emoji(&m("🎉")));
        assert!(big_emoji(&m("👍🏽 ❤\u{FE0F}")));
        assert!(!big_emoji(&m("hi 🎉")));
        assert!(!big_emoji(&m("🎉🎉🎉🎉")));
    }

    #[test]
    fn reaction_display_restores_variation_selector_for_bmp_emoji() {
        assert_eq!(reaction_display_emoji("❤"), "❤️");
        assert_eq!(reaction_display_emoji("❤️"), "❤️");
        assert_eq!(reaction_display_emoji("❤\u{200D}🔥"), "❤️\u{200D}🔥");
        assert_eq!(reaction_display_emoji("👍"), "👍");
        assert_eq!(reaction_display_emoji("✍"), "✍️");
    }

    #[test]
    fn outgoing_short_message_reactions_stay_inside_column() {
        let col = 320.0_f32;
        let m = Message {
            id: 1,
            out: true,
            text: "Hi".into(),
            reactions: vec![
                olo_tg::Reaction { emoji: "👍".into(), count: 1, mine: true, custom_id: None },
                olo_tg::Reaction { emoji: "❤".into(), count: 2, mine: false, custom_id: None },
                olo_tg::Reaction { emoji: "🔥".into(), count: 3, mine: false, custom_id: None },
                olo_tg::Reaction { emoji: "🎉".into(), count: 4, mine: false, custom_id: None },
            ],
            ..Message::default()
        };
        let look = Look::of(&olo_kit::theme::palette());
        let laid = lay(&m, Place { first: true, last: true, many: false }, &look, col, "8:35 PM", None, true);
        assert_eq!(laid.reactions.len(), 4);
        let max_right = laid.reactions.iter().map(|(r, ..)| r.right()).fold(0.0_f32, f32::max);
        assert!((max_right - laid.bubble.right()).abs() < 0.5, "outgoing reaction row right={max_right} must align to bubble.right()={}", laid.bubble.right());
        for (rect, ..) in &laid.reactions {
            assert!(rect.x >= 0.0, "reaction rect x={} went negative", rect.x);
            assert!(rect.right() <= col + 0.5, "reaction rect right={} overflowed column width {col}", rect.right());
        }
    }

    #[test]
    fn incoming_group_bare_reactions_stay_inside_column() {
        let col = 274.0_f32;
        let m = Message {
            id: 2,
            out: false,
            media: Some(Media::Sticker { emoji: "😀".into(), animated: false, w: 512, h: 512 }),
            reactions: vec![
                olo_tg::Reaction { emoji: "👍".into(), count: 1, mine: true, custom_id: None },
                olo_tg::Reaction { emoji: "❤".into(), count: 2, mine: false, custom_id: None },
                olo_tg::Reaction { emoji: "🔥".into(), count: 3, mine: false, custom_id: None },
                olo_tg::Reaction { emoji: "🎉".into(), count: 4, mine: false, custom_id: None },
                olo_tg::Reaction { emoji: "😂".into(), count: 5, mine: false, custom_id: None },
                olo_tg::Reaction { emoji: "😮".into(), count: 6, mine: false, custom_id: None },
            ],
            ..Message::default()
        };
        let look = Look::of(&olo_kit::theme::palette());
        let laid = lay(&m, Place { first: true, last: true, many: true }, &look, col, "8:35 PM", None, true);
        assert_eq!(laid.shape, Shape::Bare);
        assert_eq!(laid.reactions.len(), 6);
        for (rect, ..) in &laid.reactions {
            assert!(rect.x >= AVATAR + 8.0 - 0.5, "incoming group bare reaction x={} invaded avatar gutter", rect.x);
            assert!(rect.right() <= col + 0.5, "incoming group bare reaction right={} overflowed column width {col}", rect.right());
        }
    }

    #[test]
    fn service_message_reactions_lay_out_centered_and_respect_can_react() {
        let col = 240.0_f32;
        let reactions = vec![
            olo_tg::Reaction { emoji: "👍".into(), count: 1, mine: true, custom_id: None },
            olo_tg::Reaction { emoji: "❤".into(), count: 2, mine: false, custom_id: None },
            olo_tg::Reaction { emoji: "🔥".into(), count: 3, mine: false, custom_id: None },
            olo_tg::Reaction { emoji: "🎉".into(), count: 4, mine: false, custom_id: None },
            olo_tg::Reaction { emoji: "😂".into(), count: 5, mine: false, custom_id: None },
        ];
        let m_reactable = Message { id: 10, service: Some("Ann pinned a message".into()), reactions_are_possible: true, reactions: reactions.clone(), ..Message::default() };
        let look = Look::of(&olo_kit::theme::palette());
        let laid = lay(&m_reactable, Place { first: true, last: true, many: true }, &look, col, "9:00 PM", None, true);
        assert_eq!(laid.shape, Shape::Service);
        assert_eq!(laid.reactions.len(), 5);
        let first_y = laid.reactions[0].0.y;
        let last_r = laid.reactions.last().unwrap().0;
        assert!(last_r.y > first_y, "5 service reactions in 240 pt column should wrap to a second row");
        assert!((laid.height - last_r.bottom()).abs() < 0.5, "service message height must extend to last reaction row");
        // Verify each wrapped row is centered in `[0, col]` and non-negative.
        for (rect, ..) in &laid.reactions {
            assert!(rect.x >= 0.0 && rect.right() <= col + 0.5);
        }
        let row1: Vec<R> = laid.reactions.iter().filter(|(r, ..)| (r.y - first_y).abs() < 0.5).map(|(r, ..)| *r).collect();
        let row1_mid = (row1.first().unwrap().x + row1.last().unwrap().right()) / 2.0;
        assert!((row1_mid - col / 2.0).abs() < 1.0, "service reactions row1 midpoint {row1_mid} should be centered around {}", col / 2.0);
        let o = point(px(12.0), px(100.0));
        let last_center = last_r.at(o).center();
        assert_eq!(hit_at(o, &m_reactable, &laid, last_center), Some(Hit::Reaction(olo_tg::ReactionChoice::Emoji("😂".into()))));

        // When reactions_are_possible == false, lay out the read-only message
        // itself and verify pills are still laid out, visible, and right-clickable
        // via `contains`, while exposing neither Hit::Reaction nor a pointing hand.
        let m_readonly = Message { id: 11, service: Some("Ann pinned a message".into()), reactions_are_possible: false, reactions, ..Message::default() };
        let laid_readonly = lay(&m_readonly, Place { first: true, last: true, many: true }, &look, col, "9:00 PM", None, true);
        assert_eq!(laid_readonly.shape, Shape::Service);
        assert_eq!(laid_readonly.reactions.len(), 5);
        assert!((laid_readonly.height - laid_readonly.reactions.last().unwrap().0.bottom()).abs() < 0.5);
        let ro_last_center = laid_readonly.reactions.last().unwrap().0.at(o).center();
        assert_eq!(hit_at(o, &m_readonly, &laid_readonly, ro_last_center), None);
        assert!(hit_rects(o, &m_readonly, &laid_readonly).is_empty(), "read-only service reactions must not register pointing-hand cursor");
        assert!(contains(o, &m_readonly, &laid_readonly, ro_last_center), "read-only service reaction pill remains inside message hit region");
    }

    #[test]
    fn a_visible_part_of_a_message_has_an_agent_click_target() {
        let look = Look::of(&olo_kit::theme::palette());
        let o = point(px(16.0), px(40.0));
        for message in [
            Message { id: 1, media: Some(Media::Sticker { emoji: "🎉".into(), animated: false, w: 128, h: 140 }), ..Message::default() },
            Message {
                id: 2,
                service: Some("Ann pinned a message".into()),
                reactions_are_possible: true,
                reactions: vec![olo_tg::Reaction { emoji: "👍".into(), count: 1, mine: false, custom_id: None }],
                ..Message::default()
            },
        ] {
            let laid = lay(&message, Place { first: true, last: true, many: true }, &look, 320.0, "8:10 PM", None, true);
            let pill = if message.id == 1 { bare_meta_rect(o, &message, &laid) } else { laid.reactions[0].0.at(o) };
            let viewport = Bounds::from_corners(point(px(0.), pill.center().y), point(px(360.), pill.bottom() + px(60.)));
            let listed = item_bounds(o, &message, &laid, viewport).expect("the last pill is still visible");
            assert!(listed.origin.y >= viewport.origin.y && listed.bottom() <= viewport.bottom(), "offscreen agent target {listed:?} in {viewport:?}");
            assert!(contains(o, &message, &laid, listed.center()));
            if message.id == 2 {
                assert!(matches!(hit_at(o, &message, &laid, listed.center()), Some(Hit::Reaction(_))));
            }
        }
    }

    #[test]
    fn bare_narrow_wide_stickers_and_big_emoji_subrects_and_item_bounds() {
        let look = Look::of(&olo_kit::theme::palette());
        let o = point(px(16.0), px(40.0));
        let cases = [
            // Narrow incoming sticker (32x512): bubble wider than sticker due to timestamp.
            Message { id: 20, out: false, media: Some(Media::Sticker { emoji: "🦒".into(), animated: true, w: 32, h: 512 }), ..Message::default() },
            // Wide outgoing sticker (512x60): bubble center falls in 4pt gap between media and timestamp.
            Message { id: 21, out: true, media: Some(Media::Sticker { emoji: "🚂".into(), animated: true, w: 512, h: 60 }), ..Message::default() },
            // Outgoing large emoji with edited timestamp wider than the emoji.
            Message { id: 22, out: true, text: "🎉".into(), edited: Some(1_700_000_000), ..Message::default() },
            // Incoming large emoji.
            Message { id: 23, out: false, text: "🎉".into(), ..Message::default() },
        ];
        for m in &cases {
            let laid = lay(m, Place { first: true, last: true, many: true }, &look, 360.0, "12:34 PM", None, true);
            assert_eq!(laid.shape, Shape::Bare);
            let ib = item_bounds(o, m, &laid, Bounds { origin: o, size: size(px(360.0), px(laid.height)) }).unwrap();
            assert!(contains(o, m, &laid, ib.center()), "item_bounds center must hit for bare message id={}", m.id);
            let meta = bare_meta_rect(o, m, &laid);
            assert!(contains(o, m, &laid, meta.center()), "timestamp pill center must hit for bare message id={}", m.id);
            let mut combined_edges = hit_rects(o, m, &laid);
            for_each_extra_pointer_edge(o, m, &laid, |r| combined_edges.push(r));
            assert!(combined_edges.contains(&meta), "combined pointer edges must include bare_meta_rect for id={}", m.id);
            // Clipping reconstructs the width from the right edge. A fractional
            // emoji width can round differently while all four edges still agree.
            assert!(combined_edges.iter().any(|r| r.origin == ib.origin && r.bottom_right() == ib.bottom_right()), "pointer edges must match the agent target {ib:?} for id={}", m.id);
            let c = ib.center();
            for (d, inside) in [(px(0.5), true), (px(-0.5), false)] {
                for q in [point(ib.left() + d, c.y), point(ib.right() - d, c.y), point(c.x, ib.top() + d), point(c.x, ib.bottom() - d)] {
                    assert_eq!(contains(o, m, &laid, q), inside, "hover at {q:?} for id={}", m.id);
                    assert_eq!(hit_at(o, m, &laid, q), (inside && m.media.is_some()).then_some(Hit::Media), "click at {q:?} for id={}", m.id);
                }
            }
            // Check empty horizontal strip beside whichever of content or timestamp is narrower.
            let b = laid.bubble.at(o);
            if meta.size.width + px(8.0) < b.size.width {
                let blank_x = if m.out { b.origin.x + px(2.0) } else { b.right() - px(2.0) };
                let blank = point(blank_x, meta.center().y);
                assert!(!contains(o, m, &laid, blank), "blank strip beside bare timestamp must miss for id={}", m.id);
            }
            if ib.size.width + px(8.0) < b.size.width {
                let blank_x = if m.out { b.origin.x + px(2.0) } else { b.right() - px(2.0) };
                let blank = point(blank_x, ib.center().y);
                assert!(!contains(o, m, &laid, blank), "blank strip beside narrow bare content must miss for id={}", m.id);
            }
        }
    }
}
