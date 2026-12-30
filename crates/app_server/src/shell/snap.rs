//! Drag-time placement guide and keyboard placement (Ben, 2026-12-10:
//! "please get rid of the auto-snap to hotspot stuff when dragging
//! windows. and, instead of showing hotspot regions all over the screen,
//! show a little box in the bottom right when dragging with a screen and
//! each region on it with a letter. the idea being you drag and press a
//! key to do that instead of hotspot snapping (and the thing in the
//! bottom right is just like a guide to remind you what key to press)").
//! History and design notes: docs/reports/window-snapping.md.
//!
//! While a resizable window is moved by its tab (by the pointer, or a
//! finger), the pointer chooses no place: no pads sit on the screen and
//! no edge, corner, or other window is hot. The window stays under the
//! pointer at its own size for the whole move, and let go it stays where
//! it was let go (or, for an auto-tiled tile, follows `auto_dropped` as
//! when the preference is off).
//!
//! A small non-interactive guide panel appears in the bottom right corner
//! of the tiling area of the display the pointer is on (clear of Deskbar
//! wherever Deskbar sits), moves to another display with the pointer, and
//! goes when the move ends. It shows a picture of the screen with the
//! nine places (`Q W E`, `A S D`, `Z X C`, key caps as keyboard hints
//! draw theirs) and, below it, up to `MAX_LINES` extra keys: `U` Unlock
//! (when dragging a locked auto-tiled window) and other windows on the
//! display to swap with (`J K L H U I O P …`, front window first, titles
//! ellipsized to fit). In Auto-Tiling mode the eight tile letters lock
//! the window into that slot and the guide shows the padlock header and
//! accent-blue slot picture. Pressing any listed letter places or swaps
//! the window immediately and ends the move; Escape puts everything back.
//!
//! Its shortcut (`Shortcut::ShowPlaces`, ⌃⌥⌘G in every profile; issue
//! #127) shows the same guide for the focused window, in the same corner
//! of that window's display, without moving the window or the pointer.
//! It does so even when Preferences has the guide off for moves. The
//! letters do what they do during a move. Escape, a click, the keyboard
//! going to anything else, another shortcut or the shortcut again put the
//! guide away and leave the window where it was; until then the guide
//! stays up, as a menu does. While it is up, a key that types but isn't
//! on the guide does nothing (`types`).
//!
//! With “Snap at screen edges” on (Preferences ▸ Windows ▸ Placement &
//! Dragging, `TilingSettings::edge_snap`, off unless turned on; issue
//! #231), the edges of the screen are places too, as on the other
//! desktops: the left and right edges give the halves (`A`, `D`), a
//! corner its quarter (`Q E Z C`), the top edge the whole screen (`S`).
//! The bottom edge's middle gives nothing. Only an edge that stops the
//! pointer counts; one shared with another display is a way across
//! (`Edges`). Nothing is drawn until the pointer reaches such an edge.
//! Then an outline of where the window will go shows under the dragged
//! window, which stays under the pointer at its own size, and the guide
//! draws that place's key pressed. Let go then, the window goes there as
//! its key would put it. Escape, and a finger called off, put everything
//! back, and a few points back from the edge the outline goes. A move
//! pressed at an edge (a zoomed window taken by its tab at the top) shows
//! nothing till the pointer has left the edges once, on whichever
//! display it is by then. A display plugged in, taken out, moved or
//! scaled, new margins or a new room beside Deskbar, or Auto-Tiling
//! switched while the window is in hand, and the edges and the outline
//! are worked out again, so the outline always shows where letting go
//! puts the window.
//!
//! Nothing runs unless the guide is up: it is built when a move begins
//! (or crosses to another display) or its shortcut is pressed, its pixmap
//! is cached per scale, theme, contents and the key drawn pressed,
//! pointer motion on the same display makes no pictures, and with no
//! guide up zero elements are placed. A display's open edges are worked
//! out as a move begins there, each motion then takes a few comparisons,
//! and only a change of zone draws anything: the outline is a few solid
//! rectangles, no picture. Each frame of a move compares what the edges
//! and the outline came from (`Laid`), and works them out again only
//! when it changed.

use std::{
    collections::{HashMap, HashSet},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use olo_protocol::{letters::Letters, shortcuts::Tile};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            ImportMem, Renderer,
            element::{
                Id, Kind,
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
                solid::SolidColorRenderElement,
            },
            utils::CommitCounter,
        },
    },
    output::Output,
    utils::{IsAlive as _, Logical, Physical, Point, Rectangle, Size, Transform},
};
use tiny_skia::Pixmap;

use super::{
    WindowElement,
    autotile::{BuiltAs, Node},
    tiling::{ArrangedPart, Placed, ZoomedAlong},
    wm::{PreZoom, ZoomedFrom},
};
use crate::{
    render::Exact,
    state::{AnvilState, Backend},
    theme,
};

type Rect = Rectangle<i32, Logical>;

/// Where a window that was `from` goes at size `own` so that `at` keeps
/// its share of the window's width and height: a window taken out of a
/// tile or a zoom comes back with the pointer where it was on it.
pub(super) fn keeping_share(from: Rect, own: Size<i32, Logical>, at: Point<f64, Logical>) -> Point<i32, Logical> {
    let share = |at: f64, start: i32, length: i32| ((at - f64::from(start)) / f64::from(length.max(1))).clamp(0.0, 1.0);
    let (across, down) = (share(at.x, from.loc.x, from.size.w), share(at.y, from.loc.y, from.size.h));
    ((at.x - across * f64::from(own.w)).round() as i32, (at.y - down * f64::from(own.h)).round() as i32).into()
}

/// A place a dragged window can be sent to by its key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// A half or a quarter of the display (in auto-tiling mode, locks the
    /// window into that slot while remaining unlocked windows tile around it).
    Tile(Tile),
    /// The whole of it (zoomed).
    Whole,
    /// Another window's (by its id): the two swap.
    Window(u64),
    /// In auto-tiling mode, unlock a currently locked window from `Tile` so it
    /// rejoins the auto-tiling layout.
    Unlock(Tile),
}

impl Place {
    /// What agents read of it.
    pub fn name(self) -> String {
        match self {
            Place::Tile(t) => format!("{t:?}"),
            Place::Whole => "Whole".into(),
            Place::Window(id) => format!("Window {id}"),
            Place::Unlock(_) => "Unlock".into(),
        }
    }
}

/// Maximum extra lines listed under the screen picture (Unlock + swap
/// windows). Six covers the right-hand home/top keys (`J K L H U I`, or
/// `U` Unlock plus `J K L H I` when locked) while keeping the guide
/// compact (~264–284 pt tall) on the smallest 1280 × 800 display.
pub const MAX_LINES: usize = 6;

// All logical dimensions stay on the 4-point grid where they affect
// cumulative edges, so panel size, screen size, padding, header, divider,
// and row pitch are exact integer device pixels at 1×, 1.25×, 1.5×,
// 1.75×, and 2×.
/// Margin in from the bottom right corner of the display's tiling area.
pub const GUIDE_MARGIN: i32 = 12;
/// Inner padding around the mini-screen and extra lines.
const PANEL_PAD: i32 = 12;
/// Sunken mini-screen well size (16:10 display proportion).
const SCREEN_W: i32 = 180;
const SCREEN_H: i32 = 112;
/// Total logical width of the guide panel (without its 1 pt drop shadow).
const PANEL_W: i32 = SCREEN_W + 2 * PANEL_PAD;
/// Auto-Tiling padlock header above the mini-screen (`14 + 6 = 20` pt).
const HEADER_H: i32 = 14;
const HEADER_GAP: i32 = 6;
/// Space between the mini-screen well and the first extra line (holds the
/// etched BeOS horizontal rule centered inside it).
const DIVIDER_BAND: i32 = 12;
/// Height of each extra line's key cap (matches `hints::BADGE_H`) and gap
/// between lines (`16 + 4 = 20` pt row pitch).
const ROW_H: i32 = 16;
const ROW_GAP: i32 = 4;
/// Logical size of a square key cap on the screen picture for IPC rects.
const CAP_SIZE: i32 = 16;
/// Drop shadow opacity (out of 255), 1 pt down and right of the panel.
const SHADOW: u8 = 76;
/// Font size (logical points) for the lock header and extra line labels.
const LABEL_FONT: f32 = 11.0;

/// The nine screen places in reading order, and the key of each by its
/// letter on a US keyboard: the 3 × 3 block at its left. They stay those
/// keys on every layout ([`cap`] is what is written on them).
const PLACES: [(Place, char); 9] = [
    (Place::Tile(Tile::TopLeft), 'q'),
    (Place::Tile(Tile::Top), 'w'),
    (Place::Tile(Tile::TopRight), 'e'),
    (Place::Tile(Tile::Left), 'a'),
    (Place::Whole, 's'),
    (Place::Tile(Tile::Right), 'd'),
    (Place::Tile(Tile::BottomLeft), 'z'),
    (Place::Tile(Tile::Bottom), 'x'),
    (Place::Tile(Tile::BottomRight), 'c'),
];

/// Swap letters for other windows on the display: right hand's home row
/// first (`'u'` is skipped when a locked window uses `'u'` for Unlock).
const WINDOWS: &str = "jklhuiopynmbgtrfv";

/// The letter a US keyboard has on `key`, as [`PLACES`] and [`WINDOWS`]
/// name it.
fn us_letter(key: u32) -> Option<char> {
    Letters::default().letter(key)
}

/// What the layout in use has on the key of `letter`, one of a US
/// keyboard's: on Dvorak the first of the nine places is ' and not Q.
fn cap(letter: char) -> char {
    let here = olo_protocol::letters::current();
    olo_protocol::letters::typing_keys().find(|key| us_letter(*key) == Some(letter)).and_then(|key| here.cap(key)).unwrap_or(letter)
}

/// One key entry shown on the drag guide.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuideEntry {
    pub place: Place,
    /// Its key's letter on a US keyboard.
    pub letter: char,
    /// Words shown beside the key cap for lines below the screen picture
    /// (`"Unlock"` or a window's title); `None` for the nine screen places.
    pub label: Option<String>,
    /// Global logical rectangle on the guide panel: the key cap's rectangle
    /// on the screen picture, or the row's rectangle below it.
    pub rect: Rect,
}

/// Laid-out drag guide for one display's tiling area (empty for a guide
/// that is hidden, `Snap::hidden`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GuideLayout {
    /// Global logical rectangle of the guide panel (without its drop shadow).
    pub rect: Rect,
    /// Global logical rectangle of the sunken mini-screen well.
    pub screen: Rect,
    /// True in Auto-Tiling mode (lock header + accent-blue slot picture).
    pub auto: bool,
    /// Physical panel dimensions (without shadow) at the display's scale.
    pub physical_size: (i32, i32),
    /// The nine screen places (`Q W E A S D Z X C`) followed by any extra
    /// lines under the screen picture (`Unlock` first when locked, then
    /// other windows front-to-back, capped at `MAX_LINES` and room in `area`).
    pub entries: Vec<GuideEntry>,
    /// The key drawn pressed: the place the edge under the pointer gives
    /// (`Snap::zone`).
    pub lit: Option<char>,
}

impl GuideLayout {
    /// The place on the key a US keyboard has `c` on, if listed on the
    /// guide.
    pub fn place_for(&self, c: char) -> Option<Place> {
        self.entries.iter().find(|e| e.letter == c).map(|e| e.place)
    }

    /// The extra lines shown below the mini-screen picture (Unlock and swap
    /// windows).
    pub fn lines(&self) -> &[GuideEntry] {
        &self.entries[PLACES.len()..]
    }

    /// Cache key for the rendered pixmap (excluding screen position, since
    /// the bitmap depends only on mode, lines, scale, and theme).
    fn cache_key(&self) -> GuideKey {
        let rows = self
            .lines()
            .iter()
            .map(|e| {
                let tag = match e.place {
                    Place::Unlock(_) => 2u8,
                    _ => 1u8,
                };
                (tag, e.letter, e.label.clone().unwrap_or_default())
            })
            .collect();
        (self.auto, self.lit, olo_protocol::letters::generation(), rows)
    }
}

