//! BeOS scroll bars and the scroll view that wears them: a recessed
//! track, arrow buttons at both ends (held, they scroll on), a bevelled
//! knob with a grip, sized by how much of the content shows; a
//! click in the track pages towards it. A [`ScrollBar`] drives any
//! [`ScrollHandle`] (an element that scrolls and `track_scroll`s it), so
//! the wheel and the touchpad, which the window's stage scrolls with at
//! once, and the bar move the same content: the bar is drawn again,
//! alone, when its scroller moves.

use olo_interface::{
    Bounds, CursorStyle, Element, InteractiveElement as _, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, Painter, ParentElement, PathBuilder, Pixels, Point, ScrollHandle, SharedString,
    Styled as _, WindowCx, agent, canvas, div, point, px, size,
};
use smallvec::SmallVec;

use crate::{style, theme};

/// A scroll bar's breadth.
pub const SCROLL_BAR: f32 = 14.0;
const KNOB_MIN: f32 = SCROLL_BAR + 4.0;
/// How far an arrow scrolls at a click (then on, while it's held).
const LINE: f32 = 16.0;
/// How long an arrow is held before it scrolls on, and how fast it does
/// (points a second).
const HOLD: std::time::Duration = std::time::Duration::from_millis(300);
const HELD_SPEED: f32 = LINE * 20.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Back,
    Forward,
    Track,
    Knob,
}

/// What the pointer holds: which part, where along it was pressed, the
/// offset then, and when (an arrow scrolls on after a moment).
#[derive(Clone, Copy)]
struct Held {
    part: Part,
    at: f32,
    offset: f32,
    since: std::time::Instant,
    last: std::time::Instant,
}

/// What a bar keeps for itself (its element's state). (Its knob, an
/// element of its own over the track, keeps whether it's held.)
#[derive(Default)]
struct BarState {
    held: Option<Held>,
}

/// One BeOS scroll bar for `handle`, filling the box it's given
/// ([`SCROLL_BAR`] across).
pub struct ScrollBar {
    handle: ScrollHandle,
    vertical: bool,
    row: Option<f32>,
}

impl ScrollBar {
    pub fn vertical(handle: &ScrollHandle) -> ScrollBar {
        ScrollBar { handle: handle.clone(), vertical: true, row: None }
    }

    pub fn horizontal(handle: &ScrollHandle) -> ScrollBar {
        ScrollBar { handle: handle.clone(), vertical: false, row: None }
    }

    /// Move by whole rows on arrows and page clicks. Thumb drags stay continuous.
    pub(super) fn row_height(mut self, height: Pixels) -> Self {
        self.row = Some(f32::from(height));
        self
    }
}

/// A bar for `handle`, as its handlers and its drawing know it.
#[derive(Clone)]
struct Bar {
    handle: ScrollHandle,
    vertical: bool,
    row: Option<f32>,
}

fn next_row(offset: f32, row: f32, forward: bool, count: f32) -> f32 {
    // A thumb drag may have left part of a row at the top. Count
    // the nearest edge in the direction of travel as the first step.
    let index = offset / row;
    let index = if (index - index.round()).abs() < 0.0001 { index.round() } else { index };
    if forward { (index.floor() + count) * row } else { (index.ceil() - count) * row }
}

#[test]
fn scroll_bar_arrows_finish_a_partial_row_before_stepping_to_the_next() {
    for step in [24., 38. / 1.5, 52. / 1.75] {
        for (place, up, down) in [(7., 6., 8.), (7.3, 7., 8.), (7.9, 7., 8.)] {
            assert_eq!(next_row(place * step, step, false, 1.), up * step);
            assert_eq!(next_row(place * step, step, true, 1.), down * step);
            assert_eq!(next_row(place * step, step, true, 3.), (down + 2.) * step);
        }
    }
}

/// The bar's parts: the arrows at each end and the track between.
struct Geometry {
    arrows: Option<(Bounds<Pixels>, Bounds<Pixels>)>,
    track: Bounds<Pixels>,
    knob: Option<Bounds<Pixels>>,
    /// How far the knob can travel, and the content's.
    travel: f32,
    max: f32,
}

impl Bar {
    /// Where it is (0 to `max`), how far it can go and how much shows.
    fn offsets(&self) -> (f32, f32, f32) {
        let (o, m, b) = (self.handle.offset(), self.handle.max_offset(), self.handle.bounds());
        if self.vertical { (-f32::from(o.y), f32::from(m.height), f32::from(b.size.height)) } else { (-f32::from(o.x), f32::from(m.width), f32::from(b.size.width)) }
    }

    fn set(&self, offset: f32, cx: &mut WindowCx) {
        let (_, max, _) = self.offsets();
        let offset = offset.clamp(0.0, max);
        let o = self.handle.offset();
        let to = if self.vertical { point(o.x, px(-offset)) } else { point(px(-offset), o.y) };
        self.handle.set_offset(cx, to);
    }

    fn along(&self, p: Point<Pixels>) -> f32 {
        f32::from(if self.vertical { p.y } else { p.x })
    }

