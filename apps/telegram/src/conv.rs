//! The conversation on the window's right: its header (picture, name,
//! who's typing or when they were last seen), a forum's topics, the
//! messages from the oldest loaded to the newest (laid out once per
//! width, only those in view painted, in one canvas; scrolling up
//! loads older pages, keeping what's in view where it was), and the
//! field to write in, with what's being answered or edited and the files
//! going with it.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    hash::{Hash, Hasher},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use olo_kit::{
    Bounds, ClickEvent, CursorStyle, Cx, Element, FontWeight, Hsla, InteractiveElement as _, KeyDownEvent, Menu, MouseButton, MouseDownEvent, MouseMoveEvent, Painter, ParentElement as _, PathBuilder,
    Pixels, Point, RenderImage, ScrollHandle, Styled as _, black, canvas, div, hsla, metrics as m, point, px, size,
    style::{self, Align, c},
    theme, transparent_black, white,
    widgets::{SCROLL_BAR, ScrollView, TextField},
};
use olo_tg::{ChatId, ChatKind, Media, Message, MsgId, Pic};

use crate::{
    LeftClick as _, Tg,
    bubble::{self, Hit, Laid, Look, Place},
    when,
};

pub const HEADER: f32 = 52.0;
const DAY: f32 = 30.0;
const RUN_GAP: f32 = 8.0;
const GAP: f32 = 2.0;
const MARGIN: f32 = 16.0;
/// The topics' row, in a forum.
const TOPICS: f32 = 32.0;
/// How long a message jumped to stays lit.
const FLASH: Duration = Duration::from_millis(1200);

/// A file going with the message being written: what kind it is and
/// how big, read once, when it's staged (attached, dropped or pasted).
#[derive(Clone)]
pub struct Staged {
    pub id: usize,
    pub owner: Option<Arc<tempfile::TempPath>>,
    pub path: PathBuf,
    pub kind: olo_kit::files::Kind,
    pub size: u64,
}

impl Staged {
    pub fn new(path: PathBuf, size: u64, owner: Option<Arc<tempfile::TempPath>>) -> Staged {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let kind = olo_kit::files::kind_for_name(&name, false, 0);
        Staged { id: 0, path, kind, size, owner }
    }

    pub fn pasted(&self) -> bool {
        self.owner.is_some()
    }
}

/// A staged file's tile: a picture's is square, another file's wider,
/// for its icon, name and size.
const TILE: f32 = 64.0;
const FILE_TILE: f32 = 184.0;
/// The narrowest a file's tile gets, its name cut, before the row gives
/// up places to how many more there are.
const FILE_TILE_LEAST: f32 = 128.0;
const TILE_GAP: f32 = 8.0;

/// What a tile above the field shows.
#[derive(Clone)]
enum Face {
    /// A picture: its square, once it's made.
    Picture(Option<Arc<RenderImage>>),
    /// Another file: its kind's icon, its name (cut to fit) and size.
    File { icon: &'static str, name: olo_kit::SharedString, size: String },
    /// How many more there are than fit.
    More(usize),
}

/// A staged file's tile, where it is, and its remove mark.
#[derive(Clone)]
struct Tile {
    at: Bounds<Pixels>,
    remove: Option<Bounds<Pixels>>,
    face: Face,
    /// Its whole name (for its tip and agents); empty for a pasted picture.
    whole: olo_kit::SharedString,
}

/// The tiles for `files`, from `x` along a row at `y` no wider than
/// `room`: as many as fit, the last place saying how many more there are.
fn tiles(files: &[Staged], thumbs: &HashMap<(usize, u32), Square>, side: u32, x: f32, y: f32, room: f32) -> Vec<Tile> {
    let font = style::ui_font(FontWeight::NORMAL);
    let ts = olo_kit::thread_text_system();
    let mut out: Vec<Tile> = Vec::new();
    let mut at = x;
    // Files' tiles narrower, down to the least, so that all show.
    let pictures = if files.len() as f32 * TILE + TILE_GAP * files.len().saturating_sub(1) as f32 > room {
        // Even pictures alone would overflow. Use the least file width.
        0
    } else {
        files.iter().filter(|f| f.kind == olo_kit::files::Kind::Image).count()
    };
    let others = (files.len() - pictures) as f32;
    let gaps = TILE_GAP * files.len().saturating_sub(1) as f32;
    let file_w = if others > 0.0 { ((room - pictures as f32 * TILE - gaps) / others).floor().clamp(FILE_TILE_LEAST, FILE_TILE) } else { FILE_TILE };
    for (i, f) in files.iter().enumerate() {
        let picture = f.kind == olo_kit::files::Kind::Image;
        let w = if picture { TILE } else { file_w };
        let reserve = if i + 1 < files.len() { TILE_GAP + TILE } else { 0.0 };
        if at + w + reserve > x + room {
            out.push(Tile { at: r(at, y, TILE, TILE), remove: None, face: Face::More(files.len() - i), whole: olo_kit::SharedString::default() });
            break;
        }
        let whole: olo_kit::SharedString = if f.pasted() { olo_kit::SharedString::default() } else { f.path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned()).into() };
        let face = if picture {
            Face::Picture(thumbs.get(&(f.id, side)).and_then(|slot| slot.image.clone()))
        } else {
            let name = style::fit_with(&ts, whole.clone(), style::DETAIL_SIZE, &font, px(file_w - 52.0 - 22.0));
            Face::File { icon: f.kind.icon(), name, size: olo_tg::bytes(f.size) }
        };
        let b = r(at, y, w, TILE);
        out.push(Tile { at: b, remove: Some(r(at + w - 22.0, y + 2.0, 20.0, 20.0)), face, whole });
        at += w + TILE_GAP;
    }
    out
}

/// Reopening a draft or returning to a scale can ask for the same
/// square twice. Only the most recent request may fill its place.
pub struct Square {
    pub request: u64,
    pub image: Option<Arc<RenderImage>>,
}

/// A staged picture's square, made (`square`), for its file and size.
pub struct Thumb(pub usize, pub u32, pub u64, pub Option<Arc<RenderImage>>);

/// The picture at `path` cut to its middle square and made `side` device
/// pixels a side (on a worker), as the kit draws it (BGRA).
fn square(path: &std::path::Path, side: u32) -> Option<Arc<RenderImage>> {
    let (img, _) = olo_images::open(path).ok()?;
    let mut img = img.resize_to_fill(side, side, image::imageops::FilterType::Lanczos3).to_rgba8();
    for p in img.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    Some(Arc::new(RenderImage::new([image::Frame::new(img)])))
}

/// The conversation showing, and what's being written in it.
pub struct Conv {
    pub chat: ChatId,
    pub topic: Option<MsgId>,
    pub reply: Option<MsgId>,
    pub edit: Option<MsgId>,
    pub files: Vec<Staged>,
    /// The first message that was unread when it opened.
    pub unread_from: Option<MsgId>,
    /// The messages laid out (kept with the chat when it's left).
    pub layouts: Layouts,
    /// Where each entry goes, as last planned.
    plan: Option<Plan>,
    pub scroll: ScrollHandle,
    /// Last frame: the content's height, the offset, the view's height,
    /// the oldest message.
    last: (f32, f32, f32, Option<MsgId>),
    pub at_bottom: bool,
    /// Scroll to this message once it's laid out (and flash it).
    pub jump: Option<MsgId>,
    flash: Option<(MsgId, Instant)>,
    pub revealed: HashSet<MsgId>,
    pub typing_sent: f64,
    pub focus_field: bool,
    /// The pointer in the scrolling content, including after a wheel turn.
    pointer: Option<Point<Pixels>>,
    /// The messages as last painted, for the pointer.
    painted: Rc<RefCell<Vec<Painted>>>,
}

/// A message as painted: where, and its layout.
struct Painted {
    whole: Bounds<Pixels>,
    origin: Point<Pixels>,
    m: Rc<Message>,
    laid: Rc<Laid>,
}

/// A chat's messages laid out, by id (ours being sent by negative local
/// id), with a digest of what each layout depends on; for one width,
/// scale and look.
#[derive(Default)]
pub struct Layouts {
    laid: HashMap<i64, (u64, Rc<Laid>)>,
    width: f32,
    scale: f32,
    theme: u64,
}

/// What the plan was made from: when none of it changes, nor the width,
/// the plan stands.
#[derive(Clone, Copy, PartialEq)]
struct PlanKey {
    version: u64,
    unread_from: Option<MsgId>,
    h24: bool,
    today: i32,
    language: &'static str,
    revealed: usize,
    many: bool,
    width: u32,
}

/// Where each entry of the conversation goes (its top in the content
/// and its height), in order: what painting, scrolling and the pointer
/// read, without going through the messages again.
struct Plan {
    key: PlanKey,
    items: Vec<Planned>,
    content: f32,
    oldest: Option<MsgId>,
    /// Some messages' heights are guesses still (laid out next frame).
    partial: bool,
}

struct Planned {
    what: What,
    y: f32,
    h: f32,
}

enum What {
    Day(String),
    Unread,
    Msg { key: i64, id: MsgId, place: Place, theirs: bool },
}

/// How long laying out may take in a frame before the rest waits for
/// the next (a chat opened with a long page of messages).
const LAY_BUDGET: Duration = Duration::from_millis(3);

/// A message's height before it's laid out: near enough to scroll by.
fn guess(m: &Message, col: f32) -> f32 {
    let w = (col.min(bubble::MAX_WIDTH) - 2.0 * bubble::PAD.0).max(50.0);
    let lines = (m.text.chars().count() as f32 * bubble::TEXT * 0.5 / w).ceil().max(1.0);
    let media = if m.media.is_some() { 160.0 } else { 0.0 };
    lines * bubble::line_height(bubble::TEXT) + 2.0 * bubble::PAD.1 + 18.0 + media
}

impl Conv {
    pub fn new(chat: ChatId, topic: Option<MsgId>) -> Conv {
        Conv {
            chat,
            topic,
            reply: None,
            edit: None,
            files: Vec::new(),
            unread_from: None,
            layouts: Layouts::default(),
            plan: None,
            scroll: ScrollHandle::new(),
            last: (0.0, 0.0, 0.0, None),
            at_bottom: true,
            jump: None,
            flash: None,
            revealed: HashSet::new(),
            typing_sent: 0.0,
            focus_field: true,
            pointer: None,
            painted: Rc::default(),
        }
    }

    /// What's under `q` (scroller-local coordinates: pointer position minus
    /// `cx.listener_bounds().origin`) in the messages as last painted: which,
    /// and what a click there does. Uses `p.whole` for fast rejection, then
    /// requires `q` to hit either an interactive sub-area (reaction pill,
    /// painted avatar, media, reply, link) or the message bubble itself so
    /// empty background beside short bubbles or wide reaction rows never
    /// triggers a message hit.
    pub fn hit_at(&self, q: Point<Pixels>) -> Option<(MsgId, Option<Hit>)> {
        let painted = self.painted.borrow();
        painted.iter().filter(|p| p.whole.contains(&q)).find_map(|p| {
            let hit = bubble::hit_at(p.origin, &p.m, &p.laid, q);
            (hit.is_some() || bubble::contains(p.origin, &p.m, &p.laid, q)).then_some((p.m.id, hit))
        })
    }
}

