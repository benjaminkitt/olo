//! A person's picture where there's no photograph of them: their
//! initials on a colour of their own, round (a chat's row, a contact's
//! card, a conversation's header), and their photograph when there is
//! one. The colour is by an id (the same person the same colour
//! everywhere): Telegram's seven. (Telegram's, moved here when Phone
//! wanted the same.)
//!
//! And a person among others, where who is here matters more than a
//! picture (Agent Armada's people on its agents): their [`mark`], the
//! first letter of their handle on a colour of the look's own, round,
//! and a [`stack`] of several, overlapping, "+N" past three; and a
//! [`StackButton`], the stack pressed for the list of them.

use std::rc::Rc;
use std::sync::Arc;

use olo_theme::{Hue, Rgba};

use crate::{
    Bounds, ClickEvent, Corners, Element, FontWeight, Hsla, IntoElement, Painter, Pixels, Point, RenderImage, SharedString, WindowCx, hsla, point, px, rgb,
    style::{self, Align},
    white,
};

/// An id for [`color`] and [`picture`] from words (a number, an
/// address): the same words, the same colour.
pub fn id_of(words: &str) -> i64 {
    // (FNV-1a: stable from run to run, which the standard hasher isn't
    // promised to be.)
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in words.bytes() {
        h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    (h >> 1) as i64
}

/// Seven colours for people and chats (names in groups, pictures that
/// are initials): bright for fills, and a readable ink.
pub fn color(id: i64, dark: bool) -> (Hsla, Hsla) {
    const FILL: [u32; 7] = [0xFF845E, 0xFEBB5B, 0xB694F9, 0x9AD164, 0x5BCBE3, 0x5CAFFA, 0xFF8AAC];
    const INK_LIGHT: [u32; 7] = [0xCC5049, 0xD67722, 0x955CDB, 0x40A920, 0x309EBA, 0x368AD1, 0xC7508B];
    const INK_DARK: [u32; 7] = [0xFF8E86, 0xFFA357, 0xB18FFF, 0x7CD65F, 0x45D8E8, 0x7AC9FF, 0xFF7FD5];
    let i = (id.unsigned_abs() % 7) as usize;
    (rgb(FILL[i]).into(), rgb(if dark { INK_DARK[i] } else { INK_LIGHT[i] }).into())
}

/// A person's or chat's picture: their photo when it's here, else their
/// initials on their colour, round.
pub fn picture(gr: &mut Painter, r: Bounds<Pixels>, id: i64, name: &str, img: Option<&Arc<RenderImage>>, dark: bool) {
    picture_on_line(gr, r, id, name, img, dark);
}

/// Draw the picture and return the baseline for a name beside it.
/// Initials set the baseline. A photo centers a plain label.
pub fn picture_on_line(gr: &mut Painter, r: Bounds<Pixels>, id: i64, name: &str, img: Option<&Arc<RenderImage>>, dark: bool) -> Pixels {
    let r = style::snap(gr, r);
    let radius = r.size.width.min(r.size.height) / 2.0;
    let c = r.center();
    if let Some(img) = img {
        let _ = gr.paint_image(r, Corners::all(radius), img.clone(), 0, false);
        let hair = style::hairline(gr);
        gr.paint_sector(c, radius - hair, radius, 0.0, std::f32::consts::TAU, hsla(0.0, 0.0, 0.0, 30.0 / 255.0));
        return style::baseline_at(gr, c.y, style::PLAIN_SIZE);
    }
    let (fill, _) = color(id, dark);
    gr.paint_sector(c, px(0.0), radius, 0.0, std::f32::consts::TAU, fill);
    // Lit from above: a lighter top half of the same colour.
    gr.paint_sector(c, px(0.0), radius, 1.5 * std::f32::consts::PI, std::f32::consts::PI, hsla(0.0, 0.0, 1.0, 28.0 / 255.0));
    let letters = initials(name);
    let h = f32::from(r.size.height);
    let size = (h * if letters.chars().count() > 1 { 0.38 } else { 0.44 }).round();
    style::label(gr, c.x, c.y, Align::Center, letters, size, style::ui_font(FontWeight::BOLD), white());
    style::baseline_at(gr, c.y, size)
}

/// Somebody with no name known (a number, an address): a head and
/// shoulders on their colour.
pub fn nobody(gr: &mut Painter, r: Bounds<Pixels>, id: i64, dark: bool) {
    let r = style::snap(gr, r);
    let radius = r.size.width.min(r.size.height) / 2.0;
    let c = r.center();
    let (fill, _) = color(id, dark);
    gr.paint_sector(c, px(0.0), radius, 0.0, std::f32::consts::TAU, fill);
    gr.paint_sector(c, px(0.0), radius, 1.5 * std::f32::consts::PI, std::f32::consts::PI, hsla(0.0, 0.0, 1.0, 28.0 / 255.0));
    // The head, and the shoulders: the top half of a disc below it, its
    // flat foot inside the picture.
    let d = f32::from(radius) * 2.0;
    gr.paint_sector(crate::point(c.x, c.y - px(d * 0.12)), px(0.0), px(d * 0.16), 0.0, std::f32::consts::TAU, white());
    gr.paint_sector(crate::point(c.x, c.y + px(d * 0.36)), px(0.0), px(d * 0.27), 1.5 * std::f32::consts::PI, std::f32::consts::PI, white());
}

/// "MO" for "Mira Okafor", "D" for "Design".
pub fn initials(name: &str) -> String {
    let words: Vec<&str> = name.split_whitespace().filter(|w| w.chars().next().is_some_and(char::is_alphanumeric)).collect();
    let first = |w: &str| w.chars().next().map(|c| c.to_uppercase().collect::<String>()).unwrap_or_default();
    match words.as_slice() {
        [] => name.chars().find(|c| !c.is_whitespace()).map(|c| c.to_string()).unwrap_or_default(),
        [one] => first(one),
        [a, .., b] => format!("{}{}", first(a), first(b)),
    }
}

// ---- A person among others: a mark, a stack of marks ----

/// The size of a person's mark in a list's row or an item (Agent
/// Armada's sidebar and Activity), in points across. On the 4-point
/// grid, as each size is: whole pixels at every scale.
pub const MARK_ROW: f32 = 16.0;
/// In a head (an agent's, over what it shows).
pub const MARK_HEAD: f32 = 20.0;
/// In a list of people (who is here).
pub const MARK_LIST: f32 = 24.0;
/// The most marks a [`stack`] shows; the rest are "+N".
pub const STACK_MOST: usize = 3;

/// The hues a person may have: the look's own that never mean a state.
/// Red, orange, yellow and green say failure, warning and health in the
/// same windows, and grey is what's neutral: none of them is a person.
const PERSON_HUES: [Hue; 5] = [Hue::Teal, Hue::Blue, Hue::Purple, Hue::Pink, Hue::Brown];

/// A person's hue, by their handle: the same handle the same hue on
/// every host and in every look.
pub fn hue_of(handle: &str) -> Hue {
    PERSON_HUES[(id_of(handle).unsigned_abs() % PERSON_HUES.len() as u64) as usize]
}

/// The letter a mark shows: the handle's first letter or digit, as a
/// capital ("?" where it has none).
pub fn letter_of(handle: &str) -> char {
    handle.chars().find(|c| c.is_alphanumeric()).and_then(|c| c.to_uppercase().next()).unwrap_or('?')
}

/// A person, as a mark shows them: `handle` gives its letter and hue,
/// `name` is said where the mark stands for them among others ("+2":
/// "Also here: Jo, Kim"), and `tip` is what its tip says and agents
/// read of it, their name first ("Sam (sam)" and what they are doing).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Someone {
    pub handle: SharedString,
    pub name: SharedString,
    pub tip: SharedString,
}