    fn geometry(&self, bar: Bounds<Pixels>, scale: f32) -> Geometry {
        let (offset, max, view) = self.offsets();
        // Keep both arrows only if the knob can travel between them.
        // In Armada's History tab two 10 pt arrows left a 1 pt track.
        let len = f32::from(if self.vertical { bar.size.height } else { bar.size.width });
        let a = px(SCROLL_BAR);
        let (arrows, track) = if len <= 2.0 * SCROLL_BAR + KNOB_MIN {
            (None, bar)
        } else if self.vertical {
            let size = size(bar.size.width, a);
            (
                Some((Bounds { origin: bar.origin, size }, Bounds { origin: point(bar.left(), bar.bottom() - a), size })),
                Bounds::from_corners(point(bar.left(), bar.top() + a), point(bar.right(), bar.bottom() - a)),
            )
        } else {
            let size = size(a, bar.size.height);
            (
                Some((Bounds { origin: bar.origin, size }, Bounds { origin: point(bar.right() - a, bar.top()), size })),
                Bounds::from_corners(point(bar.left() + a, bar.top()), point(bar.right() - a, bar.bottom())),
            )
        };
        let along = |b: Bounds<Pixels>| f32::from(if self.vertical { b.size.height } else { b.size.width });
        let track_len = along(track);
        let content = max + view;
        let mut knob = None;
        let mut travel = 0.0;
        if max > 0.5 && track_len > 8.0 && content > 0.0 {
            let least = KNOB_MIN.min(if arrows.is_some() { track_len } else { track_len / 2.0 });
            let knob_len = (track_len * view / content).clamp(least, track_len);
            travel = track_len - knob_len;
            let pos = (offset / max).clamp(0.0, 1.0) * travel;
            let k = if self.vertical {
                Bounds { origin: point(track.left(), track.top() + px(pos)), size: size(track.size.width, px(knob_len)) }
            } else {
                Bounds { origin: point(track.left() + px(pos), track.top()), size: size(px(knob_len), track.size.height) }
            };
            // (On device pixels.)
            let snap = |v: Pixels| px((f32::from(v) * scale).round() / scale);
            knob = Some(Bounds::from_corners(point(snap(k.left()), snap(k.top())), point(snap(k.right()), snap(k.bottom()))));
        }
        Geometry { arrows, track, knob, travel, max }
    }

    fn part_at(&self, g: &Geometry, p: Point<Pixels>) -> Option<Part> {
        if let Some((back, forward)) = g.arrows {
            if back.contains(&p) {
                return Some(Part::Back);
            }
            if forward.contains(&p) {
                return Some(Part::Forward);
            }
        }
        if g.knob?.contains(&p) {
            Some(Part::Knob)
        } else if g.track.contains(&p) {
            Some(Part::Track)
        } else {
            None
        }
    }

    /// The bar without its knob: the track and the arrows (drawn again
    /// when one is pressed or let go, or there comes to be something,
    /// or nothing, to scroll).
    fn paint_ground(&self, g: &mut Painter, bar: Bounds<Pixels>, held: Option<Part>, enabled: bool) {
        // (Part of its scroll view, for the layout review: it sits in the
        // view's frame as the kit draws it.)
        crate::review::scroll_area(g, bar);
        let p = theme::palette();
        let geo = self.geometry(bar, g.scale_factor());
        // The track: recessed, a shade darker than the panel.
        let (track, edge) = p.scroll_track();
        style::fill_rect(g, bar, style::c(track));
        if self.vertical {
            style::vline(g, bar.left(), bar.top(), bar.bottom(), style::c(edge));
        } else {
            style::hline(g, bar.left(), bar.right(), bar.top(), style::c(edge));
        }
        let Some((back, forward)) = geo.arrows else { return };
        let down = |part| held == Some(part) && enabled;
        let (d0, d1) = if self.vertical { (Arrow::Up, Arrow::Down) } else { (Arrow::Left, Arrow::Right) };
        arrow_button(g, back, d0, down(Part::Back), enabled, &p);
        arrow_button(g, forward, d1, down(Part::Forward), enabled, &p);
        for (b, name) in [(back, d0.name()), (forward, d1.name())] {
            g.agent(agent::Node { role: "Button", name: Some(name.into()), bounds: b, enabled, clickable: enabled, ..Default::default() });
        }
    }

    /// The knob, where its scroller is now: all that's drawn again as it
    /// scrolls.
    fn paint_knob(&self, g: &mut Painter, bar: Bounds<Pixels>, held: bool) {
        let p = theme::palette();
        let geo = self.geometry(bar, g.scale_factor());
        let enabled = geo.knob.is_some();
        if let Some(k) = geo.knob {
            knob(g, k, self.vertical, held && enabled, &p);
        }
        let (offset, _, _) = self.offsets();
        let at = if geo.max > 0.0 { (offset / geo.max).clamp(0.0, 1.0).abs() } else { 0.0 };
        g.agent(agent::Node {
            role: "ScrollBar",
            name: Some(crate::words::tr("Scroll Bar").into()),
            value: Some(SharedString::from(format!("{at:.2}"))),
            bounds: geo.track,
            enabled,
            ..Default::default()
        });
    }

