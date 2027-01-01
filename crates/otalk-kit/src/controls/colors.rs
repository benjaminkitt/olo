//! ColorPicker keeps the input opacity in both presentations.

mod plane;

use super::*;
pub(super) use plane::Selection;

fn rgba(n: &Node) -> Option<[u8; 4]> {
    let hex = n.string("color").strip_prefix('#').filter(|v| v.len() == 6 || v.len() == 8)?;
    u32::from_str_radix(hex, 16).ok().map(|v| if hex.len() == 6 { (v << 8) | 255 } else { v }).map(u32::to_be_bytes)
}

fn hex([r, g, b, a]: [u8; 4]) -> String {
    if a == 255 { format!("#{r:02x}{g:02x}{b:02x}") } else { format!("#{r:02x}{g:02x}{b:02x}{a:02x}") }
}

pub(super) fn side(short: bool) -> f32 {
    if short { 2. * m::CONTROL_HEIGHT } else { 3. * m::CONTROL_HEIGHT + 2. * m::TIGHT }
}

const MIN_RAMP: f32 = 40.;

pub(super) fn natural_width() -> f32 {
    (olo_kit::widgets::ColorControl::fields_width() + m::SPACING + MIN_RAMP).max(160.)
}

pub(super) fn draw(n: &Node, flow: Flow<'_>, pick: &Selection, cx: &mut Cx<Window>) -> Element {
    let Some(color @ [r, g, b, a]) = rgba(n) else { return div().hidden() };
    if n.flag("plane") {
        return plane::draw(n, color, pick, side(flow.compact_plane()), cx);
    }
    let key = n.key.clone();
    let width = (flow.width - olo_kit::widgets::ColorControl::fields_width() - m::SPACING).clamp(MIN_RAMP, 260.);
    olo_kit::widgets::ColorControl::new(key.clone(), [r, g, b])
        .ramp_width(width)
        .enabled(n.callbacks.contains_key("change") && !n.flag("disabled"))
        .on_change(cx.listener(move |w: &mut Window, rgb: &[u8; 3], cx| {
            let [r, g, b] = *rgb;
            w.invoke(&key, "change", vec![hex([r, g, b, a]).into()], cx);
        }))
        .build(cx)
}