/// Pure layout of the drag guide inside a display's tiling area `area`
/// (already clear of Deskbar on whichever side Deskbar sits).
///
/// Places the panel in the bottom right corner of `area`, inset by
/// `GUIDE_MARGIN` (clamped inside `area` on very small displays). Caps
/// the lines under the screen picture at `MAX_LINES` and at what fits
/// vertically inside `area`. `scale` computes the exact device-pixel panel
/// dimensions.
pub fn guide_layout(area: Rect, others: &[(u64, String)], auto: bool, unlock: Option<Tile>, scale: f64) -> GuideLayout {
    let header_total = if auto { HEADER_H + HEADER_GAP } else { 0 };
    let base_h = 2 * PANEL_PAD + header_total + SCREEN_H;

    // How many extra lines fit vertically in `area` without clipping.
    let room_for_lines = if area.size.h >= base_h + 2 * GUIDE_MARGIN {
        area.size.h - 2 * GUIDE_MARGIN - base_h
    } else {
        (area.size.h - base_h).max(0)
    };
    let pitch = ROW_H + ROW_GAP;
    let fit_lines = if room_for_lines >= DIVIDER_BAND + ROW_H { 1 + ((room_for_lines - DIVIDER_BAND - ROW_H) / pitch) as usize } else { 0 };
    let line_cap = MAX_LINES.min(fit_lines);

    // Collect extra lines (Unlock always first when locked, then front-to-back
    // swap windows skipping `'u'` if Unlock claimed it).
    let mut extras: Vec<(Place, char, String)> = Vec::with_capacity(line_cap);
    let mut has_unlock = false;
    if let Some(tile) = unlock
        && extras.len() < line_cap
    {
        extras.push((Place::Unlock(tile), 'u', "Unlock".to_owned()));
        has_unlock = true;
    }
    let mut letters = WINDOWS.chars().filter(|&c| !(has_unlock && c == 'u'));
    for (id, title) in others {
        if extras.len() >= line_cap {
            break;
        }
        let Some(letter) = letters.next() else { break };
        extras.push((Place::Window(*id), letter, title.clone()));
    }

    let lines_h = if extras.is_empty() { 0 } else { DIVIDER_BAND + extras.len() as i32 * pitch - ROW_GAP };
    let panel_w = PANEL_W;
    let panel_h = base_h + lines_h;

    let x = (area.loc.x + area.size.w - GUIDE_MARGIN - panel_w).max(area.loc.x);
    let y = (area.loc.y + area.size.h - GUIDE_MARGIN - panel_h).max(area.loc.y);
    let rect = Rect::new((x, y).into(), (panel_w, panel_h).into());
    let screen = Rect::new((x + PANEL_PAD, y + PANEL_PAD + header_total).into(), (SCREEN_W, SCREEN_H).into());

    // Nine screen places on the 3 × 3 grid inside the sunken mini-screen.
    let col_x = [screen.loc.x + 22, screen.loc.x + SCREEN_W / 2, screen.loc.x + SCREEN_W - 22];
    let row_y = [screen.loc.y + 20, screen.loc.y + SCREEN_H / 2, screen.loc.y + SCREEN_H - 20];
    let mut entries = Vec::with_capacity(PLACES.len() + extras.len());
    for (idx, &(place, letter)) in PLACES.iter().enumerate() {
        let cx = col_x[idx % 3];
        let cy = row_y[idx / 3];
        let cap_rect = Rect::new((cx - CAP_SIZE / 2, cy - CAP_SIZE / 2).into(), (CAP_SIZE, CAP_SIZE).into());
        entries.push(GuideEntry { place, letter, label: None, rect: cap_rect });
    }

    // Extra lines directly beneath the screen picture and divider band.
    let first_y = screen.loc.y + screen.size.h + DIVIDER_BAND;
    for (i, (place, letter, label)) in extras.into_iter().enumerate() {
        let ry = first_y + i as i32 * pitch;
        let row_rect = Rect::new((x + PANEL_PAD, ry).into(), (SCREEN_W, ROW_H).into());
        entries.push(GuideEntry { place, letter, label: Some(label), rect: row_rect });
    }

    let s = scale.max(0.5);
    let physical_size = ((panel_w as f64 * s).round() as i32, (panel_h as f64 * s).round() as i32);

    GuideLayout { rect, screen, auto, physical_size, entries, lit: None }
}

/// How near an edge of the display the pointer comes for that edge's
/// place (logical points): the edge's first point on the left and at the
/// top, its last on the right and at the bottom. The pointer stops on
/// that point at an edge it can't cross. A pointer that comes in whole
/// points stops at `w - 1` (Remote Desktop's, `remote_desktop.rs`), so
/// the far sides count `reach` in from the edge itself, and at least a
/// device pixel (`Edges::far`).
const EDGE_REACH: f64 = 1.0;
/// The same for a finger, which doesn't stop at the edge: a narrow band.
const TOUCH_REACH: f64 = 16.0;
/// How much farther from the edge the pointer or finger goes, once the
/// outline shows, before the outline goes again. It keeps the zone shown
/// and gives no other: a zone the pointer comes to within it shows only
/// at its edge.
const EDGE_LEAVE: f64 = 8.0;
/// How far along an edge a corner's quarter reaches from the corner (no
/// more than a quarter of the edge).
const CORNER: i32 = 96;

/// The sides of a display, as `Edges::open` keeps them.
const LEFT: usize = 0;
const RIGHT: usize = 1;
const TOP: usize = 2;
const BOTTOM: usize = 3;

/// A display's edges where the pointer stops: those it doesn't cross to
/// another display. Worked out once as a move begins on the display or
/// crosses to it, so a motion costs a few comparisons.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Edges {
    /// The display, global logical.
    display: Rect,
    /// Where its picture ends on the right and at the bottom, global
    /// logical: `display` is its size rounded up to whole points
    /// (Smithay's), this its exact size. At 2048 device pixels and 150 %
    /// the display is 1366 points wide, and its last pixel, where a Remote
    /// Desktop pointer stops, is at 1364.667: 1.333 points from the
    /// rounded side, and a device pixel (0.667) from this one.
    far: Point<f64, Logical>,
    /// A device pixel, in points.
    pixel: f64,
    /// Each side's open stretches, global logical: from the top down the
    /// left and right sides, from the left along the top and bottom.
    open: [Vec<(i32, i32)>; 4],
}

impl Edges {
    /// The edges of `display` that no display of `others` continues
    /// across. The pointer crosses an edge where the point just past it is
    /// on another display (`clamp_to_screens`). `exact` is the display's
    /// size before Smithay rounds it up, at `scale`.
    pub fn of(display: Rect, exact: Size<f64, Logical>, scale: f64, others: &[Rect]) -> Edges {
        let (x0, y0, x1, y1) = (display.loc.x, display.loc.y, display.loc.x + display.size.w, display.loc.y + display.size.h);
        let far = display.loc.to_f64() + Point::from((exact.w, exact.h));
        let pixel = if scale > 0.0 { 1.0 / scale } else { 1.0 };
        let mut open = [vec![(y0, y1)], vec![(y0, y1)], vec![(x0, x1)], vec![(x0, x1)]];
        for o in others {
            let (ox0, oy0, ox1, oy1) = (o.loc.x, o.loc.y, o.loc.x + o.size.w, o.loc.y + o.size.h);
            if ox0 < x0 && x0 <= ox1 {
                cut(&mut open[LEFT], (oy0, oy1));
            }
            if ox0 <= x1 && x1 < ox1 {
                cut(&mut open[RIGHT], (oy0, oy1));
            }
            if oy0 < y0 && y0 <= oy1 {
                cut(&mut open[TOP], (ox0, ox1));
            }
            if oy0 <= y1 && y1 < oy1 {
                cut(&mut open[BOTTOM], (ox0, ox1));
            }
        }
        Edges { display, far, pixel, open }
    }

    /// Whether `side` is open at `at` along it.
    fn opens(&self, side: usize, at: f64) -> bool {
        self.open[side].iter().any(|&(from, to)| at >= f64::from(from) && at < f64::from(to))
    }

    /// The place the edge `p` is within `reach` of gives: a half at the
    /// left or right, a quarter in a corner, the whole screen at the top,
    /// and nothing at the bottom but its corners. None away from the
    /// edges, at an edge shared with another display, or off the display.
    pub fn zone(&self, p: Point<f64, Logical>, reach: f64) -> Option<Place> {
        let d = self.display;
        if !d.to_f64().contains(p) {
            return None;
        }
        let (left, right) = (p.x - f64::from(d.loc.x), self.far.x - p.x);
        let (top, bottom) = (p.y - f64::from(d.loc.y), self.far.y - p.y);
        // (The far sides' last pixel is a device pixel in from them.)
        let far_reach = reach.max(self.pixel);
        let (across, down) = (f64::from(CORNER.min(d.size.w / 4)), f64::from(CORNER.min(d.size.h / 4)));
        let ends = |before: f64, after: f64, size: f64, first: Tile, last: Tile, middle: Option<Place>| {
            if before < size {
                Some(Place::Tile(first))
            } else if after <= size {
                Some(Place::Tile(last))
            } else {
                middle
            }
        };
        if left < reach && self.opens(LEFT, p.y) {
            ends(top, bottom, down, Tile::TopLeft, Tile::BottomLeft, Some(Place::Tile(Tile::Left)))
        } else if right <= far_reach && self.opens(RIGHT, p.y) {
            ends(top, bottom, down, Tile::TopRight, Tile::BottomRight, Some(Place::Tile(Tile::Right)))
        } else if top < reach && self.opens(TOP, p.x) {
            ends(left, right, across, Tile::TopLeft, Tile::TopRight, Some(Place::Whole))
        } else if bottom <= far_reach && self.opens(BOTTOM, p.x) {
            ends(left, right, across, Tile::BottomLeft, Tile::BottomRight, None)
        } else {
            None
        }
    }
}

/// `spans` less `(from, to)`.
fn cut(spans: &mut Vec<(i32, i32)>, (from, to): (i32, i32)) {
    *spans = spans.iter().flat_map(|&(a, b)| [(a, b.min(from)), (a.max(to), b)]).filter(|(a, b)| a < b).collect();
}

/// The key on the guide of `place`, one of the nine screen places.
fn letter_of(place: Place) -> Option<char> {
    PLACES.iter().find(|(p, _)| *p == place).map(|(_, c)| *c)
}

/// How a window is arranged: what Escape gives a moved one back, and
/// what a swap gives each of the two of the other's.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Arranged {
    frame: Rect,
    tile: Option<Tile>,
    /// The part its tile's edges were dragged to.
    part: Option<ArrangedPart>,
    /// Zoomed, and where it unzooms to (a tile's frame; none: its own).
    zoomed: bool,
    zoomed_from: Option<Rect>,
    along: Option<ZoomedAlong>,
    to_part: Option<f64>,
}

/// A window being moved, and the drag guide shown for it.
#[derive(Debug)]
pub struct Snap {
    pub window: WindowElement,
    output: Output,
    guide: GuideLayout,
    /// Eligible other windows on `output`, as they were when the guide was
    /// built (used if a swap letter is pressed).
    others: Vec<(u64, Arranged)>,
    /// Place chosen by a key press (`snap_key`), applied as the grab ends.
    picked: Option<Place>,
    /// Its own size, which it keeps for the whole move.
    own: Size<i32, Logical>,
    /// How it was as the move began, and its own frame then (what Restore
    /// took it to).
    before: Arranged,
    pre: Option<Rect>,
    /// The display's scale and theme generation the guide was last drawn for.
    shown_for: (f64, u64),
    /// True when `output` is in Auto-Tiling mode for the dragged window.
    auto: bool,
    /// Up by its shortcut (`snap_ask`), with no move: nothing holds the
    /// window, and only a letter on the guide changes where it is.
    by_keys: bool,
    /// “Show the placement guide when dragging a tab” (Preferences ▸
    /// Windows ▸ Dragging a Window) is off: the move does all it does with
    /// the guide on, the guide not laid out (`guide` and `others` empty)
    /// or shown, and its letters not taken, so nothing sets `picked`.
    hidden: bool,
    /// “Snap at screen edges” is on for this move: the open edges of
    /// `output` (worked out as the move begins there or crosses to it).
    edges: Option<Edges>,
    /// Moved by a finger, which has a band at an edge (`TOUCH_REACH`).
    finger: bool,
    /// The place the edge under the pointer gives, its outline shown; let
    /// go, the window goes there as that place's key would put it.
    zone: Option<Place>,
    /// Where `zone` puts the window, gaps and margins included.
    outline: Option<Rect>,
    /// The move was pressed at an edge, and the pointer hasn't left the
    /// edges since, on any display: no zone shows, so a window taken by
    /// its tab at the top of the screen doesn't fill it at once, nor one
    /// slid along the top from a corner or onto the next display.
    began_at_edge: bool,
    /// Where the pointer (or the finger) last was, global logical.
    at: Point<f64, Logical>,
    /// What the guide, `edges` and `outline` were worked out from
    /// (`snap_relay`).
    laid: Laid,
}

/// What a move's guide, open edges and outline are worked out from. If
/// any of it changes while the window is in hand, they are worked out
/// again (`snap_relay`).
#[derive(Debug, Clone, Default, PartialEq)]
struct Laid {
    /// Every display's frame, global logical: one plugged in, taken out,
    /// moved or turned.
    displays: Vec<Rect>,
    /// The scale of the display the move is on, and its size in device
    /// pixels as its mode and turn give it (`Edges::far`: at 150 %, 2048
    /// and 2049 pixels are both 1366 points across).
    scale: f64,
    mode: Option<Size<i32, Physical>>,
    /// The room for windows there (`tile_area`): the margins, Deskbar's
    /// room and a panel's.
    area: Option<Rect>,
    /// The gap between tiles.
    gap: i32,
    /// Whether that display auto-tiles the window (`snap_auto`).
    auto: Option<bool>,
    /// The least sizes the outline gives way to (`snap_frame`): the
    /// window's, and where Auto-Tiling places it, those of the windows in
    /// that display's tiles (`snap_mins`). Kept while an edge's zone
    /// shows, since nothing else shows them.
    mins: Vec<(WindowElement, Size<i32, Logical>)>,
    /// Those tiles, their locks and their layout (`auto_tiles_on`).
    tiles: Option<Tiles>,
}

/// A display's tiles in Auto-Tiling mode, and the slots locked in them.
type Tiles = (Option<Node>, Vec<(u64, Tile)>, BuiltAs);