/// Bounding box of a painted message at `o`, covering its bubble, painted
/// avatar (only for `Shape::Bubble`, since `Shape::Bare` paints no avatar),
/// standalone media, and any reactions row extending past the bubble.
fn message_bounds(o: Point<Pixels>, laid: &Laid) -> Bounds<Pixels> {
    let mut whole = Bounds::from_corners(point(o.x + px(laid.bubble.x), o.y), point(o.x + px(laid.bubble.right()), o.y + px(laid.height)));
    if laid.shape == bubble::Shape::Bubble && laid.avatar {
        whole = whole.union(&Bounds { origin: point(o.x, o.y + px(laid.bubble.bottom() - bubble::AVATAR)), size: size(px(bubble::AVATAR), px(bubble::AVATAR)) });
    }
    if let Some(media) = laid.media {
        whole = whole.union(&media.at(o));
    }
    for (r, ..) in &laid.reactions {
        whole = whole.union(&r.at(o));
    }
    whole
}

/// What the person did in the conversation.
pub enum Act {
    Send,
    Older,
    Read(MsgId),
    /// A menu command on a message, capturing the originating `(chat, topic)`
    /// so an asynchronous chat switch while a popup is open cannot redirect
    /// the command to a different conversation.
    Message(ChatId, Option<MsgId>, MsgId, String),
    Hit(MsgId, Hit),
    Attach,
    Info,
    Topic(Option<MsgId>),
    CancelReply,
    Unstage(usize),
    /// Jump to the newest.
    Bottom,
}

fn key_of(m: &Message) -> i64 {
    match m.pending {
        Some((local, _)) => -(local as i64),
        None => m.id as i64,
    }
}

/// What a layout depends on in a message.
fn digest(m: &Message, place: Place, revealed: bool, time: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    m.text.hash(&mut h);
    m.edited.hash(&mut h);
    m.views.hash(&mut h);
    m.pending.map(|p| p.0).hash(&mut h);
    m.reply_to.as_ref().map(|r| (r.from.clone(), r.text.clone())).hash(&mut h);
    for r in &m.reactions {
        (&r.emoji, r.count, r.mine, r.custom_id).hash(&mut h);
    }
    format!("{:?}", m.media).hash(&mut h);
    m.service.hash(&mut h);
    (place.first, place.last, place.many, revealed, time).hash(&mut h);
    h.finish()
}

/// What's painted for an entry near the view, and where (its top in the
/// content).
enum Draw {
    Day(String, f32),
    Unread(f32),
    Msg {
        m: Rc<Message>,
        place: Place,
        laid: Rc<Laid>,
        y: f32,
        picture: Option<Arc<RenderImage>>,
        sender_pic: Option<Arc<RenderImage>>,
        progress: Option<f32>,
        read: bool,
        playing: Option<f32>,
        selected: bool,
    },
}

/// What a pane paints, in order.
pub type Paints = Vec<Box<dyn Fn(&mut Painter)>>;

