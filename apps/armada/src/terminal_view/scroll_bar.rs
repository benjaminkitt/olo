//! A terminal's scroll bar (ARMADA-HOST-1 B): the kit's slim bar over the pane's right
//! edge, as Olo Rex Client's panes and Olo Terminal have it. There while the terminal has
//! history and the pointer comes near the edge or it scrolls, gone a moment after; its
//! thumb drags the view, a click in its track pages. In rows, from what the terminal says
//! of its history ([`olo_rex_vt::ScrollbarState`]), so it moves with the wheel and Shift+Page
//! Up, which scroll the same terminal. Its room (12 points) is inside the pane's padding
//! (16): never over the last column. Nothing is drawn or worked out for it at rest (the
//! kit's bar draws again only for its fade). The history is what the host's snapshot
//! brought when the terminal was shown, and what has come since: nothing more is asked of
//! the host for it.

use olo_kit::{Cx, Element, IntoElement as _, ParentElement as _, Styled as _, div, px, widgets::SlimScrollBar};

use super::{BORDER_INSET, TermMsg, TerminalView};

impl TerminalView {
    /// The bar, over the well's inside.
    pub(super) fn scroll_bar(&self, cx: &mut Cx<Self>) -> Element {
        let at = self.drawn.borrow().term.scrollbar();
        let view = cx.view_ref();
        let bar = SlimScrollBar::new("armada-terminal-scroll", at.offset as f32, at.len as f32, at.total as f32).on_scroll(move |to: &f32, wcx| view.send(wcx, TermMsg::ScrollTo(*to)));
        div().absolute().inset(px(BORDER_INSET)).child(bar).into_element()
    }

    /// The bar dragged or paged to row `to` of the history.
    pub(super) fn scroll_to(&mut self, to: f32, cx: &mut Cx<Self>) {
        let want = to.round().max(0.0) as u64;
        let mut drawn = self.drawn.borrow_mut();
        if want != drawn.term.scrollbar().offset {
            let _ = drawn.term.scroll_to_row(want as usize);
            // The thumb chooses the first visible line. Only a live
            // prompt needs to hide rows above it to stay in view.
            self.foot_left_out.set(0);
            drawn.frame_current = false;
            drop(drawn);
            cx.invalidate();
        }
    }
}
