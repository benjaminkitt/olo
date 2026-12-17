//! A pane under the rest of a window that the person sizes and puts away:
//! what is selected above, read whole below (Ben, 2026-12-08: "there
//! needs to be a split pane thing here so that the bottom part is the
//! full view of the selected item"). [`super::SidePane`] is the same
//! beside the rest; this is one above the other.
//!
//! Its divider is dragged to size it, down to its least height (`min`);
//! dragged on past half that, it goes, and what's over it has the room;
//! dragged up again from the box's foot (where a grip stays), it comes
//! back. A double click on the divider puts it away or brings it back
//! ([`Split::toggle`], for a menu's Show and Hide too). Its height and
//! whether it's away are the app's to keep across restarts and upgrades
//! ([`Split::height`], [`Split::collapsed`]).
//!
//! It gives way first: in a box too short for what's over it and its
//! least height both (a window tiled in a horizontal third: CLAUDE.md,
//! "Every tiling layout"), it shows not at all and has no divider
//! ([`Split::shown`] is 0, [`Split::gave_way`]); taller again, it is back
//! as it was. What's over it is never squeezed under the least the app
//! says it needs.
//!
//! The view keeps the [`Split`] (a handle: clones are the same split) and
//! is told when its divider changed what shows (`on_change`):
//!
//! ```ignore
//! let pane = self.split.shown(total_height, 160.0);
//! // what's over it `total_height - pane - gap` tall, the pane `pane` tall under it, and:
//! if !self.split.gave_way() {
//!     column.child(split_divider(&self.split, total_height - pane, "Item", cx.msg(Msg::SplitMoved)))
//! }
//! ```

use std::{cell::RefCell, rc::Rc};

use olo_interface::{CursorStyle, Element, InteractiveElement as _, MouseButton, ParentElement as _, Styled as _, WindowCx, agent, canvas, div, px};

/// The divider's grip, points high: from the pane's top edge up over
/// what's above it.
pub const GRIP: f32 = 6.0;

#[derive(Debug, Clone, PartialEq)]
struct Pane {
    /// Its height when shown (at least `min`).
    height: f32,
    collapsed: bool,
    min: f32,
    /// The divider being dragged: where it was pressed, and the height
    /// shown then (0: away).
    drag: Option<(f32, f32)>,
    /// Laid out last too short for it and what's over it both.
    gave_way: bool,
    /// How tall it was laid out last (0: away, or gave way).
    laid: f32,
}

/// A pane's height under the rest, and whether it's put away.
#[derive(Debug, Clone)]
pub struct Split(Rc<RefCell<Pane>>);

impl Split {
    /// `height` tall, never shorter than `min` while shown.
    pub fn new(height: f32, min: f32) -> Split {
        Split(Rc::new(RefCell::new(Pane { height: height.max(min), collapsed: false, min, drag: None, gave_way: false, laid: 0.0 })))
    }

    /// As kept: `height`, and put away or not.
    pub fn restored(self, height: Option<f32>, collapsed: bool) -> Split {
        {
            let mut p = self.0.borrow_mut();
            if let Some(h) = height {
                p.height = h.max(p.min);
            }
            p.collapsed = collapsed;
        }
        self
    }

    /// Its height when shown.
    pub fn height(&self) -> f32 {
        self.0.borrow().height
    }

    /// Put away.
    pub fn collapsed(&self) -> bool {
        self.0.borrow().collapsed
    }

    /// Put away, or brought back.
    pub fn toggle(&self) {
        let mut p = self.0.borrow_mut();
        p.collapsed = !p.collapsed;
    }

    /// Laid out last too short for it: it shows not, and has no divider.
    pub fn gave_way(&self) -> bool {
        self.0.borrow().gave_way
    }

    /// Its divider is being dragged.
    pub fn dragging(&self) -> bool {
        self.0.borrow().drag.is_some()
    }

    /// How tall it shows in a box `total` high whose part over it needs at
    /// least `rest`: 0 put away, or giving way where its least height
    /// doesn't fit under `rest`; else its height, no less than `min`, no
    /// more than leaves `rest`. Whole points.
    pub fn shown(&self, total: f32, rest: f32) -> f32 {
        let mut p = self.0.borrow_mut();
        p.gave_way = total - rest < p.min;
        p.laid = if p.gave_way || p.collapsed { 0.0 } else { p.height.min(total - rest).max(p.min).round() };
        p.laid
    }

    /// The divider pressed at `y`, the pane as tall as laid out last.
    fn press(&self, y: f32) {
        let mut p = self.0.borrow_mut();
        p.drag = Some((y, p.laid));
    }

    /// The divider dragged to `y`: true if what shows changed. Up, it
    /// grows; past half its least height down, it goes; up from away by
    /// half that, it comes back.
    fn drag_to(&self, y: f32) -> bool {
        let mut p = self.0.borrow_mut();
        let Some((from, shown)) = p.drag else { return false };
        let want = shown + (from - y);
        let was = (p.height, p.collapsed);
        if want < p.min * 0.5 {
            p.collapsed = true;
        } else {
            p.collapsed = false;
            p.height = want.max(p.min);
        }
        (p.height, p.collapsed) != was
    }