    fn measured(&self, forward: bool, page: bool, scale: f32) -> Option<f32> {
        if !self.vertical {
            return None;
        }
        self.handle.measured_row_offset(forward, page, scale).map(|y| -f32::from(y))
    }

    fn mouse_down(&self, e: &MouseDownEvent, cx: &mut WindowCx) {
        let geo = self.geometry(cx.listener_bounds(), cx.scale_factor());
        if geo.max <= 0.5 {
            return;
        }
        let Some(part) = self.part_at(&geo, e.position) else { return };
        let (offset, _, view) = self.offsets();
        match part {
            Part::Back | Part::Forward => {
                let forward = part == Part::Forward;
                let at = match self.row {
                    Some(row) => next_row(offset, row, forward, 1.),
                    None => self.measured(forward, false, cx.scale_factor()).unwrap_or(offset + if forward { LINE } else { -LINE }),
                };
                self.set(at, cx);
            }
            Part::Track => {
                // A page towards the click.
                let before = geo.knob.is_some_and(|k| if self.vertical { e.position.y < k.top() } else { e.position.x < k.left() });
                let at = match self.row {
                    Some(row) => next_row(offset, row, !before, (view / row - 1.).round().max(1.)),
                    None => self.measured(!before, true, cx.scale_factor()).unwrap_or(offset + if before { -view } else { view } * 0.9),
                };
                self.set(at, cx);
            }
            Part::Knob => {}
        }
        let now = std::time::Instant::now();
        cx.node_state::<BarState>().held = Some(Held { part, at: self.along(e.position), offset, since: now, last: now });
        super::control::track_pointer(cx, Self::mouse_up);
        if part == Part::Knob {
            if let Some(held) = cx.child_state::<bool>(0) {
                *held = true;
            }
        } else {
            cx.repaint();
        }
        cx.stop_propagation();
        if matches!(part, Part::Back | Part::Forward) {
            self.scroll_on(cx);
        }
    }

    /// An arrow held: on it scrolls, after a moment, at a steady pace,
    /// a step a frame while it's held.
    fn scroll_on(&self, cx: &mut WindowCx) {
        let Some(node) = cx.listener_node() else { return };
        let bar = self.clone();
        cx.on_next_frame(move |cx| {
            cx.with_node(node, |cx| {
                let now = std::time::Instant::now();
                let scale = cx.scale_factor();
                let Some(held) = cx.node_state::<BarState>().held.as_mut() else { return };
                let (part, since) = (held.part, held.since);
                let previous = held.last;
                held.last = now;
                if now.duration_since(since) > HOLD {
                    let (offset, _, _) = bar.offsets();
                    if let Some(row) = bar.row {
                        let steps = |at: std::time::Instant| (at.saturating_duration_since(since + HOLD).as_secs_f32() * HELD_SPEED / row).floor();
                        if steps(now) > steps(previous) {
                            bar.set(next_row(offset, row, part == Part::Forward, 1.), cx);
                        }
                    } else if let Some(next) = bar.measured(part == Part::Forward, false, scale) {
                        let elapsed = now.saturating_duration_since(previous.max(since + HOLD)).as_secs_f32();
                        if next != offset && elapsed * HELD_SPEED >= (next - offset).abs() {
                            bar.set(next, cx);
                        } else {
                            held.last = previous;
                        }
                    } else {
                        let dir = if part == Part::Back { -1.0 } else { 1.0 };
                        let dt = now.duration_since(previous).as_secs_f32().min(0.05);
                        bar.set(offset + dir * HELD_SPEED * dt, cx);
                    }
                }
                bar.scroll_on(cx);
            });
        });
    }

    fn mouse_move(&self, e: &MouseMoveEvent, cx: &mut WindowCx) {
        let Some(held) = cx.node_state::<BarState>().held else { return };
        if held.part != Part::Knob || !e.dragging() {
            return;
        }
        let geo = self.geometry(cx.listener_bounds(), cx.scale_factor());
        if geo.travel > 0.0 {
            self.set(held.offset + (self.along(e.position) - held.at) * geo.max / geo.travel, cx);
        }
    }

    fn mouse_up(cx: &mut WindowCx) {
        let Some(held) = cx.node_state::<BarState>().held.take() else { return };
        super::control::end_tracking(cx);
        match held.part {
            Part::Knob => {
                if let Some(held) = cx.child_state::<bool>(0) {
                    *held = false;
                }
            }
            _ => cx.repaint(),
        }
    }
}

