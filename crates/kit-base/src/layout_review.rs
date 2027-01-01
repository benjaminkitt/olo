//! The layout review's checks: what a frame looks like it got wrong,
//! from what it painted, which the kit collects into [`Parts`] from what
//! its style drew (`olo_kit::review`) at the scale it was drawn at. See
//! "Layout review" in docs/HACKING.md for what each check finds and why.

pub use crate::review::{Finding, Level};

/// Cap height as a fraction of the font size (Noto Sans's: 714 of its
/// 1000 units): what of a line of text is seen to be centred.
pub const CAP_HEIGHT: f32 = 0.714;

/// How many of each kind a frame reports (the rest are like them).
const MOST: usize = 8;
/// Closer than this, two things count as lined up (a rounding).
const SAME: f32 = 0.5;
/// Further than this, a difference looks meant rather than missed.
const NEAR_EDGE: f32 = 4.0;
const NEAR_HEIGHT: f32 = 3.0;

/// A point, in the window's logical pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Pos2 {
    pub x: f32,
    pub y: f32,
}

impl Pos2 {
    pub const ZERO: Pos2 = Pos2 { x: 0.0, y: 0.0 };

    pub const fn new(x: f32, y: f32) -> Pos2 {
        Pos2 { x, y }
    }
}

pub const fn pos2(x: f32, y: f32) -> Pos2 {
    Pos2 { x, y }
}

/// A difference between points.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Vec2 {
    pub x: f32,
    pub y: f32,
}

impl Vec2 {
    pub fn length(self) -> f32 {
        self.x.hypot(self.y)
    }
}

impl std::ops::Sub for Pos2 {
    type Output = Vec2;
    fn sub(self, o: Pos2) -> Vec2 {
        Vec2 { x: self.x - o.x, y: self.y - o.y }
    }
}

/// A span along one axis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rangef {
    pub min: f32,
    pub max: f32,
}

impl Rangef {
    pub fn intersects(self, o: Rangef) -> bool {
        o.min <= self.max && self.min <= o.max
    }
}

impl From<std::ops::RangeInclusive<f32>> for Rangef {
    fn from(r: std::ops::RangeInclusive<f32>) -> Rangef {
        Rangef { min: *r.start(), max: *r.end() }
    }
}

/// A rectangle, `min` its top left and `max` its bottom right.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub min: Pos2,
    pub max: Pos2,
}

impl Rect {
    /// Nothing: what extending from begins with.
    pub const NOTHING: Rect = Rect { min: pos2(f32::INFINITY, f32::INFINITY), max: pos2(-f32::INFINITY, -f32::INFINITY) };

    pub const fn from_min_max(min: Pos2, max: Pos2) -> Rect {
        Rect { min, max }
    }

    pub fn from_min_size(min: Pos2, width: f32, height: f32) -> Rect {
        Rect { min, max: pos2(min.x + width, min.y + height) }
    }

    pub fn from_x_y_ranges(x: impl Into<Rangef>, y: impl Into<Rangef>) -> Rect {
        let (x, y) = (x.into(), y.into());
        Rect { min: pos2(x.min, y.min), max: pos2(x.max, y.max) }
    }

    pub fn width(&self) -> f32 {
        self.max.x - self.min.x
    }

    pub fn height(&self) -> f32 {
        self.max.y - self.min.y
    }

    pub fn left(&self) -> f32 {
        self.min.x
    }

    pub fn right(&self) -> f32 {
        self.max.x
    }

    pub fn top(&self) -> f32 {
        self.min.y
    }

    pub fn bottom(&self) -> f32 {
        self.max.y
    }

    pub fn area(&self) -> f32 {
        self.width() * self.height()
    }

    pub fn center(&self) -> Pos2 {
        pos2((self.min.x + self.max.x) / 2.0, (self.min.y + self.max.y) / 2.0)
    }

    pub fn x_range(&self) -> Rangef {
        Rangef { min: self.min.x, max: self.max.x }
    }

    pub fn y_range(&self) -> Rangef {
        Rangef { min: self.min.y, max: self.max.y }
    }

    /// `p` in it, its edges included.
    pub fn contains(&self, p: Pos2) -> bool {
        self.min.x <= p.x && p.x <= self.max.x && self.min.y <= p.y && p.y <= self.max.y
    }

    pub fn contains_rect(&self, o: Rect) -> bool {
        self.contains(o.min) && self.contains(o.max)
    }

    pub fn intersects(&self, o: Rect) -> bool {
        self.min.x <= o.max.x && o.min.x <= self.max.x && self.min.y <= o.max.y && o.min.y <= self.max.y
    }

    pub fn intersect(&self, o: Rect) -> Rect {
        Rect { min: pos2(self.min.x.max(o.min.x), self.min.y.max(o.min.y)), max: pos2(self.max.x.min(o.max.x), self.max.y.min(o.max.y)) }
    }

    pub fn union(&self, o: Rect) -> Rect {
        Rect { min: pos2(self.min.x.min(o.min.x), self.min.y.min(o.min.y)), max: pos2(self.max.x.max(o.max.x), self.max.y.max(o.max.y)) }
    }

    /// Wider and taller by `by` on every side.
    pub fn expand(&self, by: f32) -> Rect {
        Rect { min: pos2(self.min.x - by, self.min.y - by), max: pos2(self.max.x + by, self.max.y + by) }
    }

    pub fn shrink(&self, by: f32) -> Rect {
        self.expand(-by)
    }

    /// Its width and height both more than none.
    pub fn is_positive(&self) -> bool {
        self.min.x < self.max.x && self.min.y < self.max.y
    }

    pub fn extend_with(&mut self, p: Pos2) {
        self.min = pos2(self.min.x.min(p.x), self.min.y.min(p.y));
        self.max = pos2(self.max.x.max(p.x), self.max.y.max(p.y));
    }
}

#[derive(Debug, Clone)]
pub struct Text {
    pub rect: Rect,
    /// The first line's baseline, and the middle of its capitals (what
    /// `style::label` centres).
    pub baseline: f32,
    pub middle: f32,
    /// Where the layout started it (not where the first glyph's ink is).
    pub left: f32,
    pub label: String,
    pub size: f32,
}

#[derive(Debug, Clone, Copy)]
pub struct Fill {
    pub rect: Rect,
    /// Its top, bottom, left and right edges where a clip cut it (the
    /// clip's, not its own).
    pub cut: [bool; 4],
    /// Its colour as drawn: hue, saturation, lightness and alpha. (For a
    /// test that two things are filled alike; the review reads none.)
    pub color: [f32; 4],
}

/// A picture drawn from a bitmap: where, its bitmap's size in pixels
/// (if known), and whether all of it shows (all of the bitmap drawn,
/// none of it cut away by what holds it: a row half scrolled out of
/// sight isn't judged by where the rest of it would be).
#[derive(Debug, Clone)]
pub struct Icon {
    pub rect: Rect,
    pub texture: Option<[usize; 2]>,
    pub whole: bool,
}

/// What a frame painted, as the checks read it, and what it marked.
#[derive(Debug, Clone, Default)]
pub struct Parts {
    pub texts: Vec<Text>,
    /// Whole visible lines for the opt-in words check.
    pub word_samples: Vec<(Rect, String)>,
    pub fills: Vec<Fill>,
    /// Everything opaque painted over an area (fills and gradients): what
    /// a crack between two of them might be covered by.
    pub covers: Vec<Rect>,
    /// Those of them no clip cut: what's centred in a band is centred
    /// in the whole of it, not in what of it a scroll view shows.
    pub whole_covers: Vec<Rect>,
    pub icons: Vec<Icon>,
    /// Outlines' widths and where (rect strokes, straight segments).
    pub strokes: Vec<(f32, Rect)>,
    /// Areas on a grid of their own (a terminal's screen): what's in
    /// them isn't held level with what's beside them.
    pub grids: Vec<Rect>,
    /// Areas what's in them is centred across, though nothing fills
    /// them (a tab hanging in a strip).
    pub bands: Vec<Rect>,
    /// Elements whose splitter grips take drags but draw nothing.
    pub undrawn_grips: Vec<u64>,
    /// Side panes' dividers, from the pane's edge: what is across one is
    /// another column of the window (a sidebar's rows beside a page).
    pub side_dividers: Vec<Rect>,
    /// A separator beside a label marks a section heading in a form.
    pub separators: Vec<Rect>,
    /// The controls (`Control`), from the agent tree.
    pub controls: Vec<Control>,
    /// Text a clip cut short.
    pub cut_texts: Vec<CutText>,
    /// Single-line field values shortened before they were painted.
    pub field_cuts: Vec<FieldCut>,
    /// Scroll views' viewports: what they cut is scrolled out of sight,
    /// not cut off.
    pub scrolls: Vec<Rect>,
    /// Boxes and panes what's in them must fit in (a BBox's frame, a tab
    /// view's pane): what starts in one and runs out of it overflows.
    pub containers: Vec<Rect>,
    /// Tab views' panes: a window's pages are in them.
    pub panes: Vec<Rect>,
    /// Which of `containers` are drawn by a frame laid over what they
    /// hold: (its index, the element holding the frame and what's in the
    /// box, the frame's own element). What the holder holds is in the box,
    /// wherever it is laid out; what the frame says itself (a BBox's label
    /// and its group, a tab view's names) is not.
    pub holders: Vec<(usize, u64, u64)>,
    /// Where `texts` are in the window's tree, where it is known: (its
    /// index, the element it comes from and each holding it, innermost
    /// first).
    pub text_lineages: Vec<(usize, Vec<u64>)>,
    /// The same of `controls`.
    pub control_lineages: Vec<(usize, Vec<u64>)>,
    /// What a control is seen by where its agent rect is only part of it:
    /// a text field's well around its text area, or a default button's ring.
    pub frames: Vec<Rect>,
    /// Room kept by what is hidden (laid out for another state, never
    /// drawn): what the window shows, to [`bottom_slack`], and to nothing
    /// else.
    pub kept: Vec<Rect>,
}

/// A control agents read and use (the window's agent tree as painted):
/// where it was laid out, the clip it was painted in, and what it is.
#[derive(Debug, Clone)]
pub struct Control {
    pub rect: Rect,
    pub clip: Rect,
    pub role: String,
    pub name: String,
    pub clickable: bool,
    /// Its element id, whole (the ids of what it's in, then its own), as
    /// recorded while reviewing.
    pub element: Option<String>,
}

impl Control {
    /// What of it shows.
    pub fn shown(&self) -> Rect {
        self.rect.intersect(self.clip)
    }

    fn said(&self) -> String {
        if self.name.is_empty() { format!("{} (no name)", self.role) } else { format!("{} \"{}\"", self.role, self.name) }
    }
}

/// Text a clip cut: where it was laid out, the clip, and its start.
#[derive(Debug, Clone)]
pub struct CutText {
    pub rect: Rect,
    pub clip: Rect,
    pub label: String,
    /// A name its widget cut short with "…" where it must show whole (a tab's, a
    /// sidebar's section's): a fault wherever it is, in a scroll view too, where text a
    /// clip cuts is taken for scrolled out of sight. (A sidebar's were never found so.)
    pub named: bool,
}

