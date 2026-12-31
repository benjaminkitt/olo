//! What an Activity row shows besides its words, and where: the tree's
//! geometry (one for every row and every level), the state its icon
//! carries at its top right (the leading slot: the row's own state), and
//! what it has on: Keep It Going's loop and Auto Approve's check right
//! after its name, Keep It Going's first (`trailing`), its status word
//! right-aligned at its right end in the list's status slot.
//!
//! The tree is BeOS's outline list (`BOutlineListView`): a latch for a
//! row with rows under it, each level in by one step, and no lines
//! between them, the triangles and the indent showing the tree (Opus R1
//! #7 and the Neon look's R1 #4, 2026-11-28: the lines stabbed through
//! `▾`, and the latch moved 17.5 points a level where the marks and the
//! names moved 15). Measure from the left edge of the row's contents.
//! The first latch lines up with the segmented control above the list.

use olo_kit::{Bounds, Hsla, Painter, PathBuilder, Pixels, Point, point, px, style, theme};

/// Each level of the tree in from the one above it. (The reviews asked
/// for 17.5; 18 keeps every level on whole device pixels at 1×, 1.5×
/// and 2×, where 17.5 stepped 18, 17, 18 at 1×.)
pub const INDENT: f32 = 18.0;
/// The latch's ink: a `▾` is 8 points wide (`style::latch`).
pub const LATCH: f32 = 8.0;
/// From the latch to the icon.
pub const LATCH_GAP: f32 = 6.0;
/// An icon's box: 16 points, as a screen's monitor and a pane's head.
pub const ICON: f32 = 16.0;
/// From the icon to the name: one gap at every level (Opus 5.5,
/// 2026-11-26: 6 points on a top row and 3 or 4 on a child's crowded
/// the child's badge into its name).
pub const ICON_GAP: f32 = 6.0;
/// A two-line row's height, and the middles of its lines from its top.
pub const ROW: f32 = 38.0;
pub const LINE1: f32 = 12.0;
pub const LINE2: f32 = 26.0;
/// A one-line row: a filter's ancestor, shown only on the way to a row
/// that matched.
pub const ANCESTOR_ROW: f32 = 22.0;
/// The state's badge on the icon's top right, as a screen's light is
/// there (Opus R2 #3): 6 points, in an 8-point rim of what it is on.
pub const BADGE: f32 = 6.0;
/// The ring and the check, drawn rather than filled: a point more, their
/// lines heavier, so they read at 1× (Opus's look of Wave 2A).
const DRAWN_BADGE: f32 = 7.0;
/// Every badge's halo, in what it is on: one point round it.
const HALO: f32 = 1.0;
/// Keep It Going's loop and Auto Approve's check, right after a row's name.
pub const LOOP: f32 = 10.0;
pub const CHECK: f32 = 9.0;
/// Between two marks.
pub const MARK_GAP: f32 = 4.0;
/// Between the marks slot and the status slot, and between the name and
/// whatever ends the line after it.
pub const SLOT_GAP: f32 = 8.0;
/// The row already leaves room inside the selection. Use all the
/// remaining width for the status word and the line beneath it.
pub const RIGHT_PAD: f32 = 0.0;

/// Where a row at `depth` (0 at the top) has the middle of its latch.
pub fn latch_x(depth: usize) -> f32 {
    depth as f32 * INDENT + LATCH / 2.0
}

/// Where its icon's box starts.
pub fn icon_x(depth: usize) -> f32 {
    depth as f32 * INDENT + LATCH + LATCH_GAP
}

/// Where its words start, both lines.
pub fn text_x(depth: usize) -> f32 {
    icon_x(depth) + ICON + ICON_GAP
}

/// The middle of a row's first line for a row `height` tall: on a
/// two-line row its first line's, on a one-line row the row's.
pub fn line1(height: f32) -> f32 {
    if height <= ANCESTOR_ROW { height / 2.0 } else { LINE1 }
}

/// What an icon carries at its top right: the row's own state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Badge {
    /// Nothing to say (a shell at rest, a command of the asker's own at
    /// work: a terminal, as any pane running a program is).
    #[default]
    None,
    /// At work: a neutral three-quarter ring, turning.
    Working,
    /// Waiting for an answer: the asking orange.
    Waiting,
    /// Stopped on an error: the failure red.
    Failed,
    /// Finished: a check in the secondary text's grey, so a row that is
    /// done leaves no hole in the icons' column (Opus R1 #10, R2 #3).
    Done,
    /// Running, with nothing to do: a hollow grey ring.
    AtRest,
}