impl IntoElement for ScrollBar {
    fn into_element(self) -> Element {
        let bar = Bar { handle: self.handle.clone(), vertical: self.vertical, row: self.row };
        let (ground, knob, pressed, moved) = (bar.clone(), bar.clone(), bar.clone(), bar);
        // The track and arrows under, the knob over them: only the knob
        // is drawn again as its scroller moves (and neither for the view
        // that holds the bar saying what it shows again).
        let enabled = |handle: &ScrollHandle, vertical: bool| if vertical { handle.max_offset().height > px(0.5) } else { handle.max_offset().width > px(0.5) };
        let (ground_handle, vertical) = (self.handle.clone(), self.vertical);
        canvas(move |g, bounds| {
            let held = g.node_state::<BarState>().held.map(|h| h.part);
            ground.paint_ground(g, bounds, held, enabled(&ground_handle, vertical));
        })
        // (Keyed by its scroller: a view that swaps the handle it keeps,
        // for what it shows now, has the bar drawn from the new one.)
        .paint_key(style::key((self.vertical, self.handle.id())))
        .relative()
        .size_full()
        .cursor(CursorStyle::Arrow)
        // (Its arrows grey when there's nothing to scroll: its ends.)
        .watch_scroll_ends(&self.handle)
        .on_mouse_down(MouseButton::Left, move |e, cx| pressed.mouse_down(e, cx))
        .on_drag_move(move |e, cx| moved.mouse_move(e, cx))
        .on_window_mouse_up(|e, cx| {
            if e.button == MouseButton::Left {
                Bar::mouse_up(cx)
            }
        })
        .child(
            canvas(move |g, bounds| {
                let held = g.node_state::<bool>();
                let held = *held;
                knob.paint_knob(g, bounds, held);
            })
            .paint_key(style::key((self.vertical, self.handle.id())))
            .absolute()
            .inset_0()
            .watch_scroll(&self.handle)
            .id("knob"),
        )
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Arrow {
    Up,
    Down,
    Left,
    Right,
}

impl Arrow {
    fn name(self) -> &'static str {
        match self {
            Arrow::Up => crate::words::tr("Scroll Up"),
            Arrow::Down => crate::words::tr("Scroll Down"),
            Arrow::Left => crate::words::tr("Scroll Left"),
            Arrow::Right => crate::words::tr("Scroll Right"),
        }
    }
}

/// The square where a vertical and a horizontal bar meet: framed as
/// their buttons are, and raised, so each bar ends at a piece of their
/// own (BeOS's corner of a scroll view with both). Left blank, the panel's
/// colour, the two bars' last arrows read as run into each other
/// (Gemini's look at wide panels at 2×, 2026-11-28).
pub(super) fn corner_tile(g: &mut Painter, r: Bounds<Pixels>, p: &olo_theme::Palette) {
    let bg = p.panel_background;
    let inner = style::inset(g, r, 1.0);
    style::fill_rect(g, inner, style::c(bg));
    style::frame_rect(g, r, style::shade(p, bg, 1.55));
    style::bevel(g, inner, style::c(p.shine), style::shade(p, bg, 1.18));
}

fn arrow_button(g: &mut Painter, r: Bounds<Pixels>, dir: Arrow, down: bool, enabled: bool, p: &olo_theme::Palette) {
    let face = p.scroll_arrow(down);
    let inner = style::inset(g, r, 1.0);
    style::fill_rect(g, inner, style::c(face.gradient.0));
    style::frame_rect(g, r, style::c(face.border));
    style::bevel(g, inner, style::c(face.bevel.0), style::c(face.bevel.1));
    // (With nothing to scroll: the ink of a greyed button's label. It
    // was the panel shaded, which in the dark looks came out near black
    // on the arrow's slate: 2.2:1 where a greyed label beside it had
    // 4.2:1, and darker than its face where every other ink there is
    // lighter. Gemini's look at Rex's Hosts and Ports, 2026-11-23.)
    let color = if enabled { style::c(p.control_text) } else { style::disabled_text(p) };
    let c = r.center() + if down { point(px(0.5), px(0.5)) } else { point(px(0.0), px(0.0)) };
    let (s, h) = (px(3.5), px(2.0));
    let pts = match dir {
        Arrow::Up => [point(c.x - s, c.y + h), point(c.x + s, c.y + h), point(c.x, c.y - h)],
        Arrow::Down => [point(c.x - s, c.y - h), point(c.x + s, c.y - h), point(c.x, c.y + h)],
        Arrow::Left => [point(c.x + h, c.y - s), point(c.x + h, c.y + s), point(c.x - h, c.y)],
        Arrow::Right => [point(c.x - h, c.y - s), point(c.x - h, c.y + s), point(c.x + h, c.y)],
    };
    let mut path = PathBuilder::fill();
    path.move_to(pts[0]);
    path.line_to(pts[1]);
    path.line_to(pts[2]);
    path.close();
    if let Ok(path) = path.build() {
        g.paint_path(path, color);
    }
}

fn knob(g: &mut Painter, k: Bounds<Pixels>, vertical: bool, pressed: bool, p: &olo_theme::Palette) {
    // Subtracting snapped positions can leave a fraction of a device
    // pixel either side of the 12 or 20 point boundary.
    let scale = g.scale_factor();
    let len = f32::from(if vertical { k.size.height } else { k.size.width });
    let thumb = p.scroll_thumb_at((len * scale).round() / scale, pressed);
    let face = thumb.face;
    let (t0, t1) = (style::c(face.gradient.0), style::c(face.gradient.1));
    let inner = style::inset(g, k, 1.0);
    if vertical {
        // Shaded across the knob, as light falls on a vertical bar.
        style::hgradient(g, inner, t0, t1);
    } else {
        style::vgradient(g, inner, t0, t1);
    }
    style::frame_rect(g, k, style::c(face.border));
    style::bevel(g, inner, style::c(face.bevel.0), style::c(face.bevel.1));
    let (shadow, shine) = thumb.grip;
    let mid = if vertical { k.center().y } else { k.center().x };
    // On a long grip the middle ridge sits on a pixel boundary. With
    // two ridges, snap each side of the true centre independently.
    let mid = if thumb.ridges.len() == 3 { style::snap_coord(g, mid) } else { mid };
    for &offset in thumb.ridges {
        let at = mid + px(offset);
        if vertical {
            style::hline_above(g, k.left() + px(4.0), k.right() - px(4.0), at, style::c(shadow));
            style::hline(g, k.left() + px(4.0), k.right() - px(4.0), at, style::c(shine));
        } else {
            style::vline_left_of(g, at, k.top() + px(4.0), k.bottom() - px(4.0), style::c(shadow));
            style::vline(g, at, k.top() + px(4.0), k.bottom() - px(4.0), style::c(shine));
        }
    }
}

/// BScrollView: what it holds scrolled in a sunken frame, with a BeOS
/// scroll bar down the right (and along the bottom, `horizontal`). Keep
/// its [`ScrollHandle`] in the view's state: it's how the bars and the
/// view know the same scroller.
pub struct ScrollView {
    handle: ScrollHandle,
    vertical: bool,
    horizontal: bool,
    /// The vertical bar only while the content overflows.
    auto_hide: bool,
    grows: bool,
    vertical_bar_gap: f32,
    border: bool,
    focused: bool,
    background: Option<olo_theme::Rgba>,
    /// Its content scrolls itself (`scrolls_itself`).
    own: bool,
    on_scroll: Option<std::rc::Rc<dyn Fn(&Point<Pixels>, &mut WindowCx)>>,
    /// A header kept in sight once a thing it holds reaches the top
    /// (`sticky`): that thing's place among its children, the header's
    /// height, the header.
    sticky: Option<(usize, f32, Element)>,
    /// Room above and below what scrolls, inside the frame (`margin`).
    margin: (f32, f32),
    clip_bottom: Option<f32>,
    children: SmallVec<[Element; 4]>,
}

impl ScrollView {
    pub fn new(handle: &ScrollHandle) -> ScrollView {
        ScrollView {
            handle: handle.clone(),
            vertical: true,
            horizontal: false,
            auto_hide: false,
            grows: false,
            vertical_bar_gap: 0.0,
            border: true,
            focused: false,
            background: None,
            own: false,
            on_scroll: None,
            sticky: None,
            margin: (0.0, 0.0),
            clip_bottom: None,
            children: SmallVec::new(),
        }
    }