fn r(x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> {
    Bounds { origin: point(px(x), px(y)), size: size(px(w), px(h)) }
}

fn disc(gr: &mut Painter, center: Point<Pixels>, radius: f32, color: Hsla) {
    gr.paint_sector(center, px(0.0), px(radius), 0.0, std::f32::consts::TAU, color);
}

/// The conversation, filling `rect` (window coordinates).
pub fn render(tg: &mut Tg, rect: Bounds<Pixels>, cx: &mut Cx<Tg>) -> Element {
    let me = cx.view_ref();
    let p = theme::palette();
    let look = Look::of(&p);
    let Some((chat_id, topic)) = tg.conv.as_ref().map(|c| (c.chat, c.topic)) else { return div() };
    let chat = tg.store.chats.get(&chat_id).cloned().unwrap_or_default();
    let (x0, y0, w) = (f32::from(rect.origin.x), f32::from(rect.origin.y), f32::from(rect.size.width));
    let mut hits: Vec<Element> = Vec::new();
    let mut paint: Paints = Vec::new();
    let hot = tg.hot.clone();
    let is_hot = move |k: &str| hot.as_ref().is_some_and(|h| h.as_ref() == k);

    // The header (one at a time, the way back to the list at its left,
    // the picture after it).
    let head = r(x0, y0, w, HEADER);
    // (The picture 12 points after the arrow, as Phone's.)
    let lead = if tg.side.alone() { 8.0 + m::CONTROL_HEIGHT + 12.0 - m::SPACING * 2.0 } else { 0.0 };
    let pic_r = r(x0 + m::SPACING * 2.0 + lead, y0 + HEADER / 2.0 - 18.0, 36.0, 36.0);
    let pic = if chat.photo.is_some() { tg.pics.get(&Pic::Avatar(chat.id), &tg.backend) } else { None };
    let (status, live) = match tg.store.doing(chat_id, topic, crate::now()) {
        Some(t) => (t, true),
        None => (subtitle(&chat, &tg.store, topic), false),
    };
    let info = r(x0 + w - 24.0 - 14.0, y0 + HEADER / 2.0 - 14.0, 28.0, 28.0);
    {
        let (chat, look, info_hot) = (chat.clone(), look.clone(), is_hot("conv-info"));
        paint.push(Box::new(move |gr| {
            let p = theme::palette();
            style::fill_rect(gr, head, c(p.panel_background));
            if chat.kind == ChatKind::Saved {
                disc(gr, pic_r.center(), 18.0, look.accent);
                crate::list::bookmark(gr, pic_r.center(), 36.0, white());
            } else {
                bubble::avatar(gr, pic_r, chat.id, &chat.title, pic.as_ref(), look.dark);
                olo_kit::review::own_grid(gr, pic_r);
            }
            let x = pic_r.right() + px(10.0);
            let ink = c(p.panel_text);
            let room = info.origin.x - x - px(8.0);
            let t = style::label_fit(gr, x, head.origin.y + px(18.0), Align::Left, chat.title.clone(), style::PLAIN_SIZE + 1.0, style::ui_font(FontWeight::BOLD), ink, room);
            olo_kit::agent::record(gr, olo_kit::agent::Node { role: "Heading", name: Some(chat.title.clone().into()), bounds: t, enabled: true, ..Default::default() });
            let s = style::label_fit(
                gr,
                x,
                head.origin.y + px(35.0),
                Align::Left,
                status.clone(),
                style::DETAIL_SIZE,
                style::ui_font(FontWeight::NORMAL),
                if live { look.accent } else { style::secondary_text(&p) },
                room,
            );
            olo_kit::agent::record(gr, olo_kit::agent::Node::label(status.clone(), s));
            if info_hot {
                disc(gr, info.center(), 14.0, ink.opacity(0.08));
            }
            gr.paint_sector(info.center(), px(8.0 - 0.7), px(8.0 + 0.7), 0.0, std::f32::consts::TAU, ink);
            style::label(gr, info.center().x, info.center().y, Align::Center, "i", 11.0, style::ui_font(FontWeight::BOLD), ink);
            olo_kit::agent::record(gr, olo_kit::agent::Node::button(olo_kit::words::tr("Chat Info"), info));
            style::hline_above(gr, head.origin.x, head.right(), head.bottom(), c(p.shadow).opacity(0.5));
        }));
    }
    // (The header's click, Chat Info, starts after the back arrow: under
    // it, it took the arrow's click.)
    let head_x = if lead > 0.0 { x0 + 8.0 + m::CONTROL_HEIGHT + 4.0 } else { x0 };
    for (key, b) in [("conv-head", r(head_x, y0, f32::from(info.origin.x) - 8.0 - head_x, HEADER)), ("conv-info", info)] {
        let t = me.clone();
        hits.push(crate::hit(&me, key, b).on_left_click(move |_, cx| t.update(cx, move |tg, cx| tg.conv_act(Act::Info, cx))));
    }
    if tg.side.alone() {
        let t = me.clone();
        hits.push(div().absolute().left(px(x0 + 8.0)).top(px(y0 + ((HEADER - m::CONTROL_HEIGHT) / 2.0).round())).child(olo_kit::widgets::ArrowButton::back("Back to Chats").on_click(move |_, cx| {
            t.update(cx, |tg, cx| {
                tg.side.show_pane();
                cx.invalidate();
            })
        })));
    }
    let mut top = y0 + HEADER;

    // A forum's topics, as chips.
    if let Some(topics) = tg.store.topics.get(&chat_id).filter(|t| !t.is_empty()) {
        let row = r(x0, top, w, TOPICS);
        let mut x = x0 + m::SPACING;
        let all = std::iter::once((None, "All".to_owned(), 0u32, 0x6FB9F0u32))
            .chain(topics.iter().map(|t| (Some(t.id), t.emoji.clone().map_or_else(|| t.title.clone(), |e| format!("{e} {}", t.title)), t.unread, t.color)));
        let size_ = style::SMALL_SIZE + 0.5;
        let normal = style::ui_font(FontWeight::NORMAL);
        let bold = style::ui_font(FontWeight::BOLD);
        let mut chips = Vec::new();
        for (id, title, unread, color) in all {
            let tw = f32::from(style::text_width(title.clone(), size_, normal.clone())) + 6.0;
            let badge = if unread > 0 { style::pill_width(&unread.to_string(), size_, &bold) + 4.0 } else { 0.0 };
            let cw = tw + badge + 26.0;
            if x + cw > x0 + w {
                break;
            }
            let key = format!("topic:{}", id.unwrap_or(0));
            let b = r(x, top + 5.0, cw, 22.0);
            let t = me.clone();
            hits.push(crate::hit(&me, &key, b).on_left_click(move |_, cx| t.update(cx, move |tg, cx| tg.conv_act(Act::Topic(id), cx))));
            chips.push((id, title, unread, color, b, tw, is_hot(&key)));
            x += cw + 4.0;
        }
        let accent = look.accent;
        paint.push(Box::new(move |gr| {
            let p = theme::palette();
            style::fill_rect(gr, row, c(p.panel_background));
            let ink = c(p.panel_text);
            for (id, title, unread, color, b, tw, hot) in chips.clone() {
                let chosen = topic == id;
                let b = style::snap(gr, b);
                let face = if chosen {
                    c(p.list_selected_background)
                } else if hot {
                    ink.opacity(0.08)
                } else {
                    transparent_black()
                };
                gr.paint_quad(olo_kit::fill(b, face).corner_radii(px(11.0)));
                // The dot on the name's capitals, the count on its baseline.
                let base = style::baseline_at(gr, b.center().y, size_);
                disc(gr, point(b.origin.x + px(12.0), base - px(size_ * style::CAP_HEIGHT / 2.0)), 4.0, olo_kit::rgb(color).into());
                let tink = if chosen { c(p.list_selected_item_text) } else { ink };
                style::label_on_baseline(gr, b.origin.x + px(20.0), base, Align::Left, title.clone(), size_, style::ui_font(FontWeight::NORMAL), tink);
                if unread > 0 {
                    style::pill_on_baseline(gr, b.origin.x + px(20.0 + tw), base, &unread.to_string(), size_, style::ui_font(FontWeight::BOLD), accent, white());
                }
                olo_kit::agent::record(gr, olo_kit::agent::Node { role: "Tab", name: Some(title.into()), bounds: b, enabled: true, clickable: true, selected: Some(chosen), ..Default::default() });
            }
            style::hline_above(gr, row.origin.x, row.right(), row.bottom(), c(p.shadow).opacity(0.35));
        }));
        top += TOPICS;
    }

    // The messages, down to the composer (a pane of its own).
    let Tg { store, conv, pics, backend, player, h24, stickers, .. } = &mut *tg;
    let conv = conv.as_mut().expect("a conversation");
    let list = r(x0, top, w, f32::from(rect.bottom()) - top);

    // The messages: planned once for each change to the thread (or the
    // width, scale, look or clock), each laid out once for each change to
    // it; a frame then does only what's near the view.
    let col = (w - 2.0 * MARGIN - SCROLL_BAR).max(200.0);
    let scale = cx.scale_factor();
    let theme_key = {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (p.mode as u8, p.document_background, p.document_text, p.keyboard_navigation).hash(&mut h);
        h.finish()
    };
    let layouts = &mut conv.layouts;
    if (col - layouts.width).abs() > 0.5 || scale != layouts.scale || theme_key != layouts.theme {
        layouts.laid.clear();
        layouts.width = col;
        layouts.scale = scale;
        layouts.theme = theme_key;
        conv.plan = None;
    }
    let thread = store.threads.get(&(chat_id, topic));
    let key = PlanKey {
        version: thread.map_or(0, |t| t.version),
        unread_from: conv.unread_from,
        h24: *h24,
        today: when::day_number(when::now()),
        language: olo_kit::words::current().code,
        revealed: conv.revealed.len(),
        many: chat.kind.many(),
        width: col.round() as u32,
    };
    if conv.plan.as_ref().is_none_or(|p| p.key != key || p.partial) {
        conv.plan = Some(plan(thread, topic, conv.unread_from, &conv.revealed, &mut conv.layouts, &look, col, *h24, key));
    }
    let plan = conv.plan.as_ref().expect("a plan");
    let content = plan.content;
    let view_h = f32::from(list.size.height);
    // Where it's scrolled to: kept at the bottom if it was there, else
    // on the same messages when older ones come in above.
    let (last_content, last_offset, last_view, last_oldest) = conv.last;
    let oldest = plan.oldest;
    let now_offset = -f32::from(conv.scroll.offset().y);
    if (now_offset - last_offset).abs() > 0.5 && conv.jump.is_none() {
        // Scrolled by hand (or the wheel's easing) since.
        conv.at_bottom = now_offset >= last_content - last_view - 24.0 || last_content <= last_view;
    }
    let mut offset = now_offset;
    if conv.at_bottom {
        offset = (content - view_h).max(0.0);
    } else if oldest != last_oldest && last_oldest.is_some() && content > last_content {
        offset = now_offset + (content - last_content);
    }
    // (A jump waits for the heights above its message to be real.)
    if let Some(id) = conv.jump.filter(|_| !plan.partial)
        && let Some(it) = plan.items.iter().find(|it| matches!(it.what, What::Msg { id: m, key, .. } if m >= id && key >= 0))
    {
        offset = (it.y - view_h / 3.0).clamp(0.0, (content - view_h).max(0.0));
        conv.jump = None;
        conv.at_bottom = false;
        conv.flash = Some((id, Instant::now()));
    }
    // (On a device pixel: what scrolls with it is drawn on them.)
    let offset = ((offset.clamp(0.0, (content - view_h).max(0.0))) * scale).round() / scale;
    if (offset - now_offset).abs() > 0.5 {
        conv.scroll.set_offset(cx, point(px(0.0), px(-offset)));
        // (Its content may be taller than it was last laid out, a chat
        // just opened most of all: there once it is.)
        if (-f32::from(conv.scroll.offset().y) - offset).abs() > 0.5 {
            conv.scroll.reveal_span(px(offset), px(offset + view_h));
        }
    }
    conv.last = (content, offset, view_h, oldest);
    // Shorter than the view: the messages sit at its bottom.
    let lift = (view_h - content).max(0.0);
    let items = &plan.items;
    // Read: up to the newest of theirs wholly in view.
    let in_view = items.partition_point(|it| it.y + lift + it.h <= offset + view_h + 4.0);
    let seen_bottom = items[..in_view].iter().rev().find_map(|it| match it.what {
        What::Msg { id, theirs: true, .. } => Some(id),
        _ => None,
    });
    let flashing = conv.flash.filter(|f| f.1.elapsed() < FLASH);
    // What's in view (and a sliver more), to paint: a scroll draws again.
    let mut draws = Vec::new();
    // Animated stickers drawn (`stickers.rs`), and the time they're at.
    let mut animated = HashSet::new();
    let now = Instant::now();
    let first = items.partition_point(|it| it.y + it.h + lift < offset - 40.0);
    for it in items[first..].iter().take_while(|it| it.y + lift <= offset + view_h + 40.0) {
        match &it.what {
            What::Day(t) => draws.push(Draw::Day(t.clone(), it.y)),
            What::Unread => draws.push(Draw::Unread(it.y)),
            &What::Msg { key, id, place, .. } => {
                let found = if key < 0 { thread.and_then(|t| t.pending.iter().find(|m| key_of(m) == key)) } else { thread.and_then(|t| t.msgs.get(&id)) };
                let (Some(msg), Some((_, laid))) = (found, conv.layouts.laid.get(&key)) else { continue };
                let laid = laid.clone();
                let mut picture = match &msg.media {
                    Some(md) if md.visual() && msg.pending.is_none() => pics.get(&Pic::Thumb(msg.chat, msg.id, msg.attachment), backend),
                    _ => None,
                };
                // An animated sticker: its frame at its device size, once
                // its file is here (its thumbnail till then).
                if let (Some(Media::Sticker { animated: true, .. }), Some(r), None) = (&msg.media, laid.media, &msg.pending) {
                    let key = (msg.chat, msg.id, msg.attachment);
                    let file = Pic::File(msg.chat, msg.id, msg.attachment);
                    if pics.file(&file).is_none() {
                        pics.fetch_file(file.clone(), backend);
                    }
                    let size = (((r.w * scale).round() as u16).max(1), ((r.h * scale).round() as u16).max(1));
                    // A long scroll can expose a sticker outside the previous drawing.
                    let origin = point(px(MARGIN), px(lift + it.y));
                    let hovered = conv.pointer.is_some_and(|q| bubble::contains(origin, msg, &laid, q) || bubble::hit_at(origin, msg, &laid, q).is_some());
                    if let Some(frame) = stickers.shown(key, pics.file(&file), size, hovered, now) {
                        picture = Some(frame);
                    }
                    animated.insert(key);
                }
                let sender_pic = if laid.avatar && msg.from.as_ref().is_some_and(|f| f.photo.is_some()) { msg.from.as_ref().and_then(|f| pics.get(&Pic::Avatar(f.id), backend)) } else { None };
                let playing = player.as_ref().filter(|pl| pl.0 == msg.chat && pl.1 == msg.id).map(|pl| crate::played(&pl.2));
                draws.push(Draw::Msg {
                    m: Rc::new(msg.clone()),
                    place,
                    laid,
                    y: it.y,
                    picture,
                    sender_pic,
                    progress: pics.progress.get(&Pic::File(msg.chat, msg.id, msg.attachment)).copied(),
                    read: msg.out && msg.id <= chat.read_outbox,
                    playing,
                    selected: flashing.is_some_and(|f| f.0 == msg.id),
                });
            }
        }
    }
    stickers.painted(&animated);
    // (Frames replaced since: the kit lets their textures go as their
    // pictures do.)
    stickers.dropped.clear();
    let due = stickers.take_due();
    let loaded = thread.is_some_and(|t| t.loaded);
    let empty = items.is_empty();
    let partial = plan.partial;
    let older = thread.is_some_and(|t| t.more && !t.loading && t.loaded) && offset < 800.0;
    let painted = conv.painted.clone();
    let at_bottom = conv.at_bottom;
    if partial {
        // The rest laid out next frame.
        tg.wake_in(Duration::from_millis(8), cx);
    }
    // A flash to put out, a voice message's progress to move on.
    if let Some((_, since)) = flashing {
        tg.wake_in(FLASH.saturating_sub(since.elapsed()) + Duration::from_millis(10), cx);
    }
    if tg.player.as_ref().is_some_and(|pl| pl.0 == chat_id) {
        tg.wake_in(Duration::from_millis(100), cx);
    }
    for d in due {
        tg.sticker_timer(d, cx);
    }
    // Older pages, as the top comes near; read up to what's seen.
    if older {
        tg.conv_act(Act::Older, cx);
    }
    if let Some(id) = seen_bottom {
        tg.conv_act(Act::Read(id), cx);
    }

    let look2 = look.clone();
    let messages = canvas(move |gr, b| {
        let mut out = painted.borrow_mut();
        out.clear();
        // It scrolls: on a grid of its own, not level with the chat
        // list's.
        olo_kit::review::own_grid(gr, gr.content_mask().bounds);
        let origin = point(b.origin.x + px(MARGIN), b.origin.y + px(lift));
        for d in &draws {
            match d {
                Draw::Day(t, y) => {
                    let font = style::ui_font(FontWeight::BOLD);
                    let tw = f32::from(style::text_width(t.clone(), style::SMALL_SIZE, font.clone())) + 20.0;
                    let pill = style::snap(gr, Bounds { origin: point(origin.x + px(col / 2.0 - tw / 2.0), origin.y + px(*y + DAY / 2.0 - 10.0)), size: size(px(tw), px(20.0)) });
                    gr.paint_quad(olo_kit::fill(pill, look2.pill).corner_radii(px(10.0)));
                    style::label(gr, pill.center().x, pill.center().y, Align::Center, t.clone(), style::SMALL_SIZE, font, look2.pill_text);
                    crate::seen(gr, olo_kit::agent::Node::label(t.clone(), pill));
                }
                Draw::Unread(y) => {
                    let band = style::snap(gr, Bounds { origin: point(b.origin.x, origin.y + px(*y + 3.0)), size: size(b.size.width, px(DAY - 6.0)) });
                    style::fill_rect(gr, band, look2.theirs.opacity(0.85));
                    style::label(gr, origin.x + px(col / 2.0), band.center().y, Align::Center, olo_kit::words::tr("Unread Messages"), style::SMALL_SIZE, style::ui_font(FontWeight::BOLD), look2.link);
                }
                Draw::Msg { m, place, laid, y, picture, sender_pic, progress, read, playing, selected } => {
                    let o = point(origin.x, origin.y + px(*y));
                    let pp = bubble::Paint {
                        look: &look2,
                        place: *place,
                        picture: picture.clone(),
                        sender_pic: sender_pic.clone(),
                        progress: *progress,
                        read: *read,
                        playing: *playing,
                        selected: *selected,
                    };
                    bubble::paint(gr, o, m, laid, &pp);
                    // The time is a stamp in the balloon's corner, set
                    // on the text's baseline; a sender's picture is art.
                    let (g, mp) = &laid.meta;
                    olo_kit::review::own_grid(gr, Bounds { origin: point(o.x + px(mp.0 - 1.0), o.y + px(mp.1 - 1.0)), size: size(px(g.w + 2.0), px(g.h + 2.0)) });
                    if laid.shape == bubble::Shape::Bubble && laid.avatar {
                        olo_kit::review::own_grid(gr, Bounds { origin: point(o.x, o.y + px(laid.bubble.bottom() - bubble::AVATAR)), size: size(px(bubble::AVATAR), px(bubble::AVATAR)) });
                    }
                    let local_o = point(px(MARGIN), px(lift + *y));
                    let local_whole = message_bounds(local_o, laid);
                    if let Some(bounds) = bubble::item_bounds(o, m, laid, gr.content_mask().bounds) {
                        let who = if m.out { "You".to_owned() } else { m.from.as_ref().map_or_else(String::new, |f| f.name.clone()) };
                        let said = if who.is_empty() { m.summary() } else { format!("{who}: {}", m.summary()) };
                        olo_kit::agent::record(gr, olo_kit::agent::Node { role: "ListItem", name: Some(said.into()), bounds, enabled: true, clickable: true, ..Default::default() });
                    }
                    // Where the pointer's moves matter: across each painted hit
                    // sub-rect edge (without duplicating rects already added by
                    // `hit_rects` below) so animated stickers stop the moment
                    // the pointer leaves the sticker or timestamp pill into blank
                    // background.
                    bubble::for_each_extra_pointer_edge(o, m, laid, |r| gr.note_pointer_edge(r));
                    for r in bubble::hit_rects(o, m, laid) {
                        gr.set_cursor_style(CursorStyle::PointingHand, r);
                    }
                    out.push(Painted { whole: local_whole, origin: local_o, m: m.clone(), laid: laid.clone() });
                }
            }
        }
    })
    .w_full()
    .h(px(content.max(view_h)));
    let (t_move, t_click, t_menu, t_out) = (me.clone(), me.clone(), me.clone(), me.clone());
    let conv = tg.conv.as_ref().expect("a conversation");
    let scroller = div()
        .id("conv-messages")
        .w_full()
        .h(px(content.max(view_h)))
        .child(messages)
        // (Heard only across the edges the drawing notes: messages', and
        // those of what a click acts on, where the pointer's a hand.)
        .moves_matter_at_edges()
        .on_scroll_of(
            &conv.scroll,
            cx.listener(|tg: &mut Tg, _: &Point<Pixels>, cx| {
                if let Some(c) = tg.conv.as_mut()
                    && c.pointer.is_some()
                {
                    c.pointer = Some(cx.mouse_position() - cx.listener_bounds().origin);
                }
                cx.invalidate();
            }),
        )
        .on_mouse_move(move |e: &MouseMoveEvent, cx| {
            let local = e.position - cx.listener_bounds().origin;
            t_move.update(cx, move |tg, cx| {
                let Some(c) = tg.conv.as_mut() else { return };
                let was = c.pointer.and_then(|q| c.hit_at(q));
                let now = c.hit_at(local);
                // (Onto an animated sticker or off one: it plays or stops.)
                let sticker = |h: &Option<(MsgId, Option<Hit>)>| h.as_ref().is_some_and(|h| tg.stickers.is_shown((c.chat, h.0)));
                let moved = now.as_ref().map(|h| h.0) != was.as_ref().map(|h| h.0);
                let redraw = moved && (sticker(&now) || sticker(&was));
                c.pointer = Some(local);
                if redraw {
                    cx.invalidate();
                }
            });
        })
        .on_hover(move |on: &bool, cx| {
            if !*on {
                t_out.update(cx, move |tg, cx| {
                    let Some(c) = tg.conv.as_mut() else { return };
                    let was = c.pointer.take().and_then(|q| c.hit_at(q));
                    if was.is_some_and(|h| tg.stickers.is_shown((c.chat, h.0))) {
                        cx.invalidate();
                    }
                });
            }
        })
        .on_left_click(move |e: &ClickEvent, cx| {
            let ClickEvent::Mouse(mc) = e else { return };
            let (local, clicks) = (mc.up.position - cx.listener_bounds().origin, mc.down.click_count);
            t_click.update(cx, move |tg, cx| {
                let Some((chat, topic, id, h)) = tg.conv.as_ref().and_then(|c| c.hit_at(local).map(|(id, h)| (c.chat, c.topic, id, h))) else { return };
                if clicks >= 2 {
                    tg.conv_act(Act::Message(chat, topic, id, "reply".into()), cx);
                } else if let Some(h) = h {
                    tg.conv_act(Act::Hit(id, h), cx);
                }
            })
        })
        .on_mouse_down(MouseButton::Right, move |e: &MouseDownEvent, cx| {
            let at = e.position;
            let local = at - cx.listener_bounds().origin;
            t_menu.update(cx, move |tg, cx| {
                let Some(c) = tg.conv.as_ref() else { return };
                let (origin_chat, origin_topic) = (c.chat, c.topic);
                let Some((id, _)) = c.hit_at(local) else { return };
                // Only acknowledged server messages in `Thread::msgs` have a
                // message context menu; unsent `Thread::pending` messages
                // intentionally open no popup until acknowledged.
                let Some(msg) = tg.store.threads.get(&(origin_chat, origin_topic)).and_then(|t| t.msgs.get(&id)) else { return };
                let chat = tg.store.chats.get(&origin_chat).cloned().unwrap_or_default();
                let (menu, to) = (message_menu(msg, &chat), cx.view_ref());
                olo_kit::menu::context_menu(cx, menu, at, move |cmd, cx| {
                    let cmd = cmd.to_owned();
                    to.update(cx, move |tg, cx| tg.conv_act(Act::Message(origin_chat, origin_topic, id, cmd), cx))
                });
            });
        });
    let list_el = div()
        .absolute()
        .left(list.origin.x)
        .top(list.origin.y)
        .w(list.size.width)
        .h(list.size.height)
        .child(ScrollView::new(&conv.scroll).border(false).background(rgba(look.ground)).auto_hide(true).child(scroller));
    let mut overlay: Vec<Element> = Vec::new();
    if !loaded || empty {
        let (text, dim) = (olo_kit::words::tr(if !loaded { "Loading messages…" } else { "No messages here yet." }), look.dim);
        overlay.push(
            canvas(move |gr, b| {
                let at = style::label(gr, b.center().x, b.center().y, Align::Center, text, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), dim);
                olo_kit::agent::record(gr, olo_kit::agent::Node::label(text, at));
            })
            .absolute()
            .left(list.origin.x)
            .top(list.origin.y)
            .w(list.size.width)
            .h(list.size.height),
        );
    }
    // Down to the newest.
    if !at_bottom {
        let b = r(f32::from(list.right()) - 34.0 - 20.0, f32::from(list.bottom()) - 30.0 - 20.0, 40.0, 40.0);
        let (look, hot_b, unread) = (look.clone(), is_hot("to-bottom"), chat.unread);
        overlay.push(
            canvas(move |gr, _| {
                let cc = b.center();
                disc(gr, point(cc.x, cc.y + px(1.0)), 20.0, hsla(0.0, 0.0, 0.0, 30.0 / 255.0));
                disc(gr, cc, 20.0, if hot_b { bubble::blend(look.theirs, look.text, 0.06) } else { look.theirs });
                let hair = style::hairline(gr);
                gr.paint_sector(cc, px(20.0) - hair, px(20.0), 0.0, std::f32::consts::TAU, look.theirs_edge);
                gr.paint_segment(point(cc.x - px(6.0), cc.y - px(3.0)), point(cc.x, cc.y + px(3.0)), px(1.8), true, look.dim);
                gr.paint_segment(point(cc.x, cc.y + px(3.0)), point(cc.x + px(6.0), cc.y - px(3.0)), px(1.8), true, look.dim);
                if unread > 0 {
                    style::pill(gr, cc.x - px(10.0), b.origin.y - px(2.0), &unread.to_string(), 9.5, style::ui_font(FontWeight::BOLD), look.accent, white());
                }
                olo_kit::agent::record(gr, olo_kit::agent::Node::button(olo_kit::words::tr("Scroll to Newest"), b));
            })
            .absolute()
            .left(b.origin.x)
            .top(b.origin.y)
            .w(b.size.width)
            .h(b.size.height),
        );
        let t = me.clone();
        overlay.push(crate::hit(&me, "to-bottom", b).occlude().on_left_click(move |_, cx| t.update(cx, move |tg, cx| tg.conv_act(Act::Bottom, cx))));
    }

    div().absolute().inset_0().child(canvas(move |gr, _| paint.iter().for_each(|f| f(gr))).absolute().inset_0()).child(list_el).children(hits).children(overlay)
}