/// How far each mark of a stack `size` across stands from the last: the
/// next overlaps it by a fifth or so (16 → 12, 20 → 16, 24 → 20).
fn step(size: f32) -> f32 {
    size - 4.0
}

/// The ring round each mark and the "+N", in the colour it is drawn on,
/// that keeps marks overlapping apart: a point, in whole device pixels.
fn ring(g: &Painter) -> Pixels {
    let s = g.scale_factor();
    px(s.round().max(1.0) / s)
}

/// A person's mark: their handle's first letter on their hue, round,
/// `size` points across round `centre`, on device pixels, ringed in
/// `ground` (what it is drawn on). The letter is centred by its ink, to
/// the device pixel, in [`colours`]. Its tip, and what agents read of it,
/// is `someone.tip`. Returns where it is.
pub fn mark(g: &mut Painter, centre: Point<Pixels>, size: f32, someone: &Someone, ground: Rgba) -> Bounds<Pixels> {
    let r = style::snap_centred(g, centre, size, size);
    let (c, radius) = (r.center(), r.size.width / 2.0);
    let tau = std::f32::consts::TAU;
    g.paint_sector(c, px(0.0), radius + ring(g), 0.0, tau, style::c(ground));
    let (fill, ink) = colours(&crate::theme::palette(), &someone.handle);
    g.paint_sector(c, px(0.0), radius, 0.0, tau, style::c(fill));
    let ch = letter_of(&someone.handle);
    set_by_ink(g, c, (size * 0.56).round(), &ch.to_string(), ch, style::c(ink));
    note(g, r, &someone.tip);
    r
}