/// A swapped-out window's brief 1-second fade glow so the person sees where
/// it moved.
const GLOW_FADE: std::time::Duration = std::time::Duration::from_secs(1);

/// How a move ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// Let go (or a key pressed).
    Dropped,
    /// Escape: as it was.
    Cancelled,
}

/// The guide as a display shows it: where (the display's device pixels),
/// its device-pixel size, and its buffer.
struct Shown {
    at: Point<i32, Physical>,
    size: (i32, i32),
    picture: MemoryRenderBuffer,
}

/// Per-output slot holding the single active guide panel (None at rest).
#[derive(Default)]
struct Slot {
    shown: olo_sync::Mutex<Option<Shown>>,
    /// When `snap_show` last wrote it (`SHOWN`).
    written: AtomicU64,
}

/// `output`'s size in device pixels, as its mode and turn give it.
fn mode_size(output: &Output) -> Option<Size<i32, Physical>> {
    output.current_mode().map(|m| output.current_transform().transform_size(m.size))
}

fn slot(output: &Output) -> &Slot {
    output.user_data().insert_if_missing_threadsafe(Slot::default);
    output.user_data().get::<Slot>().unwrap()
}

/// The outline of where the dragged window goes, as a display shows it:
/// a tinted fill, its border's four sides and a line of contrast just
/// inside them, solid rectangles drawn under the window
/// (`render::space_elements`).
struct Outline {
    /// The window it's drawn under, the nine rectangles (the display's
    /// device pixels: `OutlineRects`) and their colours (premultiplied:
    /// `OutlineColours`). None at rest.
    shown: Option<(u64, OutlineRects, OutlineColours)>,
    /// Kept for as long as the display is, so the frame that moves the
    /// outline or takes it away repaints where it was.
    ids: [Id; 9],
    commit: CommitCounter,
}

/// The fill, then the border's left, right, top and bottom sides, then
/// the contrast line's, in device pixels.
type OutlineRects = [Rectangle<i32, Physical>; 9];
/// The fill's colour, the border's and the contrast line's
/// (premultiplied).
type OutlineColours = [[f32; 4]; 3];

/// Per-output slot holding the outline (`Outline::shown` None at rest).
struct OutlineSlot {
    outline: olo_sync::Mutex<Outline>,
    /// When `snap_show` last wrote it (`SHOWN`).
    written: AtomicU64,
}

fn outline_slot(output: &Output) -> &OutlineSlot {
    output.user_data().insert_if_missing_threadsafe(|| OutlineSlot {
        outline: olo_sync::Mutex::new(Outline { shown: None, ids: std::array::from_fn(|_| Id::new()), commit: CommitCounter::default() }),
        written: AtomicU64::new(0),
    });
    output.user_data().get::<OutlineSlot>().unwrap()
}

/// How the fill and the border of the outline are tinted: the palette's
/// colour for where keys and the next window go (as auto-tiling's
/// preselection tints the half a new window takes), see-through over
/// what's under it. Premultiplied.
const OUTLINE_FILL: f32 = 0.18;
const OUTLINE_BORDER: f32 = 0.9;
/// The border's width, in points (whole device pixels at every scale).
const OUTLINE_WIDTH: f64 = 2.0;
/// The line just inside the border, in the ink that reads on the
/// border's colour (white on the light looks' blue, near black on the
/// dark looks'), so the outline stands out from a wallpaper of the same
/// blue (Be Blue's and Aqua's: 1.2 to 1.3 to 1 with the border alone, at
/// least 2.5 to 1 with the line). A point wide, at least a device pixel.
const OUTLINE_LINE: f32 = 0.6;
const OUTLINE_LINE_WIDTH: f64 = 1.0;

/// The outline's nine rectangles on a display whose top left is `origin`
/// at `scale`, for `frame` (global logical): its edges on the device
/// pixels the window's will be on (`deco::drawn_frame` for a window with
/// Olo's frame, whose border and content round apart).
fn outline_rects(frame: Rect, origin: Point<i32, Logical>, scale: f64, framed: bool) -> OutlineRects {
    let local = Rect::new(frame.loc - origin, frame.size);
    let (x0, y0, x1, y1) = if framed {
        super::deco::drawn_frame(local, scale)
    } else {
        let at = |v: i32| (f64::from(v) * scale).round() as i32;
        (at(local.loc.x), at(local.loc.y), at(local.loc.x + local.size.w), at(local.loc.y + local.size.h))
    };
    let room = ((x1 - x0) / 2).min((y1 - y0) / 2).max(0);
    let b = ((OUTLINE_WIDTH * scale).floor() as i32).max(1).min(room);
    let l = ((OUTLINE_LINE_WIDTH * scale).floor() as i32).max(1).min(room - b);
    let r = |x: i32, y: i32, w: i32, h: i32| Rectangle::new((x, y).into(), (w.max(0), h.max(0)).into());
    // The four sides of a ring `w` wide, `inset` in from the frame.
    let sides = |inset: i32, w: i32| {
        let (left, top, right, bottom) = (x0 + inset, y0 + inset, x1 - inset, y1 - inset);
        [r(left, top, w, bottom - top), r(right - w, top, w, bottom - top), r(left + w, top, right - left - 2 * w, w), r(left + w, bottom - w, right - left - 2 * w, w)]
    };
    let ([bl, br, bt, bb], [ll, lr, lt, lb]) = (sides(0, b), sides(b, l));
    let i = b + l;
    [r(x0 + i, y0 + i, x1 - x0 - 2 * i, y1 - y0 - 2 * i), bl, br, bt, bb, ll, lr, lt, lb]
}

/// The outline's colours in palette `p`: the fill's, the border's and
/// the contrast line's.
fn outline_colours(p: &olo_theme::Palette) -> OutlineColours {
    let tint = |c: olo_theme::Rgba, a: f32| [f32::from(c[0]) / 255.0 * a, f32::from(c[1]) / 255.0 * a, f32::from(c[2]) / 255.0 * a, a];
    let c = p.keyboard_navigation;
    [tint(c, OUTLINE_FILL), tint(c, OUTLINE_BORDER), tint(p.ink_on(c), OUTLINE_LINE)]
}

/// The outline on `output`, and the id of the window it goes under (None
/// with zero locking when no move is active, and when the pointer is at
/// no edge that gives a place).
pub fn outline(output: &Output) -> Option<(u64, Vec<SolidColorRenderElement>)> {
    if !ACTIVE.load(Ordering::Relaxed) {
        return None;
    }
    let slot = outline_slot(output);
    // (Written before the display was last taken out of the layout.)
    if slot.written.load(Ordering::Relaxed) != SHOWN.load(Ordering::Relaxed) {
        return None;
    }
    let outline = slot.outline.lock().unwrap();
    let (window, rects, [fill, border, line]) = outline.shown.as_ref()?;
    let colour = |i: usize| match i {
        0 => *fill,
        1..=4 => *border,
        _ => *line,
    };
    let elements: Vec<SolidColorRenderElement> = rects
        .iter()
        .zip(&outline.ids)
        .enumerate()
        .filter(|(_, (r, _))| !r.is_empty())
        .map(|(i, (r, id))| SolidColorRenderElement::new(id.clone(), *r, outline.commit, colour(i), Kind::Unspecified))
        .collect();
    ELEMENTS_PLACED.fetch_add(elements.len() as u64, Ordering::Relaxed);
    Some((*window, elements))
}

/// Fast atomic gate so `elements()` and `outline()` do zero locking when
/// no move is active.
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// Counts each time `snap_show` writes what the displays in the layout
/// show. A display taken out of the layout keeps what it showed, written
/// at an earlier count, and shows none of it once it's back: its slots
/// are written again with the rest at the next `snap_show`.
static SHOWN: AtomicU64 = AtomicU64::new(0);
/// Total guide pixmaps rasterized (for count-based verification).
static PICTURES_MADE: AtomicU64 = AtomicU64::new(0);
/// Total guide and outline render elements placed into frames (for
/// count-based verification).
static ELEMENTS_PLACED: AtomicU64 = AtomicU64::new(0);

/// Cache key for a rendered guide panel at the current scale and theme.
type GuideKey = (bool, Option<char>, u64, Vec<(u8, char, String)>);

/// Cached guide pictures for the current `(scale_millis, theme_generation)`.
#[derive(Default)]
struct Drawn {
    key: (i64, u64),
    guides: HashMap<GuideKey, (MemoryRenderBuffer, (i32, i32))>,
}

static DRAWN: olo_sync::Mutex<Option<Drawn>> = olo_sync::Mutex::new(None);

/// Current `(pictures_made, elements_placed)` counts.
pub fn counts() -> (u64, u64) {
    (PICTURES_MADE.load(Ordering::Relaxed), ELEMENTS_PLACED.load(Ordering::Relaxed))
}