/// The badge of an agent in `act`, where `running` says an agent runs
/// in the pane (at rest it still reads as there) and `command` that the
/// pane runs a command of the asker's own (no agent's states).
pub fn badge_of(act: crate::agent::AgentActivity, running: bool, command: bool) -> Badge {
    use crate::agent::AgentActivity as A;
    match act {
        A::Blocked => Badge::Waiting,
        A::Error => Badge::Failed,
        A::Done if !command => Badge::Done,
        A::Working if !command => Badge::Working,
        A::Idle if running && !command => Badge::AtRest,
        _ => Badge::None,
    }
}

/// The badge's middle on an icon `icon`: its top right, inside the box,
/// as a screen's light (`activity_screens::paint_neutral_screen_icon`).
pub fn badge_centre(icon: Bounds<Pixels>) -> Point<Pixels> {
    point(icon.right() - px(BADGE / 2.0), icon.top() + px(BADGE / 2.0))
}

/// Paints `badge` on the icon `icon`, rimmed in `ground` (what the row is
/// drawn on: the selection's colour on the chosen row). A working ring
/// asks to be drawn again a tenth of a second on (it alone).
pub fn paint_badge(g: &mut Painter, icon: Bounds<Pixels>, badge: Badge, ground: Hsla) {
    if badge == Badge::None {
        return;
    }
    let p = theme::palette();
    let drawn = matches!(badge, Badge::Working | Badge::Done);
    let size = if drawn { DRAWN_BADGE } else { BADGE };
    let c = style::snap_centred(g, badge_centre(icon), size, size).center();
    // (A halo in what it is on, the selection's colour on a chosen row, so
    // it never merges with the icon's outline: Opus's look of Wave 2A.)
    style::dot(g, c, size + 2.0 * HALO, ground);
    match badge {
        // (The kit's turning ring, Armada's working agents' too: one look,
        // one clock, one ink.)
        Badge::Working => olo_kit::widgets::paint_turning(g, c, DRAWN_BADGE),
        Badge::Waiting => style::dot(g, c, BADGE, style::c(p.hue(olo_theme::Hue::Orange))),
        Badge::Failed => style::dot(g, c, BADGE, style::c(p.failure)),
        Badge::Done => paint_check_of(g, c, DRAWN_BADGE, 1.25, style::secondary_text(&p)),
        Badge::AtRest => style::ring_of_width(g, c, BADGE, 1.0, style::disabled_text(&p)),
        Badge::None => {}
    }
}

/// A check `across` points wide round `centre`, its stroke `stroke`
/// points, a whole number of device pixels (at least one): crisp where the
/// kit's 1.6-point check is drawn for 12 points and up.
pub fn paint_check_of(g: &mut Painter, centre: Point<Pixels>, across: f32, stroke: f32, ink: Hsla) {
    let s = g.scale_factor();
    let line = (stroke * s).round().max(1.0) / s;
    let r = style::snap_centred(g, centre, across, across * 0.8);
    let mut path = PathBuilder::stroke(px(line));
    path.move_to(point(r.left(), r.top() + r.size.height * 0.52));
    path.line_to(point(r.left() + r.size.width * 0.38, r.bottom()));
    path.line_to(point(r.right(), r.top()));
    if let Ok(path) = path.build() {
        g.paint_path(path, ink);
    }
}

/// Keep It Going's mark: a loop, a ring open at its top right with one
/// arrowhead going on round it (a repeat: Opus's look, 2026-11-27, "▶
/// already means three things in this window": the tree's collapsed
/// latch, a submenu's arrow, play). `size` points across round `centre`,
/// in `ink`.
pub fn paint_loop(g: &mut Painter, centre: Point<Pixels>, size: f32, ink: Hsla) {
    let s = g.scale_factor();
    let c = style::snap_centred(g, centre, size, size).center();
    // (The ring a little inside the box, for the arrowhead's room; its
    // line a whole number of device pixels, at least one.)
    let line = (size * 0.125 * s).round().max(1.0) / s;
    let outer = size * 0.42;
    let inner = outer - line;
    let mid = (outer + inner) / 2.0;
    // From half past two round to just past twelve, clockwise.
    let start = 75f32.to_radians();
    let sweep = 290f32.to_radians();
    g.paint_sector(c, px(inner), px(outer), start, sweep, ink);
    // The arrowhead at its end, pointing on round (clockwise): its base
    // across the ring's line, its tip ahead along the ring.
    let end = start + sweep;
    let (sin, cos) = end.sin_cos();
    let along = (cos, sin); // clockwise tangent, y down
    let out = (sin, -cos); // outward from the middle
    let at = |r: f32, a: f32| point(c.x + px(out.0 * r + along.0 * a), c.y + px(out.1 * r + along.1 * a));
    let half = (line * 1.9).max(size * 0.2);
    let ahead = half * 1.15;
    let mut path = PathBuilder::fill();
    path.move_to(at(mid - half, -line * 0.25));
    path.line_to(at(mid + half, -line * 0.25));
    path.line_to(at(mid, ahead));
    path.close();
    if let Ok(path) = path.build() {
        g.paint_path(path, ink);
    }
}