    /// `top` and `bottom` points of room inside the frame, above and below what scrolls,
    /// which nothing scrolled is drawn in; the bars still run the frame's height. A field
    /// of lines with room around its text has it here, not in what scrolls: there, a line
    /// scrolled up past the top left its feet showing in the room (Armada's message bar,
    /// six lines in a bar of five, every scale). Scrolled to a line's place, the lines
    /// shown are whole.
    pub fn margin(mut self, top: f32, bottom: f32) -> Self {
        self.margin = (top.max(0.0), bottom.max(0.0));
        self
    }

    /// Hide the bottom of the viewport without changing the scroll range
    /// or the thumb. Pass zero to show it all while keeping the same
    /// content wrapper, for example when scrolling between whole rows.
    pub fn clip_bottom(mut self, points: f32) -> Self {
        self.clip_bottom = Some(points.max(0.0));
        self
    }

    /// `header` kept at the top of what shows, over the content, once
    /// the `item`th thing it holds (its children, in order) has scrolled
    /// up to the top, as wide as the content (not over the bar): a
    /// chart's time axis staying in sight as its panels scroll under it
    /// (Weather's, `Timeline::axis`), a table's column names. `height` is
    /// the header's. It comes and goes as scrolling crosses that thing's
    /// top (the view holding this is told then, `invalidate_owner`), so
    /// scrolling costs nothing more otherwise. The header draws its own
    /// ground: what scrolls under it mustn't show through.
    pub fn sticky(mut self, item: usize, height: f32, header: impl IntoElement) -> Self {
        self.sticky = Some((item, height, header.into_element()));
        self
    }

    /// Shows the vertical bar only while the content overflows: columns
    /// of lists side by side, where bars on every one would be heavy.
    pub fn auto_hide(mut self, on: bool) -> Self {
        self.auto_hide = on;
        self
    }

