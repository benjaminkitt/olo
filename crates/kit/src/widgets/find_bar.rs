//! Find's bar: a band over what it searches (a document's pages, a
//! text), as a tool bar is (the panel's ground, a line under it), with
//! the field, how many it found ("3 of 90", "Not found", still looking),
//! Previous, Next and Close. Return goes to the next match, ⇧Return the
//! one before, Escape closes it. The view owns the field and the matches;
//! this is how they're shown, the same in every app (Viewer's PDFs and
//! texts). [`find_row`] is the same in a page that has margins of its own
//! (Agent Armada's pins), over the well it searches.

use std::rc::Rc;

use olo_interface::{Child, Element, InteractiveElement as _, IntoElement as _, KeyDownEvent, ParentElement as _, Styled as _, WindowCx, canvas, div, px};
use olo_kit_base::metrics as m;

use super::{ArrowButton, Button, StringView, TextControl, TextField, button_width};
use crate::{FontWeight, style, theme, words};

/// What a find says: nothing before anything's typed, how many it
/// found and which is shown, or that it's still looking (`looking`, its
/// progress: "12 of 38 pages").
pub fn find_said(query: &str, found: usize, current: Option<usize>, looking: Option<String>) -> String {
    match (query.is_empty(), found, current, looking) {
        (true, ..) => String::new(),
        (false, 0, _, Some(l)) => crate::tr!("Looking… ({})", l),
        (false, 0, _, None) => words::tr("Not found").into(),
        (false, n, Some(c), l) => crate::tr!("{} of {}", c + 1, n) + if l.is_some() { "…" } else { "" },
        (false, n, None, _) => crate::tr!("{} found", n),
    }
}

/// Quick Look widens to this when Find opens. In a narrower window
/// the field leaves room for the result. Previous and Next become
/// arrows if their names would crowd the field.
pub const MIN_WIDTH: f32 = 640.0;

/// The bar: `field` (the view's, its Return and ⇧Return its own to
/// handle), `said` ([`find_said`]), Previous and Next (`step`, told
/// whether it's back: `cx.msg_with(|back: &bool| ..)`) while anything's
/// found, Close.
pub fn find_bar(cx: &WindowCx, field: &Child<TextField>, said: String, found: bool, step: impl Fn(&bool, &mut WindowCx) + 'static, close: impl Fn(&(), &mut WindowCx) + 'static) -> Element {
    // The tool bar's band: the panel's ground, a line under it.
    let ground = canvas(|g, b| {
        let p = theme::palette();
        // (`style`'s fill, as the tool bar's: the layout review knows
        // a band along the window's edge by it, and leaves the band's
        // own insets to it.)
        style::fill_rect(g, b, style::c(p.panel_background));
        style::hline_above(g, b.left(), b.right(), b.bottom(), style::shade(&p, p.panel_background, 1.3));
    })
    .paint_key(0)
    // (At the band's own edges: `size_full` alone left it past the inset,
    // its line 6 points in from the left and out past the right.)
    .absolute()
    .inset_0();
    let inset = m::WINDOW_INSET - m::TEXT_INSET - 4.0;
    let (field_w, arrows) = field_width(f32::from(cx.viewport_size().width) - inset - m::SPACING, &said);
    div()
        .relative()
        .h(px(m::TOOLBAR_HEIGHT))
        .w_full()
        .flex()
        .flex_col()
        .justify_center()
        // The field's text at the window's inset, under the menu bar's
        // first title (a field's text is `TEXT_INSET` and 4 more in).
        .pl(px(inset))
        .pr(px(m::SPACING))
        .child(ground)
        .child(controls(cx, field, StringView::new(said), field_w, found, arrows, step, close))
}

/// The bar's field, where there is room for all of it.
const FIELD: f32 = 260.0;
/// Minimum field widths beside Previous and Next and beside their arrows.
const FIELD_LEAST: f32 = 160.0;
const FIELD_LEAST_ARROWS: f32 = 80.0;