    fn release(&self) {
        self.0.borrow_mut().drag = None;
    }
}

/// `split`'s divider in the box the rest and the pane are in (a
/// `relative` column of the window's), across it whole: a grip just over
/// `y`, the pane's top (the box's height when it's away, a grip at its
/// foot to drag it up). Dragged, it sizes the pane (and puts it away, or
/// brings it back); a double click puts it away or brings it back;
/// `on_change` is told each time what shows changed (the view lays out
/// again: `cx.msg(..)`). Agents read a Splitter named `name`, its value
/// the pane's height or "hidden". Not given where the pane gave way.
pub fn split_divider(split: &Split, y: f32, name: &'static str, on_change: impl Fn(&(), &mut WindowCx) + 'static) -> Element {
    let top = (y - GRIP).max(0.0);
    let on_change = Rc::new(on_change);
    let (said, down, moved, up) = (split.clone(), split.clone(), split.clone(), split.clone());
    let (pressed, dragged) = (on_change.clone(), on_change);
    div().absolute().left(px(0.0)).right(px(0.0)).top(px(top)).h(px(GRIP)).child(
        // (Nothing drawn: the panes' edges are the divider.)
        canvas(move |g, b| {
            let (collapsed, height) = (said.collapsed(), said.height());
            crate::review::undrawn_grip(g);
            g.agent(agent::Node {
                role: "Splitter",
                name: Some(name.into()),
                value: Some(if collapsed { "hidden".into() } else { format!("{height:.0}").into() }),
                bounds: b,
                enabled: true,
                clickable: true,
                ..Default::default()
            });
        })
        .size_full()
        .cursor(CursorStyle::ResizeUpDown)
        .on_mouse_down(MouseButton::Left, move |e, cx| {
            if e.click_count >= 2 {
                down.toggle();
                down.release();
                pressed(&(), cx);
            } else {
                down.press(f32::from(e.position.y));
            }
            cx.stop_propagation();
        })
        .on_drag_move(move |e, cx| {
            if !moved.dragging() {
                return;
            }
            if e.pressed_button != Some(MouseButton::Left) {
                moved.release();
                return;
            }
            if moved.drag_to(f32::from(e.position.y)) {
                dragged(&(), cx);
            }
        })
        .on_window_mouse_up(move |e, _| {
            if e.button == MouseButton::Left && up.dragging() {
                up.release();
            }
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Dragged down it stops at its least height, past half that it goes;
    /// from away, dragged up, it comes back; a toggle does the same; it
    /// never takes what's over it below its least; too short for both, it
    /// gives way and is back as it was once there's room; kept, as left.
    #[test]
    fn a_split_sizes_goes_gives_way_and_comes_back() {
        let s = Split::new(200.0, 120.0);
        assert_eq!(s.shown(600.0, 160.0), 200.0);
        // Up: taller.
        s.press(400.0);
        assert!(s.drag_to(350.0));
        assert_eq!(s.shown(600.0, 160.0), 250.0);
        // Down, to its least.
        s.drag_to(480.0);
        assert_eq!((s.shown(600.0, 160.0), s.collapsed()), (120.0, false));
        // Past half its least: away, its height kept.
        s.drag_to(550.0);
        assert_eq!((s.shown(600.0, 160.0), s.collapsed(), s.height()), (0.0, true, 120.0));
        s.release();
        // Up from the foot.
        assert_eq!(s.shown(600.0, 160.0), 0.0);
        s.press(600.0);
        assert!(!s.drag_to(560.0));
        assert!(s.drag_to(520.0));
        assert_eq!((s.collapsed(), s.shown(600.0, 160.0)), (false, 120.0));
        // Never more than leaves what's over it its least; dragged again
        // from there, from what shows, not from the height it was given.
        s.drag_to(100.0);
        s.release();
        assert_eq!(s.shown(600.0, 160.0), 440.0);
        s.press(160.0);
        assert!(s.drag_to(200.0));
        s.release();
        assert_eq!(s.shown(600.0, 160.0), 400.0);
        // A double click, or a menu's Hide, and back as it was.
        s.toggle();
        assert_eq!(s.shown(600.0, 160.0), 0.0);
        s.toggle();
        assert_eq!(s.shown(600.0, 160.0), 400.0);
        // A horizontal third of the smallest screen: too short, it gives way
        // (no divider); taller again, it is as it was.
        assert_eq!((s.shown(230.0, 160.0), s.gave_way()), (0.0, true));
        assert_eq!((s.shown(600.0, 160.0), s.gave_way()), (400.0, false));
        // Kept: as it was left, never under its least.
        let k = Split::new(200.0, 120.0).restored(Some(80.0), true);
        assert_eq!((k.height(), k.collapsed(), k.shown(600.0, 160.0)), (120.0, true, 0.0));
    }
}