/// The conversation's entries in order with day headings and the unread
/// line, laid out (newest first, within [`LAY_BUDGET`]; the rest
/// guessed) and placed.
#[allow(clippy::too_many_arguments)]
fn plan(
    thread: Option<&crate::store::Thread>,
    topic: Option<MsgId>,
    unread_from: Option<MsgId>,
    revealed: &HashSet<MsgId>,
    layouts: &mut Layouts,
    look: &Look,
    col: f32,
    h24: bool,
    key: PlanKey,
) -> Plan {
    let mut entries: Vec<(What, Option<&Message>)> = Vec::new();
    if let Some(t) = thread {
        let all: Vec<&Message> = t.all().filter(|m| topic.is_none() || m.topic == topic || m.id == topic.unwrap_or(0)).collect();
        let mut last_day = None;
        let same = |a: &Message, b: &Message| {
            a.service.is_none()
                && b.service.is_none()
                && a.out == b.out
                && a.from.as_ref().map(|f| f.id) == b.from.as_ref().map(|f| f.id)
                && (b.date - a.date).abs() < 300
                && when::day_number(a.date) == when::day_number(b.date)
        };
        for (i, m) in all.iter().enumerate() {
            let day = when::day_number(m.date);
            if last_day != Some(day) {
                entries.push((What::Day(when::day(m.date, when::now())), None));
                last_day = Some(day);
            }
            if unread_from == Some(m.id) && m.pending.is_none() {
                entries.push((What::Unread, None));
            }
            let first = i == 0 || !same(all[i - 1], m) || unread_from == Some(m.id);
            let last = i + 1 == all.len() || !same(m, all[i + 1]) || unread_from == Some(all[i + 1].id);
            let place = Place { first, last, many: key.many };
            entries.push((What::Msg { key: key_of(m), id: m.id, place, theirs: !m.out && m.pending.is_none() }, Some(m)));
        }
    }
    // Heights: the newest first, as the view starts there.
    let until = Instant::now() + LAY_BUDGET;
    let mut partial = false;
    let mut heights = vec![DAY; entries.len()];
    for (i, (what, m)) in entries.iter().enumerate().rev() {
        let (What::Msg { key, place, .. }, Some(m)) = (what, m) else { continue };
        let time = when::time(m.date, h24);
        let shown = revealed.contains(&m.id);
        let d = digest(m, *place, shown, &time);
        heights[i] = match layouts.laid.get(key) {
            Some((k, l)) if *k == d => l.height,
            _ if Instant::now() < until => {
                let name = m.from.as_ref().map(|f| f.name.clone());
                let laid = bubble::lay(m, *place, look, col, &time, name.as_deref(), shown);
                let h = laid.height;
                layouts.laid.insert(*key, (d, Rc::new(laid)));
                h
            }
            _ => {
                partial = true;
                guess(m, col)
            }
        };
    }
    // Placed top to bottom.
    let mut items = Vec::with_capacity(entries.len());
    let mut y = MARGIN;
    for (i, ((what, _), h)) in entries.iter().zip(&heights).enumerate() {
        let gap = match (what, entries.get(i + 1)) {
            (What::Msg { place, .. }, Some((What::Msg { .. }, _))) if !place.last => GAP,
            _ => RUN_GAP,
        };
        items.push(Planned {
            what: match what {
                What::Day(t) => What::Day(t.clone()),
                What::Unread => What::Unread,
                &What::Msg { key, id, place, theirs } => What::Msg { key, id, place, theirs },
            },
            y,
            h: *h,
        });
        y += h + gap;
    }
    // Layouts of messages gone (deleted, sent under another id) go too.
    if !partial && layouts.laid.len() > items.len() + 64 {
        let keep: HashSet<i64> = items
            .iter()
            .filter_map(|it| match it.what {
                What::Msg { key, .. } => Some(key),
                _ => None,
            })
            .collect();
        layouts.laid.retain(|k, _| keep.contains(k));
    }
    Plan { key, items, content: y + MARGIN - RUN_GAP, oldest: thread.and_then(|t| t.oldest()), partial }
}