    /// In a fitted column, take the height of the children up to the
    /// space the column leaves. For example, cap the column at
    /// `screen_room()` and keep its title and buttons outside this list.
    /// A sticky header, a clipped footer or self-scrolling content
    /// still needs a viewport sized by the parent.
    pub fn grows(mut self) -> Self {
        self.grows = true;
        self
    }

    /// Leave this many points between the content and a visible vertical
    /// bar. When the bar hides, the content gets the full width back.
    pub fn vertical_bar_gap(mut self, points: f32) -> Self {
        self.vertical_bar_gap = points.max(0.0);
        self
    }

    /// Width reserved for a vertical bar and its gap, excluding the
    /// frame. A heading above the view can use the same right edge.
    pub fn vertical_bar_space(&self) -> f32 {
        if self.vertical && (!self.auto_hide || self.handle.max_offset().height > px(0.5)) { SCROLL_BAR + self.vertical_bar_gap } else { 0.0 }
    }

    pub fn horizontal(mut self, on: bool) -> Self {
        self.horizontal = on;
        self
    }

    pub fn vertical(mut self, on: bool) -> Self {
        self.vertical = on;
        self
    }

    pub fn border(mut self, on: bool) -> Self {
        self.border = on;
        self
    }

    /// The keyboard's frame round it (what's in it has the keyboard).
    pub fn focused(mut self, on: bool) -> Self {
        self.focused = on;
        self
    }

    pub fn background(mut self, rgba: olo_theme::Rgba) -> Self {
        self.background = Some(rgba);
        self
    }

    /// Told as it scrolls (where it shows from now): for what puts in
    /// it only what's near what shows, and so has more to put in (rows
    /// of different heights, a wall of cards: what `uniform_rows` can't
    /// place).
    /// The desk under a document's sheets of paper
    /// ([`crate::editor::desk`]), in the theme's colours.
    pub fn desk(mut self) -> Self {
        self.background = Some(crate::editor::desk(&theme::palette()));
        self
    }

    /// Its content scrolls itself, laying out only what shows, and tells
    /// the handle where it is and how far it goes
    /// (`ScrollHandle::set_extent`); the bars drive the handle as ever,
    /// and the content hears (`on_scroll_of`).
    pub fn scrolls_itself(mut self, on: bool) -> Self {
        self.own = on;
        self
    }