#[derive(Debug, Clone)]
pub struct FieldCut {
    pub name: String,
    pub rect: Rect,
    pub value_width: f32,
}

/// What looks wrong in a frame (its `parts`), drawn at `ppp` device
/// pixels a point in a window `width` × `height` (logical), errors
/// first.
pub fn review(parts: &Parts, width: f32, height: f32, ppp: f32) -> Vec<Finding> {
    let screen = Rect::from_min_size(Pos2::ZERO, width, height);
    let mut out = Vec::new();
    blurry_icons(parts, ppp, &mut out);
    line_weights(parts, ppp, &mut out);
    blurry_outlines(parts, ppp, &mut out);
    seams(parts, ppp, &mut out);
    off_pixels(parts, screen, ppp, &mut out);
    near_heights(parts, screen, &mut out);
    near_level(parts, ppp, &mut out);
    near_edges(parts, ppp, &mut out);
    off_centre(parts, &mut out);
    cramped(parts, ppp, &mut out);
    uneven_rows(parts, ppp, &mut out);
    controls(parts, screen, &mut out);
    texts_over(parts, screen, &mut out);
    texts_over_controls(parts, &mut out);
    overflow(parts, ppp, &mut out);
    // The track has its own role. Its arrows are buttons, including
    // the two at the ends of a scrolling menu.
    let (_, arrows) = crate::words::tr_together(["Scroll Up", "Scroll Down", "Scroll Left", "Scroll Right"]);
    let bars: Vec<_> = parts.controls.iter().filter(|c| c.role == "ScrollBar" || (c.role == "Button" && arrows.contains(&c.name.as_str()))).map(Control::shown).collect();
    crowded(parts, screen, ppp, &bars, &mut out);
    window_edges(parts, screen, &mut out);
    crowded_lines(parts, ppp, &mut out);
    control_edges(parts, ppp, &mut out);
    uneven_gaps(parts, ppp, &mut out);
    after_commit(parts, &bars, &mut out);
    same_ids(parts, &mut out);
    label_columns(parts, &mut out);
    out.sort_by_key(|f| f.level);
    out
}

/// Fields under each other, their labels lined up on the left, the
/// fields not: one label wider than the column the form gave them pushed
/// its field over, as a translation does ("Domaines de recherche :" put
/// French's Search domains field 28 points right of DNS servers'). A
/// few points off is `control-edges`'; this is a column's worth.
fn label_columns(p: &Parts, out: &mut Vec<Finding>) {
    // (A control's own words, a filter menu's "Kind: All Kinds", aren't
    // the label of the one beside it: a row of such menus wrapped in
    // two isn't a form, 2026-11-19.)
    let inside = |t: &Text| p.controls.iter().any(|o| o.rect.expand(0.5).contains_rect(t.rect));
    let fields: Vec<(&Control, &Text)> = showing(p)
        .filter(|c| matches!(c.role.as_str(), "TextInput" | "PasswordInput" | "ComboBox" | "SpinButton"))
        .filter_map(|c| {
            // Its label: words on its row, ending before it starts.
            let label = p
                .texts
                .iter()
                .filter(|t| t.rect.max.x <= c.rect.min.x + SAME && c.rect.min.x - t.rect.max.x <= 80.0 && t.middle >= c.rect.min.y && t.middle <= c.rect.max.y && !inside(t))
                .max_by(|a, b| a.rect.max.x.total_cmp(&b.rect.max.x))?;
            Some((c, label))
        })
        .collect();
    for (a, la) in &fields {
        for (b, lb) in &fields {
            let below = b.rect.min.y - a.rect.max.y;
            let d = (b.rect.min.x - a.rect.min.x).abs();
            if (-2.0..=48.0).contains(&below)
                && (la.left - lb.left).abs() <= SAME
                && d > NEAR_EDGE
                && d <= 160.0
                && grid_of(p, &a.rect) == grid_of(p, &b.rect)
                && section_of(p, &a.rect) == section_of(p, &b.rect)
            {
                let text = format!(
                    "“{}” and “{}” under it start their fields {d:.0} pt apart (x {:.0} and {:.0}): give them one column, from the wider label (`form::divider_for`)",
                    la.label, lb.label, a.rect.min.x, b.rect.min.x
                );
                push(out, finding(Level::Error, "label-column", text, a.rect.union(b.rect)));
            }
        }
    }
}

/// Two controls with one element id share their state (a press, the
/// keyboard's focus), so a click on either is lost: a kit Button's id is
/// its label unless given one, and two Remove buttons in one window, in
/// nothing with an id of its own, collided (Preferences ▸ Security's,
/// 2026-11-08).
fn same_ids(p: &Parts, out: &mut Vec<Finding>) {
    let mut seen: Vec<(&str, &Control)> = Vec::new();
    for c in showing(p) {
        let Some(id) = c.element.as_deref() else { continue };
        match seen.iter().find(|(s, _)| *s == id) {
            Some((_, first)) => push(
                out,
                finding(Level::Error, "same-id", format!("{} and {} have one element id: clicks on them are lost (give each its own: `.id(…)`)", first.said(), c.said()), first.rect.union(c.rect)),
            ),
            None => seen.push((id, c)),
        }
    }
}

/// Nearer than this to the window's edge (and not on it, nor in a bar
/// along it), content looks crammed against it: the window's inset, less
/// a rounding's worth (a centred line of text sits a little in).
const EDGE_ROOM: f32 = crate::metrics::WINDOW_INSET - 4.0;
/// Closer than this (and not touching), two things look crammed
/// together: the closest the rhythm puts them (`metrics::TIGHT`).
const CROWDED: f32 = crate::metrics::TIGHT - SAME;
/// Two lines closer than this (and not touching): a box's edge almost on
/// its container's.
const LINE_ROOM: f32 = 4.0;

/// A scroll view's frame and bar round its viewport: a clip this much
/// bigger than a viewport is still the scroll view's.
const SCROLL_FRAME: f32 = 16.0;

/// Whether what `clip` cuts is scrolled out of sight (it's a scroll
/// view's viewport, or in one, or the scroll view with its frame), not
/// cut off. (Not any clip with a scroll view somewhere in it: a pane's
/// let a scroll view's content run past it, over the buttons below,
/// unseen: Touchpad ▸ Mouse.) In one is also a row's cell the viewport's
/// top or bottom edge cuts: a scroll view paints a band round what
/// shows, so a cell's clip is its own, not the viewport's (Activity's
/// marks under Who, in a row half scrolled out, 2026-12-08). Such a
/// clip is within the viewport's width, shorter than it, and crosses
/// one of its edges, not both. And so is a cell of a row wholly past
/// the viewport's top or bottom, made in the band: its cell cut by the
/// viewport comes to nothing at that edge, the wrong way up (its top
/// below the viewport's bottom, or its bottom above its top; the row
/// under the last one showing, in a horizontal half, 2026-12-08).
fn scrolled(p: &Parts, clip: Rect) -> bool {
    p.scrolls.iter().any(|s| {
        let across = clip.min.x >= s.min.x - 1.0 && clip.max.x <= s.max.x + 1.0;
        let cell = across && clip.height() < s.height() && clip.min.y < s.max.y && clip.max.y > s.min.y;
        let one_edge = clip.min.y >= s.min.y - 1.0 || clip.max.y <= s.max.y + 1.0;
        let past = across && clip.height() <= 0.0 && ((clip.max.y - s.max.y).abs() <= 1.0 || (clip.min.y - s.min.y).abs() <= 1.0);
        s.expand(1.0).contains_rect(clip) || (clip.expand(1.0).contains_rect(*s) && s.expand(SCROLL_FRAME).contains_rect(clip)) || (cell && one_edge) || past
    })
}

/// The controls that show (scrolled out of sight they're nowhere).
fn showing(p: &Parts) -> impl Iterator<Item = &Control> {
    p.controls.iter().filter(|c| c.clickable && c.role != "Window" && c.shown().is_positive())
}

// A shared edge can differ by one representable value when restored
// from separate origins and widths. Keep larger protrusions visible.
fn encloses(outer: Rect, inner: Rect) -> bool {
    outer.min.x.next_down() <= inner.min.x && outer.min.y.next_down() <= inner.min.y && outer.max.x.next_up() >= inner.max.x && outer.max.y.next_up() >= inner.max.y
}

/// Controls laid out to nothing, cut off by what they're in or by the
/// window's edge, or over each other.
fn controls(p: &Parts, screen: Rect, out: &mut Vec<Finding>) {
    for c in p.controls.iter().filter(|c| c.clickable && c.role != "Window") {
        if c.rect.width() < 1.0 || c.rect.height() < 1.0 {
            push(out, finding(Level::Error, "collapsed", format!("{} is laid out to {:.1}×{:.1}", c.said(), c.rect.width(), c.rect.height()), c.rect));
            continue;
        }
        if !c.shown().is_positive() || c.clip.expand(SAME).contains_rect(c.rect) || scrolled(p, c.clip) {
            continue;
        }
        let (kind, said) = if !screen.expand(SAME).contains_rect(c.rect) { ("outside", "runs past the window") } else { ("cut", "is cut off by what it's in") };
        push(out, finding(Level::Error, kind, format!("{} ({:.0}×{:.0}) {said}: give it room", c.said(), c.rect.width(), c.rect.height()), c.rect));
    }
    // A disabled button still paints over its neighbours. Ignore an icon
    // inside the button and anything clipped at the edge of a scroll view.
    for button in p.controls.iter().filter(|c| c.role == "Button" && c.clip.expand(SAME).contains_rect(c.rect)) {
        for icon in p.icons.iter().filter(|i| i.whole) {
            let over = button.rect.intersect(icon.rect);
            if over.width() > 1.0 && over.height() > 1.0 && !encloses(button.rect, icon.rect) && !encloses(icon.rect, button.rect) {
                push(out, finding(Level::Error, "overlap", format!("{} and an icon overlap by {:.1}×{:.1}", button.said(), over.width(), over.height()), over));
            }
        }
    }
    let shown: Vec<&Control> = showing(p).collect();
    for (i, a) in shown.iter().enumerate() {
        for b in &shown[i + 1..] {
            let (ra, rb) = (a.shown(), b.shown());
            let over = ra.intersect(rb);
            // (One inside the other is a control in a row, a cell in a
            // list: not over it.)
            if over.width() > 1.0 && over.height() > 1.0 && !encloses(ra, rb) && !encloses(rb, ra) {
                push(out, finding(Level::Error, "overlap", format!("{} and {} overlap by {:.1}×{:.1}", a.said(), b.said(), over.width(), over.height()), over));
            }
        }
    }
}

/// How far what's in the frame runs out of the box or pane it starts in,
/// at most (0: it all fits): what a window must grow by.
pub fn overflow_depth(p: &Parts, ppp: f32) -> f32 {
    overflows(p, ppp).into_iter().map(|(_, _, d)| d).fold(0.0, f32::max)
}