fn rgba(h: Hsla) -> olo_kit::palette::Rgba {
    let r = h.to_rgb();
    [(r.r * 255.0).round() as u8, (r.g * 255.0).round() as u8, (r.b * 255.0).round() as u8, (r.a * 255.0).round() as u8]
}

/// Under the name: "online", "last seen …", "5 members", a topic's name.
fn subtitle(chat: &olo_tg::Chat, store: &crate::store::Store, topic: Option<MsgId>) -> String {
    if let Some(t) = topic.and_then(|t| store.topics.get(&chat.id)?.iter().find(|x| x.id == t)) {
        return t.title.clone();
    }
    match chat.kind {
        ChatKind::Saved => olo_kit::words::tr("your cloud storage").into(),
        ChatKind::Bot => olo_kit::words::tr("bot").into(),
        ChatKind::User => chat.seen.as_ref().map_or_else(|| olo_kit::words::tr("last seen recently").into(), |s| s.describe(when::now())),
        ChatKind::Channel => {
            chat.members.map_or_else(|| olo_kit::words::tr("channel").into(), |n| olo_kit::words::formatted_count(n.into(), "{n} subscriber", "{n} subscribers", &bubble::short_count(n)))
        }
        ChatKind::Group | ChatKind::Forum => chat.members.map_or_else(|| olo_kit::words::tr("group").into(), |n| olo_kit::words::grouped_count(n.into(), "{n} member", "{n} members")),
    }
}

fn message_menu(m: &Message, chat: &olo_tg::Chat) -> Menu {
    let mine = m.out;
    let has_text = !m.text.is_empty();
    let file = matches!(m.media, Some(Media::Photo { .. } | Media::Video { .. } | Media::File { .. } | Media::Audio { .. } | Media::Voice { .. }));
    let can_reply = m.pending.is_none() && m.service.is_none();
    let can_react = m.can_react();
    let mut react = Menu::new("React");
    for e in ["👍", "❤️", "😂", "😮", "😢", "🙏", "🔥", "🎉", "👏", "🤔"] {
        let mine_too = m.reactions.iter().any(|r| r.mine && r.custom_id.is_none() && olo_tg::same_reaction_emoji(&r.emoji, e));
        react = react.item(e, format!("react:{e}")).checked(mine_too).enabled(can_react);
    }
    // Any other, from Olo's emoji picker (as the chat allows it: Telegram
    // says if it doesn't).
    react = react.separator().item("Other…", "react-other").enabled(can_react);
    let mut menu = Menu::new("").item("Reply", "reply").enabled(can_reply);
    if mine && has_text {
        menu = menu.item("Edit", "edit").enabled(m.pending.is_none());
    }
    menu = menu
        .item("Copy Text", "copy")
        .enabled(has_text)
        .submenu(react)
        .separator()
        .item("Forward…", "forward")
        .enabled(can_reply)
        .item(if m.pinned { "Unpin" } else { "Pin" }, "pin")
        .enabled(m.pending.is_none() && chat.kind != ChatKind::Channel || mine);
    if file {
        menu = menu.separator().item("Open", "open").item("Save As…", "save");
    }
    menu.separator().item("Delete…", "delete").enabled(m.pending.is_none())
}

/// The composer's measure for a conversation `w` wide: the field's
/// height (its lines, up to eight), the whole composer's, and what's
/// being answered or edited.
pub fn composer_size(tg: &Tg, w: f32, cx: &Cx<Tg>) -> (f32, f32, Option<Message>) {
    let Some(conv) = tg.conv.as_ref() else { return (0.0, 0.0, None) };
    let field_w = (w - 2.0 * m::SPACING - 36.0 - 44.0 - 28.0).max(80.0);
    let lines = tg.field.read(cx).rows_at(px(field_w)).min(8);
    let lh = f32::from(TextField::line_height_for(cx.scale_factor(), bubble::TEXT));
    let field_h = (lines as f32 * lh + 16.0).max(36.0);
    let quoted = conv.edit.or(conv.reply).and_then(|id| tg.store.threads.get(&(conv.chat, conv.topic)).and_then(|t| t.msgs.get(&id)).cloned());
    let composer_h = field_h + if quoted.is_some() { 42.0 } else { 0.0 } + if conv.files.is_empty() { 0.0 } else { TILE + TILE_GAP } + 2.0 * m::SPACING;
    (field_h, composer_h, quoted)
}