    pub fn on_scroll(mut self, f: impl Fn(&Point<Pixels>, &mut WindowCx) + 'static) -> Self {
        self.on_scroll = Some(std::rc::Rc::new(f));
        self
    }
}

impl ParentElement for ScrollView {
    fn extend(&mut self, elements: impl IntoIterator<Item = Element>) {
        self.children.extend(elements);
    }
}

impl IntoElement for ScrollView {
    fn into_element(self) -> Element {
        // Inside the sunken frame's two lines, on device pixels (two
        // points would be three device pixels at 1.5×, a gap of one).
        let s = olo_interface::scale_factor();
        let inset = if self.border { style::line_pixels(s) * 2.0 / s } else { 0.0 };
        let bar = self.vertical_bar_space();
        let (vbar, hbar) = (bar > 0.0, self.horizontal);
        let right = inset + bar;
        let bottom = inset + if hbar { SCROLL_BAR } else { 0.0 };
        let (border, focused, background) = (self.border, self.focused, self.background);
        let (above, below) = self.margin;
        // Where the sticky header's item starts in the content (as last
        // laid out), and whether it has reached the top: the header shows
        // from then, and the view holding this hears when that changes.
        let stuck = self.sticky.as_ref().and_then(|(item, ..)| self.handle.bounds_for_item(*item)).map(|b| b.top());
        let sticking = stuck.is_some_and(|top| -self.handle.offset().y > top);
        // While it shows, what scrolls is cut below it, not just covered:
        // nothing under it is drawn, and to the layout review it's
        // scrolled out of sight. The scroller keeps its place and size
        // (its offsets mean the same), in a cut of its own whose top moves.
        let cut = match &self.sticky {
            Some((_, height, _)) if sticking => *height,
            _ => 0.0,
        };
        let clip = self.sticky.is_some() || self.clip_bottom.is_some();
        let trim = self.clip_bottom.unwrap_or_default();
        let grows = self.grows && !clip && !self.own;
        let mut content = if grows {
            // Keep the scroller in flow so its children contribute to
            // the column's natural height before flex shrinks it.
            div().w_full().min_h_0().flex_auto()
        } else if clip {
            div().absolute().left(px(0.0)).top(px(-cut)).right(px(0.0)).bottom(px(-trim))
        } else {
            div().absolute().left(px(inset)).top(px(inset + above)).right(px(right)).bottom(px(bottom + below))
        };
        // (A hidden bar's content scrolls all the same: clipped to the
        // view, and measured, so the bar comes when it overflows.)
        let vscroll = vbar || (self.vertical && self.auto_hide);
        content = match (self.own, vscroll, hbar) {
            // (What scrolls itself is only cut to its place.)
            (true, ..) => content.overflow_hidden(),
            (false, true, true) => content.track_scroll(&self.handle).overflow_scroll(),
            (false, true, false) => content.track_scroll(&self.handle).overflow_y_scroll(),
            (false, false, true) => content.track_scroll(&self.handle).overflow_x_scroll(),
            (false, false, false) => content.track_scroll(&self.handle),
        };
        if !self.own {
            content = content.on_scroll(|_, cx| crate::cut::scrolled(cx));
        }
        if self.vertical && self.auto_hide {
            // The bar comes and goes with what there is to scroll: the
            // view that holds this says what it shows again when that
            // changes.
            let handle = self.handle.clone();
            content = content.on_scroll(move |_, cx| {
                if (handle.max_offset().height > px(0.5)) != vbar {
                    cx.invalidate_owner();
                }
            });
        }
        if let Some(f) = self.on_scroll.clone() {
            content = content.on_scroll(move |at, cx| f(at, cx));
        }
        if let Some((item, ..)) = &self.sticky {
            let (handle, item) = (self.handle.clone(), *item);
            content = content.on_scroll(move |_, cx| {
                let now = handle.bounds_for_item(item).is_some_and(|b| -handle.offset().y > b.top());
                if now != sticking {
                    cx.invalidate_owner();
                }
            });
        }
        let backdrop = canvas(move |g, b| {
            let inner = style::inset(g, b, if border { 2.0 } else { 0.0 });
            crate::review::scroll_area(g, Bounds::from_corners(point(inner.left(), inner.top() + px(above)), point(inner.right(), inner.bottom() - px(below))));
            // (Under the bars too, which paint their own track over it:
            // stopped at a bar's edge, a point count off the device
            // pixels, it left a pixel's seam at 1.75×, where layout put
            // the bar a pixel further on.)
            if let Some(bg) = background {
                style::fill_rect(g, inner, style::c(bg));
            }
        })
        .paint_key(style::key((border, vbar, hbar, background, above.to_bits(), below.to_bits())))
        .absolute()
        .inset_0();
        let frame = canvas(move |g, b| {
            if border {
                let p = theme::palette();
                style::sunken(g, b, &p, focused);
            }
        })
        .paint_key(style::key(&(border, focused)))
        .absolute()
        .inset_0();
        let content = content.children(self.children);
        let content = if clip { div().absolute().left(px(inset)).top(px(inset + cut + above)).right(px(right)).bottom(px(bottom + below + trim)).overflow_hidden().child(content) } else { content };
        let frame_box =
            if grows { div().relative().w_full().min_h_0().flex().flex_col().pl(px(inset)).pr(px(right)).pt(px(inset + above)).pb(px(bottom + below)) } else { div().relative().size_full() };
        let mut root = frame_box.child(backdrop).child(content);
        if let Some((_, height, header)) = self.sticky
            && sticking
        {
            root = root.child(div().absolute().top(px(inset)).left(px(inset)).right(px(right)).h(px(height)).child(header));
        }
        // The bars, inside the frame.
        let corner = |other: bool| inset + if other { SCROLL_BAR } else { 0.0 };
        if vbar {
            root = root.child(div().absolute().top(px(inset)).right(px(inset)).bottom(px(corner(hbar))).w(px(SCROLL_BAR)).child(ScrollBar::vertical(&self.handle)));
        }
        if hbar {
            root = root.child(div().absolute().left(px(inset)).bottom(px(inset)).right(px(corner(vbar))).h(px(SCROLL_BAR)).child(ScrollBar::horizontal(&self.handle)));
        }
        if vbar && hbar {
            // Layout rounds each shared edge in device space. The backdrop
            // receives only the rounded outer box, which cannot recover
            // where layout put the bars when they span 17½ or 24½ pixels.
            root = root.child(canvas(|g, b| corner_tile(g, b, &theme::palette())).paint_key(0).absolute().right(px(inset)).bottom(px(inset)).size(px(SCROLL_BAR)));
        }
        root.child(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cx, View, WindowOptions, lint, open_window, widgets::Button};

    #[test]
    fn scrolling_a_label_out_from_under_the_pointer_puts_its_tip_away() {
        struct Rows {
            top: ScrollHandle,
            bottom: ScrollHandle,
        }
        impl View for Rows {
            type Message = ();

            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                let row = |handle: &ScrollHandle| {
                    let line = canvas(|g, b| {
                        for (x, name) in [(0., "A document with a long name.txt"), (160., "Another document with a long name.txt")] {
                            let font = style::ui_font(olo_interface::FontWeight::NORMAL);
                            style::label_fit(g, b.left() + px(x), b.center().y, style::Align::Left, name, style::PLAIN_SIZE, font, style::c(theme::palette().panel_text), px(90.));
                        }
                    })
                    .w(px(800.))
                    .h(px(30.));
                    div().h(px(50.)).hears_motion().child(ScrollView::new(handle).vertical(false).horizontal(true).child(line))
                };
                div().size_full().flex().flex_col().child(row(&self.top)).child(row(&self.bottom)).into_element()
            }
        }
        let _lint = lint::Lint::new();
        let window = open_window(WindowOptions::new("Files", 280., 100.), |_| Rows { top: ScrollHandle::new(), bottom: ScrollHandle::new() });
        let at = lint::drawn(&window, |cx| cx.cut_texts().into_iter().map(|(b, _)| b.center()).find(|p| p.y < px(50.)).expect("the first clipped label"));
        // Command shows the tip immediately, without a timing assumption.
        let command = olo_interface::Modifiers { platform: true, ..Default::default() };
        let hover = |point| lint::drawn(&window, move |cx| cx.headless_move(point, None, command)).recv_timeout(lint::DRAWN_GUARD).unwrap();
        let shown = || lint::drawn(&window, crate::tip::shown);
        hover(at);
        let tip = shown().expect("the first label's tip");
        window.update(|rows, cx| rows.bottom.set_offset(cx, point(px(-160.), px(0.))));
        lint::until_drawn(&window, "the other row to scroll", |rows, _| rows.bottom.offset().x < px(-90.));
        assert_eq!(shown(), Some(tip.clone()));
        lint::drawn(&window, move |cx| cx.headless_wheel(at, point(px(160.), px(0.)))).recv_timeout(lint::DRAWN_GUARD).unwrap();
        lint::until_drawn(&window, "the second label under the pointer", |rows, _| rows.top.offset().x <= px(-159.));
        assert!(shown().is_none(), "the old label's tip covered the new content");
        // The compositor can report the same position again as the popup closes.
        hover(at);
        assert!(shown().is_none(), "a stationary pointer reopened the tip");
        hover(at + point(px(3.), px(0.)));
        assert_ne!(shown().expect("the new label after moving"), tip);
        window.update(|rows, cx| rows.top.set_offset(cx, Point::default()));
        assert!(shown().is_none());
        for modifiers in [Default::default(), command] {
            lint::drawn(&window, move |cx| cx.headless_key_event(olo_interface::ModifiersChangedEvent { modifiers, ..Default::default() })).recv_timeout(lint::DRAWN_GUARD).unwrap();
        }
        assert_eq!(shown(), Some(tip), "Command asks for the current label again");
        window.close();
    }