/// Keep It Going on a terminal's icon (a tab's, a pane's head's), in
/// the place the kit's triangle was, its bottom right corner: the loop,
/// in the look's blue, rimmed in what it is drawn on.
pub fn paint_icon_loop(g: &mut Painter, icon: Bounds<Pixels>, rim: Hsla) {
    let p = theme::palette();
    let size = 7.0;
    let c = point(icon.right() - px(size / 2.0), icon.bottom() - px(size / 2.0));
    style::dot(g, c, size + 2.0, rim);
    paint_loop(g, c, size, style::c(p.keyboard_navigation));
}

/// A mark right after a row's name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mark {
    KeepGoing,
    AutoApprove,
}

impl Mark {
    pub fn size(self) -> f32 {
        match self {
            Mark::KeepGoing => LOOP,
            Mark::AutoApprove => CHECK,
        }
    }
}

/// Where a row's line puts things, in points from the row's left: the
/// status word ends at `word_right`; each mark's middle, right after the
/// name; where the name must end.
#[derive(Clone, Debug, PartialEq)]
pub struct Trailing {
    pub word_right: f32,
    pub marks: Vec<(Mark, f32)>,
    pub title_right: f32,
}

/// Lays out a row's line in a row `width` wide: its status word `word`
/// points wide (0: none), right-aligned in the status slot, which is
/// `slot` points wide for every row of the list (as wide as the widest
/// status word any row has: 0 where none has one), or as wide as this
/// row's word where that is wider (a count under a folded row); its name,
/// begun at `title_left`, `title` points wide, cut so that it and its
/// marks end `SLOT_GAP` short of the slot where the row has a word in it,
/// else short of nothing (a row with nothing at its right kept the slot's
/// room and cut its name beside it: "Refactor VT rend…" with 51 points
/// empty, Opus's look of Wave 2A's second round); and its marks right
/// after the name, `MARK_GAP` apart, Keep It Going's first: properties of
/// the agent, read with its name (in a slot of their own left of the
/// status slot they lined up with nothing and floated mid-row: both looks
/// of Wave 2A). The status slot holds state words only.
pub fn trailing(width: f32, word: f32, slot: f32, title_left: f32, title: f32, keep_going: bool, auto_approve: bool) -> Trailing {
    let word_right = width - RIGHT_PAD;
    let slot = if word > 0.0 { slot.max(word) } else { 0.0 };
    let limit = if slot > 0.0 { word_right - slot - SLOT_GAP } else { word_right };
    let on: Vec<Mark> = [(keep_going, Mark::KeepGoing), (auto_approve, Mark::AutoApprove)].into_iter().filter(|(on, _)| *on).map(|(_, m)| m).collect();
    let marks_w: f32 = on.iter().map(|m| MARK_GAP + m.size()).sum();
    let title_right = (limit - marks_w).max(title_left);
    let mut x = (title_left + title).min(title_right);
    let marks = on
        .into_iter()
        .map(|m| {
            x += MARK_GAP;
            let mid = x + m.size() / 2.0;
            x += m.size();
            (m, mid)
        })
        .collect();
    Trailing { word_right, marks, title_right }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every level moves the latch, the icon and the words by one step
    /// (no level moves one without the others), and the latch's ink
    /// starts at the row's left, the control's edge over the list.
    #[test]
    fn every_level_moves_latch_icon_and_words_alike() {
        assert_eq!(latch_x(0) - LATCH / 2.0, 0.0, "the latch's ink at the row's left edge");
        for d in 0..4 {
            assert_eq!(latch_x(d + 1) - latch_x(d), INDENT);
            assert_eq!(icon_x(d + 1) - icon_x(d), INDENT);
            assert_eq!(text_x(d + 1) - text_x(d), INDENT);
            assert_eq!(text_x(d) - (icon_x(d) + ICON), ICON_GAP, "one icon gap at every level");
            assert!(icon_x(d) - (latch_x(d) + LATCH / 2.0) >= LATCH_GAP);
        }
        // Whole points at every level: whole device pixels at 1×, 1.5× (an even step) and 2×.
        for d in 0..5 {
            assert_eq!(icon_x(d).fract(), 0.0);
            assert_eq!((icon_x(d) * 1.5).fract(), 0.0);
        }
    }

    /// The status word ends at the row's right inset whatever else the
    /// row has; the marks follow the name, `MARK_GAP` after it, Keep It
    /// Going's first, and the name is cut so that it and its marks end 8
    /// points short of the status slot, which is the list's, where the row
    /// has a word there (both looks of Wave 2A: in a slot of their own they
    /// floated mid-row); a row with none runs its name to the inset (Opus's
    /// look of the second round).
    #[test]
    fn marks_follow_the_name_and_the_slot_holds_words_only() {
        let (width, slot, left) = (220.0, 40.0, 50.0);
        let none = trailing(width, 0.0, slot, left, 60.0, false, false);
        assert_eq!(none.word_right, width - RIGHT_PAD);
        assert!(none.marks.is_empty());
        assert_eq!(none.title_right, width - RIGHT_PAD, "nothing at its right: no room kept for a word it hasn't");
        let worded = trailing(width, 26.0, slot, left, 60.0, false, false);
        assert_eq!(worded.title_right, width - RIGHT_PAD - slot - SLOT_GAP, "a word: the name stops short of the list's status slot");

        // A short name: its marks right after it.
        let both = trailing(width, 26.0, slot, left, 60.0, true, true);
        assert_eq!(both.marks.iter().map(|(m, _)| *m).collect::<Vec<_>>(), [Mark::KeepGoing, Mark::AutoApprove], "Keep It Going first");
        assert_eq!(both.marks[0].1 - LOOP / 2.0, left + 60.0 + MARK_GAP, "the loop right after the name");
        assert_eq!(both.marks[1].1 - CHECK / 2.0, both.marks[0].1 + LOOP / 2.0 + MARK_GAP);
        assert_eq!(both.title_right, width - RIGHT_PAD - slot - SLOT_GAP - (MARK_GAP + LOOP) - (MARK_GAP + CHECK));

        // A long name: cut so its marks end at the slot's edge, never clipped.
        let long = trailing(width, 20.0, slot, left, 400.0, true, false);
        assert_eq!(long.marks[0].1 + LOOP / 2.0, width - RIGHT_PAD - slot - SLOT_GAP);
        assert_eq!(long.title_right + MARK_GAP + LOOP, width - RIGHT_PAD - slot - SLOT_GAP);
        // Without a word, at the inset.
        let long_alone = trailing(width, 0.0, slot, left, 400.0, true, false);
        assert_eq!(long_alone.marks[0].1 + LOOP / 2.0, width - RIGHT_PAD);

        // A word wider than the slot (a folded row's count) takes the room it needs.
        let wide = trailing(width, 60.0, slot, left, 400.0, false, true);
        assert_eq!(wide.marks[0].1 + CHECK / 2.0, width - RIGHT_PAD - 60.0 - SLOT_GAP);
    }

    /// Every state an agent can be in has a badge, finished too, and a
    /// command of the asker's own has none of an agent's.
    #[test]
    fn every_agent_state_has_a_badge() {
        use crate::agent::AgentActivity as A;
        assert_eq!(badge_of(A::Done, false, false), Badge::Done, "a finished row leaves no hole");
        assert_eq!(badge_of(A::Working, true, false), Badge::Working);
        assert_eq!(badge_of(A::Blocked, true, false), Badge::Waiting);
        assert_eq!(badge_of(A::Error, false, false), Badge::Failed);
        assert_eq!(badge_of(A::Idle, true, false), Badge::AtRest);
        assert_eq!(badge_of(A::Idle, false, false), Badge::None);
        assert_eq!(badge_of(A::Working, true, true), Badge::None, "a command's work is a terminal's");
        assert_eq!(badge_of(A::Done, false, true), Badge::None);
    }
}