/// The bar's controls alone, a control tall and `width` across: in a page
/// with margins of its own, over the well it searches, its field and
/// Close at the well's edges ([`find_bar`] is the band across a window).
/// What it found is said in secondary ink and always whole: the field
/// gives way to it, and Previous and Next are a pair of arrows where they
/// would leave the field less than [`FIELD_LEAST`].
pub fn find_row(cx: &WindowCx, width: f32, field: &Child<TextField>, said: String, found: bool, step: impl Fn(&bool, &mut WindowCx) + 'static, close: impl Fn(&(), &mut WindowCx) + 'static) -> Element {
    let (field_w, arrows) = field_width(width, &said);
    controls(cx, field, StringView::new(said).dim(true), field_w, found, arrows, step, close)
}

fn field_width(width: f32, said: &str) -> (f32, bool) {
    // (The room of the longest it says, whatever it says now: the field keeps its width as
    // the words are typed.)
    let across = |words: &str| f32::from(style::text_width(words.to_owned(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))).ceil() + 1.0;
    let count = [across(said), across(words::tr("Not found")), across(&crate::tr!("{} of {}", 99, 999))].into_iter().fold(0.0, f32::max);
    let left = |steps: f32| width - steps - button_width("Close", false) - count - 3.0 * m::SPACING;
    let named = left(button_width("Previous", false) + m::SPACING + button_width("Next", false));
    let arrows = named < FIELD_LEAST;
    let field_w = if arrows { left(2.0 * m::CONTROL_HEIGHT).max(FIELD_LEAST_ARROWS) } else { named }.min(FIELD);
    (field_w, arrows)
}

/// The field `field_w` across, what is said of what it found, the way to the match before and
/// the one after (`arrows`: a pair of arrows, for their names) and Close.
#[allow(clippy::too_many_arguments)]
fn controls(cx: &WindowCx, field: &Child<TextField>, said: StringView, field_w: f32, found: bool, arrows: bool, step: impl Fn(&bool, &mut WindowCx) + 'static, close: impl Fn(&(), &mut WindowCx) + 'static) -> Element {
    let step = Rc::new(step);
    let close = Rc::new(close);
    let (back, next, before, esc, done) = (step.clone(), step.clone(), step, close.clone(), close);
    let steps = if arrows {
        let back = ArrowButton::back("Previous").enabled(found).on_click(move |_, cx| back(&true, cx));
        let on = ArrowButton::on("Next").enabled(found).on_click(move |_, cx| next(&false, cx));
        vec![div().flex().flex_row().flex_shrink_0().child(back).child(on).into_element()]
    } else {
        let back = Button::new("Previous").enabled(found).on_click(move |_, cx| back(&true, cx));
        vec![back.into_element(), Button::new("Next").enabled(found).on_click(move |_, cx| next(&false, cx)).into_element()]
    };
    div()
        .relative()
        .h(px(m::CONTROL_HEIGHT))
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(m::SPACING))
        .on_key_down(move |e: &KeyDownEvent, cx| {
            if e.keystroke.key == "escape" {
                esc(&(), cx);
                cx.stop_propagation();
            } else if e.keystroke.key == "enter" && e.keystroke.modifiers.shift {
                // ⇧Return, which a one-line field lets go on (Return alone
                // is its `Entered`): the match before. Here, for every
                // find bar: each view handled `Entered` with ⇧ held,
                // which never came.
                before(&true, cx);
                cx.stop_propagation();
            }
        })
        .child(div().w(px(field_w)).child(TextControl::new(cx, field)))
        .child(div().flex_1().min_w_0().child(said.cut(true)))
        .children(steps)
        .child(Button::new("Close").on_click(move |_, cx| done(&(), cx)))
}

#[cfg(test)]
mod tests {
    use super::find_said;

    #[test]
    fn what_it_says() {
        assert_eq!(find_said("", 4, Some(0), None), "");
        assert_eq!(find_said("x", 0, None, None), "Not found");
        assert_eq!(find_said("x", 0, None, Some("3 of 38 pages".into())), "Looking… (3 of 38 pages)");
        assert_eq!(find_said("x", 90, Some(2), None), "3 of 90");
        assert_eq!(find_said("x", 90, Some(2), Some("…".into())), "3 of 90…");
    }
}