/// Rasterize the drag guide panel at scale `s` (device pixels per logical
/// point). Every line, bevel, quadrant pane, key cap, padlock, and row sits
/// on whole device pixels so nothing is resampled.
pub fn guide_pixmap(p: &olo_theme::Palette, guide: &GuideLayout, s: f64) -> Option<Pixmap> {
    let u = (s.floor() as i32).max(1);
    let px = |l: f64| (l * s).round() as i32;
    let rect = |pm: &mut Pixmap, x: i32, y: i32, w: i32, h: i32, c: [u8; 4], a: u8| {
        let Some(r) = tiny_skia::Rect::from_xywh(x as f32, y as f32, w.max(0) as f32, h.max(0) as f32) else { return };
        let mut paint = tiny_skia::Paint::default();
        paint.set_color_rgba8(c[0], c[1], c[2], a);
        paint.anti_alias = false;
        paint.blend_mode = tiny_skia::BlendMode::Source;
        pm.fill_rect(r, &paint, tiny_skia::Transform::identity(), None);
    };
    let bevel = |pm: &mut Pixmap, x: i32, y: i32, w: i32, h: i32, tl: [u8; 4], br: [u8; 4], a: u8| {
        rect(pm, x, y, w, u, tl, a);
        rect(pm, x, y + u, u, h - u, tl, a);
        rect(pm, x + u, y + h - u, w - u, u, br, a);
        rect(pm, x + w - u, y + u, u, h - 2 * u, br, a);
    };

    let (w, h) = (px(guide.rect.size.w as f64), px(guide.rect.size.h as f64));
    let mut pm = Pixmap::new((w + u).max(1) as u32, (h + u).max(1) as u32)?;

    let dark = p.mode == olo_theme::ThemeMode::Dark;
    let panel = if dark { olo_theme::tint(p.panel_background, 0.9) } else { p.panel_background };
    let lit = if dark { olo_theme::mix(panel, [255, 255, 255, 255], 0.22) } else { olo_theme::mix(panel, p.shine, 0.85) };
    let shaded = if dark { olo_theme::mix(panel, [0, 0, 0, 255], 0.45) } else { p.shade(panel, 1.2) };
    let accent_ink = if dark { olo_theme::mix(p.control_highlight, [255, 255, 255, 255], 0.38) } else { p.control_highlight };

    // Drop shadow, crisp BeOS outer frame, lifted panel ground, and raised bevel.
    rect(&mut pm, u, u, w, h, [0, 0, 0, 255], SHADOW);
    rect(&mut pm, 0, 0, w, h, p.frame_focused[0], 255);
    rect(&mut pm, u, u, w - 2 * u, h - 2 * u, panel, 255);
    bevel(&mut pm, u, u, w - 2 * u, h - 2 * u, lit, shaded, 255);

    let pad = px(PANEL_PAD as f64);
    let header_total = if guide.auto { px((HEADER_H + HEADER_GAP) as f64) } else { 0 };

    // Auto-Tiling lock header: crisp pixel-snapped closed padlock + "Lock to Slot".
    if guide.auto {
        let hh = px(HEADER_H as f64);
        let lock_w = px(7.0).max(5 * u);
        let lock_h = px(9.0).max(5 * u);
        let ly = pad + (hh - lock_h) / 2;
        super::deco::draw_lock_glyph(&mut pm, pad, ly, lock_w, lock_h, u, accent_ink, panel);
        let font = LABEL_FONT * s as f32;
        let ty = crate::text::top_for_centre(pad as f32 + hh as f32 / 2.0, font, true);
        crate::text::draw(&mut pm, "Lock to Slot", (pad + lock_w + px(6.0)) as f32, ty, (font, s), true, p.panel_text);
    }

    // Sunken mini-screen well (matching Olo's BeOS wells in snap/osd).
    let (sx, sy, sw, sh) = (pad, pad + header_total, px(SCREEN_W as f64), px(SCREEN_H as f64));
    bevel(&mut pm, sx, sy, sw, sh, p.shade(panel, 1.147), lit, 255);
    bevel(&mut pm, sx + u, sy + u, sw - 2 * u, sh - 2 * u, p.shade(panel, 1.55), p.shade(panel, 1.06), 255);
    let (ix, iy, iw, ih) = (sx + 2 * u, sy + 2 * u, sw - 4 * u, sh - 4 * u);
    rect(&mut pm, ix, iy, iw, ih, p.document_background, 255);

    // Four screen quadrants inside the mini-screen: corner caps sit inside their
    // quadrants, side caps straddle two quadrants (halves), and S sits at the
    // four-way intersection (whole screen).
    let m = px(4.0);
    let g = px(4.0);
    let mid_x = ix + iw / 2;
    let mid_y = iy + ih / 2;
    let hg = g / 2;
    let (q_stroke, q_fill) = if guide.auto {
        let st = if dark { olo_theme::mix(p.control_highlight, [255, 255, 255, 255], 0.25) } else { p.control_highlight };
        (st, olo_theme::mix(p.document_background, st, if dark { 0.20 } else { 0.14 }))
    } else {
        let st = if dark { [104, 118, 136, 255] } else { [146, 158, 174, 255] };
        (st, olo_theme::mix(p.document_background, st, if dark { 0.16 } else { 0.11 }))
    };
    let quads = [
        (ix + m, iy + m, mid_x - hg, mid_y - hg),
        (mid_x + g - hg, iy + m, ix + iw - m, mid_y - hg),
        (ix + m, mid_y + g - hg, mid_x - hg, iy + ih - m),
        (mid_x + g - hg, mid_y + g - hg, ix + iw - m, iy + ih - m),
    ];
    for (x0, y0, x1, y1) in quads {
        let (qw, qh) = (x1 - x0, y1 - y0);
        if qw > 2 * u && qh > 2 * u {
            rect(&mut pm, x0, y0, qw, qh, q_stroke, 255);
            rect(&mut pm, x0 + u, y0 + u, qw - 2 * u, qh - 2 * u, q_fill, 255);
        }
    }

    // Nine key caps (Q W E, A S D, Z X C) drawn exactly as keyboard hints draw theirs.
    let col_cx = [ix + m + px(16.0), mid_x, ix + iw - m - px(16.0)];
    let row_cy = [iy + m + px(14.0), mid_y, iy + ih - m - px(14.0)];
    let paint = tiny_skia::PixmapPaint::default();
    let id_xf = tiny_skia::Transform::identity();
    for (idx, entry) in guide.entries.iter().take(PLACES.len()).enumerate() {
        let cap = crate::hints::key_cap(p, cap(entry.letter), s, guide.lit == Some(entry.letter));
        let (cw, ch) = (cap.width() as i32, cap.height() as i32);
        let cx = col_cx[idx % 3] - cw / 2;
        let cy = row_cy[idx / 3] - ch / 2;
        pm.draw_pixmap(cx, cy, cap.as_ref(), &paint, id_xf, None);
    }

    // Extra lines under the picture (Unlock and swap windows).
    let lines = guide.lines();
    if !lines.is_empty() {
        // Etched BeOS horizontal separator centered in the divider band.
        let band = px(DIVIDER_BAND as f64);
        let dy = sy + sh + (band - 2 * u) / 2;
        let div_dark = if dark { olo_theme::mix(panel, [0, 0, 0, 255], 0.45) } else { p.shade(panel, 1.25) };
        rect(&mut pm, pad, dy, sw, u, div_dark, 255);
        rect(&mut pm, pad, dy + u, sw, u, lit, 255);

        let caps: Vec<Pixmap> = lines.iter().map(|e| crate::hints::key_cap(p, cap(e.letter), s, false)).collect();
        let rh = px(ROW_H as f64);
        let pitch = px((ROW_H + ROW_GAP) as f64);
        let cap_col_w = caps.iter().map(|c| c.width() as i32).max().unwrap_or(rh).max(rh);
        let text_x = pad + cap_col_w + px(8.0);
        let font = LABEL_FONT * s as f32;
        let first_y = sy + sh + band;

        for (i, (entry, cap)) in lines.iter().zip(caps.iter()).enumerate() {
            let ry = first_y + i as i32 * pitch;
            let (cw, ch) = (cap.width() as i32, cap.height() as i32);
            pm.draw_pixmap(pad + (cap_col_w - cw) / 2, ry + (rh - ch) / 2, cap.as_ref(), &paint, id_xf, None);

            let right_edge = if matches!(entry.place, Place::Unlock(_)) {
                let lock_w = px(7.0).max(5 * u);
                let lock_h = px(9.0).max(5 * u);
                let lx = w - pad - lock_w;
                let ly = ry + (rh - lock_h) / 2;
                super::deco::draw_open_lock_glyph(&mut pm, lx, ly, lock_w, lock_h, u, accent_ink, panel);
                lx - px(6.0)
            } else {
                w - pad
            };
            let label = entry.label.as_deref().unwrap_or_default();
            let room = (right_edge - text_x).max(0) as f32;
            let shown_label = crate::text::ellipsize(label, font, false, room);
            let ty = crate::text::top_for_centre(ry as f32 + rh as f32 / 2.0, font, false);
            crate::text::draw(&mut pm, &shown_label, text_x as f32, ty, (font, s), false, p.panel_text);
        }
    }

    Some(pm)
}

/// Fetch or rasterize the cached render buffer for `guide` at `(scale, theme_gen)`.
fn cached_guide(palette: &olo_theme::Palette, guide: &GuideLayout, scale: f64, theme_gen: u64) -> Option<(MemoryRenderBuffer, (i32, i32))> {
    let key = ((scale * 1000.0).round() as i64, theme_gen);
    let guide_key = guide.cache_key();
    let mut drawn = DRAWN.lock().unwrap();
    let drawn = drawn.get_or_insert_with(Drawn::default);
    if drawn.key != key {
        *drawn = Drawn { key, ..Default::default() };
    }
    if let Some(hit) = drawn.guides.get(&guide_key) {
        return Some(hit.clone());
    }
    if drawn.guides.len() >= 16 {
        drawn.guides.clear();
    }
    let pm = guide_pixmap(palette, guide, scale)?;
    PICTURES_MADE.fetch_add(1, Ordering::Relaxed);
    let whole = (pm.width() as i32, pm.height() as i32);
    let buf = MemoryRenderBuffer::from_slice(pm.data(), Fourcc::Abgr8888, whole, 1, Transform::Normal, None);
    drawn.guides.insert(guide_key, (buf.clone(), whole));
    Some((buf, whole))
}

/// The drag guide on `output`, while a window is being moved there.
/// Returns empty with zero locking when no move is active.
pub fn elements<R>(renderer: &mut R, output: &Output) -> Vec<Exact<MemoryRenderBufferRenderElement<R>>>
where
    R: Renderer + ImportMem,
    R::TextureId: Send + Clone + 'static,
{
    if !ACTIVE.load(Ordering::Relaxed) {
        return Vec::new();
    }
    let slot = slot(output);
    // (Written before the display was last taken out of the layout.)
    if slot.written.load(Ordering::Relaxed) != SHOWN.load(Ordering::Relaxed) {
        return Vec::new();
    }
    let shown = slot.shown.lock().unwrap();
    let Some(guide) = shown.as_ref() else { return Vec::new() };
    let mut out = Vec::with_capacity(1);
    if let Some(el) = crate::render::picture(renderer, guide.at.to_f64(), &guide.picture, guide.size, None, Kind::Unspecified) {
        ELEMENTS_PLACED.fetch_add(1, Ordering::Relaxed);
        out.push(el);
    }
    out
}

/// Result of laying out the drag guide on an output: the guide itself,
/// eligible swap windows with their pre-drag arrangements, and whether the
/// output is in Auto-Tiling mode for the dragged window.
type BuiltGuide = (GuideLayout, Vec<(u64, Arranged)>, bool);

/// Why the guide's shortcut put no guide up for a window (`snap_ask`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoGuide {
    /// The screen is locked.
    Locked,
    /// The screen saver runs or the displays are asleep: the next key is
    /// the one that wakes the screen.
    Asleep,
    /// The window's program is going away, and the window with it.
    Gone,
    /// The window is picture in picture.
    PictureInPicture,
    /// The window is full screen.
    FullScreen,
    /// The window stays over another: a dialog, Quick Look, an alert.
    Child,
    /// The window can't be resized (an alert, a panel of one size).
    FixedSize,
    /// A press or a move is in hand (`press_held`), or a window is being
    /// moved and has its own guide.
    Held,
    /// The app switcher is up, and its keys are held.
    Switching,
    /// Preferences is recording a shortcut: the next keys are its.
    Recording,
    /// A shortcut of two keys has its first and waits for its second
    /// (`Keymap::group_waits`).
    Waiting,
    /// A layer keeps the keyboard while it shows (`keyboard_layer`).
    Overlay,
    /// A menu of the window's own has the keyboard and keeps it.
    OwnMenu,
    /// The window was brought forward and still lacks the keyboard.
    NoKeyboard,
    /// The window has no display the guide can be shown on (or no frame
    /// yet, or its display no room for a guide), or Olo Rescue shows its
    /// own workspace there.
    NoDisplay,
}

/// What a request for the guide is refused with when it names no window
/// and none has the keyboard.
pub const NO_WINDOW: &str = "No window has the keyboard. Name the window the guide is for.";

impl NoGuide {
    /// What a request for the guide is refused with, of window `id`: read
    /// by an agent, never shown to a person (English only, in no catalog).
    pub fn reason(self, id: u64) -> String {
        match self {
            NoGuide::Locked => "The screen is locked.".into(),
            NoGuide::Asleep => "The screen saver is on or the displays are asleep. Try again once the screen is awake.".into(),
            // (What a request for a window that has gone is answered.)
            NoGuide::Gone => "no such window".into(),
            NoGuide::PictureInPicture => format!("Window {id} is picture in picture, so the guide has no places for it."),
            NoGuide::FullScreen => format!("Window {id} is full screen. Take it out of full screen first."),
            NoGuide::Child => format!("Window {id} is a dialog, alert, or child window, so the guide has no places for it."),
            NoGuide::FixedSize => format!("Window {id} has a fixed size, so the guide has no places for it."),
            NoGuide::Held => "The pointer or a touch is held by a press or move. Try again once it is released.".into(),
            NoGuide::Switching => "The app switcher is open. Try again once it closes.".into(),
            NoGuide::Recording => "A shortcut is being recorded. Try again once recording finishes.".into(),
            NoGuide::Waiting => "A shortcut is waiting for its second key. Try again once the shortcut finishes.".into(),
            NoGuide::Overlay => "An overlay (such as the Palette) has the keyboard. Close it first.".into(),
            NoGuide::OwnMenu => format!("Window {id} has a menu open, and the menu has the keyboard. Close the menu first."),
            NoGuide::NoKeyboard => format!("Window {id} couldn't be given the keyboard, so the guide can't be shown."),
            NoGuide::NoDisplay => format!("Window {id} has no display where the guide can be shown."),
        }
    }
}