/// A person's fill and their letter's ink in `p`'s look: one ink for
/// everyone (white by day; at night the panel deepened, as a label's),
/// and their hue deepened or lightened till it reads on it (4:1). By
/// each hue's own best ink, a teal's letter was dark beside a blue's
/// white one, in one stack.
fn colours(p: &olo_theme::Palette, handle: &str) -> (Rgba, Rgba) {
    let ink = if p.is_dark() { olo_theme::mix(p.panel_background, olo_theme::BLACK, 0.6) } else { olo_theme::WHITE };
    (olo_theme::readable(p.hue(hue_of(handle)), ink, 4.0), ink)
}

/// `text` in bold `font_size` points, set in the middle of a shape round
/// `c` by its ink, as part of the shape (a mark's letter, a "+N"'s count;
/// not a line of text beside others): across by its glyph's ink where it
/// is one, else by its advance; up and down by `by`'s ink (the capital,
/// or the count's last figure).
fn set_by_ink(g: &mut Painter, c: Point<Pixels>, font_size: f32, text: &str, by: char, ink: Hsla) {
    let font = style::ui_font(FontWeight::BOLD);
    let one = text.chars().count() == 1;
    let text = SharedString::from(text.to_owned());
    let ts = g.text_system().clone();
    let run = olo_interface::TextRun { len: text.len(), font: font.clone(), color: ink, background_color: None, underline: None, strikethrough: None, size: None };
    let line = ts.shape_line(text, px(font_size), &[run], None);
    // The glyph's ink, from its pen and its baseline (rising from it): a
    // capital's is its cap height, a digit's a little over, and a letter
    // of another script its own.
    let ink_box = line.runs.first().and_then(|run| ts.typographic_bounds(run.font_id, px(font_size), by).ok()).filter(|b| b.size.width > px(0.0) && b.size.height > px(0.0));
    let (left, baseline) = match ink_box {
        Some(b) if one => (c.x - b.origin.x - b.size.width / 2.0, c.y + b.origin.y + b.size.height / 2.0),
        Some(b) => (c.x - line.width / 2.0, c.y + b.origin.y + b.size.height / 2.0),
        None => (c.x - line.width / 2.0, c.y + px(font_size * style::CAP_HEIGHT / 2.0)),
    };
    let (left, baseline) = (style::snap_coord(g, left), style::snap_coord(g, baseline));
    let _ = line.paint(point(left, baseline - line.ascent), line.ascent + line.descent, g);
}