/// The field to write in, at `rect`: what's being answered or edited,
/// the files going with it, the paperclip, the field, send.
pub fn composer(tg: &mut Tg, rect: Bounds<Pixels>, cx: &mut Cx<Tg>) -> Element {
    let me = cx.view_ref();
    let me = &me;
    let p = theme::palette();
    let look = Look::of(&p);
    let look = &look;
    let chat = tg.conv.as_ref().and_then(|c| tg.store.chats.get(&c.chat)).cloned().unwrap_or_default();
    let (field_h, _, quoted) = composer_size(tg, f32::from(rect.size.width), cx);
    let hot = tg.hot.clone();
    let is_hot = move |k: &str| hot.as_ref().is_some_and(|h| h.as_ref() == k);
    let mut paint: Paints = Vec::new();
    let mut hits: Vec<Element> = Vec::new();
    let mut overlay: Vec<Element> = Vec::new();
    // A voice message being recorded: held or not, its time and levels.
    let rec = tg.voice.as_ref().map(|v| (v.held, v.seconds, v.levels.iter().copied().collect::<Vec<f32>>()));
    let Some(conv) = tg.conv.as_mut() else { return div() };
    let (x0, y0, w, h) = (f32::from(rect.origin.x), f32::from(rect.origin.y), f32::from(rect.size.width), f32::from(rect.size.height));
    let mut y = y0 + m::SPACING;
    let editing = conv.edit.is_some();
    let quote = quoted.map(|q| {
        let bar = r(x0 + m::SPACING, y, w - 2.0 * m::SPACING, 34.0);
        let x = r(f32::from(bar.right()) - 23.0, y + 6.0, 22.0, 22.0);
        y += 42.0;
        (bar, x, q)
    });
    // The files going with it, as tiles over the field, from its left
    // edge to the send button's right.
    let mut files = Vec::new();
    if conv.files.is_empty() {
        tg.thumbs.clear();
    } else {
        let left = x0 + m::SPACING + 36.0;
        // Pictures' squares, inside the tile's edge, in device pixels:
        // made on a worker the first time they're wanted at this scale.
        let side = ((TILE - 2.0) * cx.scale_factor()).round() as u32;
        files = tiles(&conv.files, &tg.thumbs, side, left, y, x0 + w - m::SPACING - left);
        let shown = &conv.files[..files.iter().take_while(|t| t.remove.is_some()).count()];
        tg.thumbs.retain(|(id, at), _| *at == side && shown.iter().any(|f| f.id == *id));
        for f in shown.iter().filter(|f| f.kind == olo_kit::files::Kind::Image) {
            if let std::collections::hash_map::Entry::Vacant(slot) = tg.thumbs.entry((f.id, side)) {
                tg.next_square += 1;
                let request = tg.next_square;
                slot.insert(Square { request, image: None });
                let file = f.clone();
                cx.work(move || Thumb(file.id, side, request, square(&file.path, side)), |t| Box::new(t));
            }
        }
        y += TILE + TILE_GAP;
    }
    let attach = r(x0 + m::SPACING, y0 + h - m::SPACING - 36.0, 32.0, 36.0);
    let send = r(x0 + w - m::SPACING - 36.0, y0 + h - m::SPACING - 36.0, 36.0, 36.0);
    let well = Bounds::from_corners(point(attach.right() + px(4.0), px(y)), point(send.origin.x - px(8.0), px(y + field_h)));
    let inner = Bounds::from_corners(point(well.origin.x + px(14.0), well.origin.y + px(8.0)), point(well.right() - px(14.0), well.bottom() - px(8.0)));
    let can_send = !tg.field.read(cx).text().trim().is_empty() || !conv.files.is_empty();
    // Nothing to send: the button records a voice message instead.
    let mic = rec.is_none() && !can_send && !editing;
    let hint = match chat.kind {
        // (The recording's strip is over it: nothing to show through.)
        _ if rec.is_some() => "",
        ChatKind::Channel => "Broadcast",
        _ if editing => "Edit message",
        _ => "Message",
    };
    tg.field.update(cx, |f, cx| f.set_hint(hint, cx));
    {
        let look = look.clone();
        let (attach_hot, send_hot, x_hot) = (is_hot("attach"), is_hot("send"), is_hot("cancel-reply"));
        let rec = rec.clone();
        let file_hots: Vec<bool> = (0..files.len()).map(|i| is_hot(&format!("unstage:{i}"))).collect();
        let (quote, files) = (quote.clone(), files.clone());
        paint.push(Box::new(move |gr| {
            let p = theme::palette();
            style::fill_rect(gr, rect, c(p.panel_background));
            style::hline(gr, rect.origin.x, rect.right(), rect.origin.y, c(p.shadow).opacity(0.5));
            if let Some((bar, x, q)) = quote.clone() {
                let accent = look.accent;
                gr.paint_quad(olo_kit::fill(style::snap(gr, Bounds { origin: point(bar.origin.x + px(28.0), bar.origin.y + px(2.0)), size: size(px(2.5), px(30.0)) }), accent).corner_radii(px(1.0)));
                // A curved arrow (reply) or a pencil (edit).
                let ic = point(bar.origin.x + px(12.0), bar.center().y);
                let at = |dx: f32, dy: f32| point(ic.x + px(dx), ic.y + px(dy));
                if editing {
                    gr.paint_segment(at(-5.0, 5.0), at(4.0, -4.0), px(3.0), false, accent);
                    gr.paint_segment(at(-6.0, 6.0), at(-4.5, 4.5), px(1.6), false, accent);
                } else {
                    gr.paint_segment(at(-6.0, 0.0), at(-1.0, -5.0), px(1.6), true, accent);
                    gr.paint_segment(at(-6.0, 0.0), at(-1.0, 5.0), px(1.6), true, accent);
                    gr.paint_segment(at(-6.0, 0.0), at(6.0, 0.0), px(1.6), true, accent);
                }
                let head = if editing { olo_kit::words::tr("Edit Message").to_owned() } else { olo_kit::tr!("Reply to {}", q.from.as_ref().map_or("message", |f| f.name.as_str())) };
                style::label(gr, bar.origin.x + px(38.0), bar.origin.y + px(10.0), Align::Left, head, style::SMALL_SIZE + 0.5, style::ui_font(FontWeight::BOLD), accent);
                style::label_fit(
                    gr,
                    bar.origin.x + px(38.0),
                    bar.origin.y + px(25.0),
                    Align::Left,
                    q.summary().replace('\n', " "),
                    style::DETAIL_SIZE,
                    style::ui_font(FontWeight::NORMAL),
                    c(p.panel_text),
                    bar.size.width - px(80.0),
                );
                close_mark(gr, x.center(), if x_hot { c(p.panel_text) } else { style::disabled_text(&p) });
                olo_kit::agent::record(gr, olo_kit::agent::Node::button(olo_kit::words::tr("Cancel Reply"), x));
            }
            for (t, hot) in files.clone().into_iter().zip(file_hots.clone()) {
                paint_tile(gr, &t, hot);
            }
            if rec.is_some() {
                close_mark(gr, attach.center(), if attach_hot { c(p.panel_text) } else { style::disabled_text(&p) });
                olo_kit::agent::record(gr, olo_kit::agent::Node::button(olo_kit::words::tr("Cancel Recording"), attach));
            } else {
                paperclip(gr, attach.center(), if attach_hot { look.accent } else { style::disabled_text(&p) });
                olo_kit::agent::record(gr, olo_kit::agent::Node::button(olo_kit::words::tr("Attach Files"), attach));
            }
            let well = style::snap(gr, well);
            gr.paint_quad(olo_kit::quad(well, px(18.0), c(p.document_background), style::hairline(gr), c(olo_kit::palette::mix(p.panel_background, p.panel_text, 0.22)), olo_kit::BorderStyle::Solid));
            match &rec {
                // Held: red while it records, paler away from it (let go
                // there, it's thrown away).
                Some((true, ..)) => {
                    let red = c(p.failure);
                    disc(gr, send.center(), 17.0, if send_hot { red } else { red.opacity(0.45) });
                    microphone(gr, send.center(), white());
                    olo_kit::agent::record(gr, olo_kit::agent::Node::button(olo_kit::words::tr("Send Voice Message"), send));
                }
                Some((false, ..)) => {
                    disc(gr, send.center(), 17.0, if send_hot { bubble::blend(look.accent, black(), 0.1) } else { look.accent });
                    plane(gr, send.center(), white());
                    olo_kit::agent::record(gr, olo_kit::agent::Node::button(olo_kit::words::tr("Send Voice Message"), send));
                }
                None if mic => {
                    disc(gr, send.center(), 17.0, if send_hot { bubble::blend(look.accent, black(), 0.1) } else { look.accent });
                    microphone(gr, send.center(), white());
                    olo_kit::agent::record(gr, olo_kit::agent::Node::button(olo_kit::words::tr("Record Voice Message"), send));
                }
                None => {
                    let face = if can_send { look.accent } else { look.accent.opacity(0.35) };
                    let face = if send_hot && can_send { bubble::blend(face, black(), 0.1) } else { face };
                    disc(gr, send.center(), 17.0, face);
                    plane(gr, send.center(), white());
                    olo_kit::agent::record(
                        gr,
                        olo_kit::agent::Node {
                            role: "Button",
                            name: Some(olo_kit::words::tr(if editing { "Save" } else { "Send" }).into()),
                            bounds: send,
                            enabled: can_send,
                            clickable: can_send,
                            ..Default::default()
                        },
                    );
                }
            }
        }));
    }
    if let Some((_, x, _)) = &quote {
        let t = me.clone();
        hits.push(crate::hit(me, "cancel-reply", *x).on_left_click(move |_, cx| t.update(cx, move |tg, cx| tg.conv_act(Act::CancelReply, cx))));
    }
    // More than fit: their tile's menu names each, and removes it.
    if let Some(more) = files.last().filter(|t| matches!(t.face, Face::More(_))) {
        let shown = files.len() - 1;
        let (t, at) = (*me, point(more.at.origin.x, more.at.bottom()));
        hits.push(crate::hit(me, "more-files", more.at).on_left_click(move |_, cx| {
            t.update(cx, move |tg, cx| {
                let Some(c) = &tg.conv else { return };
                let menu = c.files.iter().skip(shown).fold(Menu::new(""), |menu, file| {
                    let name = if file.pasted() { olo_kit::words::tr("Remove Picture").to_owned() } else { olo_kit::tr!("Remove {}", file.path.file_name().unwrap_or_default().to_string_lossy()) };
                    menu.item(name, file.id.to_string())
                });
                let to = cx.view_ref();
                olo_kit::menu::context_menu(cx, menu, at, move |cmd, cx| {
                    if let Ok(id) = cmd.parse::<usize>() {
                        to.update(cx, move |tg, cx| tg.conv_act(Act::Unstage(id), cx));
                    }
                });
            });
        }));
    }
    for (i, xr) in files.iter().enumerate().filter_map(|(i, t)| Some((i, t.remove?))) {
        let id = conv.files[i].id;
        let t = me.clone();
        hits.push(crate::hit(me, &format!("unstage:{i}"), xr).on_left_click(move |_, cx| t.update(cx, move |tg, cx| tg.conv_act(Act::Unstage(id), cx))));
    }
    let t = me.clone();
    if rec.is_some() {
        hits.push(crate::hit(me, "attach", attach).on_left_click(move |_, cx| t.update(cx, move |tg, cx| tg.voice_end(false, cx))));
    } else {
        hits.push(crate::hit(me, "attach", attach).on_left_click(move |_, cx| t.update(cx, move |tg, cx| tg.conv_act(Act::Attach, cx))));
    }
    let t = me.clone();
    let send_hit = match &rec {
        // Held: let go on it, it's sent; away from it, thrown away.
        Some((true, ..)) => {
            let out = me.clone();
            crate::hit(me, "send", send)
                .on_mouse_up(MouseButton::Left, move |_, cx| t.update(cx, move |tg, cx| tg.voice_release(true, cx)))
                .on_mouse_up_out(MouseButton::Left, move |_, cx| out.update(cx, move |tg, cx| tg.voice_release(false, cx)))
        }
        Some((false, ..)) => crate::hit(me, "send", send).on_left_click(move |_, cx| t.update(cx, move |tg, cx| tg.voice_end(true, cx))),
        // Pressed, it records; let go soon (a click), it goes on.
        None if mic => crate::hit(me, "send", send).on_mouse_down(MouseButton::Left, move |_, cx| {
            cx.stop_propagation();
            t.update(cx, move |tg, cx| tg.voice_start(true, cx))
        }),
        None => crate::hit(me, "send", send).on_left_click(move |_, cx| {
            t.update(cx, move |tg, cx| {
                if tg.conv.as_ref().is_some_and(|c| !tg.field.read(cx).text().trim().is_empty() || !c.files.is_empty()) {
                    tg.conv_act(Act::Send, cx);
                }
            })
        }),
    };
    hits.push(send_hit);
    // The field itself; Escape puts a reply or edit away.
    if std::mem::take(&mut conv.focus_field) {
        tg.field.focus(cx);
    }
    overlay.push(
        div()
            .absolute()
            .left(inner.origin.x)
            .top(inner.origin.y)
            .w(inner.size.width)
            .h(inner.size.height)
            .on_key_down(cx.listener(|tg: &mut Tg, e: &KeyDownEvent, cx| {
                if e.keystroke.key == "escape" && !e.keystroke.modifiers.modified() {
                    if tg.voice.is_some() {
                        tg.voice_end(false, cx);
                        cx.stop_propagation();
                    } else if tg.conv.as_ref().is_some_and(|c| c.reply.is_some() || c.edit.is_some()) {
                        tg.conv_act(Act::CancelReply, cx);
                        cx.stop_propagation();
                    }
                }
            }))
            .child(&tg.field),
    );
    // Recording: the field gives way to the recording's time and levels
    // (drawn over it; it keeps the keyboard, for Escape).
    let strip = rec.map(|(held, seconds, levels)| {
        let send_hot = is_hot("send");
        canvas(move |gr, _| voice_strip(gr, well, held, send_hot, seconds, &levels)).absolute().inset_0()
    });
    div().absolute().inset_0().child(canvas(move |gr, _| paint.iter().for_each(|f| f(gr))).absolute().inset_0()).children(hits).children(overlay).children(strip)
}