impl<B: Backend + 'static> AnvilState<B> {
    /// Whether the guide places `window`: a resizable window that isn't
    /// floating-only, full screen or picture-in-picture.
    fn placeable(window: &WindowElement) -> bool {
        Self::unplaceable(window).is_none()
    }

    /// Why the guide has no places for `window` (None: it places it).
    fn unplaceable(window: &WindowElement) -> Option<NoGuide> {
        if window.meta().pip.get() {
            Some(NoGuide::PictureInPicture)
        } else if window.meta().fullscreen.get() {
            Some(NoGuide::FullScreen)
        } else if Self::floats_always(window) {
            Some(NoGuide::Child)
        } else if !super::tiling::resizable(window) {
            Some(NoGuide::FixedSize)
        } else {
            None
        }
    }

    /// How `window` is arranged now (where it's going, if it's on its way).
    fn snap_arranged(&self, window: &WindowElement) -> Option<Arranged> {
        let goal = self.glide_goal(window);
        Some(Arranged {
            frame: goal.map_or_else(|| self.space.element_geometry(window), |(to, _)| Some(to))?,
            tile: Self::tiled(window),
            part: Self::arranged_part(window),
            zoomed: self.is_zoomed(window) || goal.is_some_and(|(_, zoom)| zoom),
            zoomed_from: window.user_data().get::<ZoomedFrom>().and_then(|z| *z.0.borrow()),
            along: Self::zoomed_along(window),
            to_part: Self::part_zoomed(window),
        })
    }

    /// `window` arranged as `a` says, gliding there.
    fn snap_arrange(&mut self, window: &WindowElement, a: &Arranged) {
        Self::restore_tile(window, a.tile, a.part);
        window.user_data().insert_if_missing(ZoomedFrom::default);
        *window.user_data().get::<ZoomedFrom>().unwrap().0.borrow_mut() = a.zoomed_from;
        self.snap_put(window, a.frame);
        if a.zoomed {
            self.glide_then_zoom(window);
        }
    }

    /// `window`'s own frame, which Restore takes it to, is `own` (none:
    /// where it is).
    fn set_own_frame(window: &WindowElement, own: Option<Rect>) {
        window.user_data().insert_if_missing(PreZoom::default);
        *window.user_data().get::<PreZoom>().unwrap().0.borrow_mut() = own;
    }

    /// Build the drag guide for `window` on `output`, returning the laid-out
    /// guide, the eligible swap windows with their pre-drag arrangements,
    /// and whether `output` is in Auto-Tiling mode for `window`.
    fn snap_guide(&self, window: &WindowElement, output: &Output, locked_tile: Option<Tile>) -> Option<BuiltGuide> {
        let area = self.tile_area(output)?;
        let auto = self.snap_auto(window, output)?;
        let tree = if auto { self.auto_tiles_on(output).0 } else { None };
        // Another window of the same app takes drops as tabs (`window_drop`),
        // not as a swap.
        let client = window.meta().owner.borrow().as_ref().map(|(_, c)| c.clone());
        let mut others: Vec<(u64, Arranged)> = Vec::new();
        let mut titles: Vec<(u64, String)> = Vec::new();
        for w in self.space.elements().rev() {
            if *w == *window
                || !w.alive()
                || w.meta().covered.get()
                || w.meta().fullscreen.get()
                || Self::floats_always(w)
                || (if auto { !tree.is_some_and(|t| t.contains(w.id())) } else { self.auto_tiled(w) })
                || !super::tiling::resizable(w)
                || (client.is_some() && w.meta().owner.borrow().as_ref().map(|(_, c)| c.clone()) == client)
            {
                continue;
            }
            let Some(a) = self.snap_arranged(w) else { continue };
            // A scrolling column can extend past its strip onto another
            // display without putting a single visible pixel there.
            let visible = w.kept_to().map_or(Some(a.frame), |clip| clip.intersection(a.frame));
            if !visible.is_some_and(|frame| frame.overlaps(area)) {
                continue;
            }
            let id = w.id();
            let raw = w.window_label();
            let title = if !raw.trim().is_empty() {
                raw
            } else {
                let app = w.app_id();
                if !app.trim().is_empty() { app } else { format!("Window {id}") }
            };
            others.push((id, a));
            titles.push((id, title));
        }
        let unlock = if auto { locked_tile } else { None };
        let scale = output.current_scale().fractional_scale();
        let guide = guide_layout(area, &titles, auto, unlock, scale);
        Some((guide, others, auto))
    }

    /// Whether `output` is in Auto-Tiling mode for `window`, or None when
    /// it has no area to place windows in (and so no guide).
    fn snap_auto(&self, window: &WindowElement, output: &Output) -> Option<bool> {
        self.snap_auto_in(window, output, self.tile_area(output))
    }

    /// `snap_auto`, with `output`'s room for windows read already.
    fn snap_auto_in(&self, window: &WindowElement, output: &Output, area: Option<Rect>) -> Option<bool> {
        area?;
        Some(self.auto_on(output, self.showing(output)) && !self.floats_on(window, output))
    }

    /// A move's guide for `window` on `output` (`snap_guide`). A hidden
    /// one is never shown or read, so nothing is laid out for it: only
    /// whether Auto-Tiling places the window (`Snap::hidden`).
    fn snap_parts(&self, window: &WindowElement, output: &Output, locked_tile: Option<Tile>, hidden: bool) -> Option<BuiltGuide> {
        if hidden {
            return Some((GuideLayout::default(), Vec::new(), self.snap_auto(window, output)?));
        }
        self.snap_guide(window, output, locked_tile)
    }

    /// Update each output's displayed guide panel and outline (or clear all
    /// outputs when no move is active).
    fn snap_show(&mut self) {
        let palette = theme::palette();
        let theme_gen = theme::generation();
        let mut any = false;
        // (What a display out of the layout shows stays at the count before.)
        let written = SHOWN.fetch_add(1, Ordering::Relaxed) + 1;
        for output in self.space.outputs() {
            let snap = self.snap.as_ref().filter(|s| s.output == *output);
            let geo = self.space.output_geometry(output);
            let scale = output.current_scale().fractional_scale();
            // (The outline: only a change of where or how it's drawn
            // repaints it.)
            {
                let slot = outline_slot(output);
                let mut outline = slot.outline.lock().unwrap();
                let now = snap.zip(geo).and_then(|(snap, geo)| Some((snap.window.id(), outline_rects(snap.outline?, geo.loc, scale, snap.window.decorated()), outline_colours(&palette))));
                if outline.shown != now {
                    outline.shown = now;
                    outline.commit.increment();
                }
                slot.written.store(written, Ordering::Relaxed);
                any |= outline.shown.is_some();
            }
            let slot = slot(output);
            slot.written.store(written, Ordering::Relaxed);
            let mut shown = slot.shown.lock().unwrap();
            *shown = None;
            let (Some(snap), Some(geo)) = (snap.filter(|s| !s.hidden), geo) else { continue };
            let Some((picture, whole)) = cached_guide(&palette, &snap.guide, scale, theme_gen) else { continue };
            let local = snap.guide.rect.loc - geo.loc;
            let at: Point<i32, Physical> = ((local.x as f64 * scale).round() as i32, (local.y as f64 * scale).round() as i32).into();
            *shown = Some(Shown { at, size: whole, picture });
            any = true;
        }
        ACTIVE.store(any, Ordering::Relaxed);
        if let Some(snap) = self.snap.as_mut() {
            snap.shown_for = (snap.output.current_scale().fractional_scale(), theme_gen);
        }
        self.backend_data.wake(None);
    }

    /// Focus can go to nothing without a focus_changed call. A display
    /// can also go away, or the window can move to another display, while
    /// the keyboard stays with it. A key or a request can arrive before
    /// the next frame, so all three check the same guide.
    ///
    /// A move's window put away while still in hand (minimized, or its
    /// workspace left) takes its guide with it at once (`park`, with
    /// `put_down`), nothing placed. One taken out of the space without
    /// `park` (its toplevel destroyed, or held back for its display or its
    /// parent) goes here: the grab sees it only at its next event
    /// (`grabs.rs`, `put_away`), and a letter pressed before then must not
    /// place either window.
    pub(crate) fn snap_check_window(&mut self) {
        let Some(snap) = self.snap.as_ref() else { return };
        if !snap.by_keys {
            if self.space.element_location(&snap.window).is_none() {
                let window = snap.window.clone();
                self.snap_discard(&window);
            }
            return;
        }
        if !snap.window.alive() || !self.has_keyboard(&snap.window) || self.window_output(&snap.window).as_ref() != Some(&snap.output) {
            self.snap_put_away();
        }
    }

    /// `window`'s move is over with its window put away (`put_down`): its
    /// guide goes, placing nothing and leaving its own frame as it is.
    pub(crate) fn snap_discard(&mut self, window: &WindowElement) {
        if self.snap.take_if(|s| s.window == *window && !s.by_keys).is_some() {
            self.snap_show();
        }
    }

    /// What a move shows and does, by how things are now: worked out again
    /// (`snap_relay`) if the displays, the room for windows, the mode or
    /// the tiles changed since (`Laid`), and whether they had. Asked before
    /// each frame, and by whatever comes before the next one and goes by
    /// them: displays that come or go (an agent would read an edge and an
    /// outline on a display that is out, and with none left no frame comes),
    /// a letter, and letting go.
    pub(crate) fn snap_catch_up(&mut self) -> bool {
        let changed = self.snap.as_ref().is_some_and(|s| !s.by_keys && !self.snap_laid_still(s));
        if changed {
            self.snap_relay();
        }
        changed
    }

    /// Before a frame: rebuild the guide if the display's scale or theme
    /// changed while it is up, and clear it if the window closed or nothing
    /// holds the move any longer (a guide its shortcut put up has no move).
    /// During a move, if the displays, the room for windows or the mode
    /// changed (`Laid`), the edges and the outline are worked out again
    /// too (`snap_relay`).
    pub fn snap_tick(&mut self) {
        self.snap_check_window();
        let Some(snap) = self.snap.as_ref() else { return };
        let held = snap.by_keys || self.pointer.is_grabbed() || self.seat.get_touch().is_some_and(|t| t.is_grabbed());
        if !snap.window.alive() || !held {
            let window = snap.window.clone();
            self.snap_end(&window, End::Cancelled);
            return;
        }
        // (Compared at each frame while a window is in hand, and worked out
        // again only when something changed: the outline and the place let
        // go gives stay the same.)
        if self.snap_catch_up() {
            return;
        }
        let Some(snap) = self.snap.as_ref() else { return };
        let now = (snap.output.current_scale().fractional_scale(), theme::generation());
        if snap.shown_for != now && (!snap.hidden || snap.outline.is_some()) {
            let (window, output) = (snap.window.clone(), snap.output.clone());
            let locked = self.locked_slot_of(&window);
            if !snap.hidden
                && let Some((guide, others, auto)) = self.snap_guide(&window, &output, locked)
                && let Some(s) = self.snap.as_mut()
            {
                (s.guide, s.others, s.auto) = (guide, others, auto);
                s.guide.lit = s.zone.and_then(letter_of);
            }
            self.snap_show();
        }
    }

    /// What a move on `output` is worked out from now (`Laid`).
    fn snap_laid(&self, window: &WindowElement, output: &Output) -> Laid {
        let area = self.tile_area(output);
        let auto = self.snap_auto_in(window, output, area);
        Laid {
            displays: self.space.outputs().filter_map(|o| self.space.output_geometry(o)).collect(),
            scale: output.current_scale().fractional_scale(),
            mode: mode_size(output),
            area,
            gap: self.tile_gap(),
            auto,
            mins: Vec::new(),
            tiles: (auto == Some(true)).then(|| {
                let (tree, locks, built_as) = self.auto_tiles_on(output);
                (tree.cloned(), locks.to_vec(), built_as)
            }),
        }
    }

    /// Whether what `snap`'s guide, edges and outline were worked out
    /// from is as it was (`snap_laid`, read without keeping it).
    fn snap_laid_still(&self, snap: &Snap) -> bool {
        let (laid, output) = (&snap.laid, &snap.output);
        if !self.space.outputs().filter_map(|o| self.space.output_geometry(o)).eq(laid.displays.iter().copied()) {
            return false;
        }
        if output.current_scale().fractional_scale() != laid.scale || mode_size(output) != laid.mode || self.tile_gap() != laid.gap {
            return false;
        }
        let area = self.tile_area(output);
        let auto = self.snap_auto_in(&snap.window, output, area);
        if area != laid.area || auto != laid.auto {
            return false;
        }
        if let Some((tree, locks, built_as)) = &laid.tiles
            && self.auto_tiles_on(output) != (tree.as_ref(), locks.as_slice(), *built_as)
        {
            return false;
        }
        // (The windows in the tiles are the ones they were, or the tiles
        // had changed. With no zone showing there are none to read.)
        laid.mins.is_empty() || self.least_frames(laid.mins.iter().map(|(w, _)| w)).into_iter().eq(laid.mins.iter().map(|(_, least)| *least))
    }

    /// The least sizes the outline of `snap`'s zone gives way to
    /// (`snap_frame`), by window: the window's (an app can change it while
    /// the window is in hand), and where Auto-Tiling places it, those of
    /// the windows in that display's tiles (`auto_lock_frame`). None are
    /// read while no zone shows: a frame then costs nothing for them.
    fn snap_mins(&self, snap: &Snap) -> Vec<(WindowElement, Size<i32, Logical>)> {
        if snap.zone.is_none() {
            return Vec::new();
        }
        let mut of = vec![snap.window.clone()];
        if snap.auto
            && let Some(tree) = self.auto_tiles_on(&snap.output).0
        {
            let tiles: HashSet<u64> = tree.windows().into_iter().collect();
            of.extend(self.all_windows().into_iter().filter(|w| *w != snap.window && tiles.contains(&w.id())));
        }
        let least = self.least_frames(of.iter());
        of.into_iter().zip(least).collect()
    }

    /// The displays, the room for windows or the windowing mode changed
    /// while a window is in hand (a display plugged in, taken out, moved,
    /// turned or scaled; the margins, the gap, Deskbar's room or a panel's
    /// changed; Auto-Tiling switched on or off), or the pointer crossed to
    /// another display: the guide, the open edges, the zone and its
    /// outline are worked out again for the display the pointer is on, so
    /// what shows is what letting go does.
    fn snap_relay(&mut self) {
        let Some(snap) = self.snap.as_ref().filter(|s| !s.by_keys) else { return };
        let (window, mut at, was) = (snap.window.clone(), snap.at, snap.output.clone());
        if self.space.output_geometry(&was).is_none() && window.meta().ghost.replace(false) {
            crate::window_drop::tell(&window, None, false);
        }
        // (The display it was over taken out: the nearest point of the
        // displays left, where the pointer's next motion puts it.)
        if self.space.output_under(at).next().is_none() {
            let screens: Vec<Rect> = self.space.outputs().filter_map(|o| self.space.output_geometry(o)).collect();
            at = crate::input_handler::clamp_to_screens(&screens, at);
        }
        let Some(output) = self.space.output_under(at).next().cloned() else {
            // (No display left: no edge, outline or guide, and no letter to
            // press, the move still in hand. The first display back is
            // laid out afresh.)
            let snap = self.snap.as_mut().unwrap();
            snap.laid.displays.clear();
            (snap.zone, snap.outline, snap.guide) = (None, None, GuideLayout::default());
            snap.others.clear();
            self.snap_show();
            return;
        };
        let locked = self.locked_slot_of(&window);
        let parts = self.snap_parts(&window, &output, locked, snap.hidden);
        // (One with no room for windows: the guide stays where it was.)
        let output = if parts.is_some() { output } else { was.clone() };
        let edges = snap.edges.is_some().then(|| self.snap_edges(&output)).flatten();
        let laid = self.snap_laid(&window, &output);
        let snap = self.snap.as_mut().unwrap();
        (snap.laid, snap.at) = (laid, at);
        if let Some((guide, others, auto)) = parts {
            (snap.output, snap.guide, snap.others, snap.auto) = (output.clone(), guide, others, auto);
        }
        if edges.is_some() {
            snap.edges = edges;
        }
        // (On another display, no zone from the one it left is kept: one
        // shows only at an edge of this one. The edges it began at still
        // count till the pointer leaves them: `began_at_edge`.)
        if snap.output != was {
            snap.zone = None;
        }
        self.snap_zone_at(at, true);
        // (An edge's zone shown with the pointer still: no window under it
        // takes the window as a tab now, as after a motion. `grabs.rs`
        // joins them only while it shows so, `ghost`.)
        if self.snap_at_edge(&window) && window.meta().ghost.replace(false) {
            crate::window_drop::tell(&window, None, false);
        }
        self.snap_show();
    }

    /// `window`'s move began (pressed at `pressed`, the pointer now at
    /// `pointer`, past a click's distance) with the window at `from`: the
    /// drag guide comes up in the bottom right of the pointer's display.
    /// Out of a tile or a zoom (in Standard mode) it restores its own size,
    /// keeping its tab under the pointer. Taken from inside (`inside`, the
    /// drag key held), it keeps the pointer where it was on it, across and
    /// down, and its top on the display (`below_display_top`). With “Show
    /// the placement guide when dragging a tab” off, it does all the same,
    /// the guide not laid out or shown (`Snap::hidden`). With “Snap at
    /// screen edges” on, the display's open edges are worked out, and if
    /// the pointer is at one now, no edge counts till it has left them
    /// (`Snap::began_at_edge`); `finger` says a finger moves it. Answers where
    /// the window would have been at the press at that size, or `None` if
    /// the window does not tile.
    pub fn snap_begin(&mut self, window: &WindowElement, from: Rect, pressed: Point<f64, Logical>, pointer: Point<f64, Logical>, inside: bool, finger: bool) -> Option<Point<i32, Logical>> {
        self.snap = None;
        if !Self::placeable(window) {
            return None;
        }
        let output = self.space.output_under(pointer).next().cloned()?;
        let before = self.snap_arranged(window)?;
        let pre = window.user_data().get::<PreZoom>().and_then(|p| *p.0.borrow());
        let locked_tile = self.locked_slot_of(window);
        let hidden = !self.settings.tiling.snap;
        let (guide, others, auto) = self.snap_parts(window, &output, locked_tile, hidden)?;
        if auto {
            self.auto_moving(window);
        }
        // In auto-tiling mode keep the tile's dragged size intact; in standard
        // mode restore its own size when taken out of a tile or zoom.
        let own = if auto {
            from.size
        } else if before.tile.is_some() || before.zoomed {
            pre.map_or(from.size, |k| k.size)
        } else {
            from.size
        };
        let mut initial = from.loc;
        if own != from.size {
            if inside {
                initial = keeping_share(from, own, pressed);
            } else if window.decorated() {
                // Keep its tab under the pointer as it returns to its own size.
                let (title, content) = (window.window_label(), window.content_size());
                let mut deco = window.decoration();
                let tab = deco.tab_layout(&title, content);
                initial.x = from.loc.x + tab.x - deco.tab_offset.clamp(0, (own.w - tab.width).max(0));
            } else {
                initial.x = keeping_share(from, own, pressed).x;
            }
            let to = initial.to_f64() + (pointer - pressed);
            let to = if inside { self.below_display_top(to, pointer) } else { to };
            self.snap_put(window, Rect::new(to.to_i32_round(), own));
        }
        let edges = self.settings.tiling.edge_snap().then(|| self.snap_edges(&output)).flatten();
        // (Where it was pressed, on the display it was pressed on: a press
        // inside the screen whose first motion reaches an edge, as a quick
        // one does, shows that edge's zone at once.)
        let reach = if finger { TOUCH_REACH } else { EDGE_REACH };
        let began_at_edge = edges.is_some() && self.space.output_under(pressed).next().and_then(|o| self.snap_edges(o)).and_then(|e| e.zone(pressed, reach)).is_some();
        let laid = self.snap_laid(window, &output);
        self.snap = Some(Snap {
            window: window.clone(),
            output,
            guide,
            others,
            picked: None,
            own,
            before,
            pre,
            shown_for: (0.0, 0),
            auto,
            by_keys: false,
            hidden,
            edges,
            finger,
            zone: None,
            outline: None,
            began_at_edge,
            at: pointer,
            laid,
        });
        self.snap_show();
        Some(initial)
    }

    /// The open edges of `output` (`Edges::of`), the other displays read
    /// as they are now.
    fn snap_edges(&self, output: &Output) -> Option<Edges> {
        let display = self.space.output_geometry(output)?;
        let scale = output.current_scale().fractional_scale();
        // (As Smithay works out `display`'s size, before rounding it up.)
        let exact = mode_size(output).map_or(display.size.to_f64(), |m| m.to_f64().to_logical(scale));
        let others: Vec<Rect> = self.space.outputs().filter(|o| *o != output).filter_map(|o| self.space.output_geometry(o)).collect();
        Some(Edges::of(display, exact, scale, &others))
    }

    /// The guide's shortcut (`Shortcut::ShowPlaces`) for `window`, pressed
    /// or asked for by name (the Palette, a menu, an agent's
    /// `Request::RunShortcut`): the guide for it on its display, as a move
    /// shows it, with nothing moved. It comes up whether Preferences ▸
    /// Windows ▸ Dragging a Window has the guide on for moves or not,
    /// since the person asked for it by name. If its shortcut put it up
    /// for `window` already, it goes.
    ///
    /// The guide takes the letters typed, so it comes up only on the
    /// window that has the keyboard (`has_keyboard`). A window named that
    /// doesn't have it is brought forward first, as `Request::Activate`
    /// brings it, when what has the keyboard gives it up: another
    /// window, another surface's menu, a layer that doesn't keep it.
    ///
    /// For everything app_server can see, the guide never stands beside
    /// anything else that waits for the next key (a window's own waiting
    /// group, such as Armada's, can outlive what app_server tracks). The
    /// request is refused, with nothing brought forward or put away, while
    /// a press or a move is in hand (`press_held`) and while something
    /// keeps the keys: the screen saver or sleeping displays (the next key
    /// wakes the screen), the app switcher, a shortcut being recorded, a
    /// shortcut of two keys waiting for its second, a layer that keeps the
    /// keyboard while it shows (`keyboard_layer`, such as the Palette: an
    /// agent never takes the keyboard from such a layer, though a normal
    /// window can still give it up), or a menu of the window's own. Each of
    /// those puts the guide away when it begins with the guide up.
    ///
    /// What else takes letters or presses gives way to a request, as it
    /// does to `Request::Activate`: the Overview, keyboard hints and a
    /// held letter's accents go as the guide comes.
    ///
    /// Ok says the guide is up for `window` now, or that this call put it
    /// away. Because Ok can mean the guide was toggled off, callers must
    /// check `Snap` (`SnapInfo`) for `keyboard: true` and the target window
    /// before sending a guide letter. Anything else is an Err with why,
    /// which a request answers with (`NoGuide::reason`) and a key press
    /// drops.
    pub fn snap_ask(&mut self, window: &WindowElement) -> Result<(), NoGuide> {
        self.snap_check_window();
        if self.snap.as_ref().is_some_and(|s| s.by_keys && s.window == *window) {
            self.snap_put_away();
            return Ok(());
        }
        if self.lock.locked() {
            return Err(NoGuide::Locked);
        }
        // The key that wakes the screen goes on to whatever takes keys. A
        // guide put up under the saver would take it and place a window.
        if self.saver.running() || self.power.display_asleep() {
            return Err(NoGuide::Asleep);
        }
        // (It takes no keyboard: `focus_window`.)
        if !super::wm::live(window) {
            return Err(NoGuide::Gone);
        }
        if let Some(why) = Self::unplaceable(window) {
            return Err(why);
        }
        // A press or a move in hand goes on, and a window being moved
        // keeps its guide: nothing comes forward over either. (A menu's
        // hold of the pointer is neither. A menu up goes below, or keeps
        // the keyboard; one gone already, the menu the guide was chosen
        // from, holds the pointer only until it next moves.)
        if self.press_held() || self.snap.as_ref().is_some_and(|s| !s.by_keys) {
            return Err(NoGuide::Held);
        }
        // What keeps the keys keeps them, each decided before anything
        // changes: a window brought forward under a layer that takes
        // every key has the keyboard only until the next key (the release
        // of the Return that chose the guide's command in the Palette
        // took it back, and the guide went with it).
        if self.twitch.is_some() {
            return Err(NoGuide::Switching);
        }
        if self.keymap.recording() {
            return Err(NoGuide::Recording);
        }
        // A shortcut of two keys owns the next key. Let go of here, its
        // second key would land on the guide and could place the window.
        // (Decided before the layer: the panel that shows what the
        // shortcut can be finished with is the Palette's.)
        if self.keymap.group_waits(std::time::Instant::now()) {
            return Err(NoGuide::Waiting);
        }
        if self.keyboard_layer().is_some() {
            return Err(NoGuide::Overlay);
        }
        if self.own_menus_up(window) {
            return Err(NoGuide::OwnMenu);
        }
        // Olo Rescue shows its own workspace on every display. A window
        // of the person's stays where it is (`restore` would bring one
        // that is put away into Rescue).
        if self.rescue.is_some() && !self.shows(window) {
            return Err(NoGuide::NoDisplay);
        }
        // (The Overview steps aside, as for a window an agent or Deskbar
        // chose: it takes the keys the guide leaves.)
        self.overview_interrupted();
        if !self.has_keyboard(window) {
            self.restore(window);
            if !self.has_keyboard(window) {
                return Err(NoGuide::NoKeyboard);
            }
        }
        // Keyboard hints take letters too, and a held letter's accents
        // take digits and clicks (the wait for a letter still held goes
        // with the strip).
        if self.hints.active() {
            self.hints.close();
        }
        self.accents_dismiss();
        let Some(snap) = self.snap_by_keys(window) else { return Err(NoGuide::NoDisplay) };
        tracing::info!(window = window.id(), "drag guide shown by its shortcut");
        self.snap = Some(snap);
        self.snap_show();
        Ok(())
    }

    /// The guide for `window` on the display it's on, as its shortcut puts
    /// it up: the window where it is, its own size what a move would give
    /// it back.
    fn snap_by_keys(&self, window: &WindowElement) -> Option<Snap> {
        if !window.alive() || !Self::placeable(window) {
            return None;
        }
        let output = self.window_output(window)?;
        let before = self.snap_arranged(window)?;
        let pre = window.user_data().get::<PreZoom>().and_then(|p| *p.0.borrow());
        let (guide, others, auto) = self.snap_guide(window, &output, self.locked_slot_of(window))?;
        let own = if !auto && (before.tile.is_some() || before.zoomed) { pre.map_or(before.frame.size, |k| k.size) } else { before.frame.size };
        Some(Snap {
            window: window.clone(),
            output,
            guide,
            others,
            picked: None,
            own,
            before,
            pre,
            shown_for: (0.0, 0),
            auto,
            by_keys: true,
            hidden: false,
            edges: None,
            finger: false,
            zone: None,
            outline: None,
            began_at_edge: false,
            // (Put up with no move: nothing is worked out again but its
            // picture, `snap_tick`.)
            at: Point::default(),
            laid: Laid::default(),
        })
    }

    /// The guide its shortcut put up goes, and nothing else changes. A
    /// move's guide stays: it goes as the move ends (`snap_end`).
    pub fn snap_put_away(&mut self) {
        if self.snap.take_if(|s| s.by_keys).is_some() {
            self.snap_show();
        }
    }

    /// The keyboard went to `target`. The guide its shortcut put up goes
    /// unless the keyboard is still its window's (or the window's frame's,
    /// for a window in a group of tabs).
    pub fn snap_focus(&mut self, target: Option<&crate::focus::KeyboardFocusTarget>) {
        let Some(snap) = self.snap.as_ref().filter(|s| s.by_keys) else { return };
        if !target.is_some_and(|t| t.is_of(&snap.window)) {
            self.snap_put_away();
        }
    }

    /// A letter on the guide its shortcut put up: the window goes there as
    /// it would during a move, and the guide goes. How the window and the
    /// others on its display are arranged is read again now, since an app
    /// or an agent can move them while the guide is up.
    fn snap_keys_place(&mut self, place: Place) {
        let Some(shown) = self.snap.take() else { return };
        self.snap_show();
        if let Some(now) = self.snap_by_keys(&shown.window) {
            self.snap_keep(&now, place);
        }
    }

    /// The frame `place` gives the window being moved: in Standard mode,
    /// as `snap_keep` places it; in Auto-Tiling mode, a slot as the tiles
    /// beside it leave it (`auto_lock_frame`).
    fn snap_frame(&self, snap: &Snap, place: Place) -> Option<Rect> {
        let area = self.tile_area(&snap.output)?;
        match place {
            Place::Tile(tile) if snap.auto => self.auto_lock_frame(&snap.window, &snap.output, tile),
            Place::Tile(tile) => Some(self.given_way(&snap.window, super::tiling::part(area, tile.fraction(), self.tile_gap()), area)),
            Place::Whole => Some(area),
            Place::Window(id) => snap.others.iter().find(|(i, _)| *i == id).map(|(_, a)| a.frame),
            Place::Unlock(_) => None,
        }
    }

    /// The pointer moved to `pointer` while `window` is being moved. It moves
    /// the guide when the pointer crosses onto another display. Pointer
    /// position never snaps or resizes the window itself. With “Snap at
    /// screen edges” on, an open edge within reach (`Edges::zone`) shows
    /// the outline of where letting go puts the window, and the guide
    /// draws that place's key pressed. Only a change of zone draws.
    pub fn snap_motion(&mut self, window: &WindowElement, pointer: Point<f64, Logical>) {
        let Some(snap) = self.snap.as_mut().filter(|s| s.window == *window && !s.by_keys) else { return };
        snap.at = pointer;
        // (No display: no edges, till one is back and laid out afresh.)
        if self.space.outputs().next().is_none() {
            return;
        }
        let output = snap.output.clone();
        if self.space.output_under(pointer).next().is_some_and(|on| *on != output) {
            self.snap_relay();
        } else if self.snap_zone_at(pointer, false) {
            self.snap_show();
        }
    }

    /// The zone of the edge `pointer` is at, and its outline: true if
    /// either changed. A motion works the outline out only when the zone
    /// changes; `again` works it out whatever the zone (the room for
    /// windows may have changed: `snap_relay`).
    fn snap_zone_at(&mut self, pointer: Point<f64, Logical>, again: bool) -> bool {
        let Some(snap) = self.snap.as_mut() else { return false };
        let Some(edges) = snap.edges.as_ref() else { return false };
        let reach = if snap.finger { TOUCH_REACH } else { EDGE_REACH };
        let mut zone = edges.zone(pointer, reach);
        // (Once shown, a zone stays till the pointer is a few points
        // further in. That margin keeps it and gives no other zone.)
        if zone.is_none() && snap.zone.is_some() && edges.zone(pointer, reach + EDGE_LEAVE) == snap.zone {
            zone = snap.zone;
        }
        if snap.began_at_edge {
            snap.began_at_edge = zone.is_some();
            zone = None;
        }
        if zone == snap.zone && !again {
            return false;
        }
        let mut changed = zone != snap.zone;
        snap.zone = zone;
        snap.guide.lit = zone.and_then(letter_of);
        let snap = self.snap.as_ref().unwrap();
        let (outline, mins) = (zone.and_then(|z| self.snap_frame(snap, z)), self.snap_mins(snap));
        let snap = self.snap.as_mut().unwrap();
        changed |= outline != snap.outline;
        (snap.outline, snap.laid.mins) = (outline, mins);
        changed
    }

    /// Whether `window` is in hand with its places up (`snap_begin`), not
    /// yet let go.
    pub(super) fn snap_holds(&self, window: &WindowElement) -> bool {
        self.snap.as_ref().is_some_and(|s| s.window == *window && !s.by_keys)
    }

    /// Whether an edge's zone shows for `window`'s move: let go, the
    /// window goes there, so no window under the pointer takes it as one
    /// of its tabs (`grabs.rs`).
    pub(crate) fn snap_at_edge(&self, window: &WindowElement) -> bool {
        self.snap.as_ref().is_some_and(|s| s.window == *window && !s.by_keys && s.zone.is_some())
    }

    /// The move ended. True if the guide placed the window (a key was
    /// pressed, or it was let go with an edge's outline shown) or
    /// restored it (Escape); false if it was let go by the pointer/finger
    /// with no key pressed, away from the edges.
    pub fn snap_end(&mut self, window: &WindowElement, how: End) -> bool {
        // (Let go before the frame that would have shown a change to the
        // displays or the mode: what letting go does follows them.)
        if how == End::Dropped {
            self.snap_catch_up();
        }
        let Some(snap) = self.snap.take_if(|s| s.window == *window && !s.by_keys) else { return false };
        self.snap_show();
        let placed = match (how, snap.picked.or(snap.zone)) {
            (End::Cancelled, _) => {
                self.snap_arrange(window, &snap.before);
                Self::set_zoomed_along(window, snap.before.along);
                Self::set_zoomed_to_part(window, snap.before.to_part);
                Self::set_own_frame(window, snap.pre);
                self.auto_stop_moving(window);
                if snap.auto || self.auto_tiled(window) {
                    self.auto.changed();
                    self.auto_tick();
                }
                return true;
            }
            (End::Dropped, Some(place)) => self.glide_handed_over(window, |s| s.snap_keep(&snap, place)),
            (End::Dropped, None) => false,
        };
        // Let go with no key pressed, or where its place can't be had
        // after all (its slot not taken: `snap_keep`): it stays where it
        // was let go (in Auto-Tiling mode, `grabs.rs` calls
        // `auto_dropped`, matching the preference switched off).
        if !placed && !snap.auto && (snap.before.tile.is_some() || snap.before.zoomed) {
            self.forget_own_frame(window);
        }
        placed
    }

    /// Apply `place` chosen by a key during a move (or the edge it was let
    /// go at): in Auto-Tiling mode, lock into the slot (or unlock / swap /
    /// zoom); in Standard mode, tile, zoom, or swap with the chosen window.
    /// False, with nothing moved, if it can't go there: the display doesn't
    /// auto-tile it, so the slot can't be locked, or the place has gone
    /// (its display, the window to swap with). A tile is then still marked
    /// as being moved, and the move ends as one let go with no place chosen
    /// (`auto_dropped`).
    fn snap_keep(&mut self, snap: &Snap, place: Place) -> bool {
        let (window, before) = (&snap.window, snap.before);
        // The target may have closed or been minimized since its letter
        // appeared. Only a window still on screen can trade places.
        let partner = if let Place::Window(id) = place {
            let Some(other) = self.space.elements().find(|w| w.id() == id && w.alive()).cloned() else { return false };
            Some(other)
        } else {
            None
        };
        if snap.auto {
            let area = self.tile_area(&snap.output);
            if matches!(place, Place::Whole) && area.is_none() {
                return false;
            }
            // (As the move began, for Undo Window Arrangement.)
            let was = self.placed(std::slice::from_ref(window)).pop();
            let was = was.map(|now| Placed {
                frame: before.frame,
                tile: before.tile,
                part: before.part,
                zoomed: before.zoomed,
                zoomed_from: before.zoomed_from,
                along: before.along,
                to_part: before.to_part,
                pre: snap.pre,
                ..now
            });
            tracing::info!(window = window.id(), place = %place.name(), "placed via drag guide in auto-tiling");
            // (One to lock is in hand till its slot is sure, `lock_slot_on`.)
            if !matches!(place, Place::Tile(_)) {
                self.auto_stop_moving(window);
            }
            match place {
                Place::Tile(tile) => return self.lock_slot_on(window, &snap.output, tile, was),
                Place::Unlock(_) => {
                    // (Taken again as it glided back: its slot has it now.)
                    self.glide_stop(window);
                    self.lock_slot(window, None);
                }
                Place::Whole => {
                    // (On the display the outline was on, whichever the
                    // window's middle is over, and whichever a Scrolling
                    // column was kept to. In that display's tiles first:
                    // zoomed from the ones it came from, it was still kept
                    // to that display, and drawn on neither.)
                    if let Some(area) = area {
                        self.bring_onto(window, &snap.output, area);
                    }
                    self.auto.changed();
                    self.auto_tick();
                    self.zoom_window_into(window, area);
                }
                Place::Window(_) => {
                    let other = partner.expect("checked the swap target");
                    // (In no tiles while it was held: from a display in
                    // Standard mode, `snap_holds`.)
                    if !self.auto_tiled(window) {
                        return self.auto_swap_in(window, &other, was);
                    }
                    self.glide_stop(window);
                    if !self.auto_swap_windows(window, &other) {
                        self.auto.changed();
                        self.auto_tick();
                    }
                }
            }
            return true;
        }
        let Some(frame) = self.snap_frame(snap, place) else { return false };
        tracing::info!(window = window.id(), place = %place.name(), "placed via drag guide");
        let arranged = before.tile.is_some() || before.zoomed;
        let own = if arranged { snap.pre.unwrap_or(Rect::new(before.frame.loc, snap.own)) } else { before.frame };
        self.leave_tiles(window, &snap.output, frame);
        let free = Arranged { frame, tile: None, part: None, zoomed: false, zoomed_from: None, along: None, to_part: None };
        match place {
            Place::Tile(tile) => {
                self.snap_arrange(window, &Arranged { tile: Some(tile), ..free });
                Self::set_own_frame(window, Some(own));
            }
            Place::Whole => {
                self.snap_arrange(window, &Arranged { zoomed: true, ..free });
                Self::set_own_frame(window, Some(own));
            }
            Place::Unlock(_) => return false,
            Place::Window(id) => {
                let Some(theirs) = snap.others.iter().find(|(i, _)| *i == id).map(|(_, a)| *a) else { return false };
                let other = partner.expect("checked the swap target");
                let their_own = other.user_data().get::<PreZoom>().and_then(|p| *p.0.borrow()).unwrap_or(theirs.frame);
                self.snap_arrange(&other, &before);
                other.meta().glow.set(Some((std::time::Instant::now(), GLOW_FADE)));
                Self::set_own_frame(&other, arranged.then_some(their_own));
                self.snap_arrange(window, &theirs);
                Self::set_own_frame(window, (theirs.tile.is_some() || theirs.zoomed).then_some(own));
            }
        }
        true
    }

    /// `window`'s frame is to be `frame`, gliding there.
    fn snap_put(&mut self, window: &WindowElement, frame: Rect) {
        self.glided(|s| s.set_frame(window, frame, false));
    }

    /// A key while the guide is up: pressing any letter on it places,
    /// swaps or unlocks the window immediately (and ends the move, if the
    /// window is being moved). True if the key was taken.
    ///
    /// Put up by its shortcut, the guide takes the keyboard as a menu
    /// does: Escape puts it away, and a key that types (`types`) but isn't
    /// on the guide does nothing. Keys pressed with ⌃, ⌥ or ⌘, function
    /// keys, Print, volume and brightness keys go where they always go.
    pub fn snap_key(&mut self, key: u32, pressed: bool) -> bool {
        if !pressed {
            // (Its press was taken, so its release is too, even after the
            // guide has gone.)
            let Some(i) = self.snap_keys_up.iter().position(|k| *k == key) else { return false };
            // Two keyboards can press the same key. Give the first release
            // to the app if it already had the key down before the guide.
            if self.keymap.is_held(&[key]) {
                return false;
            }
            self.snap_keys_up.swap_remove(i);
            return true;
        }
        // Pressed again, its release went astray (the seat was taken while
        // it was held): this press's release is whoever gets the press.
        self.snap_keys_up.retain(|k| *k != key);
        self.snap_check_window();
        // (Before the frame that would show a change: a letter that isn't
        // on the guide any more is no place.)
        self.snap_catch_up();
        // (A guide not shown takes no letters: they're typed.)
        let Some(snap) = self.snap.as_ref().filter(|s| !s.hidden) else { return false };
        // A translated chord can lift the Ctrl sent to the window while
        // the person is still holding Command.
        let chord = self.keymap.chord_now(key);
        if chord.ctrl || chord.cmd {
            return false;
        }
        // Right Alt can select another level on this layout. AltGr+Q
        // types @ on a German keyboard and must not place the window.
        let typing_level = snap.by_keys
            && self.seat.get_keyboard().is_some_and(|keyboard| {
                let mods = keyboard.modifier_state();
                mods.iso_level3_shift || mods.iso_level5_shift
            });
        if chord.alt && !typing_level {
            return false;
        }
        let place = if typing_level { None } else { us_letter(key).and_then(|c| snap.guide.place_for(c)) };
        if snap.by_keys {
            const ESC: u32 = 1;
            match place {
                Some(place) => self.snap_keys_place(place),
                None if key == ESC => self.snap_put_away(),
                None if types(key) => {}
                None => return false,
            }
            self.snap_keys_up.push(key);
            return true;
        }
        let Some(place) = place else { return false };
        self.snap.as_mut().unwrap().picked = Some(place);
        // Swallow the key release so nothing is typed into the focused window.
        self.snap_keys_up.push(key);
        // End the move so `snap_end` applies `picked` cleanly: the move of
        // this guide's window, not another, nor one whose window was put
        // away since it began, whose press or touch stays in hand till
        // it's let go (`grabs.rs`, `put_away`). The button or finger still
        // down is held till it's let go (`hold_press`, `hold_touch`), so
        // its release reaches no window.
        let window = self.snap.as_ref().unwrap().window.clone();
        let pointer = self.pointer.clone();
        let pointer_move = pointer.with_grab(|_, g| g.downcast_ref::<super::PointerMoveSurfaceGrab<B>>().is_some_and(|m| m.window == window && !m.away(self)));
        if pointer_move == Some(true) {
            self.hold_press();
        }
        if self.snap.is_some()
            && let Some(touch) = self.seat.get_touch()
            && touch.with_grab(|_, g| g.downcast_ref::<super::TouchMoveSurfaceGrab<B>>().is_some_and(|m| m.window == window && !m.away(self))) == Some(true)
        {
            self.hold_touch();
        }
        true
    }

    /// What agents and tools read of the active drag guide (`Request::Snap`).
    pub fn snap_info(&self) -> olo_protocol::SnapInfo {
        let (pictures_made, elements_placed) = counts();
        let frame = |r: Rect| olo_protocol::Frame { x: r.loc.x, y: r.loc.y, width: r.size.w, height: r.size.h };
        // (With the guide hidden, only an edge's outline is shown, and with
        // no display left nothing is.)
        let shown = |s: &&Snap| (!s.hidden || s.zone.is_some()) && self.space.outputs().next().is_some();
        let Some(snap) = self.snap.as_ref().filter(shown) else {
            return olo_protocol::SnapInfo { pictures_made, elements_placed, ..Default::default() };
        };
        let zone = snap.zone.map(Place::name);
        let outline = snap.outline.map(frame);
        if snap.hidden {
            return olo_protocol::SnapInfo { window: Some(snap.window.id()), output: Some(snap.output.name()), zone, outline, pictures_made, elements_placed, ..Default::default() };
        }
        olo_protocol::SnapInfo {
            window: Some(snap.window.id()),
            output: Some(snap.output.name()),
            guide: Some(frame(snap.guide.rect)),
            pads: snap
                .guide
                .entries
                .iter()
                .map(|e| olo_protocol::SnapPad {
                    letter: cap(e.letter).to_ascii_uppercase().to_string(),
                    place: e.place.name(),
                    x: e.rect.loc.x,
                    y: e.rect.loc.y,
                    width: e.rect.size.w,
                    height: e.rect.size.h,
                    inside: snap.guide.lit == Some(e.letter),
                    lock: snap.auto && matches!(e.place, Place::Tile(_)),
                })
                .collect(),
            pictures_made,
            elements_placed,
            keyboard: snap.by_keys,
            zone,
            outline,
        }
    }
}