/// The empty space at the bottom of what holds a window's content: its
/// tab view's pane if it has one (the biggest), else the window
/// (`height` tall): what a window too tall for what it shows has to spare.
pub fn bottom_slack(p: &Parts, width: f32, height: f32) -> f32 {
    let mut items: Vec<Rect> = p.texts.iter().map(caps).collect();
    items.extend(p.controls.iter().filter(|c| c.role != "Window" && c.rect.width() >= 1.0 && !scrolled(p, c.clip)).map(|c| c.rect));
    // (A list filling the space is content too, and room kept for what
    // shows in another state: Preferences ▸ Rex's caution, kept by its
    // page hidden, which the review saw only while what was hidden was
    // drawn for it.)
    items.extend(p.scrolls.iter().copied());
    items.extend(p.kept.iter().copied());
    let _ = width;
    let pane = p.panes.iter().copied().max_by(|a, b| a.area().total_cmp(&b.area()));
    let (bottom, inside): (f32, Vec<&Rect>) = match pane {
        Some(b) => (b.max.y, items.iter().filter(|r| b.contains(r.min)).collect()),
        None => (height, items.iter().collect()),
    };
    bottom - inside.iter().map(|r| r.max.y).fold(0.0, f32::max)
}

/// Each thing that runs out of the bottom of the box or pane it is in:
/// what, the box, and by how much. It is in the innermost box it starts
/// in, of those inside the box its place in the window's tree puts it in
/// ([`held_in`]: a well in a tab's page, else the page's pane); or in that
/// box where it starts in none of them, laid out under it.
fn overflows(p: &Parts, ppp: f32) -> Vec<(String, Rect, f32)> {
    let mut items: Vec<(Rect, String, Option<Rect>)> = p.texts.iter().enumerate().map(|(i, t)| (caps(t), quote(t), held_in(p, &p.text_lineages, i))).collect();
    items.extend(
        p.controls
            .iter()
            .enumerate()
            .filter(|(_, c)| c.role != "Window" && c.rect.width() >= 1.0 && !scrolled(p, c.clip))
            .map(|(i, c)| (c.rect, c.said(), held_in(p, &p.control_lineages, i))),
    );
    let mut out = Vec::new();
    for (r, name, held) in items {
        // (By where it starts alone, a line laid out under its page, across
        // the panel's foot, was in no box and was never found: Armada's
        // Providers in the smallest tile, a sentence at y 210 to 225 where
        // the page ends at 206, 2026-12-09.)
        let inside = |b: &Rect| {
            held.is_none_or(|h| b.min.x >= h.min.x - SAME && b.min.y >= h.min.y - SAME && b.max.x <= h.max.x + SAME && b.max.y <= h.max.y + SAME)
        };
        // A sibling can start exactly at the bottom of a box, as Tracker's
        // scroll bar does below its preview. The tree still identifies a
        // real child laid out entirely below the box.
        let starts_in = p.containers.iter().filter(|b| b.contains(r.min) && r.min.y < b.max.y && inside(b)).min_by(|a, b| a.area().total_cmp(&b.area())).copied();
        let Some(b) = starts_in.or(held) else { continue };
        let d = r.max.y - b.max.y;
        // (A device pixel is layout's rounding at 1×.)
        if d > SAME.max(1.0 / ppp + 0.01) {
            out.push((name, b, d));
        }
    }
    out
}

/// The box item `i` (of `lineages`) is in by the window's tree: of the
/// boxes a frame draws over what it holds (`holders`), the one whose
/// holder holds the item most nearly, its own frame's left out (the box's
/// label and group are the frame's, not in the box); none where its place
/// isn't known or no such box holds it.
fn held_in(p: &Parts, lineages: &[(usize, Vec<u64>)], i: usize) -> Option<Rect> {
    let (_, lineage) = lineages.iter().find(|(at, _)| *at == i)?;
    let (from, holding) = lineage.split_first()?;
    holding.iter().find_map(|e| {
        p.holders.iter().filter(|(_, holder, frame)| holder == e && frame != from).filter_map(|(b, _, _)| p.containers.get(*b)).min_by(|a, b| a.area().total_cmp(&b.area())).copied()
    })
}

/// What runs past the right edge of the box or pane it starts in (a
/// check box's long label into the box's frame).
fn overflows_right(p: &Parts, ppp: f32) -> Vec<(String, Rect, f32)> {
    let mut items: Vec<(Rect, String)> = p.texts.iter().map(|t| (caps(t), quote(t))).collect();
    items.extend(p.controls.iter().filter(|c| c.role != "Window" && c.rect.width() >= 1.0 && !scrolled(p, c.clip)).map(|c| (c.rect, c.said())));
    let mut out = Vec::new();
    for (r, name) in items {
        let Some(b) = p.containers.iter().filter(|b| b.contains(r.min)).min_by(|a, b| a.area().total_cmp(&b.area())) else { continue };
        let d = r.max.x - b.max.x;
        if d > SAME.max(1.0 / ppp + 0.01) {
            out.push((name, *b, d));
        }
    }
    out
}

/// What runs past the left edge of the box or pane it ends in: a row laid
/// out from the right with more in it than the box is wide (Preferences ▸
/// Integrations ▸ Calendars' four buttons, the first across the box's
/// frame, which the checks that go by where a thing starts never saw:
/// it starts outside. 2026-11-18).
fn overflows_left(p: &Parts, ppp: f32) -> Vec<(String, Rect, f32)> {
    let mut items: Vec<(Rect, String)> = p.texts.iter().map(|t| (caps(t), quote(t))).collect();
    items.extend(p.controls.iter().filter(|c| c.role != "Window" && c.rect.width() >= 1.0 && !scrolled(p, c.clip)).map(|c| (c.rect, c.said())));
    let mut out = Vec::new();
    for (r, name) in items {
        // The innermost box its right end is in, level with its middle.
        let end = Pos2 { x: r.max.x - SAME, y: (r.min.y + r.max.y) / 2.0 };
        let Some(b) = p.containers.iter().filter(|b| b.contains(end)).min_by(|a, b| a.area().total_cmp(&b.area())) else { continue };
        let d = b.min.x - r.min.x;
        // (Within the box's height: not something across its top or bottom line.)
        if d > SAME.max(1.0 / ppp + 0.01) && r.min.y >= b.min.y && r.max.y <= b.max.y {
            out.push((name, *b, d));
        }
    }
    out
}

/// What runs out of the bottom of its box or pane (a tab's content under
/// the panel's Defaults row): the window or the box needs that much more.
fn overflow(p: &Parts, ppp: f32, out: &mut Vec<Finding>) {
    for (name, b, d) in overflows_left(p, ppp) {
        push(
            out,
            finding(Level::Error, "overflow", format!("{name} runs {d:.1} pt past the left of what it's in (x {:.0}): give the row fewer things, or make that (or the window) wider", b.min.x), b),
        );
    }
    for (name, b, d) in overflows(p, ppp) {
        push(out, finding(Level::Error, "overflow", format!("{name} runs {d:.1} pt past the bottom of what it's in (y {:.0}): make that (or the window) taller", b.max.y), b));
    }
    for (name, b, d) in overflows_right(p, ppp) {
        push(
            out,
            finding(
                Level::Error,
                "overflow",
                format!("{name} runs {d:.1} pt past the right of what it's in (x {:.0}), into its inset: make that (or the window) wider, or say it in fewer words", b.max.x),
                b,
            ),
        );
    }
}

/// Text cut off (by what it's in, or the window's edge), or over text.
fn texts_over(p: &Parts, screen: Rect, out: &mut Vec<Finding>) {
    for field in &p.field_cuts {
        let name = if field.name.is_empty() { "Text field" } else { &field.name };
        push(
            out,
            finding(
                Level::Error,
                "field-cut",
                format!("Field “{name}” needs {:.1} pt for its value, {:.1} pt available", field.value_width, field.rect.width()),
                field.rect,
            ),
        );
    }
    for t in &p.cut_texts {
        if !t.named && scrolled(p, t.clip) {
            continue;
        }
        let (kind, said) = if !screen.expand(SAME).contains_rect(t.rect) { ("text-outside", "runs past the window") } else { ("text-cut", "is cut off by what it's in") };
        push(
            out,
            finding(
                Level::Error,
                kind,
                format!(
                    "\"{}\" {said} (laid out {:.0} wide, {:.0} shows; its line {:.1}–{:.1} down, what it's in {:.1}–{:.1}): give it room, or cut it short with an ellipsis (`style::fit`)",
                    t.label,
                    t.rect.width(),
                    t.rect.intersect(t.clip).width(),
                    t.rect.min.y,
                    t.rect.max.y,
                    t.clip.min.y,
                    t.clip.max.y
                ),
                t.rect,
            ),
        );
    }
    for (i, a) in p.texts.iter().enumerate() {
        for b in &p.texts[i + 1..] {
            let over = a.rect.intersect(b.rect);
            // (Lines' boxes touch by their leading, and keys' symbols set
            // closer than their advance by a point or so; their ink
            // doesn't.)
            // (The same words a point or less off are a shadow: the
            // desktop's labels have one. A title's falls further, by its
            // size: Olo Setup's, 4 points under 46-point words.)
            let off = (a.size.min(b.size) * 0.1).max(1.5);
            let shadow = a.label == b.label && (a.rect.min.x - b.rect.min.x).abs() <= off && (a.rect.min.y - b.rect.min.y).abs() <= off;
            if over.width() > 2.0 && over.height() > a.size.min(b.size) * 0.4 && !shadow {
                push(out, finding(Level::Error, "text-over-text", format!("{} and {} overlap by {:.1}×{:.1}", quote(a), quote(b), over.width(), over.height()), over));
            }
        }
    }
}

/// Text that runs over a control it isn't in: a line laid out past the
/// room it was given (a title as long as its window, with buttons beside
/// it: DiskBackup's "Getting ready: counting what to back up" over its
/// Restore… button, Ben, 2026-11-09). Its box stays where the layout put
/// it, so only the text's own extent shows it. A control's own text
/// starts in it (a button's label, a field's text, a row's cells) and
/// isn't over it.
fn texts_over_controls(p: &Parts, out: &mut Vec<Finding>) {
    for t in &p.texts {
        let start = Pos2::new(t.left + 0.5, t.middle);
        for c in showing(p) {
            let shown = c.shown();
            if shown.expand(SAME).contains(start) || shown.expand(SAME).contains_rect(t.rect) {
                continue;
            }
            let over = t.rect.intersect(shown);
            // (A line's box reaches into what's under it by its leading;
            // its ink doesn't.)
            if over.width() > 2.0 && over.height() > t.size * 0.4 {
                push(
                    out,
                    finding(
                        Level::Error,
                        "text-over-control",
                        format!("{} runs over {} by {:.1}×{:.1}: give it room (wrap it, or cut it short: `StringView::cut`)", quote(t), c.said(), over.width(), over.height()),
                        over,
                    ),
                );
            }
        }
    }
}

/// The parts of a list or a strip the kit lays out together (rows under
/// their header, tabs side by side): spaced as the kit means them.
fn part_of_a_whole(c: &Control) -> bool {
    matches!(c.role.as_str(), "Row" | "ListItem" | "Cell" | "ColumnHeader" | "Tab" | "MenuItem" | "TreeItem")
}