    #[test]
    fn tab_reveals_a_button_below_the_fold_and_shift_tab_brings_the_first_one_back() {
        struct Form {
            down: ScrollHandle,
            across: ScrollHandle,
            show_page: bool,
        }
        impl View for Form {
            type Message = ();

            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                // The last button extends past the row. A clipped picture
                // and an inactive page extend further but need no scrolling.
                let picture = div().w(px(350.)).h(px(24.)).flex_shrink_0().overflow_hidden().child(div().w(px(600.)).h(px(24.)).flex_shrink_0());
                let page = div().absolute().left(px(0.)).w(px(800.)).h(px(18.));
                let page = if self.show_page { page } else { page.invisible() };
                let row = div().relative().w_full().flex().flex_row().child(picture).child(Button::new("Last")).child(page);
                let across = ScrollView::new(&self.across).vertical(false).horizontal(true).child(row);
                let fields = div().w_full().flex().flex_col().child(Button::new("First")).child(div().h(px(360.)).flex_shrink_0()).child(div().h(px(48.)).flex_shrink_0().child(across));
                ScrollView::new(&self.down).child(fields).into_element()
            }
        }
        let _lint = lint::Lint::new();
        let window = open_window(WindowOptions::new("Form", 280., 130.), |_| Form { down: ScrollHandle::new(), across: ScrollHandle::new(), show_page: false });
        let ranges = || lint::drawn(&window, |cx| cx.update_main_view(|form: &mut Form, _| (form.down.max_offset(), form.across.max_offset(), form.across.bounds())).unwrap());
        let (down, across, view) = ranges();
        let last = lint::drawn(&window, |cx| crate::agent::tree(cx).nodes.into_iter().find(|n| n.name.as_deref() == Some("Last"))).unwrap();
        assert!(down.height > px(0.) && across.width > px(0.), "vertical {down:?}, horizontal {across:?}, viewport {view:?}");
        assert_eq!(view.right() + across.width, px(last.x + last.width));
        for show_page in [true, false] {
            window.update(move |form, cx| {
                form.show_page = show_page;
                cx.invalidate();
            });
            lint::settle(&window);
            assert_eq!(ranges().1.width, if show_page { px(800.) - view.size.width } else { across.width });
        }
        let tab = |back, label| {
            lint::drawn(&window, move |cx| cx.focus_next(back));
            let nodes = lint::drawn(&window, |cx| crate::agent::tree(cx).nodes);
            let focused = nodes.iter().find(|n| n.role == "Button" && n.focused).unwrap();
            assert_eq!(focused.name.as_deref(), Some(label));
            assert!(!focused.offscreen && focused.height >= crate::metrics::CONTROL_HEIGHT - 1. && focused.width >= crate::metrics::BUTTON_MIN_WIDTH - 1., "{focused:?}");
        };
        tab(false, "First");
        tab(false, "Last");
        tab(true, "First");
        window.close();
    }
}
