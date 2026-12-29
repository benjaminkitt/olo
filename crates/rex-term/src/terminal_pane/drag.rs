//! Keep the first selected cell fixed while the viewport scrolls.

use super::{Bounds, GhosttyTerminal, PaneVisualState, Pixels};
use std::time::{Duration, Instant};

const STEP: Duration = Duration::from_millis(50);

#[derive(Clone, Copy)]
pub(super) struct SelectionDrag {
    owner: u64,
    start: (u16, u32),
    end: (u16, u16),
    rectangle: bool,
    step: isize,
    due: Instant,
}

fn edge(rect: Bounds<Pixels>, y: Pixels) -> isize {
    // Include the last device pixel. A pointer on the screen edge can’t
    // travel past a full-screen pane.
    let band = (f32::from(rect.size.height) / 4.0).min(2.0);
    if f32::from(rect.bottom() - y) <= band {
        1
    } else if f32::from(y - rect.top()) <= band {
        -1
    } else {
        0
    }
}

fn absolute(term: &GhosttyTerminal, (col, row): (u16, u16)) -> (u16, u32) {
    let (cols, rows) = term.size();
    let y = term.scrollbar().offset + u64::from(row.min(rows.saturating_sub(1)));
    (col.min(cols.saturating_sub(1)), u32::try_from(y).unwrap_or(u32::MAX))
}

impl SelectionDrag {
    fn select(self, term: &mut GhosttyTerminal) {
        let end = absolute(term, self.end);
        if term.set_screen_selection(self.start, end, self.rectangle).is_err() {
            let _ = term.clear_selection();
        }
    }

    fn can_scroll(self, term: &GhosttyTerminal) -> bool {
        let view = term.scrollbar();
        (self.step > 0 && view.display_offset_from_bottom() > 0) || (self.step < 0 && view.offset > 0)
    }
}

impl PaneVisualState {
    pub fn begin_selection(&self, term: &GhosttyTerminal, owner: u64, cell: (u16, u16)) {
        self.drag_anchor.set(Some(cell));
        self.selection_drag.set(Some(SelectionDrag { owner, start: absolute(term, cell), end: cell, rectangle: false, step: 0, due: Instant::now() }));
    }

    pub fn extend_selection(&self, term: &mut GhosttyTerminal, owner: u64, end: (u16, u16), y: Pixels, rectangle: bool) {
        let Some(mut drag) = self.selection_drag.get().filter(|drag| drag.owner == owner) else { return };
        let direction = edge(self.bounds.get(), y);
        if direction != drag.step {
            drag.due = Instant::now() + STEP;
        }
        drag.step = direction;
        drag.end = end;
        drag.rectangle = rectangle;
        drag.select(term);
        self.selection_drag.set(Some(drag));
    }

    /// Return the time to the next row and whether the scrollbar changed.
    pub fn scroll_selection(&self, term: &mut GhosttyTerminal, owner: u64, now: Instant) -> (Option<Duration>, bool) {
        let Some(mut drag) = self.selection_drag.get() else { return (None, false) };
        if drag.owner != owner || self.drag_anchor.get().is_none() {
            self.selection_drag.set(None);
            return (None, false);
        }
        if drag.step == 0 || !drag.can_scroll(term) {
            return (None, false);
        }
        if drag.due > now {
            return (Some(drag.due - now), false);
        }
        let before = term.scrollbar().offset;
        if term.scroll_delta(drag.step).is_err() || term.scrollbar().offset == before {
            self.selection_drag.set(None);
            return (None, false);
        }
        drag.select(term);
        drag.due = now + STEP;
        self.selection_drag.set(Some(drag));
        (drag.can_scroll(term).then_some(STEP), true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_kit::{point, px, size};

    #[test]
    fn the_last_physical_pixel_scrolls_inside_the_window() {
        let bounds = Bounds::new(point(px(7.), px(19.)), size(px(320.), px(204.)));
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            assert_eq!(edge(bounds, bounds.bottom() - px(1. / scale)), 1);
            assert_eq!(edge(bounds, bounds.top() + px(1. / scale)), -1);
            assert_eq!(edge(bounds, bounds.bottom() - px(4.)), 0);
        }
    }

    #[test]
    fn a_held_edge_extends_the_original_selection_and_stops_without_polling() {
        let mut term = GhosttyTerminal::new(8, 3).unwrap();
        term.vt_write(b"zero\r\none\r\ntwo\r\nthree\r\nfour");
        term.scroll_to_top().unwrap();
        let visual = PaneVisualState::default();
        visual.bounds.set(Bounds::new(point(px(0.), px(0.)), size(px(80.), px(48.))));
        visual.begin_selection(&term, 42, (0, 1));
        visual.extend_selection(&mut term, 42, (3, 2), px(47.), false);
        let at = Instant::now() + STEP;
        assert_eq!(visual.scroll_selection(&mut term, 42, at), (Some(STEP), true));
        assert_eq!(visual.scroll_selection(&mut term, 42, at), (Some(STEP), false));
        assert_eq!(visual.scroll_selection(&mut term, 42, at + STEP), (None, true));
        assert_eq!(term.selection_text().unwrap().as_deref(), Some("one\ntwo\nthree\nfour"));
        assert_eq!(visual.scroll_selection(&mut term, 42, at + STEP * 2), (None, false));
        visual.extend_selection(&mut term, 42, (2, 0), px(0.), true);
        visual.drag_anchor.set(None);
        assert_eq!(visual.scroll_selection(&mut term, 42, Instant::now() + STEP), (None, false));
        assert!(term.is_viewport_at_bottom());
    }
}