/// What shows of text and controls, for spacing: (rect, name, is text,
/// baseline).
fn items(p: &Parts) -> Vec<(Rect, String, bool, f32)> {
    let mut out: Vec<(Rect, String, bool, f32)> = p.texts.iter().map(|t| (caps(t), quote(t), true, t.baseline)).collect();
    out.extend(showing(p).filter(|c| !part_of_a_whole(c)).map(|c| (c.shown(), c.said(), false, 0.0)));
    // Paragraphs (a note under a control) say themselves as labels only.
    out.extend(p.controls.iter().filter(|c| c.role == "Label" && c.shown().is_positive() && c.rect.height() > 20.0).map(|c| (c.shown(), c.said(), false, 0.0)));
    out
}

/// Two things (text, controls) side by side or one over the other with
/// next to no room between them (a point or two).
/// The tallest a link set on a line of text is (`LinkButton`: a label's
/// row): what a word apart from the line's words isn't crowded.
const LINE_LINK: f32 = crate::metrics::LABEL_ROW;

fn crowded(p: &Parts, screen: Rect, ppp: f32, bars: &[Rect], out: &mut Vec<Finding>) {
    let all = items(p);
    let touching = SAME.max(1.0 / ppp);
    // (What scrolls passes its own scroll bar: a list's row at the foot
    // of the list, its check box over the bar's left arrow as it scrolls,
    // isn't crowded with the bar. Something its scroller clips, beside a
    // bar's part outside the clip: OS Updates' list in a third of a
    // screen, 2026-11-19.)
    let scrolls_past = |r: &Rect, bar: &Rect| bars.contains(bar) && p.controls.iter().any(|c| c.shown() == *r && !c.clip.expand(SAME).contains_rect(*bar));
    // (A view across the window, a document's or a list's, sets its own
    // insets: under a menu bar it's flush, as BeOS has it.)
    let across = |r: &Rect| r.width() >= 0.8 * screen.width();
    for (i, (ra, na, ta, ba)) in all.iter().enumerate() {
        for (rb, nb, tb, bb) in &all[i + 1..] {
            if (!ta && across(ra)) || (!tb && across(rb)) {
                continue;
            }
            // (Two on one grid of its own are spaced by it: a tray's icons.)
            let grid = grid_of(p, ra);
            if ra.expand(SAME).contains_rect(*rb) || rb.expand(SAME).contains_rect(*ra) || grid != grid_of(p, rb) || grid.is_some() {
                continue;
            }
            // (A line of text set in pieces, a word apart, is one line; a
            // piece set a device pixel off its line is on it still: a
            // key's symbol stood on the capitals' line, `style::
            // key_combo`'s ⇧, which at 1.5× is 0.67 pt from the comma's
            // line two pieces on. Preferences ▸ Keyboard ▸ Shortcuts,
            // "⌃⌥⇧↑,   ⌃⌥⇧↓", 2026-11-20.)
            if *ta && *tb && (ba - bb).abs() <= touching + 0.01 {
                continue;
            }
            // (A link among words, a word apart, is a piece of their line
            // too: a control no taller than a line whose own words sit on
            // the line's baseline. Rex's Host window, "Your agents and
            // repositories: Set Up This Host’s Account…", where the gap a
            // push button needs read as a hole, Opus's look, 2026-11-24.)
            let on_line =
                |base: f32, control: &Rect| control.height() <= LINE_LINK + SAME && p.texts.iter().any(|t| control.expand(SAME).contains_rect(caps(t)) && (t.baseline - base).abs() <= touching + 0.01);
            if (*ta && !*tb && on_line(*ba, rb)) || (*tb && !*ta && on_line(*bb, ra)) {
                continue;
            }
            if scrolls_past(ra, rb) || scrolls_past(rb, ra) {
                continue;
            }
            // (A control's own text is as near its neighbour as the
            // control is: marks in rows one under the other touch, as
            // BeOS stacks them, and their labels are then a few points
            // from the next row.)
            let abuts = |text: &Rect, other: &Rect| {
                p.controls.iter().any(|c| {
                    let r = c.shown();
                    r != *text && r.expand(SAME).contains_rect(*text) && !r.expand(SAME).contains_rect(*other) && {
                        let gx = (other.min.x - r.max.x).max(r.min.x - other.max.x);
                        let gy = (other.min.y - r.max.y).max(r.min.y - other.max.y);
                        gx.max(gy) <= touching
                    }
                })
            };
            if (*ta && abuts(ra, rb)) || (*tb && abuts(rb, ra)) {
                continue;
            }
            let overlap_y = ra.max.y.min(rb.max.y) - ra.min.y.max(rb.min.y);
            let overlap_x = ra.max.x.min(rb.max.x) - ra.min.x.max(rb.min.x);
            let gap_x = (rb.min.x - ra.max.x).max(ra.min.x - rb.max.x);
            let gap_y = (rb.min.y - ra.max.y).max(ra.min.y - rb.max.y);
            // (A paragraph's box is snapped outward to device pixels,
            // what follows placed to the nearest: TIGHT between it and
            // the next paragraph or control can read a pixel less.
            // Spanish's two notes under Security ▸ Passwords, four lines
            // then two, were 6 laid out, 5 read; Agent Armada's note of
            // two lines under the Attach… it is about, in a pin's row, 6
            // laid out, 5.4 read at 1.5×, its ink 8.7 points under the
            // button, 2026-12-09.)
            let crowded = if na.starts_with("Label ") || nb.starts_with("Label ") { CROWDED - 1.0 / ppp } else { CROWDED };
            let side = overlap_y >= 0.5 * ra.height().min(rb.height()) && gap_x > touching && gap_x < crowded;
            let stacked = overlap_x >= 0.5 * ra.width().min(rb.width()) && gap_y > touching && gap_y < crowded;
            if (side && ruled(p, ra, rb, false, ppp)) || (stacked && ruled(p, ra, rb, true, ppp)) {
                continue;
            }
            if side || stacked {
                let gap = if side { gap_x } else { gap_y };
                push(out, finding(Level::Error, "crowded", format!("{na} and {nb} are {gap:.1} pt apart: give them room (`metrics::TIGHT` or `SPACING`)"), ra.union(*rb)));
            }
        }
    }
}

/// Whether a rule is drawn across the gap between `a` and `b` (one over
/// the other, `stacked`, or side by side): a line no more than 2 pt
/// thick, between them and as long as where they face each other. It
/// sets them apart, as a status bar's etched edge does the scroll bar's
/// arrow over it (Tracker's icon view, 5 pt apart, a rule between). A
/// control's own edge, inside it, isn't one: half a device pixel is all
/// a rule may reach into either.
fn ruled(p: &Parts, a: &Rect, b: &Rect, stacked: bool, ppp: f32) -> bool {
    let slack = 0.5 / ppp;
    // (Along the gap and across it, for either way round.)
    let span = |r: &Rect| if stacked { (r.min.y, r.max.y, r.min.x, r.max.x) } else { (r.min.x, r.max.x, r.min.y, r.max.y) };
    let (a, b) = (span(a), span(b));
    let (first, second) = if a.1 <= b.0 { (a, b) } else { (b, a) };
    let (from, to) = (first.2.max(second.2), first.3.min(second.3));
    p.fills.iter().any(|f| {
        let (r0, r1, s0, s1) = span(&f.rect);
        r1 - r0 <= 2.0 && r0 >= first.1 - slack && r1 <= second.0 + slack && s0 <= from + slack && s1 >= to - slack
    })
}

/// Text or a control almost against the window's edge (not in a bar
/// along it: a menu bar's, a toolbar's, a list's, which set their own).
fn window_edges(p: &Parts, screen: Rect, out: &mut Vec<Finding>) {
    // (Anything painted along an edge sets its own insets: a bar, a list,
    // a document's page. Not the window's own panel.)
    let bars: Vec<Rect> = p.covers.iter().copied().filter(|c| c.area() < 0.98 * screen.area()).collect();
    for (r, name, ..) in items(p) {
        for (side, d) in [("left", r.min.x - screen.min.x), ("right", screen.max.x - r.max.x), ("top", r.min.y - screen.min.y), ("bottom", screen.max.y - r.max.y)] {
            let on_edge = |b: &Rect| match side {
                "left" => b.min.x - screen.min.x <= SAME,
                "right" => screen.max.x - b.max.x <= SAME,
                "top" => b.min.y - screen.min.y <= SAME,
                _ => screen.max.y - b.max.y <= SAME,
            };
            // (A view across the window, a document's or a list's, sets
            // its own insets too.)
            // (So do a scroll view's bars, on the edge of a view along the
            // window's: a document's, as BeOS has it.)
            let in_scroll = p.scrolls.iter().any(|s| {
                s.expand(SAME).contains_rect(r)
                    && s.width() >= 0.8 * screen.width()
                    && (on_edge(s)
                        || match side {
                            "left" => s.min.x - screen.min.x < EDGE_ROOM,
                            "right" => screen.max.x - s.max.x < EDGE_ROOM,
                            "top" => s.min.y - screen.min.y < EDGE_ROOM,
                            _ => screen.max.y - s.max.y < EDGE_ROOM,
                        })
            });
            if bars.iter().any(|b| on_edge(b) && b.expand(SAME).contains_rect(r)) || grid_of(p, &r).is_some() || r.width() >= 0.8 * screen.width() || in_scroll {
                continue;
            }
            // (Less a hundredth of a point: the hair a shaped width adds to
            // text set at a whole point, right-aligned at the inset (Armada's
            // Status, "0 items" 11.9955 points from the edge, its page's
            // Refresh 12).)
            if d > SAME && d < EDGE_ROOM - 0.01 {
                push(out, finding(Level::Error, "window-edge", format!("{name} is {d:.1} pt from the window's {side} edge: inset it (`metrics::WINDOW_INSET`)"), r));
            }
        }
    }
}

/// A small button centred in a menu bar has three points above and
/// below it. Match the two frames so a panel beside the
/// button, even at the same height, still gets checked.
fn menu_button_lines(p: &Parts, edge: Rect, face: Rect) -> bool {
    let near = |a: f32, b: f32| (a - b).abs() <= SAME;
    p.grids.iter().any(|bar| {
        if bar.height() != crate::metrics::MENU_BAR_HEIGHT || !near(edge.left(), bar.left()) || !near(edge.right(), bar.right()) {
            return false;
        }
        let top = near(edge.top(), bar.top());
        if !top && !near(edge.bottom(), bar.bottom()) {
            return false;
        }
        if !p.controls.iter().any(|c| c.role == "MenuBarItem" && bar.contains_rect(c.rect)) {
            return false;
        }
        p.controls.iter().any(|c| {
            let r = c.rect;
            if c.role != "Button" || r.height() != crate::metrics::SMALL_BUTTON_HEIGHT || !bar.contains_rect(r) || !c.clip.contains_rect(r) || (r.center().y - bar.center().y).abs() >= SAME {
                return false;
            }
            // The inner bevel sits one line inside the frame. Its top
            // ends where the right bevel begins (style::bevel).
            let line = face.height();
            let matches = |b: Rect, right: f32| {
                let aligned = if top { near(face.top(), b.top()) } else { near(face.bottom(), b.bottom()) };
                aligned && near(face.left(), b.left()) && near(face.right(), right)
            };
            let inner = r.shrink(line);
            matches(r, r.right()) || matches(inner, inner.right()) || (top && matches(inner, inner.right() - line))
        })
    })
}

