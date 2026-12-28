//! Keep the same width when a number crosses zero or gains a digit.

use super::*;
use olo_kit::{FontWeight, widgets::buttons::step_button};

fn field_width(n: &Node) -> f32 {
    let digits = ["from", "to"].iter().filter_map(|&key| n.props.get(key)?.as_i64()).map(|v| v.to_string().len()).max().unwrap_or(1).max(2);
    // Leave room for one more digit while correcting an entry such
    // as 1000 in a field that accepts up to 999.
    let text = style::text_width("0".repeat(digits + 1), style::PLAIN_SIZE, style::mono_font(FontWeight::NORMAL));
    f32::from(text).ceil() + 2. * m::TEXT_INSET + m::TIGHT
}

pub(super) fn width(n: &Node) -> f32 {
    field_width(n) + 2. * (m::CONTROL_HEIGHT + m::TIGHT)
}

pub(super) fn draw(n: &Node, inputs: &Inputs, cx: &mut Cx<Window>) -> Element {
    let field = inputs.stepper_field(n, cx).w(px(field_width(n))).min_w_0().flex_shrink_0();
    let [less, more] = n.children.as_slice() else { return field };
    let button = |increase: bool| {
        let part = if increase { more } else { less };
        let target = n.key.clone();
        let mut face = step_button(part.key.clone(), increase).enabled(inputs.can_step(n, increase, cx));
        if !n.flag("hidden") {
            face = face.agent("Button", part.label().to_owned(), None).tip(part.label().to_owned());
        }
        face.on_click(cx.listener(move |w: &mut Window, event: &ClickEvent, cx| {
            if event.standard_click() {
                cx.stop_propagation();
                w.step_entry(&target, increase, cx);
            }
        }))
    };
    div().flex().items_center().flex_shrink_0().gap(px(m::TIGHT)).child(button(false)).child(field).child(button(true))
}
