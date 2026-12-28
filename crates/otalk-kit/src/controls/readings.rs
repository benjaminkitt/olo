//! The worker sends readings and approved pictures. The kit fits the
//! labels and drawings to their wells.

mod bars;
mod breakdown;
mod day;

use super::*;
pub(super) use breakdown::{Cursor, breakdown};
use olo_kit::{
    Bounds, Corners, Pixels, RenderImage,
    widgets::{STATUS_GAP, StatusBar, charts, level_bar},
};
use std::sync::Arc;

fn values<'a>(n: &'a Node, key: &str) -> &'a [Value] {
    n.props.get(key).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

pub(super) fn bar(n: &Node, inline: bool) -> Element {
    let name = n.string("name");
    let share = n.number("share").unwrap_or_default().clamp(0., 1.);
    let mode = bars::Mode::new(n.props.get("steps").and_then(Value::as_u64), n.flag("audio"));
    let p = theme::palette();
    let accessible = !n.flag("hidden") && !n.flag("secret");
    if accessible && !inline && mode == bars::Mode::Level {
        return StatusBar::new(share).color(style::neutral_bar(&p)).label(name.to_owned()).into_element();
    }
    let key = style::key(("bar", mode, share.to_bits(), style::neutral_bar_rgba(&p), p.success, p.failure));
    let track = canvas(move |g, bounds| mode.paint(g, bounds, share)).paint_key(key).h(px(m::LABEL_ROW - STATUS_GAP)).w_full().flex_shrink_0();
    // In a toolbar the name and reading already share a row above the bar.
    let bar = if inline {
        track
    } else {
        let label = StringView::new(name.to_owned()).unlabelled().cut(true).height(m::LABEL_ROW);
        div().flex().flex_col().w_full().min_w_0().flex_shrink_0().gap(px(STATUS_GAP)).child(label).child(track)
    };
    if accessible { bar.agent("ProgressBar", name.to_owned()).agent_value(format!("{:.0}%", 100. * share)) } else { bar }
}

pub(super) fn day_track(n: &Node, inline: bool) -> Element {
    let day = day::Track::new(values(n, "spans"), &theme::palette());
    let key = style::key(("day", &day, inline));
    let value = (!n.flag("hidden") && !n.flag("secret")).then(|| match n.string("value") {
        "" => day.description(),
        text => text.to_owned(),
    });
    let height = if inline { m::LABEL_ROW - STATUS_GAP } else { m::LABEL_ROW + STATUS_GAP + m::CONTROL_HEIGHT };
    let track = canvas(move |g, b| day.paint(g, b, inline)).paint_key(key).h(px(height)).w_full().min_w_0().flex_shrink_0();
    if let Some(value) = value { track.agent("Graph", title(n)).agent_value(value) } else { track }
}

fn heading(label: &str, reading: String, selected: Option<bool>) -> Element {
    let p = theme::palette();
    let ink = selected.map_or(style::c(p.panel_text), |chosen| style::c(if chosen { p.list_selected_item_text } else { p.list_item_text }));
    let text = |s: String| StringView::new(s).unlabelled().color(ink).height(m::LABEL_ROW);
    div()
        .flex()
        .items_center()
        .gap(px(m::SPACING))
        .min_w_0()
        .flex_shrink_0()
        .child(text(label.to_owned()).cut(true).into_element().flex_1().min_w_0())
        .child(text(reading).bold(true).into_element().flex_shrink_0())
}

pub(super) fn trend(n: &Node, compact: bool) -> Element {
    let points: Vec<_> = values(n, "samples")
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let level = v.as_f64().filter(|x| *x >= 0.).map_or(f32::NAN, |x| (x.min(100.) / 100.) as f32);
            (i as f64, level)
        })
        .collect();
    let latest = points.last().map(|p| p.1).filter(|x| x.is_finite());
    let reading = latest.map_or_else(|| "…".to_owned(), |fraction| format!("{:.0}%", fraction * 100.));
    let key = style::key((points.iter().map(|p| p.1.to_bits()).collect::<Vec<_>>(), compact));
    let graph = canvas(move |g, bounds| {
        let p = theme::palette();
        let color = style::neutral_bar(&p);
        if compact && let Some(level) = latest {
            level_bar(g, bounds, level, Some(color), &p);
        } else {
            let inside = charts::paint_well(g, bounds, &p);
            let now = points.len().saturating_sub(1) as f64;
            charts::paint_trace(g, inside, &points, now, now.max(12.), color, false);
        }
    })
    .paint_key(key)
    .h(px(if compact { m::STACK } else { 2. * m::CONTROL_HEIGHT }))
    .w_full();
    div().flex().flex_col().min_w_0().gap(px(STATUS_GAP)).agent("Graph", title(n)).agent_value(reading.clone()).child(heading(n.string("name"), reading, None)).child(graph)
}

fn track(share: f32) -> Element {
    canvas(move |g, b| {
        let p = theme::palette();
        level_bar(g, b, share, Some(style::neutral_bar(&p)), &p);
    })
    .paint_key(style::key((share.to_bits(), style::neutral_bar_rgba(&theme::palette()))))
    .h(px(m::STACK))
    .w_full()
}