/// Two long lines side by side, a point or three apart: a box's edge
/// almost on its container's (a box run down onto the tab view's edge).
fn crowded_lines(p: &Parts, ppp: f32, out: &mut Vec<Finding>) {
    // (Long ones: a box's or a panel's. A scroll bar's lines are a point
    // apart, and a selection's or a default button's ring a few points
    // round something small: drawn so.)
    let lines: Vec<Rect> = p.fills.iter().map(|f| f.rect).filter(|r| r.width().min(r.height()) <= 1.01 && r.width().max(r.height()) >= 120.0).collect();
    let touching = 1.5f32.max(1.0 / ppp + 0.01);
    for (i, a) in lines.iter().enumerate() {
        for b in &lines[i + 1..] {
            let flat = a.width() > a.height() && b.width() > b.height();
            let upright = a.height() > a.width() && b.height() > b.width();
            let (overlap, end, start) = if flat {
                (a.max.x.min(b.max.x) - a.min.x.max(b.min.x), a.max.y.min(b.max.y), a.min.y.max(b.min.y))
            } else if upright {
                (a.max.y.min(b.max.y) - a.min.y.max(b.min.y), a.max.x.min(b.max.x), a.min.x.max(b.min.x))
            } else {
                continue;
            };
            // Count the pixels between snapped edges. At 1.25× a five-pixel
            // gap can subtract to slightly less than four points.
            let gap = if whole(end * ppp) && whole(start * ppp) { device_span(end, start, ppp) as f32 / ppp } else { start - end };
            let shorter = if flat { a.width().min(b.width()) } else { a.height().min(b.height()) };
            // (A scroll view's frame and its bars and rows inside it are
            // the kit's, drawn so.)
            let framing = |a: &Rect, b: &Rect| p.scrolls.iter().any(|s| s.expand(SAME).contains_rect(*a) && !s.contains_rect(*b) && s.expand(LINE_ROOM).intersects(*b));
            if framing(a, b) || framing(b, a) {
                continue;
            }
            // (A button's edge and its default ring round it, however wide
            // the button: the kit's, drawn so.)
            let ring = LINE_ROOM + 1.0;
            let ringed = p.controls.iter().any(|c| c.role == "Button" && c.rect.expand(ring).contains_rect(*a) && c.rect.expand(ring).contains_rect(*b));
            if ringed {
                continue;
            }
            // (A level bar's edges and the gloss along its fill, however
            // thin the bar, a password's strength under it: the kit's,
            // drawn so.)
            let barred = p.controls.iter().any(|c| c.role == "ProgressBar" && c.rect.expand(SAME).contains_rect(*a) && c.rect.expand(SAME).contains_rect(*b));
            if barred {
                continue;
            }
            if overlap >= 0.5 * shorter && gap > touching && gap < LINE_ROOM {
                if flat && (menu_button_lines(p, *a, *b) || menu_button_lines(p, *b, *a)) {
                    continue;
                }
                let text = format!(
                    "two lines {gap:.1} pt apart (at {:.0},{:.0} and {:.0},{:.0}): an edge almost on another's; give it room (`metrics::BOX_INSET`, `WINDOW_INSET`)",
                    a.min.x, a.min.y, b.min.x, b.min.y
                );
                push(out, finding(Level::Error, "crowded-lines", text, a.union(*b)));
            }
        }
    }
}

/// Smaller across and down than any control the kit draws (a check box,
/// a scroll bar's arrow): a point an app marks in what it draws for
/// agents to click (Disk Usage's 8-point squares at its slices'
/// middles), not a box anyone sees.
const POINT: f32 = 10.0;

fn a_point(c: &Control) -> bool {
    c.rect.width() < POINT && c.rect.height() < POINT
}

/// Controls down a column almost lined up, on the left or the right. Two
/// centred one over the other are lined up, by their centres, whatever
/// their edges.
fn control_edges(p: &Parts, ppp: f32, out: &mut Vec<Finding>) {
    // (A menu bar's titles are set by their lengths, as tabs are. A
    // point has no edges to line up: a slice's lined up with the box of
    // Disk Usage's middle by chance, 1.7 points off.)
    let shown: Vec<&Control> = showing(p).filter(|c| !part_of_a_whole(c) && c.role != "MenuBarItem" && !a_point(c)).collect();
    let right_room = SAME.max(1.0 / ppp + 0.01);
    // (A check box or radio button ends where its label does: its right
    // edge lines up with nothing.)
    let sized = |c: &Control| !matches!(c.role.as_str(), "CheckBox" | "RadioButton" | "DisclosureTriangle" | "Label" | "Link" | "Clickable");
    // (One under the other as a column has them: both in what a scroll
    // view shows or both outside it. Across its edge they are one under
    // the other only where the scroll left them: Armada's Agent Pins in a
    // vertical third, a box's triangle in its list 4 points off the
    // pop-up of the window's pages over the list.)
    let scroll_of = |r: &Rect| p.scrolls.iter().position(|s| s.expand(SAME).contains_rect(*r));
    // (And directly: with a control between them, each is judged by that
    // one. Activity Monitor in a vertical third: its filters, set in two
    // points to put their words over its list's, under its search field,
    // under the pop-up of its pages.)
    let between = |a: &Control, b: &Control| {
        let (ra, rb) = (a.shown(), b.shown());
        let (from, to) = (ra.min.x.max(rb.min.x), ra.max.x.min(rb.max.x));
        (-2.0..=48.0).contains(&(rb.min.y - ra.max.y))
            && shown.iter().any(|m| {
                let rm = m.shown();
                !std::ptr::eq(*m, a) && !std::ptr::eq(*m, b) && rm.min.y >= ra.max.y - SAME && rm.max.y <= rb.min.y + SAME && rm.max.x > from && rm.min.x < to
            })
    };
    let column = |a: &Control, b: &Control| scroll_of(&a.shown()) == scroll_of(&b.shown()) && !between(a, b);
    // (A link that ends where a control of the row beside it does is set
    // from the right: it starts where its words make it. Armada's “Show in
    // Activity” under an agent's row, its right edge the last button's,
    // began 4 points off the lock in the middle of that row.)
    let words_only = |c: &Control| p.texts.iter().any(|t| c.rect.contains(t.rect.center()) && (t.left - c.rect.min.x).abs() <= 1.0 && c.rect.max.x - t.rect.max.x <= NEAR_EDGE);
    let set_right = |link: &Control, row: &Rect| {
        let right = link.shown().max.x;
        words_only(link) && shown.iter().map(|c| c.shown()).any(|r| r.min.y < row.max.y && r.max.y > row.min.y && (r.max.x - right).abs() <= right_room)
    };
    for a in &shown {
        for b in shown.iter().filter(|b| column(a, b)) {
            let (ra, rb) = (a.shown(), b.shown());
            let below = rb.min.y - ra.max.y;
            if !(-2.0..=48.0).contains(&below) || grid_of(p, &ra) != grid_of(p, &rb) || section_of(p, &ra) != section_of(p, &rb) {
                continue;
            }
            // (Centred one over the other: Armada's flagship over a ship in
            // its column, 1.18 times its length, were "almost lined up" 2.7
            // points apart on the left wherever the ships were 44 points
            // long or less.)
            if (ra.center().x - rb.center().x).abs() <= SAME {
                continue;
            }
            let dl = (ra.min.x - rb.min.x).abs();
            let dr = (ra.max.x - rb.max.x).abs();
            if dl > SAME && dl <= NEAR_EDGE && dr > right_room && !set_right(a, &rb) && !set_right(b, &ra) {
                push(
                    out,
                    finding(
                        Level::Error,
                        "control-edges",
                        format!("{} (x {:.1}) and {} under it (x {:.1}) almost line up on the left: line them up", a.said(), ra.min.x, b.said(), rb.min.x),
                        ra.union(rb),
                    ),
                );
            } else if dr > right_room && dr <= NEAR_EDGE && dl > SAME && ra.width() >= 40.0 && rb.width() >= 40.0 && sized(a) && sized(b) {
                push(
                    out,
                    finding(
                        Level::Error,
                        "control-edges",
                        format!("{} (right {:.1}) and {} under it (right {:.1}) almost line up on the right: line them up", a.said(), ra.max.x, b.said(), rb.max.x),
                        ra.union(rb),
                    ),
                );
            }
        }
    }
}

/// The section `r` is in: the innermost band painted round it (a tray's
/// well, a workspace's row), or none. Things in different sections line
/// up only by chance.
fn section_of(p: &Parts, r: &Rect) -> Option<usize> {
    let c = r.center();
    p.covers.iter().enumerate().filter(|(_, b)| b.contains(c) && b.expand(SAME).contains_rect(*r)).min_by(|(_, a), (_, b)| a.area().total_cmp(&b.area())).map(|(i, _)| i)
}

/// The controls a row is made of ([`uneven_gaps`]).
const ROW_ROLES: [&str; 7] = ["Button", "CheckBox", "RadioButton", "ComboBox", "PopUpButton", "TextInput", "PasswordInput"];

/// A row of controls one height (buttons along the bottom) spaced
/// unevenly by a point or few.
fn uneven_gaps(p: &Parts, ppp: f32, out: &mut Vec<Finding>) {
    // Text fields and default buttons are spaced by their painted frames.
    // Group them by their control bounds so a ring stays in its button row.
    let seen = |c: &Control| {
        let r = c.shown();
        if !matches!(c.role.as_str(), "Button" | "TextInput" | "PasswordInput") {
            return r;
        }
        p.frames.iter().filter(|f| f.expand(SAME).contains_rect(r)).min_by(|a, b| a.area().total_cmp(&b.area())).map_or(r, |f| f.intersect(c.clip))
    };
    let rounding = 1.0 / ppp + 0.01;
    let mut rows: Vec<(Rect, Vec<Rect>)> = Vec::new();
    for c in showing(p).filter(|c| ROW_ROLES.contains(&c.role.as_str())) {
        let painted = seen(c);
        let bounds = if matches!(c.role.as_str(), "TextInput" | "PasswordInput") { painted } else { c.shown() };
        match rows.iter_mut().find(|(first, _)| (first.min.y - bounds.min.y).abs() <= SAME && (first.height() - bounds.height()).abs() <= SAME) {
            Some((_, row)) => row.push(painted),
            None => rows.push((bounds, vec![painted])),
        }
    }
    // (A dimmed control is not judged, but it stands in its row all the
    // same: the stretch across it is no gap between neighbours, and the
    // gaps either side of it are not set against each other. Armada's
    // Back, 30 points from its location field across a dimmed Forward,
    // read as uneven beside the 28 from the field to the page's pop-up.)
    let dimmed: Vec<Rect> = p.controls.iter().filter(|c| !c.clickable && ROW_ROLES.contains(&c.role.as_str()) && c.shown().is_positive()).map(|c| c.shown()).collect();
    let across = |a: &Rect, b: &Rect| dimmed.iter().any(|d| d.min.x >= a.max.x - SAME && d.max.x <= b.min.x + SAME && d.y_range().intersects(a.y_range()));
    for (_, mut row) in rows {
        row.sort_by(|a, b| a.min.x.total_cmp(&b.min.x));
        let gaps = row.chunk_by(|a, b| !across(a, b)).flat_map(|run| {
            let gaps: Vec<f32> = run.windows(2).map(|w| w[1].min.x - w[0].max.x).filter(|g| (0.0..=40.0).contains(g)).collect();
            gaps.windows(2).map(|w| (w[0], w[1])).collect::<Vec<_>>()
        });
        for (first, second) in gaps {
            let d = (first - second).abs();
            if d > rounding && d <= NEAR_EDGE {
                push(
                    out,
                    finding(
                        Level::Error,
                        "uneven-gaps",
                        format!("controls in a row at y {:.0} are {first:.1} and {second:.1} pt apart: space them evenly", row[0].min.y),
                        row[0].union(*row.last().unwrap()),
                    ),
                );
                break;
            }
        }
    }
}

