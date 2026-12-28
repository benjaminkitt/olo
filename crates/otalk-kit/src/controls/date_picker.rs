//! The same field and calendar button stay in place when the form folds
//! the month into a popup.

use super::*;
use olo_kit::widgets::{button_face, control, inline_error, month};

// Panel edges survive a render or a resize that leaves them in place.
// A picker can arrive later, when the pane has no new bounds to report.
#[derive(Default)]
pub(super) struct Layout {
    measured: HashMap<String, Size>,
    pub(super) single: bool,
    pending: bool,
}

#[derive(Clone, Copy, PartialEq)]
struct Size {
    bottom: f32,
    width: f32,
    inline: bool,
}

fn fits(available: f32, width: f32, inline: bool) -> bool {
    // The current month is already counted in the height of the form.
    // Allow one point for snapping the edges on fractional scales.
    width >= month::WIDTH && if inline { available >= 0. } else { available >= month::HEIGHT + m::TIGHT + 1. }
}

impl Layout {
    pub(super) fn is_empty(&self) -> bool {
        self.measured.is_empty()
    }

    pub(super) fn retain(&mut self, live: &HashSet<&str>) {
        self.measured.retain(|k, _| live.contains(k.as_str()));
    }

    pub(super) fn measured(&mut self, key: &str, b: &olo_kit::Bounds<olo_kit::Pixels>, inline: bool, cx: &mut Cx<Window>) {
        let next = Size { bottom: f32::from(b.bottom()), width: f32::from(b.size.width), inline };
        if self.measured.get(key) == Some(&next) {
            return;
        }
        self.measured.insert(key.to_owned(), next);
        if self.single && !std::mem::replace(&mut self.pending, true) {
            let laid = cx.listener(|w: &mut Window, _: &(), cx| {
                w.controls.month.pending = false;
                cx.invalidate();
            });
            cx.after_bounds(move |cx| laid(&(), cx));
        }
    }

    pub(super) fn available(&self, pane: &Node, last: &Node, inset: f32) -> Option<f32> {
        let pad = pane.number("pad_bottom").or_else(|| pane.number("pad_y")).or_else(|| pane.number("pad")).unwrap_or(inset);
        let margin = last.number("margin_bottom").or_else(|| last.number("margin_y")).or_else(|| last.number("margin")).unwrap_or(0.);
        Some(self.measured.get(&pane.key)?.bottom - pad - self.measured.get(&last.key)?.bottom - margin)
    }

    pub(super) fn inline(&self, field: &Node, available: Option<f32>) -> bool {
        self.single
            && !["height", "max_height", "fill_height"].iter().any(|key| field.number(key).is_some())
            && available.is_some_and(|space| self.measured.get(&field.key).is_some_and(|size| fits(space, size.width, size.inline)))
    }
}

pub(super) fn contains(node: &Node) -> bool {
    !node.flag("away") && (node.kind == "DatePicker" || node.children.iter().any(contains))
}

pub(super) fn width() -> f32 {
    month::WIDTH
}

pub(super) fn draw(node: &Node, inputs: &Inputs, inline: bool, problem: bool, cx: &mut Cx<Window>) -> Element {
    let enabled = node.callbacks.contains_key("change");
    let mut button = control(format!("{}/calendar", node.key), m::CONTROL_HEIGHT, m::CONTROL_HEIGHT, |g, b, state| {
        button_face(g, b, state);
        let icon = style::snap_centred(g, b.center(), 16., 16.);
        icons::paint(g, icon, "calendar");
    })
    .look("calendar")
    .enabled(enabled);
    if !node.flag("hidden") {
        let name = olo_kit::tr!("Calendar for {}", node.label());
        button = button.agent("Button", name.clone(), None).tip(name);
    }
    let target = node.key.clone();
    let button = button.on_click(cx.listener(move |w: &mut Window, event: &ClickEvent, cx| {
        if event.standard_click() {
            cx.stop_propagation();
            w.enter_month(&target, inline, cx);
        }
    }));
    let (field, error, confirm) = inputs.date_entry(node, problem, cx);
    let key = node.key.clone();
    let row = div().flex().items_center().min_w_0().gap(px(m::TIGHT)).child(field.flex_1().min_w_0()).child(button).on_key_down(cx.listener(move |w: &mut Window, event: &KeyDownEvent, cx| {
        let k = &event.keystroke;
        let mods = k.modifiers;
        if enabled && !k.composing && k.key == "down" && mods.alt && !mods.control && !mods.shift && !mods.platform && !mods.function {
            cx.stop_propagation();
            if !event.is_held {
                w.enter_month(&key, inline, cx);
            }
        }
    }));
    let mut group = div().min_w_0().flex().flex_col().gap(px(m::TIGHT)).child(row);
    if let Some(error) = error {
        group = group.child(if node.flag("hidden") { olo_kit::widgets::views::inline_error_unlabelled(error) } else { inline_error(error) });
    } else if confirm {
        let text = olo_kit::tr!("Press Enter to use this date.");
        let hint = StringView::new(text).dim(true).wrap(true).unlabelled().into_element();
        group = group.child(if node.flag("hidden") { hint } else { hint.agent("Status", text) });
    }
    if let Some(grid) = inputs.date_month(node, inline, cx) {
        group = group.child(div().flex().items_start().child(grid));
    }
    let field = node.key.clone();
    group
        .flex_shrink_0()
        .on_click(|e, cx| {
            if matches!(e, ClickEvent::Mouse(_)) {
                cx.stop_propagation();
            }
        })
        .on_bounds_changed(cx.listener(move |w: &mut Window, b, cx| w.controls.month.measured(&field, b, inline, cx)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_month_needs_a_full_column_and_must_leave_the_action_bar_inside_the_panel() {
        let space = month::HEIGHT + m::TIGHT;
        assert!(!fits(space + 20., month::WIDTH - 1., false));
        assert!(fits(space + 1., month::WIDTH, false));
        assert!(!fits(space - 1., month::WIDTH, false));
        assert!(fits(0., month::WIDTH, true));
        assert!(!fits(-1., month::WIDTH, true));
    }
}