/// A recording's strip, in the field's well: a red dot and the time,
/// then the last levels as bars (newest at the right), and while it's
/// held what letting go does.
fn voice_strip(gr: &mut Painter, well: Bounds<Pixels>, held: bool, send_hot: bool, seconds: f32, levels: &[f32]) {
    let p = theme::palette();
    let well = style::snap(gr, well);
    gr.paint_quad(olo_kit::quad(well, px(18.0), c(p.document_background), style::hairline(gr), c(olo_kit::palette::mix(p.panel_background, p.panel_text, 0.22)), olo_kit::BorderStyle::Solid));
    let mid = well.center().y;
    let x = well.origin.x + px(16.0);
    disc(gr, point(x + px(4.0), mid), 4.0, c(p.failure));
    let s = seconds as u32;
    let time = format!("{}:{:02}", s / 60, s % 60);
    let font = style::ui_font(FontWeight::NORMAL);
    let t = style::label(gr, x + px(14.0), mid, Align::Left, time.clone(), bubble::TEXT, font.clone(), c(p.document_text));
    let hint = match (held, send_hot) {
        (true, true) => "Let go to send, or move away to cancel",
        (true, false) => "Let go to cancel",
        (false, _) => "",
    };
    let right = well.right() - px(16.0);
    let hint_w = if hint.is_empty() { px(0.0) } else { style::text_width(hint, style::DETAIL_SIZE, font.clone()).ceil() + px(12.0) };
    if !hint.is_empty() {
        style::label(gr, right, mid, Align::Right, hint, style::DETAIL_SIZE, font, style::secondary_on(&p, p.document_background));
    }
    // Bars: 2 points wide, 4 apart, as loud as each 100 ms was (from
    // -50 dB to the top).
    let (from, to) = (t.right() + px(12.0), right - hint_w);
    let n = (f32::from(to - from) / 4.0).floor().max(0.0) as usize;
    let tall = f32::from(well.size.height) - 16.0;
    let ink = c(p.document_text).opacity(0.55);
    for (i, &l) in levels.iter().rev().take(n).enumerate() {
        let db = 20.0 * l.max(1e-5).log10();
        let k = ((db + 50.0) / 50.0).clamp(0.0, 1.0);
        let h = (2.0 + k * (tall - 2.0)).round();
        let bx = to - px(4.0 * (i + 1) as f32);
        let bar = style::snap(gr, Bounds { origin: point(bx, mid - px(h / 2.0)), size: size(px(2.0), px(h)) });
        gr.paint_quad(olo_kit::fill(bar, ink).corner_radii(px(1.0)));
    }
    let name = if held { olo_kit::tr!("Recording a voice message, {}", time) } else { olo_kit::tr!("Recording a voice message, {}: Send Voice Message or Cancel Recording", time) };
    // (Where the field's text would be, inside the well.)
    let inner = Bounds::from_corners(point(well.origin.x + px(14.0), well.origin.y + px(8.0)), point(well.right() - px(14.0), well.bottom() - px(8.0)));
    olo_kit::agent::record(gr, olo_kit::agent::Node { role: "Label", name: Some(name.into()), bounds: inner, enabled: true, ..Default::default() });
}

/// The record button's microphone: a capsule on a stand.
fn microphone(gr: &mut Painter, cc: Point<Pixels>, ink: Hsla) {
    let at = |dx: f32, dy: f32| point(cc.x + px(dx), cc.y + px(dy));
    gr.paint_quad(olo_kit::fill(Bounds::from_corners(at(-3.0, -9.0), at(3.0, 2.0)), ink).corner_radii(px(3.0)));
    let mut path = PathBuilder::stroke(px(1.5));
    for i in 0..=12 {
        let a = std::f32::consts::PI * i as f32 / 12.0;
        let q = at(5.5 * a.cos(), -2.5 + 5.5 * a.sin());
        if i == 0 { path.move_to(q) } else { path.line_to(q) }
    }
    if let Ok(path) = path.build() {
        gr.paint_path(path, ink);
    }
    gr.paint_segment(at(0.0, 3.0), at(0.0, 7.0), px(1.5), false, ink);
    gr.paint_segment(at(-3.5, 7.5), at(3.5, 7.5), px(1.5), true, ink);
}

/// A staged file's tile: on the field's own ground and edge, a
/// picture's thumbnail (its kind's icon until it's made), another file's
/// icon, name and size, or how many more there are; its remove mark a
/// dark disc in the corner, read on a picture and on white alike.
fn paint_tile(gr: &mut Painter, t: &Tile, hot: bool) {
    let p = theme::palette();
    let p = &*p;
    let at = style::snap(gr, t.at);
    let edge = c(olo_kit::palette::mix(p.panel_background, p.panel_text, 0.22));
    gr.paint_quad(olo_kit::quad(at, px(8.0), c(p.document_background), style::hairline(gr), edge, olo_kit::BorderStyle::Solid));
    let s = gr.scale_factor();
    match &t.face {
        Face::Picture(img) => {
            // Filling the tile inside its edge, a texture pixel to a
            // device pixel.
            match img {
                Some(img) => {
                    let sz = img.size(0);
                    let b = style::snap_centred(gr, at.center(), sz.width.0 as f32 / s, sz.height.0 as f32 / s);
                    let _ = gr.paint_image(b, olo_kit::Corners::all(px(7.0)), img.clone(), 0, false);
                }
                None => {
                    olo_kit::icons::paint(gr, style::snap_centred(gr, at.center(), 32.0, 32.0), "image");
                }
            }
            if !t.whole.is_empty() {
                olo_kit::cut::note(gr, t.whole.clone(), at);
            }
            olo_kit::agent::record(
                gr,
                olo_kit::agent::Node {
                    role: "Image",
                    name: Some(if t.whole.is_empty() { olo_kit::words::tr("Picture").into() } else { t.whole.clone() }),
                    bounds: at,
                    enabled: true,
                    ..Default::default()
                },
            );
        }
        Face::File { icon, name, size } => {
            olo_kit::icons::paint(gr, style::snap_centred(gr, point(at.origin.x + px(26.0), at.center().y), 32.0, 32.0), icon);
            let x = at.origin.x + px(52.0);
            style::label(gr, x, at.center().y - px(8.0), Align::Left, name.clone(), style::DETAIL_SIZE, style::ui_font(FontWeight::NORMAL), c(p.panel_text));
            style::label(gr, x, at.center().y + px(9.0), Align::Left, size.clone(), style::DETAIL_SIZE, style::ui_font(FontWeight::NORMAL), style::secondary_on(p, p.document_background));
            if *name != t.whole {
                olo_kit::cut::note(gr, t.whole.clone(), Bounds::from_corners(point(x, at.origin.y), at.bottom_right()));
            }
            olo_kit::agent::record(gr, olo_kit::agent::Node { role: "Label", name: Some(t.whole.clone()), value: Some(size.clone().into()), bounds: at, enabled: true, ..Default::default() });
        }
        Face::More(n) => {
            let more = format!("+{n}");
            style::label(gr, at.center().x, at.center().y, Align::Center, more.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::BOLD), c(p.panel_text));
            olo_kit::agent::record(gr, olo_kit::agent::Node::button(olo_kit::tr!("More files: {}", n), at));
        }
    }
    if let Some(xr) = t.remove {
        let cc = xr.center();
        disc(gr, cc, 9.0, black().opacity(if hot { 0.75 } else { 0.55 }));
        close_mark_small(gr, cc, white());
        let name = if t.whole.is_empty() { olo_kit::words::tr("Remove Picture").to_owned() } else { olo_kit::tr!("Remove {}", t.whole) };
        olo_kit::agent::record(gr, olo_kit::agent::Node::button(name, xr));
    }
}

/// A smaller × (on a tile's remove disc).
fn close_mark_small(gr: &mut Painter, cc: Point<Pixels>, ink: Hsla) {
    let at = |dx: f32, dy: f32| point(cc.x + px(dx), cc.y + px(dy));
    gr.paint_segment(at(-3.0, -3.0), at(3.0, 3.0), px(1.5), false, ink);
    gr.paint_segment(at(-3.0, 3.0), at(3.0, -3.0), px(1.5), false, ink);
}

fn close_mark(gr: &mut Painter, cc: Point<Pixels>, ink: Hsla) {
    let at = |dx: f32, dy: f32| point(cc.x + px(dx), cc.y + px(dy));
    gr.paint_segment(at(-4.0, -4.0), at(4.0, 4.0), px(1.5), false, ink);
    gr.paint_segment(at(-4.0, 4.0), at(4.0, -4.0), px(1.5), false, ink);
}

/// The attach button's paperclip.
fn paperclip(gr: &mut Painter, cc: Point<Pixels>, ink: Hsla) {
    use std::f32::consts::PI;
    let (cx_, cy_) = (f32::from(cc.x), f32::from(cc.y));
    let arc = |ax: f32, ay: f32, r: f32, from: f32, to: f32| -> Vec<(f32, f32)> {
        (0..=12)
            .map(|i| {
                let a = from + (to - from) * i as f32 / 12.0;
                (cx_ + ax + r * a.cos(), cy_ + ay + r * a.sin())
            })
            .collect()
    };
    let mut pts = vec![(cx_ + 3.0, cy_ + 4.0), (cx_ + 3.0, cy_ - 6.0)];
    pts.extend(arc(0.0, -6.0, 3.0, 0.0, -PI));
    pts.push((cx_ - 3.0, cy_ + 7.0));
    pts.extend(arc(1.0, 7.0, 4.0, PI, 0.0).into_iter().skip(1));
    pts.push((cx_ + 5.0, cy_ - 8.0));
    // Leant like a paperclip on a desk.
    let (sn, cs) = (-0.6f32).sin_cos();
    let rot = |(x, y): (f32, f32)| {
        let (dx, dy) = (x - cx_, y - cy_);
        point(px(cx_ + dx * cs - dy * sn), px(cy_ + dx * sn + dy * cs))
    };
    let mut path = PathBuilder::stroke(px(1.6));
    path.move_to(rot(pts[0]));
    for &q in &pts[1..] {
        path.line_to(rot(q));
    }
    if let Ok(path) = path.build() {
        gr.paint_path(path, ink);
    }
}