/// What a commit row's buttons say: they act on what's above them.
const COMMITS: [&str; 5] = ["Apply", "Revert", "Save", "Save Changes", "Done"];

/// A commit row (Apply, Revert…) with something close under it. The row acts on what's above it and ends that group, so what
/// follows is a new section, `metrics::SECTION` under it; closer, the
/// row reads as the start of what follows (Preferences ▸ Power ▸ Graphics' Screen
/// Recordings box was 15 pt under its Apply, as close as the rows above
/// were to each other).
fn after_commit(p: &Parts, bars: &[Rect], out: &mut Vec<Finding>) {
    let all = items(p);
    let mut rows: Vec<f32> = Vec::new();
    // (Enabled or not: a dimmed Apply ends its group all the same. Push
    // buttons, a commit row's: a toolbar's Save is an icon, not one.)
    let push_button = |c: &Control| c.shown().width() >= crate::metrics::BUTTON_MIN_WIDTH - SAME;
    for c in p.controls.iter().filter(|c| c.role == "Button" && COMMITS.contains(&c.name.as_str()) && c.shown().is_positive() && push_button(c)) {
        let r = c.shown();
        // (One row once. A box it's in starts above it: only what starts
        // under it counts.)
        if rows.iter().any(|y| (y - r.max.y).abs() <= SAME) {
            continue;
        }
        rows.push(r.max.y);
        // (Only what's under it in its own column: the box it's in, the
        // innermost, is as wide as what it acts on, or where no box is
        // round it the tab view's pane it's in (a page's footer); a
        // column beside it, its rows and boxes, isn't what follows it.
        // With the pane not counted, a footer straight in its pane had no
        // column, and a row of the list beside the pane, where it fell
        // just under the footer's Save, followed it: Armada's Activity,
        // its agent tree beside it, in some tiles, B4. Armada's pages
        // are in no tab view now, so with no box round the row its
        // column is its side of a side pane's divider: in a horizontal
        // third the sidebar's third agent, 3 points under Activity's
        // Save, followed it.)
        let column = p.containers.iter().filter(|b| b.contains_rect(r)).min_by(|a, b| a.area().total_cmp(&b.area())).map(|b| b.x_range()).or_else(|| side_of(p, r));
        let in_column = |o: &Rect| column.is_none_or(|c| o.min.x < c.max && o.max.x > c.min);
        // (Not a scroll bar's own parts: the arrow at the foot of the
        // bar beside a form scrolled to its end is the scroller's, not
        // something that follows the form's Save.)
        let under = all.iter().filter(|(o, ..)| o.min.y > r.max.y && !bars.contains(o) && in_column(o)).map(|(o, name, ..)| (o.min.y - r.max.y, name.clone(), *o));
        let boxes = p.containers.iter().filter(|b| b.min.y > r.max.y && !p.panes.contains(b) && in_column(b)).map(|b| (b.min.y - r.max.y, "a box".to_owned(), *b));
        let Some((gap, name, at)) = under.chain(boxes).min_by(|a, b| a.0.total_cmp(&b.0)) else { continue };
        if gap < crate::metrics::SECTION - NEAR_EDGE {
            push(
                out,
                finding(Level::Error, "after-commit", format!("{} ends its group, but {name} is {gap:.0} pt under it: start what follows a section down (`metrics::SECTION`)", c.said()), r.union(at)),
            );
        }
    }
}

/// `r`'s side of the side panes' dividers that pass it, where one does:
/// from the divider on its left to the one on its right, or the
/// window's edge.
fn side_of(p: &Parts, r: Rect) -> Option<Rangef> {
    let passing = || p.side_dividers.iter().filter(|d| d.min.y <= r.min.y && d.max.y >= r.max.y);
    let left = passing().filter(|d| d.min.x <= r.min.x).map(|d| d.min.x).max_by(f32::total_cmp);
    let right = passing().filter(|d| d.min.x >= r.max.x).map(|d| d.min.x).min_by(f32::total_cmp);
    (left.is_some() || right.is_some()).then(|| Rangef { min: left.unwrap_or(f32::NEG_INFINITY), max: right.unwrap_or(f32::INFINITY) })
}

fn finding(level: Level, kind: &str, text: String, at: Rect) -> Finding {
    Finding { level, kind: kind.into(), text, x: at.min.x, y: at.min.y, width: at.width(), height: at.height() }
}

/// Keep the first [`MOST`] of each kind.
fn push(out: &mut Vec<Finding>, f: Finding) {
    if out.iter().filter(|o| o.kind == f.kind).count() < MOST && !out.iter().any(|o| o.kind == f.kind && o.text == f.text) {
        out.push(f);
    }
}

fn whole(v: f32) -> bool {
    (v - v.round()).abs() < 0.02
}

fn quote(t: &Text) -> String {
    format!("“{}”", t.label)
}

fn blurry_icons(p: &Parts, ppp: f32, out: &mut Vec<Finding>) {
    for icon in &p.icons {
        let r = icon.rect;
        let (x, y, w, h) = (r.min.x * ppp, r.min.y * ppp, r.width() * ppp, r.height() * ppp);
        if !(whole(x) && whole(y) && whole(w) && whole(h)) {
            let text = format!("an icon at {x:.2},{y:.2} ({w:.2}×{h:.2} device px) isn't on whole device pixels at {ppp}×: it blurs (style::snap it)");
            push(out, finding(Level::Error, "blurry-icon", text, r));
            continue;
        }
        // On whole pixels, but a pixel or two off the texture's own size
        // (its corners snapped one by one): resampled all the same. Further
        // off, it is a picture scaled on purpose.
        let Some([tw, th]) = icon.texture else { continue };
        let off = |a: f32, b: usize| (a.round() - b as f32).abs();
        let (dw, dh) = (off(w, tw), off(h, th));
        if icon.whole && dw.max(dh) > 0.0 && dw.max(dh) <= 2.0 {
            let text =
                format!("an icon drawn {w:.0}×{h:.0} device px from a {tw}×{th} texture at {ppp}×: resampled a pixel off its size, it blurs (draw it at its texture's size, as icons::paint does)");
            push(out, finding(Level::Error, "blurry-icon", text, r));
        }
    }
}

/// The device pixels a fill of `a..b` covers, each edge rounded to the
/// nearest.
fn device_span(a: f32, b: f32, ppp: f32) -> i32 {
    ((b * ppp).round() - (a * ppp).round()) as i32
}

fn line_weights(p: &Parts, ppp: f32, out: &mut Vec<Finding>) {
    // One-point lines (`style::hline`, `vline`, `frame_rect`), by how
    // many device pixels thick they come out.
    let mut by: std::collections::BTreeMap<i32, Vec<Rect>> = Default::default();
    for f in &p.fills {
        let r = f.rect;
        let (thin, long) = if (r.height() - 1.0).abs() < 0.01 && r.width() >= 3.0 {
            (device_span(r.min.y, r.max.y, ppp), true)
        } else if (r.width() - 1.0).abs() < 0.01 && r.height() >= 3.0 {
            (device_span(r.min.x, r.max.x, ppp), true)
        } else {
            (0, false)
        };
        if long {
            by.entry(thin).or_default().push(r);
        }
    }
    if by.len() > 1 {
        let total: usize = by.values().map(Vec::len).sum();
        let (_, fewest) = by.iter().min_by_key(|(_, v)| v.len()).expect("two weights");
        let weights: Vec<String> = by.iter().map(|(w, v)| format!("{} at {w} px", v.len())).collect();
        let text = format!("one-point lines come out at different weights at {ppp}× ({} of {total}): draw lines whole device pixels thick", weights.join(", "));
        push(out, finding(Level::Error, "line-weights", text, fewest[0]));
    }
}

fn blurry_outlines(p: &Parts, ppp: f32, out: &mut Vec<Finding>) {
    let blurry: Vec<&(f32, Rect)> = p.strokes.iter().filter(|(w, _)| !whole(w * ppp)).collect();
    if let Some((w, r)) = blurry.first() {
        let text = format!("{} outline(s) {w} pt wide are {:.2} device px at {ppp}×: they blur (make strokes whole device pixels)", blurry.len(), w * ppp);
        push(out, finding(Level::Error, "blurry-outline", text, *r));
    }
}

/// Fills laid out between device pixels: snapped (`style::snap`), one
/// comes out a pixel taller, shorter or further over than laid out, and
/// not snapped its edges blur: rows of one height end up of two, a bar a pixel off
/// the band beside it, and the text centred in it a pixel off its middle
/// (`style::text_origin` rounds on its own). Sizes on the 2-point grid
/// (`metrics`) are whole device pixels at 1×, 1.5× and 2×; what is
/// worked out (centred, divided) wants `style::snap`. At a scale the grid
/// can't land on (1.25×, 1.75×: two points are 2.5 and 3.5 pixels) the
/// edges are still crisp, each rounded, and spacing may differ by a
/// pixel; nothing to fix there.
fn off_pixels(p: &Parts, screen: Rect, ppp: f32, out: &mut Vec<Finding>) {
    if !whole(2.0 * ppp) {
        return;
    }
    for f in &p.fills {
        let r = f.rect;
        // A line's ends round with what they meet: only its sides count.
        let (wide, tall) = (r.width() > 1.01, r.height() > 1.01);
        let (rows, cols) = (wide || !tall, tall || !wide);
        let edges = [("top", r.min.y, rows, screen.min.y), ("bottom", r.max.y, rows, screen.max.y), ("left", r.min.x, cols, screen.min.x), ("right", r.max.x, cols, screen.max.x)];
        // At the window's own edge there is nothing past it to be off from.
        let off: Vec<String> =
            edges.iter().zip(f.cut).filter(|((_, v, judged, window), cut)| *judged && !cut && (v - window).abs() > 0.01 && !whole(v * ppp)).map(|((side, v, ..), _)| format!("{side} {v}")).collect();
        if !off.is_empty() {
            let text = format!(
                "a fill {:.1}×{:.1} has edges between device pixels at {ppp}× ({}): it comes out a pixel off what it lines up with (keep sizes on the 2-point grid, style::snap what is worked out)",
                r.width(),
                r.height(),
                off.join(", ")
            );
            push(out, finding(Level::Error, "off-pixel", text, r));
        }
    }
}