/// What a mark or a "+N" says, as a tip where the pointer rests on it
/// and to agents (an image named by it).
fn note(g: &mut Painter, r: Bounds<Pixels>, tip: &SharedString) {
    if tip.trim().is_empty() {
        return;
    }
    g.note_cut(tip.clone(), r);
    crate::agent::record(g, crate::agent::Node { role: "Image", name: Some(tip.clone()), bounds: r, enabled: true, ..Default::default() });
}

/// How many of a stack's `count` people show as marks `size` across in
/// `room` points, and how many as "+N" after them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StackFit {
    pub marks: usize,
    pub more: usize,
}

impl StackFit {
    /// Whether nothing shows.
    pub fn is_empty(&self) -> bool {
        self.marks == 0 && self.more == 0
    }
}

/// The words of a "+N".
fn more_text(more: usize) -> String {
    format!("+{more}")
}

/// How much of a "+N" shows beside marks `size` across: a pill as tall
/// as a mark, at least as wide as one. (After a mark it reaches under it
/// as well, as far as a mark overlaps the last.)
fn more_width(more: usize, size: f32) -> f32 {
    let font_size = (size * 0.5).round();
    let words = f32::from(style::text_width(more_text(more), font_size, style::ui_font(FontWeight::BOLD)));
    (words + size * 0.5).ceil().max(size)
}

/// How wide a stack is, as `fit` shows it.
pub fn stack_width(fit: StackFit, size: f32) -> f32 {
    let marks = if fit.marks == 0 { 0.0 } else { size + step(size) * (fit.marks - 1) as f32 };
    match (fit.marks, fit.more) {
        (_, 0) => marks,
        (0, more) => more_width(more, size),
        (_, more) => marks + more_width(more, size),
    }
}

/// How a stack of `count` people, marks `size` across, gives way in
/// `room` points: all of them where they fit, three at most; then a mark
/// fewer for each "+N" that fits; then "+N" alone; then nothing. (A
/// row's name is never cut for it: what holds the stack says how much
/// room is left after the name.)
pub fn stack_fit(count: usize, size: f32, room: f32) -> StackFit {
    for marks in (0..=count.min(STACK_MOST)).rev() {
        let fit = StackFit { marks, more: count - marks };
        if !fit.is_empty() && stack_width(fit, size) <= room + 0.01 {
            return fit;
        }
    }
    StackFit::default()
}

/// A stack of `people`'s marks, `size` across and centred on `cy`, in
/// `room` points from `x` (its left edge, or its right with
/// [`Align::Right`]), as [`stack_fit`] gives way: the first person on
/// top and nearest the start, "+N" after the last mark, its tip naming
/// the rest. Drawn on `ground`. Returns where it is, if any of it shows.
#[allow(clippy::too_many_arguments)]
pub fn stack(g: &mut Painter, x: Pixels, cy: Pixels, align: Align, size: f32, people: &[Someone], room: f32, ground: Rgba) -> Option<Bounds<Pixels>> {
    // (A device pixel over: a box made `stack_width` wide is that less a
    // fraction where it is snapped, at 1.75× (58 points, 57.7): a mark
    // fewer, and the box's end left bare.)
    let fit = stack_fit(people.len(), size, room + 1.0 / g.scale_factor());
    if fit.is_empty() {
        return None;
    }
    let width = stack_width(fit, size);
    let left = match align {
        Align::Right => x - px(width),
        Align::Center => x - px(width / 2.0),
        Align::Left => x,
    };
    let step = step(size);
    // ("+N" first, under the marks: it reaches under the last mark, as a
    // mark does, and its words are set in what shows of it.)
    if fit.more > 0 {
        let under = if fit.marks > 0 { size - step } else { 0.0 };
        let w = more_width(fit.more, size) + under;
        let at = left + px(width - w);
        more(g, Bounds { origin: point(at, cy - px(size / 2.0)), size: crate::size(px(w), px(size)) }, under, size, fit.more, &people[fit.marks..], ground);
    }
    for (i, someone) in people[..fit.marks].iter().enumerate().rev() {
        mark(g, point(left + px(step * i as f32 + size / 2.0), cy), size, someone, ground);
    }
    Some(Bounds { origin: point(left, cy - px(size / 2.0)), size: crate::size(px(width), px(size)) })
}