/// The guide leaves modifiers, locks, shortcuts and hardware keys alone.
/// Take the rest, including keys that switch input modes on Japanese and
/// Korean keyboards.
fn types(key: u32) -> bool {
    use olo_protocol::shortcuts::{MODIFIER_KEYS, assignable_alone};
    const ESC: u32 = 1;
    const NUM_LOCK: u32 = 69;
    const SCROLL_LOCK: u32 = 70;
    // Linux input-event-codes.h: volume and power, Pause and Scale,
    // application and media keys, brightness and radio controls, then
    // remote controls and function keys. Leave the keypad, Compose and
    // the braille dots with the other typing keys.
    let hardware = matches!(key, 112..=116 | 119 | 120 | 140..=169 | 171..=174 | 200..=213 | 215..=221 | 224..=248 | 0x160..=0x1ef | 0x210..=0x2ff);
    !hardware && !matches!(key, ESC | NUM_LOCK | SCROLL_LOCK) && !MODIFIER_KEYS.contains(&key) && !assignable_alone(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect::new((x, y).into(), (w, h).into())
    }

    fn windows(n: usize) -> Vec<(u64, String)> {
        (1..=n).map(|i| (100 + i as u64, format!("Window {i}"))).collect()
    }

    /// The guide sits in the bottom right corner of `area` inset by
    /// `GUIDE_MARGIN` for Deskbar at every side (right, left, top, bottom)
    /// and on a second display offset in global coordinates, with every
    /// entry rect inside the guide panel.
    #[test]
    fn guide_place_for_deskbar_at_every_side() {
        let screen = r(0, 0, 1280, 800);
        let cases = [
            // Deskbar at right (164 pt wide) + 8 pt tiling margin
            ("deskbar-right", r(8, 8, 1100, 784), r(1116, 0, 164, 800)),
            // Deskbar at left (164 pt wide) + 8 pt margin
            ("deskbar-left", r(172, 8, 1100, 784), r(0, 0, 164, 800)),
            // Deskbar at top (36 pt tall) + 8 pt margin
            ("deskbar-top", r(8, 44, 1264, 748), r(0, 0, 1280, 36)),
            // Deskbar at bottom (36 pt tall) + 8 pt margin
            ("deskbar-bottom", r(8, 8, 1264, 748), r(0, 764, 1280, 36)),
            // Second display at x = 1280, Deskbar at bottom
            ("second-display", r(1288, 8, 1264, 748), r(1280, 764, 1280, 36)),
        ];
        let others = windows(3);
        for (name, area, deskbar) in cases {
            for auto in [false, true] {
                let g = guide_layout(area, &others, auto, auto.then_some(Tile::Left), 2.0);
                assert!(area.contains_rect(g.rect), "{name} auto={auto}: {:?} outside area {:?}", g.rect, area);
                assert!(!g.rect.overlaps(deskbar), "{name} auto={auto}: {:?} overlaps Deskbar {:?}", g.rect, deskbar);
                assert_eq!(g.rect.loc.x + g.rect.size.w, area.loc.x + area.size.w - GUIDE_MARGIN, "{name}: right margin");
                assert_eq!(g.rect.loc.y + g.rect.size.h, area.loc.y + area.size.h - GUIDE_MARGIN, "{name}: bottom margin");
                assert!(g.rect.contains_rect(g.screen), "{name}: screen well inside panel");
                for entry in &g.entries {
                    assert!(g.rect.contains_rect(entry.rect), "{name}: entry {entry:?} outside panel {:?}", g.rect);
                }
                if name != "second-display" {
                    assert!(screen.contains_rect(g.rect), "{name}: inside screen");
                }
            }
        }
    }

    /// At every fractional and integer scale (1×, 1.25×, 1.5×, 1.75×, 2×)
    /// and in both light and dark modes, the panel's dimensions land on
    /// exact whole device pixels, `guide_pixmap` renders to `(pw + u, ph + u)`,
    /// and Auto-Tiling draws the lock header cleanly above the mini-screen.
    #[test]
    fn guide_scales_and_renders_at_whole_device_pixels() {
        let area = r(8, 8, 1100, 784);
        let others = windows(3);
        for palette in [olo_theme::Palette::light(), olo_theme::Palette::dark()] {
            for s in [1.0f64, 1.25, 1.5, 1.75, 2.0] {
                let u = (s.floor() as i32).max(1);
                let std_g = guide_layout(area, &others, false, None, s);
                let auto_g = guide_layout(area, &others, true, Some(Tile::TopLeft), s);

                // Every logical size is a multiple of 4, so `size * scale` is an exact integer.
                for g in [&std_g, &auto_g] {
                    assert_eq!((g.rect.size.w as f64 * s).fract(), 0.0, "w exact at {s}");
                    assert_eq!((g.rect.size.h as f64 * s).fract(), 0.0, "h exact at {s}");
                    assert_eq!(g.physical_size, ((g.rect.size.w as f64 * s) as i32, (g.rect.size.h as f64 * s) as i32));
                    let pm = guide_pixmap(&palette, g, s).expect("guide pixmap");
                    assert_eq!((pm.width() as i32, pm.height() as i32), (g.physical_size.0 + u, g.physical_size.1 + u), "pixmap size at {s}");
                }
                // Auto-Tiling adds the lock header (`HEADER_H + HEADER_GAP`) plus one Unlock row.
                assert_eq!(auto_g.rect.size.h - std_g.rect.size.h, HEADER_H + HEADER_GAP + ROW_H + ROW_GAP);

                // Standard vs Auto-Tiling with the same row count differ by the lock header pixels.
                let auto_unlocked = guide_layout(area, &others, true, None, s);
                assert_eq!(auto_unlocked.rect.size.h - std_g.rect.size.h, HEADER_H + HEADER_GAP);
                let pm_std = guide_pixmap(&palette, &std_g, s).unwrap();
                let pm_auto = guide_pixmap(&palette, &auto_unlocked, s).unwrap();
                assert_ne!(pm_std.data(), pm_auto.data(), "auto-tiling padlock header & blue panes visibly differ");
            }
        }
    }

    /// On a small display (320 × 240, and an ultra-small 220 × 150), the
    /// guide still fits completely inside `area`, keeps all nine screen
    /// places, caps extra lines to what fits vertically, and keeps Unlock
    /// first when locked.
    #[test]
    fn guide_fits_a_small_display() {
        let many = windows(12);
        let small = r(0, 0, 320, 240);
        let g = guide_layout(small, &many, false, None, 1.0);
        assert!(small.contains_rect(g.rect), "320x240: {:?} outside {:?}", g.rect, small);
        assert_eq!(g.entries.iter().take(9).map(|e| e.letter).collect::<String>(), "qweasdzxc");
        assert!(g.lines().len() < MAX_LINES && !g.lines().is_empty(), "320x240 caps lines to fit: got {}", g.lines().len());

        let g_locked = guide_layout(small, &many, true, Some(Tile::Right), 1.0);
        assert!(small.contains_rect(g_locked.rect), "320x240 locked: {:?} outside {:?}", g_locked.rect, small);
        assert_eq!(g_locked.lines().first().map(|e| (e.place, e.letter)), Some((Place::Unlock(Tile::Right), 'u')));

        let tiny = r(0, 0, 220, 150);
        let g_tiny = guide_layout(tiny, &many, false, None, 1.0);
        assert!(tiny.contains_rect(g_tiny.rect), "220x150: {:?} outside {:?}", g_tiny.rect, tiny);
        assert_eq!(g_tiny.lines().len(), 0, "220x150 drops extra lines to keep screen picture inside");
    }

    /// Listings for 0, 3, and 12 other windows, both unlocked and locked:
    /// nine screen places always in `q w e a s d z x c` order, front-to-back
    /// swap windows capped at `MAX_LINES` (6), and `Unlock` (`u`) pinned
    /// first for a locked window without ever reusing `'u'` for a swap window.
    #[test]
    fn guide_lists_for_0_3_12_windows_and_locked() {
        let area = r(8, 8, 1264, 748);

        // 0 other windows, unlocked
        let g0 = guide_layout(area, &windows(0), false, None, 2.0);
        assert_eq!(g0.entries.iter().map(|e| e.letter).collect::<String>(), "qweasdzxc");
        assert_eq!(g0.lines().len(), 0);

        // 3 other windows, unlocked
        let g3 = guide_layout(area, &windows(3), false, None, 2.0);
        assert_eq!(g3.lines().iter().map(|e| (e.place, e.letter)).collect::<Vec<_>>(), [(Place::Window(101), 'j'), (Place::Window(102), 'k'), (Place::Window(103), 'l')]);

        // 12 other windows, unlocked -> capped at MAX_LINES (6), frontmost 6
        let g12 = guide_layout(area, &windows(12), false, None, 2.0);
        assert_eq!(g12.lines().len(), MAX_LINES);
        assert_eq!(
            g12.lines().iter().map(|e| (e.place, e.letter)).collect::<Vec<_>>(),
            [
                (Place::Window(101), 'j'),
                (Place::Window(102), 'k'),
                (Place::Window(103), 'l'),
                (Place::Window(104), 'h'),
                (Place::Window(105), 'u'),
                (Place::Window(106), 'i'),
            ]
        );

        // Locked window with 0, 3, and 12 other windows
        let l0 = guide_layout(area, &windows(0), true, Some(Tile::Left), 2.0);
        assert_eq!(l0.lines().iter().map(|e| (e.place, e.letter, e.label.as_deref())).collect::<Vec<_>>(), [(Place::Unlock(Tile::Left), 'u', Some("Unlock"))]);

        let l3 = guide_layout(area, &windows(3), true, Some(Tile::Left), 2.0);
        assert_eq!(
            l3.lines().iter().map(|e| (e.place, e.letter)).collect::<Vec<_>>(),
            [(Place::Unlock(Tile::Left), 'u'), (Place::Window(101), 'j'), (Place::Window(102), 'k'), (Place::Window(103), 'l')]
        );

        let l12 = guide_layout(area, &windows(12), true, Some(Tile::Left), 2.0);
        assert_eq!(l12.lines().len(), MAX_LINES);
        assert_eq!(
            l12.lines().iter().map(|e| (e.place, e.letter)).collect::<Vec<_>>(),
            [
                (Place::Unlock(Tile::Left), 'u'),
                (Place::Window(101), 'j'),
                (Place::Window(102), 'k'),
                (Place::Window(103), 'l'),
                (Place::Window(104), 'h'),
                (Place::Window(105), 'i'),
            ]
        );
        assert_eq!(l12.entries.iter().filter(|e| e.letter == 'u').count(), 1);
    }

    /// Guide pixmap caching: rasterizes once per unique `(scale, theme,
    /// guide)` and reuses the buffer with zero new rasterizations on repeat
    /// lookups; invalidates cleanly on scale or theme change.
    #[test]
    fn guide_pixmap_cache_reuses_buffer() {
        let area = r(8, 8, 1264, 748);
        let p = olo_theme::Palette::light();
        let g = guide_layout(area, &windows(2), false, None, 2.0);
        // Use a dedicated high theme generation so this test never collides with
        // another test sharing `DRAWN`.
        let gen_a = 9_000_001;
        let gen_b = 9_000_002;
        let (before, _) = counts();
        assert!(cached_guide(&p, &g, 2.0, gen_a).is_some());
        let (after_first, _) = counts();
        assert_eq!(after_first, before + 1);
        assert!(cached_guide(&p, &g, 2.0, gen_a).is_some());
        let (after_hit, _) = counts();
        assert_eq!(after_hit, after_first, "cache hit must rasterize 0 pictures");
        assert!(cached_guide(&p, &g, 1.5, gen_a).is_some());
        let (after_scale, _) = counts();
        assert_eq!(after_scale, after_hit + 1, "scale change rasterizes once");
        assert!(cached_guide(&p, &g, 1.5, gen_b).is_some());
        let (after_theme, _) = counts();
        assert_eq!(after_theme, after_scale + 1, "theme change rasterizes once");
    }
}
