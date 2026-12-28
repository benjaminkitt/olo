//! Object drawings and group marks are part of the control that owns them.
//! The visible label stays in the control tree even when the drawing folds.

use super::*;
use olo_kit::palette::{Hue, Palette};

pub(super) fn subject(name: &str) -> Option<&'static str> {
    Some(match name {
        "time" => "otalk-hours",
        "invoice" => "otalk-invoice",
        "task" => "todo",
        "event" => "calendar",
        "file" => "document",
        "folder" | "project" => "folder",
        "mail" => "mail",
        "availability" => "otalk-available",
        "departure" => "otalk-train",
        "length" => "ruler",
        "mass" => "otalk-weight",
        "temperature" => "otalk-thermometer",
        "voice" => "microphone",
        "music" => "otalk-note",
        "film" => "video",
        "effects" => "otalk-effects",
        "study" => "otalk-cards",
        "counter" => "otalk-counter",
        "sound" => "sound",
        "search" => "query",
        "notes" => "styled-edit",
        "photo" => "image",
        _ => return None,
    })
}

pub(super) fn picture(name: &str, size: f32) -> Element {
    let name = name.to_owned();
    let key = style::key((&name, size.to_bits()));
    canvas(move |g, b| {
        icons::paint(g, b, &name);
    })
    .paint_key(key)
    .size(px(size))
    .flex_shrink_0()
    .into_element()
}

// Text snaps its baseline first. At a fractional scale, centering a
// drawing in the row independently can put it one pixel above the text.
pub(super) fn beside_text(name: &str, size: f32, font: f32, height: f32) -> Element {
    let name = name.to_owned();
    let key = style::key((&name, size.to_bits(), font.to_bits()));
    canvas(move |g, b| {
        let y = style::baseline_at(g, b.center().y, font) - px(font * style::CAP_HEIGHT / 2.);
        let rect = style::snap_centred(g, point(b.center().x, y), size, size);
        icons::paint(g, rect, &name);
    })
    .paint_key(key)
    .w(px(size))
    .h(px(height.max(size)))
    .flex_shrink_0()
    .into_element()
}

pub(super) fn alongside(item: Element, icon: &str, size: f32) -> Element {
    div().flex().min_w_0().items_center().gap(px(m::SPACING)).child(picture(icon, size)).child(item)
}

// The same project can appear in a day track, a list and a second app.
// Hash the stable key, so a rename, sort or translation keeps its hue.
pub(super) fn swatch(key: &str, p: &Palette) -> [u8; 4] {
    const COLORS: [Hue; 6] = [Hue::Blue, Hue::Teal, Hue::Purple, Hue::Orange, Hue::Pink, Hue::Brown];
    let hash = key.bytes().fold(2166136261_u32, |h, b| (h ^ u32::from(b)).wrapping_mul(16777619));
    p.hue(COLORS[hash as usize % COLORS.len()])
}

pub(super) fn mark(n: &Node, selected: bool) -> Option<Element> {
    let p = theme::palette();
    let state = n.string("state");
    let check = state == "complete";
    let color = match state {
        "complete" => p.success,
        "warning" => olo_kit::widgets::WARNING_AMBER,
        "error" => p.failure,
        _ if !n.string("identity").is_empty() => swatch(n.string("identity"), &p),
        _ => return None,
    };
    let ink = if selected { p.list_selected_item_text } else { p.list_item_text };
    let dot = matches!(state, "warning" | "error");
    Some(
        canvas(move |g, b| {
            if check {
                let mark = style::snap_centred(g, b.center(), 14., 14.);
                style::check_mark(g, mark, style::c(if selected { ink } else { color }));
            } else if dot {
                style::dot(g, b.center(), 9., style::c(color));
            } else {
                let bounds = style::snap_centred(g, b.center(), 10., 10.);
                style::fill_rect(g, bounds, style::c(color));
                style::frame_rect(g, bounds, style::c(ink));
            }
        })
        .paint_key(style::key((ink, color, check, dot, selected)))
        .size(px(14.))
        .flex_shrink_0()
        .into_element(),
    )
}