/// "+N" for `rest`, in a neutral pill as tall as a mark, ringed in
/// `ground`, its first `under` points under the last mark: its tip names
/// them.
fn more(g: &mut Painter, at: Bounds<Pixels>, under: f32, size: f32, count: usize, rest: &[Someone], ground: Rgba) {
    let p = crate::theme::palette();
    let r = style::snap(g, at);
    let o = ring(g);
    let outer = Bounds { origin: point(r.left() - o, r.top() - o), size: crate::size(r.size.width + o * 2.0, r.size.height + o * 2.0) };
    g.paint_quad(olo_interface::fill(outer, style::c(ground)).corner_radii(outer.size.height / 2.0));
    let fill = style::neutral_bar_rgba(&p);
    g.paint_quad(olo_interface::fill(r, style::c(fill)).corner_radii(r.size.height / 2.0));
    // (By its figures' ink, as a mark's letter is: set as a line of text,
    // its baseline a device pixel off the name's beside it at 1×, the
    // layout review's "near-level".)
    let words = more_text(count);
    let by = words.chars().last().unwrap_or('0');
    set_by_ink(g, point((r.left() + px(under) + r.right()) / 2.0, r.center().y), (size * 0.5).round(), &words, by, style::ink_on(fill));
    let names: Vec<&str> = rest.iter().map(|s| s.name.as_ref()).collect();
    note(g, r, &SharedString::from(crate::tr!("Also here: {}", names.join(", "))));
}

/// What a [`StackButton`] does when pressed.
type OnPress = Rc<dyn Fn(&ClickEvent, &mut WindowCx)>;

/// How far a [`StackButton`]'s face reaches past its marks, each side:
/// what holds it sets it out by this where its marks are to meet an edge
/// (a status line's inset, as its words do).
pub const STACK_BUTTON_PAD: f32 = 3.0;

/// The people here as a button, pressed for the list of them (a
/// window's status line: Agent Armada's who is here): their [`stack`],
/// marks [`MARK_ROW`] across, flat as a [`crate::widgets::TextButton`]
/// is; under the pointer a quiet face, held a deeper one, each mark
/// ringed in it; focused, underlined in the keyboard's colour. Agents
/// read it as a button named by its `label` ("Who’s Here: Sam, Jo"), and
/// each mark in it as the person (its tip). As tall as a mark, its face
/// reaching [`STACK_BUTTON_PAD`] past it all round, into what holds it.
pub struct StackButton {
    id: SharedString,
    label: SharedString,
    people: Vec<Someone>,
    on_click: Option<OnPress>,
}

impl StackButton {
    pub fn new(id: impl Into<SharedString>, label: impl Into<SharedString>, people: Vec<Someone>) -> StackButton {
        StackButton { id: id.into(), label: label.into(), people, on_click: None }
    }

    pub fn on_click(mut self, f: impl Fn(&ClickEvent, &mut WindowCx) + 'static) -> Self {
        self.on_click = Some(Rc::new(f));
        self
    }

    /// How wide it is: its whole stack, and its face's reach each side.
    pub fn width(people: usize) -> f32 {
        stack_width(stack_fit(people, MARK_ROW, f32::MAX), MARK_ROW) + 2.0 * STACK_BUTTON_PAD
    }
}