fn storage(n: &Node, handle: &ScrollHandle, cx: &mut Cx<Window>) -> Element {
    let labels = values(n, "labels");
    let amounts = values(n, "amounts");
    let total = amounts.iter().filter_map(Value::as_u64).map(|a| a as f64).sum::<f64>().max(n.props.get("total").and_then(Value::as_f64).unwrap_or_default()).max(1.);
    let selected = n.props.get("selected").and_then(Value::as_u64).map(|x| x as usize);
    let enabled = n.callbacks.contains_key("select");
    let accessible = !n.flag("hidden") && !n.flag("secret");
    let rows = labels.iter().zip(amounts).enumerate().map(|(i, (label, amount))| {
        let p = theme::palette();
        let label = label.as_str().unwrap_or_default();
        let bytes = amount.as_u64().unwrap_or_default();
        let share = (bytes as f64 / total) as f32;
        let reading = olo_kit::files::format_size(bytes);
        let chosen = selected == Some(i);
        let mut row = div().flex().flex_col().min_w_0().p(px(m::CELL_INSET)).gap(px(STATUS_GAP)).flex_shrink_0();
        if accessible {
            row = row.agent("ListItem", label.to_owned()).agent_selected(Some(chosen)).agent_clickable(enabled).agent_value(reading.clone());
        }
        row = row.child(heading(label, reading, Some(chosen))).child(track(share));
        if chosen {
            row = row.bg(style::c(p.list_selected_background));
        }
        if enabled {
            let key = n.key.clone();
            let label = label.to_owned();
            row = row.on_click(cx.listener(move |w: &mut Window, e: &ClickEvent, cx| {
                if e.standard_click() {
                    cx.stop_propagation();
                    let pick = gestures::BreakdownPick::Index { label: label.clone(), amount: bytes, group: None, key: None };
                    w.invoke_guarded(&key, "select", vec![Value::from(i)], gestures::Guard::Breakdown(pick), cx);
                }
            }));
        }
        row
    });
    let mut well = ScrollView::new(handle).background(theme::palette().list_background).children(rows).into_element();
    if enabled && !labels.is_empty() {
        let key = n.key.clone();
        let last = labels.len() - 1;
        let index = selected.unwrap_or_default().min(last);
        well = well.tab_stop().focusable().on_key_down(cx.listener(move |w: &mut Window, e: &KeyDownEvent, cx| {
            if e.keystroke.composing || e.keystroke.modifiers.platform || e.keystroke.modifiers.alt {
                return;
            }
            let next = match e.keystroke.key.as_str() {
                "up" => index.saturating_sub(1),
                "down" => (index + 1).min(last),
                "home" => 0,
                "end" => last,
                _ => return,
            };
            cx.stop_propagation();
            w.invoke(&key, "select", vec![next.into()], cx);
        }));
    }
    well
}

fn fit(inside: Bounds<Pixels>, image: &RenderImage, maximum: f32) -> Option<Bounds<Pixels>> {
    let size = image.size(0);
    let width = size.width.0.max(1) as f32;
    let height = size.height.0.max(1) as f32;
    let ratio = (f32::from(inside.size.width) / width).min(f32::from(inside.size.height) / height).min(maximum);
    if ratio <= 0. {
        return None;
    }
    let size = olo_kit::size(px(width * ratio), px(height * ratio));
    let origin = point(inside.center().x - size.width / 2., inside.center().y - size.height / 2.);
    Some(Bounds::new(origin, size))
}

pub(super) fn preview(n: &Node, image: Option<Arc<RenderImage>>) -> Element {
    let token = n.string("token");
    let asset = token.starts_with("assets/");
    let empty = token.is_empty();
    let key = style::key((asset, empty, image.as_ref().map(|i| i.id.0)));
    let picture = canvas(move |g, frame| {
        let p = theme::palette();
        let inside = if asset { frame } else { charts::paint_well(g, frame, &p) };
        if let Some(image) = image.as_ref() {
            let maximum = if asset { 1. } else { 1. / g.scale_factor() };
            if let Some(bounds) = fit(inside, image, maximum) {
                let _ = g.paint_image(bounds, Corners::default(), image.clone(), 0, false);
            }
        } else {
            let label = if asset {
                "Image unavailable"
            } else if empty {
                "Nothing captured yet"
            } else {
                "Capture unavailable"
            };
            style::label_fit(
                g,
                inside.center().x,
                inside.center().y,
                style::Align::Center,
                label,
                style::PLAIN_SIZE,
                style::ui_font(olo_kit::FontWeight::NORMAL),
                style::c(if asset { p.panel_text } else { p.list_item_text }),
                inside.size.width,
            );
        }
    })
    .paint_key(key)
    .size_full();
    div().flex().min_w_0().min_h_0().child(picture)
}

#[test]
fn picture_fit_preserves_the_center_and_aspect_in_tall_and_wide_slots() {
    use olo_kit::size;
    let image = RenderImage::new([image::Frame::new(image::RgbaImage::new(120, 160))]);
    let slot = |w, h| Bounds::new(point(px(7.), px(13.)), size(px(w), px(h)));
    assert!(fit(slot(0., 20.), &image, 1.).is_none());
    for (room, limit, width, height) in [(slot(60., 200.), 1., 60., 80.), (slot(300., 40.), 1., 30., 40.), (slot(300., 240.), 1., 120., 160.), (slot(300., 240.), 0.5, 60., 80.)] {
        let fitted = fit(room, &image, limit).unwrap();
        assert_eq!(fitted.center(), room.center());
        assert_eq!(fitted.size, size(px(width), px(height)));
    }
}