/// A line (a fill a point thick or less) and a fill beside it along its
/// length, less than a point apart but a whole device pixel or more
/// apart once drawn: what shows through looks like a crack.
fn seams(p: &Parts, ppp: f32, out: &mut Vec<Finding>) {
    let px = |v: f32| (v * ppp).round();
    for (i, l) in p.fills.iter().enumerate() {
        let l = l.rect;
        let horizontal = l.height() <= 1.01 && l.width() >= 3.0;
        let vertical = l.width() <= 1.01 && l.height() >= 3.0;
        if !horizontal && !vertical {
            continue;
        }
        for (j, f) in p.fills.iter().enumerate() {
            let f = f.rect;
            if i == j {
                continue;
            }
            // Along the line: shared for two device pixels or more.
            let (along, gaps) = if horizontal {
                (px(l.max.x.min(f.max.x)) - px(l.min.x.max(f.min.x)), [(f.min.y - l.max.y, px(f.min.y) - px(l.max.y)), (l.min.y - f.max.y, px(l.min.y) - px(f.max.y))])
            } else {
                (px(l.max.y.min(f.max.y)) - px(l.min.y.max(f.min.y)), [(f.min.x - l.max.x, px(f.min.x) - px(l.max.x)), (l.min.x - f.max.x, px(l.min.x) - px(f.max.x))])
            };
            if along < 2.0 {
                continue;
            }
            for (k, (gap, device)) in gaps.into_iter().enumerate() {
                // The crack's middle, in points: covered by something else?
                let mid_along = if horizontal { (l.min.x.max(f.min.x) + l.max.x.min(f.max.x)) / 2.0 } else { (l.min.y.max(f.min.y) + l.max.y.min(f.max.y)) / 2.0 };
                let (a, b) = if horizontal {
                    if k == 0 { (l.max.y, f.min.y) } else { (f.max.y, l.min.y) }
                } else if k == 0 {
                    (l.max.x, f.min.x)
                } else {
                    (f.max.x, l.min.x)
                };
                // The device pixel just past the line's edge, its centre.
                let first = if k == 0 { (px(a) + 0.5) / ppp } else { (px(b) - 0.5) / ppp };
                let probe = if horizontal { Pos2::new(mid_along, first) } else { Pos2::new(first, mid_along) };
                let covered = p.covers.iter().any(|c| *c != l && *c != f && c.contains(probe));
                // (One in what a scroll view shows, ending short of the view's
                // edge, the other outside the view: the one ends where the
                // scroll left it, never meant to touch the other (Armada's
                // Agent Pins in a quarter at 2×: a decision's box a device
                // pixel over the list's frame). One to the view's edge, its
                // background, is the view's own: a crack there is a seam.)
                let (before, after) = if k == 0 { (l, f) } else { (f, l) };
                let scrolled = p.scrolls.iter().any(|s| {
                    let inside = |r: &Rect| s.expand(SAME).contains_rect(*r);
                    let (start, end) = if horizontal { (s.min.y, s.max.y) } else { (s.min.x, s.max.x) };
                    (inside(&before) && !inside(&after) && (end - a).abs() > 0.01) || (inside(&after) && !inside(&before) && (b - start).abs() > 0.01)
                });
                if gap > 0.01 && gap < 1.0 && device >= 1.0 && !covered && !scrolled {
                    let at = |r: Rect| format!("{:.2},{:.2}–{:.2},{:.2}", r.min.x, r.min.y, r.max.x, r.max.y);
                    let text =
                        format!("a line ({}) and what it borders ({}) are {device:.0} device px apart at {ppp}× (meant to touch): inset from a rect on device pixels (style::inset)", at(l), at(f));
                    push(out, finding(Level::Error, "seam", text, l.union(f)));
                }
            }
        }
    }
}

/// Filled bands: wide, and a bar's height.
fn bands(p: &Parts, screen: Rect) -> Vec<Rect> {
    let wide = (screen.width() * 0.2).max(80.0);
    let mut out: Vec<Rect> = p.fills.iter().map(|f| f.rect).filter(|r| r.width() >= wide && (12.0..=48.0).contains(&r.height())).collect();
    out.dedup_by(|a, b| (a.min - b.min).length() < 0.01 && (a.max - b.max).length() < 0.01);
    out
}

fn near_heights(p: &Parts, screen: Rect, out: &mut Vec<Finding>) {
    let bands = bands(p, screen);
    for a in &bands {
        for b in &bands {
            let overlap_x = a.max.x.min(b.max.x) - a.min.x.max(b.min.x);
            let d = (a.height() - b.height()).abs();
            // One over the other (a line between them at most).
            if overlap_x >= 0.5 * a.width().min(b.width()) && (0.0..=1.01).contains(&(b.min.y - a.max.y)) && d > SAME && d <= NEAR_HEIGHT {
                let text = format!("a band {:.0} tall over one {:.0} tall (at y {:.0}): make them one height, or clearly different", a.height(), b.height(), b.min.y);
                push(out, finding(Level::Review, "near-height", text, a.union(*b)));
            }
            // Side by side: their tops or bottoms almost level.
            let overlap_y = a.max.y.min(b.max.y) - a.min.y.max(b.min.y);
            if overlap_y > 0.0 && (0.0..=1.01).contains(&(b.min.x - a.max.x)) {
                for (what, ea, eb) in [("tops", a.min.y, b.min.y), ("bottoms", a.max.y, b.max.y)] {
                    let d = (ea - eb).abs();
                    if d > SAME && d <= NEAR_HEIGHT {
                        let text = format!("bands side by side with {what} {d:.1} px apart (y {ea:.0} and {eb:.0}): line them up");
                        push(out, finding(Level::Review, "near-height", text, a.union(*b)));
                    }
                }
            }
        }
    }
}

/// Text and icons in neighbouring columns: almost level.
fn near_level(p: &Parts, ppp: f32, out: &mut Vec<Finding>) {
    // (rect, baseline, middle, name, is text, is a lone symbol)
    let mut items: Vec<(Rect, f32, f32, String, bool, bool)> = p.texts.iter().map(|t| (t.rect, t.baseline, t.middle, quote(t), true, lone_symbol(t))).collect();
    items.extend(p.icons.iter().map(|i| i.rect).map(|r| (r, r.center().y, r.center().y, "an icon".to_owned(), false, false)));
    let grid = |r: &Rect| grid_of(p, r);
    for (ra, la, ma, na, ta, sa) in &items {
        // Its nearest neighbour to the right, in the same row (and on
        // the same grid, in the same box: two boxes side by side each
        // lay their rows out themselves, a slider's label in one beside
        // a menu field in the other, so their rows are level only by
        // chance, as a BBox's children were laid out in it in BeOS;
        // the boxes' labels, outside them, are held level).
        let beside = items
            .iter()
            .filter(|(rb, ..)| {
                let gap = rb.min.x - ra.max.x;
                let overlap = ra.max.y.min(rb.max.y) - ra.min.y.max(rb.min.y);
                (0.0..=160.0).contains(&gap) && overlap >= 0.4 * ra.height().min(rb.height()) && grid(ra) == grid(rb) && box_of(p, ra) == box_of(p, rb)
            })
            .min_by(|a, b| a.0.min.x.total_cmp(&b.0.min.x));
        if let Some((rb, lb, mb, nb, tb, sb)) = beside {
            // Text against text by baseline; an icon by its middle against
            // the text's capitals' (as `style::label` centres them).
            let (a, b) = if *ta && *tb { (*la, *lb) } else { (*ma, *mb) };
            let d = (a - b).abs();
            let most = if *ta && *tb { 0.5 * ra.height().min(rb.height()) } else { NEAR_EDGE };
            // A symbol set by its ink (`style::key_combo`) may be off its
            // face's baseline by up to two device pixels (↵ stands that
            // far above its own, and is set down onto the capitals'), and
            // a small one beside it (⌃) a fraction of one off the letters'.
            let same = if *sa || *sb { SAME.max(2.0 / ppp + 0.01) } else { SAME };
            if d > same && d <= most {
                let text = format!("{na} and {nb} beside it are almost level, {:.0} px apart: line them up", d.max(1.0));
                push(out, finding(Level::Review, "near-level", text, ra.union(*rb)));
            }
        }
    }
}

/// A single symbol (⇧ ⌘ ←), not a letter or a word.
fn lone_symbol(t: &Text) -> bool {
    let mut chars = t.label.chars();
    matches!((chars.next(), chars.next()), (Some(c), None) if !c.is_ascii() && !c.is_alphanumeric())
}

/// Left edges down a column: almost lined up.
fn near_edges(p: &Parts, ppp: f32, out: &mut Vec<Finding>) {
    // Text set from its right starts on a device pixel, so its right
    // edge is up to one off another's.
    let right = SAME.max(1.0 / ppp + 0.01);
    // (A piece of a line set in pieces starts where the piece before it
    // on its line ends, so where it starts is that piece's length, and
    // lines up with nothing: Save All's report, “Trip notes.md · Not
    // saved” over “Draft.md · Not saved”, 2026-12-19.)
    let touching = SAME.max(1.0 / ppp);
    let continues = |t: &Text| p.texts.iter().any(|u| u.left < t.left && (u.rect.max.x - t.left).abs() <= right && (u.baseline - t.baseline).abs() <= touching);
    // (A label of a character or three is centred in a cell: a date, a key.)
    let mut items: Vec<(Rect, f32, String)> = p.texts.iter().filter(|t| t.label.chars().count() > 3 && !centred(p, t) && !continues(t)).map(|t| (t.rect, t.left, quote(t))).collect();
    items.extend(p.icons.iter().map(|i| i.rect).map(|r| (r, r.min.x, "an icon".to_owned())));
    // One of a column set from the right (a list's sizes: "1 file, 199
    // bytes" over "sealed"): another over or under it ends where it does
    // and starts elsewhere, so where it starts is its length's doing, and
    // lines up with nothing (Backup's "sealed" under Select None).
    let from_right =
        |r: &Rect, x: f32| items.iter().any(|(o, ox, _)| (o.max.x - r.max.x).abs() <= right && (ox - x).abs() > SAME && (-2.0..=48.0).contains(&(o.min.y - r.max.y).max(r.min.y - o.max.y)));
    for (ra, xa, na) in &items {
        for (rb, xb, nb) in &items {
            let below = rb.min.y - ra.max.y;
            let d = xb - xa;
            // Lined up on the right (a column of labels before their
            // fields, of sizes), or centred over each other (icons of two
            // sizes).
            let other_way = (ra.max.x - rb.max.x).abs() <= right || (ra.center().x - rb.center().x).abs() <= SAME;
            // (On another grid, it lines up with the window's only by
            // chance. In another box, it lines up with that box's label
            // and inset, not with what's outside, as a BBox's children
            // were laid out in the box in BeOS: a check box under a box
            // lines up with its frame by its mark, its label where the
            // mark puts it, a few points from the box's text.)
            if (-2.0..=48.0).contains(&below)
                && d > SAME
                && d <= NEAR_EDGE
                && !other_way
                && grid_of(p, ra) == grid_of(p, rb)
                && box_of(p, ra) == box_of(p, rb)
                && !from_right(ra, *xa)
                && !from_right(rb, *xb)
            {
                let text = format!("{na} (x {xa:.0}) and {nb} under it (x {xb:.0}) almost line up on the left: line them up");
                push(out, finding(Level::Review, "near-edge", text, ra.union(*rb)));
            }
        }
    }
}