/// The send button's paper plane.
fn plane(gr: &mut Painter, cc: Point<Pixels>, ink: Hsla) {
    let at = |dx: f32, dy: f32| point(cc.x + px(dx), cc.y + px(dy));
    let mut path = PathBuilder::fill();
    path.move_to(at(8.0, 0.0));
    path.line_to(at(-7.0, -7.0));
    path.line_to(at(-4.0, 0.0));
    path.line_to(at(-7.0, 7.0));
    path.close();
    if let Ok(path) = path.build() {
        gr.paint_path(path, ink);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_tg::Reaction;

    #[test]
    fn hit_at_matches_scroller_local_coordinates_and_wide_reactions() {
        let conv = Conv::new(1, None);
        let msg = Rc::new(Message {
            id: 42,
            chat: 1,
            text: "Hi".into(),
            reactions: vec![
                Reaction { emoji: "👍".into(), count: 1, mine: false, custom_id: None },
                Reaction { emoji: "❤".into(), count: 2, mine: true, custom_id: None },
                Reaction { emoji: "🔥".into(), count: 3, mine: false, custom_id: None },
            ],
            ..Message::default()
        });
        let dummy_line = |w: f32, h: f32| olo_kit::para::Line { shaped: olo_kit::ShapedLine::default(), w, h, full: None };
        let laid = Rc::new(Laid {
            shape: bubble::Shape::Bubble,
            bubble: bubble::R::new(0.0, 0.0, 60.0, 32.0),
            avatar: false,
            name: None,
            forward: None,
            reply: None,
            media: None,
            media_text: None,
            page: None,
            poll: None,
            text: None,
            meta: (dummy_line(28.0, 12.0), (24.0, 18.0)),
            meta_over: false,
            reactions: vec![
                (bubble::R::new(0.0, 36.0, 40.0, 24.0), dummy_line(14.0, 14.0), dummy_line(8.0, 12.0), olo_tg::ReactionChoice::Emoji("👍".into()), false),
                (bubble::R::new(44.0, 36.0, 40.0, 24.0), dummy_line(14.0, 14.0), dummy_line(8.0, 12.0), olo_tg::ReactionChoice::Emoji("❤".into()), true),
                (bubble::R::new(88.0, 36.0, 40.0, 24.0), dummy_line(14.0, 14.0), dummy_line(8.0, 12.0), olo_tg::ReactionChoice::Emoji("🔥".into()), false),
            ],
            big_emoji: None,
            height: 60.0,
        });
        // Simulate a message deep in a scrolled conversation (`y = 2400`).
        let local_o = point(px(MARGIN), px(2400.0));
        let local_whole = message_bounds(local_o, &laid);
        let bubble_center = laid.bubble.at(local_o).center();
        conv.painted.borrow_mut().push(Painted { whole: local_whole, origin: local_o, m: msg, laid });

        // The advertised agent `ListItem` bounds (`laid.bubble.at(o)`) center must hit the bubble.
        assert_eq!(conv.hit_at(bubble_center), Some((42, None)));

        // Window pointer at y=420 when scroller's shifted window origin is y=-1996
        // converts to local y = 420 - (-1996) = 2416, inside the bubble!
        let scrolled_origin = point(px(300.0), px(-1996.0));
        let window_click = point(px(336.0), px(420.0));
        assert_eq!(conv.hit_at(window_click), None, "raw window coordinates must not hit deep scrolled message");
        let local_click = window_click - scrolled_origin;
        assert_eq!(conv.hit_at(local_click), Some((42, None)));

        // Clicking the 3rd reaction pill (x=88..128, past the 60 pt bubble width) must hit it.
        let reaction_click = point(px(300.0 + MARGIN + 100.0), px(2448.0 - 1996.0));
        assert_eq!(conv.hit_at(reaction_click - scrolled_origin), Some((42, Some(Hit::Reaction(olo_tg::ReactionChoice::Emoji("🔥".into()))))));

        // Clicking empty background beside the short bubble and above the
        // 3rd reaction pill (x=100, y=10 relative to message) must NOT hit!
        let empty_bg = point(px(MARGIN + 100.0), px(2410.0));
        assert_eq!(conv.hit_at(empty_bg), None, "empty background inside enclosing bbox must not hit message");

        // Bare stickers with `laid.avatar = true` do not paint an avatar, so
        // `message_bounds` must not add an invisible avatar box on the left,
        // and empty space beside the floating timestamp pill must not hit.
        let bare_msg = Rc::new(Message {
            id: 43,
            chat: 1,
            out: true,
            media: Some(Media::Sticker { emoji: "🐱".into(), animated: true, w: 120, h: 120 }),
            reactions: vec![Reaction { emoji: "👍".into(), count: 1, mine: false, custom_id: None }],
            ..Message::default()
        });
        let bare = Rc::new(Laid {
            shape: bubble::Shape::Bare,
            bubble: bubble::R::new(40.0, 0.0, 120.0, 140.0),
            avatar: true,
            name: None,
            forward: None,
            reply: None,
            media: Some(bubble::R::new(40.0, 0.0, 120.0, 120.0)),
            media_text: None,
            page: None,
            poll: None,
            text: None,
            // Timestamp pill sits right-aligned at x=104..160, y=124..140;
            // x=40..104, y=124..140 beside it is transparent background.
            meta: (dummy_line(28.0, 12.0), (104.0, 124.0)),
            meta_over: true,
            reactions: vec![(bubble::R::new(120.0, 144.0, 40.0, 24.0), dummy_line(14.0, 14.0), dummy_line(8.0, 12.0), olo_tg::ReactionChoice::Emoji("👍".into()), false)],
            big_emoji: None,
            height: 168.0,
        });
        let bare_o = point(px(MARGIN), px(0.0));
        let bare_box = message_bounds(bare_o, &bare);
        assert_eq!(bare_box.origin.x, px(MARGIN + 40.0), "bare sticker must not include unpainted avatar gutter");
        let bare_conv = Conv::new(1, None);
        bare_conv.painted.borrow_mut().push(Painted { whole: bare_box, origin: bare_o, m: bare_msg, laid: bare });

        // Inside sticker -> Hit::Media
        assert_eq!(bare_conv.hit_at(point(px(MARGIN + 80.0), px(60.0))), Some((43, Some(Hit::Media))));
        // Inside timestamp pill -> message hit (no sub-action)
        assert_eq!(bare_conv.hit_at(point(px(MARGIN + 130.0), px(130.0))), Some((43, None)));
        // Inside reaction pill -> Hit::Reaction
        assert_eq!(bare_conv.hit_at(point(px(MARGIN + 135.0), px(154.0))), Some((43, Some(Hit::Reaction(olo_tg::ReactionChoice::Emoji("👍".into()))))));
        // Empty space beside the timestamp pill -> must NOT hit!
        assert_eq!(bare_conv.hit_at(point(px(MARGIN + 60.0), px(132.0))), None, "empty space beside bare timestamp pill must not hit");
        // Empty 4pt gap between sticker and timestamp pill -> must NOT hit!
        assert_eq!(bare_conv.hit_at(point(px(MARGIN + 130.0), px(122.0))), None, "gap between bare sticker and timestamp pill must not hit");

        // Service message reaction pills are hit-testable even though the pill has no other sub-areas.
        let svc_msg = Rc::new(Message {
            id: 44,
            chat: 1,
            service: Some("Ann pinned a message".into()),
            reactions_are_possible: true,
            reactions: vec![Reaction { emoji: "🎉".into(), count: 2, mine: false, custom_id: None }],
            ..Message::default()
        });
        let svc_laid = Rc::new(Laid {
            shape: bubble::Shape::Service,
            bubble: bubble::R::new(100.0, 0.0, 140.0, 22.0),
            avatar: false,
            name: None,
            forward: None,
            reply: None,
            media: None,
            media_text: None,
            page: None,
            poll: None,
            text: None,
            meta: (dummy_line(0.0, 0.0), (0.0, 0.0)),
            meta_over: false,
            reactions: vec![(bubble::R::new(150.0, 26.0, 40.0, 24.0), dummy_line(14.0, 14.0), dummy_line(8.0, 12.0), olo_tg::ReactionChoice::Emoji("🎉".into()), false)],
            big_emoji: None,
            height: 50.0,
        });
        let svc_o = point(px(MARGIN), px(200.0));
        let svc_box = message_bounds(svc_o, &svc_laid);
        bare_conv.painted.borrow_mut().push(Painted { whole: svc_box, origin: svc_o, m: svc_msg, laid: svc_laid });
        assert_eq!(bare_conv.hit_at(point(px(MARGIN + 170.0), px(236.0))), Some((44, Some(Hit::Reaction(olo_tg::ReactionChoice::Emoji("🎉".into()))))));
    }

    #[test]
    fn message_menu_checks_heart_without_variation_selector() {
        let m = Message { id: 7, text: "hello".into(), reactions: vec![Reaction { emoji: "❤".into(), count: 1, mine: true, custom_id: None }], ..Message::default() };
        let chat = olo_tg::Chat::default();
        let menu = message_menu(&m, &chat);
        let react = menu.items.iter().find_map(|it| match it {
            olo_kit::MenuItem::Submenu(sub) if sub.title == "React" => Some(sub),
            _ => None,
        });
        let react = react.expect("React submenu present");
        let heart = react.items.iter().find_map(|it| match it {
            olo_kit::MenuItem::Action(a) if a.command == "react:❤️" => Some(a),
            _ => None,
        });
        assert!(heart.expect("heart reaction item").checked, "heart reaction from MTProto without U+FE0F must check ❤️ item");

        // Non-reactable service messages and pending messages disable all React submenu items.
        for unreactable in [
            Message { id: 8, service: Some("Ann joined".into()), reactions_are_possible: false, ..Message::default() },
            Message { id: i32::MAX, text: "sending".into(), pending: Some((1, olo_tg::Pending::Sending)), ..Message::default() },
        ] {
            let m = message_menu(&unreactable, &chat);
            let sub = m
                .items
                .iter()
                .find_map(|it| match it {
                    olo_kit::MenuItem::Submenu(sub) if sub.title == "React" => Some(sub),
                    _ => None,
                })
                .expect("React submenu");
            assert!(sub.items.iter().all(|it| match it {
                olo_kit::MenuItem::Action(a) => !a.enabled,
                _ => true,
            }));
        }

        // Service messages with `reactions_are_possible` enable React while keeping Reply/Forward disabled.
        let reactable_svc = Message {
            id: 9,
            service: Some("Ann pinned a message".into()),
            reactions_are_possible: true,
            reactions: vec![Reaction { emoji: "🎉".into(), count: 1, mine: true, custom_id: None }],
            ..Message::default()
        };
        let svc_menu = message_menu(&reactable_svc, &chat);
        let svc_react = svc_menu
            .items
            .iter()
            .find_map(|it| match it {
                olo_kit::MenuItem::Submenu(sub) if sub.title == "React" => Some(sub),
                _ => None,
            })
            .expect("React submenu");
        assert!(svc_react.items.iter().all(|it| match it {
            olo_kit::MenuItem::Action(a) => a.enabled,
            _ => true,
        }));
        let reply = svc_menu.items.iter().find_map(|it| match it {
            olo_kit::MenuItem::Action(a) if a.command == "reply" => Some(a),
            _ => None,
        });
        assert!(!reply.expect("reply item").enabled, "service message must keep Reply disabled even when reactable");
        let forward = svc_menu.items.iter().find_map(|it| match it {
            olo_kit::MenuItem::Action(a) if a.command == "forward" => Some(a),
            _ => None,
        });
        assert!(!forward.expect("forward item").enabled, "service message must keep Forward disabled even when reactable");
    }
}