impl IntoElement for StackButton {
    fn into_element(self) -> Element {
        let people = self.people;
        let w = StackButton::width(people.len());
        // (Drawn again when who or what their tips say changes, not only its label.)
        let look: Vec<(SharedString, SharedString)> = people.iter().map(|s| (s.handle.clone(), s.tip.clone())).collect();
        let mut c = crate::widgets::control(self.id.clone(), w, MARK_ROW, move |g, r, s| {
            let p = crate::theme::palette();
            let face = if s.enabled && s.pressed {
                Some(olo_theme::mix(p.panel_background, p.panel_text, 0.16))
            } else if s.enabled && s.hovered {
                Some(olo_theme::mix(p.panel_background, p.panel_text, 0.08))
            } else {
                None
            };
            let pad = px(STACK_BUTTON_PAD);
            if let Some(face) = face {
                let outer = style::snap(g, Bounds::from_corners(point(r.left(), r.top() - pad), point(r.right(), r.bottom() + pad)));
                g.paint_quad(olo_interface::fill(outer, style::c(face)).corner_radii(outer.size.height / 2.0));
            }
            let ground = face.unwrap_or(p.panel_background);
            let room = f32::from(r.size.width) - 2.0 * STACK_BUTTON_PAD;
            let shown = stack(g, r.left() + pad, r.center().y, Align::Left, MARK_ROW, &people, room, ground);
            if s.focused
                && let Some(shown) = shown
            {
                crate::widgets::buttons::focus_underline(g, shown, &p);
            }
        })
        .look((&self.label, look))
        .focusable()
        .agent("Button", self.label.clone(), None);
        if let Some(f) = self.on_click {
            c = c.on_click(move |e, cx| f(e, cx));
        }
        c.into_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_to_initials() {
        assert_eq!(initials("Mira Okafor"), "MO");
        assert_eq!(initials("Design Crew Team"), "DT");
        assert_eq!(initials("jun"), "J");
        assert_eq!(initials("🎉 Party"), "P");
        assert_eq!(id_of("4155550134"), id_of("4155550134"));
        assert_ne!(id_of("4155550134"), id_of("4155550135"));
    }

    /// A stack of people gives way as the room left to it narrows, and is
    /// never wider than that room: all of them up to three; four or more,
    /// three and "+N"; then a mark fewer for each "+N" that fits; then
    /// "+N" alone; then nothing. A person on two apps is one person:
    /// that's the caller's to count, never the stack's.
    #[test]
    fn a_stack_of_people_gives_way_and_never_takes_more_room() {
        let fit = |count, room| stack_fit(count, MARK_ROW, room);
        let wide = 1000.0;
        assert_eq!(fit(1, wide), StackFit { marks: 1, more: 0 });
        assert_eq!(fit(3, wide), StackFit { marks: 3, more: 0 });
        assert_eq!(fit(6, wide), StackFit { marks: 3, more: 3 });
        assert_eq!(stack_width(fit(3, wide), MARK_ROW), 40.0, "16 + 12 + 12: on the 4-point grid");
        assert!(fit(0, wide).is_empty());
        // (Narrowing a point at a time from where six show as three and "+3".)
        let mut last = fit(6, wide);
        let mut seen = vec![last];
        for room in (0..=f32::ceil(stack_width(last, MARK_ROW)) as i32).rev() {
            let now = fit(6, room as f32);
            assert!(now.is_empty() || stack_width(now, MARK_ROW) <= room as f32 + 0.01, "{now:?} in {room}");
            assert!(now.marks <= last.marks && now.marks + now.more == if now.is_empty() { 0 } else { 6 }, "{last:?} → {now:?} in {room}");
            if now != last {
                seen.push(now);
                last = now;
            }
        }
        assert_eq!(
            seen,
            [StackFit { marks: 3, more: 3 }, StackFit { marks: 2, more: 4 }, StackFit { marks: 1, more: 5 }, StackFit { marks: 0, more: 6 }, StackFit::default()],
            "gives way a mark at a time"
        );
        // (A person's hue is never one that says a state.)
        for handle in ["sam", "jo", "kim", "lee", "ana", "ben", "zoe", "7up"] {
            assert!(![Hue::Red, Hue::Orange, Hue::Yellow, Hue::Green, Hue::Gray].contains(&hue_of(handle)), "{handle}");
        }
        assert_eq!((letter_of("sam"), letter_of("_jo"), letter_of("7up"), letter_of("ß"), letter_of("…")), ('S', 'J', '7', 'S', '?'));
    }
}