/// The innermost box or pane (`Parts::containers`) `r` starts in, if any.
fn box_of(p: &Parts, r: &Rect) -> Option<usize> {
    let boxes = p.containers.iter().enumerate();
    boxes.filter(|(_, b)| b.contains(r.min)).min_by(|(_, a), (_, b)| a.area().total_cmp(&b.area())).map(|(i, _)| i)
}

/// The grid (`Parts::grids`) `r` is laid out on, if not the window's: the
/// innermost one marked around it (a card in a scrolled list).
fn grid_of(p: &Parts, r: &Rect) -> Option<usize> {
    let grids = p.grids.iter().enumerate();
    grids.filter(|(_, g)| g.contains(r.center())).min_by(|(_, a), (_, b)| a.area().total_cmp(&b.area())).map(|(i, _)| i)
}

/// The band (a fill or gradient no more than a few times as tall) `r`
/// sits in, if any.
fn band_of(p: &Parts, r: Rect) -> Option<Rect> {
    p.whole_covers.iter().chain(&p.bands).copied().filter(|f| f.height() > 2.0 && f.height() <= 3.2 * r.height() && f.expand(SAME).contains_rect(r)).min_by(|a, b| a.area().total_cmp(&b.area()))
}

/// What of `t` is seen to be centred: its capitals, across its width.
fn caps(t: &Text) -> Rect {
    let half = t.size * CAP_HEIGHT / 2.0;
    Rect::from_x_y_ranges(t.rect.x_range(), (t.middle - half)..=(t.middle + half))
}

/// Text centred across the fill it is on (a button's): its left edge is
/// wherever its length puts it.
fn centred(p: &Parts, t: &Text) -> bool {
    band_of(p, caps(t)).is_some_and(|b| (b.center().x - t.rect.center().x).abs() <= 1.0 && b.width() <= 240.0)
}

/// An alert's leading icon starts level with its title. The explanation
/// and buttons below the title add to the height of the whole alert.
fn alert_title_top(p: &Parts, band: Rect, icon: Rect) -> Option<f32> {
    let within = p.controls.iter().filter(|c| c.rect.is_positive() && encloses(band, c.rect) && encloses(c.clip, c.rect));
    if !within.clone().any(|c| c.role == "Alert" && encloses(c.rect, band)) {
        return None;
    }
    let labels = within.clone().filter(|c| c.role == "Label").map(|c| c.rect);
    let title = labels.clone().min_by(|a, b| a.top().total_cmp(&b.top()))?;
    if !(0.0..=icon.width()).contains(&(title.left() - icon.right())) || !title.y_range().intersects(icon.y_range()) {
        return None;
    }
    let detail = labels.filter(|r| r.top() >= title.bottom() && (r.left() - title.left()).abs() <= SAME).min_by(|a, b| a.top().total_cmp(&b.top()))?;
    within.filter(|c| c.role == "Button").any(|c| c.rect.top() >= detail.bottom() && c.rect.left() >= title.left() - SAME).then_some(title.top())
}

fn off_centre(p: &Parts, out: &mut Vec<Finding>) {
    let texts = p.texts.iter().map(|t| (caps(t), Some(t)));
    // An icon level with text beside it on its line (an emoji in a
    // message, a mark after a name) goes with that line: the line is
    // judged, and the icon against it (near-level), not the band.
    let in_line = |r: Rect| {
        p.texts.iter().any(|t| {
            let gap = (t.rect.left() - r.right()).max(r.left() - t.rect.right());
            (t.middle - r.center().y).abs() <= 1.0 && gap <= t.size * 1.5 && t.rect.y_range().intersects(r.y_range())
        })
    };
    let icons = p.icons.iter().filter(|i| i.whole && !in_line(i.rect)).map(|i| (i.rect, None));
    for (r, line) in texts.chain(icons) {
        let Some(mut band) = band_of(p, r) else { continue };
        // A short list's background can look like a single band. Only
        // replace a band covering the viewport, preserving a button's
        // own face. Measure the full row even when the view clips it.
        if line.is_none()
            && let Some(row) = p.controls.iter().find(|c| {
                c.role == "Row"
                    && c.rect.height() < band.height()
                    && c.shown().expand(SAME).contains_rect(r)
                    && p.scrolls.iter().any(|s| band.expand(SAME).contains_rect(*s) && s.expand(SAME).contains_rect(c.shown()))
            })
        {
            band = row.rect;
        }
        let middle = line.map_or_else(|| r.center().y, |t| t.middle);
        // Lines one over the other in one band (the two characters on a
        // key of a keyboard's picture) are centred in it together.
        let stacked = p.texts.iter().map(caps).filter(|t| (t.center().y - middle).abs() > SAME && t.x_range().intersects(r.x_range()) && band.contains_rect(*t));
        let all = stacked.fold(r, |all, t| all.union(t));
        let d = if all == r { middle } else { all.center().y } - band.center().y;
        if d.abs() > 1.0 {
            let text = if line.is_none()
                && all == r
                && let Some(top) = alert_title_top(p, band, r)
            {
                let by = r.top() - top;
                if by.abs() <= 1.0 {
                    continue;
                }
                let way = if by > 0.0 { "low" } else { "high" };
                format!("an alert icon sits {:.0} pt {way} beside its title. Align their top edges", by.abs())
            } else {
                let way = if d > 0.0 { "low" } else { "high" };
                let name = line.map_or_else(|| "an icon".to_owned(), quote);
                format!("{name} sits {:.0} px {way} in its {:.0}-px band: center it", d.abs(), band.height())
            };
            push(out, finding(Level::Review, "off-centre", text, band));
        }
    }
}

/// The least of a control's face (the band its words are on) that
/// shows over and under their capitals, in points: with less, a name
/// looks squeezed into its plate. A push button has 6.7 and a small one
/// 4; a pill's count has 4 and a count in a segmented control's disc 3.
const ROOM: f32 = 3.0;
/// And the least of it before their first letter and after their last:
/// a button has 12 and a small one 7, a tag 5, a segmented control's
/// plate 4 at its narrowest, a numeral in its disc 3.7.
const SIDE_ROOM: f32 = 3.5;

/// Words squeezed into the band they are on: less than [`ROOM`] of it
/// over their capitals or under them (Ben, 2026-11-22, of a segmented
/// control twenty points tall whose names had two points over and under
/// them in their plate, and which no rule here found: "this is way too
/// squashed. you should add lints to ensure this kind of stuff too
/// (spacing/padding/alignment/crowdedness/etc)"). The band is the fill
/// or gradient the words sit in, no more than a few times their
/// capitals' height (`band_of`: a button's face, a plate, a pill; not a
/// pane or a page). Text on a grid of its own is judged too: where it
/// stands against its neighbours is its grid's business, how much room
/// it has in its own band is not (a segmented control's names are on a
/// grid of their own, and were the case this was written for).
fn cramped(p: &Parts, ppp: f32, out: &mut Vec<Finding>) {
    for t in &p.texts {
        let capitals = caps(t);
        let Some(band) = band_of(p, capitals) else { continue };
        let (over, under) = (capitals.top() - band.top(), band.bottom() - capitals.bottom());
        let least = over.min(under);
        // (Half a device pixel is a rounding, not a squeeze.)
        if least + 0.5 / ppp < ROOM {
            let which = if over < under { "over" } else { "under" };
            let text = format!(
                "{} has {:.1} pt of its {:.0}-pt band {which} its capitals: give its words room ({ROOM:.0} pt at least, a taller control or smaller words)",
                quote(t),
                least.max(0.0),
                band.height()
            );
            push(out, finding(Level::Review, "cramped", text, band));
        }
        // Beside them too. (A ground just as wide as its words is a
        // mark on them, a selection or a match found, not a face they
        // were set on: that one is as wide as they are by its nature.
        // Words that run out of their band are another rule's.)
        let (before, after) = (t.rect.left() - band.left(), band.right() - t.rect.right());
        let side = before.min(after);
        if side >= 1.0 && side + 0.5 / ppp < SIDE_ROOM {
            let which = if before < after { "before" } else { "after" };
            let text = format!("{} has {side:.1} pt of its band {which} it: give its words room ({SIDE_ROOM:.1} pt at least either side)", quote(t));
            push(out, finding(Level::Review, "cramped", text, band));
        }
    }
}

/// Rows down a column (text starting at one x, in one size) spaced
/// unevenly, beyond what rounding to device pixels makes. Only where the
/// column has a rhythm (most of its gaps one step): a column of different
/// things (a box's title, a slider, a field, a paragraph) is spaced by
/// what each is, not by one step.
fn uneven_rows(p: &Parts, ppp: f32, out: &mut Vec<Finding>) {
    let mut texts: Vec<&Text> = p.texts.iter().collect();
    texts.sort_by(|a, b| a.left.total_cmp(&b.left).then(a.baseline.total_cmp(&b.baseline)));
    // A column on one grid: a list's heading is a row apart from its
    // first row only when the list is scrolled to a whole row.
    let same_column = |a: &Text, b: &Text| {
        (a.left - b.left).abs() <= SAME && a.size == b.size && grid_of(p, &a.rect) == grid_of(p, &b.rect) && p.scrolls.iter().all(|s| s.contains(a.rect.center()) == s.contains(b.rect.center()))
    };
    let mut columns: Vec<Vec<&Text>> = Vec::new();
    for t in texts {
        match columns.iter_mut().find(|c| same_column(c[0], t)) {
            Some(c) => c.push(t),
            None => columns.push(vec![t]),
        }
    }
    let rounding = 1.0 / ppp + 0.01;
    // A ruled heading starts a new section. Its height and the space
    // above it can both differ from the rows in the form. Allow for
    // StringView rounding its width up and snapping its text to pixels.
    let heading = |t: &Text| {
        p.separators.iter().any(|rule| {
            let gap = rule.left() - t.rect.right();
            (0.0..=crate::metrics::SPACING + 1.0 + rounding).contains(&gap) && rule.top() <= t.middle && t.middle <= rule.bottom()
        })
    };
    for c in &mut columns {
        c.sort_by(|a, b| a.baseline.total_cmp(&b.baseline));
    }
    for c in columns.iter().flat_map(|c| c.split(|t| heading(t))) {
        let gaps: Vec<f32> = c.windows(2).map(|w| w[1].baseline - w[0].baseline).collect();
        if gaps.len() < 3 {
            continue;
        }
        // The step: the gap most others are within rounding of (a median
        // would lean towards the long gaps between rows further apart).
        let near = |s: f32| gaps.iter().filter(|g| (*g - s).abs() <= rounding).count();
        let usual = gaps.iter().copied().max_by(|a, b| near(*a).cmp(&near(*b)).then(b.total_cmp(a))).unwrap_or(0.0);
        let even = near(usual);
        if even < 2 || even * 2 < gaps.len() {
            continue;
        }
        for (i, g) in gaps.iter().enumerate() {
            let d = (g - usual).abs();
            if d > rounding && d <= NEAR_HEIGHT {
                let text = format!("rows at x {:.0} are {usual:.0} px apart, but {} to {} is {g:.0}: space them evenly", c[0].left, quote(c[i]), quote(c[i + 1]));
                push(out, finding(Level::Review, "uneven-rows", text, c[i].rect.union(c[i + 1].rect)));
            }
        }
    }
}

#[cfg(test)]
mod tests;
