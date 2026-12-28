//! A calendar day runs from midnight at the left to midnight at the
//! right. Both the hour marks and the entries use the same scale.

use crate::controls::art;
use olo_kit::{
    Bounds, FontWeight, Painter, Pixels, metrics as m,
    palette::{self, Palette},
    point, px, style, theme,
    widgets::charts,
};
use serde_json::Value;

const MINUTES: u32 = 24 * 60;
const MAX_SPANS: usize = 256;
const HOURS: [&str; 9] = ["00:00", "03:00", "06:00", "09:00", "12:00", "15:00", "18:00", "21:00", "24:00"];

#[derive(Hash)]
struct Span {
    start: u32,
    end: u32,
    color: [u8; 4],
    free: bool,
}

impl Span {
    fn read(value: &Value, p: &Palette) -> Option<Self> {
        let minute = |field: &str| Some(value.get(field)?.as_i64()?.clamp(0, i64::from(MINUTES)) as u32);
        let (start, end) = (minute("start")?, minute("end")?);
        if end <= start {
            return None;
        }
        let free = value.get("free").and_then(Value::as_bool).unwrap_or_default();
        let key = value.get("identity").and_then(Value::as_str).unwrap_or_default();
        let color = if free {
            p.success
        } else if key.is_empty() || key.len() > 512 {
            style::neutral_bar_rgba(p)
        } else {
            art::swatch(key, p)
        };
        Some(Self { start, end, color, free })
    }

    // A short appointment still occupies a pixel, even in the last
    // minute of the day. Adjacent entries share their rounded edge.
    fn edges(&self, width: u32) -> (u32, u32) {
        let left = position(self.start, width).min(width.saturating_sub(1));
        (left, position(self.end, width).max(left + 1).min(width))
    }
}

fn position(minute: u32, width: u32) -> u32 {
    ((u64::from(minute) * u64::from(width) + u64::from(MINUTES / 2)) / u64::from(MINUTES)) as u32
}

#[derive(Hash)]
pub(super) struct Track {
    spans: Vec<Span>,
    more: bool,
}

impl Track {
    pub(super) fn new(values: &[Value], p: &Palette) -> Self {
        let spans = values.iter().take(MAX_SPANS).filter_map(|v| Span::read(v, p)).collect();
        Self { spans, more: values.len() > MAX_SPANS }
    }

    // A project key chooses a color. Only its times belong in the agent
    // tree. The list alongside the track supplies the project names.
    pub(super) fn description(&self) -> String {
        let time = |m: u32| format!("{:02}:{:02}", m / 60, m % 60);
        let mut parts = Vec::new();
        for span in self.spans.iter().take(8) {
            let mut words = olo_kit::tr!("From {} to {}", time(span.start), time(span.end));
            if span.free {
                words.push_str(" · ");
                words.push_str(olo_kit::tr!("Free"));
            }
            parts.push(words);
        }
        if self.more || self.spans.len() > parts.len() {
            parts.push("…".into());
        }
        if parts.is_empty() { olo_kit::tr!("No entries.").to_owned() } else { parts.join(", ") }
    }

    pub(super) fn paint(&self, g: &mut Painter, bounds: Bounds<Pixels>, inline: bool) {
        if bounds.size.width <= px(4.) || bounds.size.height <= px(4.) {
            return;
        }
        let p = theme::palette();
        let inner = charts::paint_well(g, bounds, &p);
        let scale = g.scale_factor();
        let width = (f32::from(inner.size.width) * scale).round() as u32;
        let x = |at: u32| inner.left() + px(at as f32 / scale);
        let line = style::hairline(g);
        let mut bottom = inner.bottom();
        if !inline && inner.size.height >= px(2. * m::LABEL_ROW) {
            bottom = axis(g, inner, width, &p);
        }
        let top = inner.top();
        // An appointment wins over a free interval that covers the same time.
        for span in self.spans.iter().filter(|s| s.free).chain(self.spans.iter().filter(|s| !s.free)) {
            let (start, end) = span.edges(width);
            let block = Bounds::from_corners(point(x(start), top + line), point(x(end), bottom - line));
            style::fill_rect(g, block, style::c(span.color));
        }
        let room = f32::from(inner.size.width);
        if let Some(stride) = [1, 3, 6].into_iter().find(|&step| room * step as f32 >= 24. * m::SPACING) {
            for hour in (stride..24).step_by(stride) {
                let ink = style::c(p.document_text).opacity(if hour % 6 == 0 { 0.22 } else { 0.11 });
                style::vline(g, x(position(hour as u32 * 60, width)), top, bottom, ink);
            }
        }
    }
}

// The first and last labels face inward. Allow a whole label at the
// edge and half of its neighbor before choosing the tick interval.
fn label_step(room: f32, label: f32) -> Option<usize> {
    let pitch = 1.5 * label + m::CELL_INSET + m::TIGHT;
    [1, 2].into_iter().find(|&step| room * step as f32 >= 8. * pitch)
}

fn axis(g: &mut Painter, inner: Bounds<Pixels>, width: u32, p: &Palette) -> Pixels {
    let font = style::ui_font(FontWeight::NORMAL);
    let size = style::SMALL_SIZE;
    let widest = HOURS.iter().map(|&text| f32::from(style::text_width(text, size, font.clone()))).fold(0., f32::max);
    let Some(step) = label_step(f32::from(inner.size.width), widest) else { return inner.bottom() };
    let y = style::snap_coord(g, inner.bottom() - px(m::LABEL_ROW));
    let strip = Bounds::from_corners(point(inner.left(), y), inner.bottom_right());
    let ground = palette::mix(p.document_background, p.panel_background, 0.5);
    let ink = style::secondary_on(p, ground);
    style::fill_rect(g, strip, style::c(ground));
    style::hline(g, strip.left(), strip.right(), y, ink.opacity(0.25));
    olo_kit::review::own_grid(g, strip);
    for (i, &text) in HOURS.iter().enumerate().step_by(step) {
        let (x, align) = match i {
            0 => (strip.left() + px(m::CELL_INSET), style::Align::Left),
            8 => (strip.right() - px(m::CELL_INSET), style::Align::Right),
            _ => (strip.left() + px(position(i as u32 * 180, width) as f32 / g.scale_factor()), style::Align::Center),
        };
        style::label(g, x, strip.center().y, align, text, size, font.clone(), ink);
    }
    y
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_track_clips_to_the_day_and_skips_invalid_spans() {
        for p in [Palette::light(), Palette::dark()] {
            let values = [
                json!({"start":-90, "end":60, "identity":"atlas"}),
                json!({"start":60, "end":140, "free":true}),
                json!({"start":1440, "end":1600}),
                json!({"start":480, "end":420}),
                json!({"start":0, "end":0}),
                json!({"end":300}),
                json!({"start":0.25, "end":60}),
                json!({"start":1439, "end":i64::MAX}),
            ];
            let day = Track::new(&values, &p);
            assert_eq!(day.spans.len(), 3);
            assert_eq!(day.spans[0].start, 0);
            assert_eq!(day.spans[2].end, MINUTES);
            assert_eq!(day.spans[0].color, art::swatch("atlas", &p));
            assert_eq!(day.spans[1].color, p.success);
            assert_eq!(day.spans[2].color, style::neutral_bar_rgba(&p));
            for width in [1, 99, 125, 150, 175, 200, 511] {
                assert_eq!(day.spans[0].edges(width).0, 0);
                assert_eq!(day.spans[2].edges(width), (width - 1, width));
                if width > 1 {
                    assert_eq!(day.spans[0].edges(width).1, day.spans[1].edges(width).0);
                }
            }
        }
    }

    #[test]
    fn track_limits_the_work_and_keeps_project_keys_out_of_the_summary() {
        let values = vec![json!({"start":540,"end":1020,"identity":"internal-project-id"}); MAX_SPANS + 1];
        let day = Track::new(&values, &Palette::light());
        assert_eq!(day.spans.len(), MAX_SPANS);
        let text = day.description();
        assert!(text.contains("09:00") && text.contains("17:00") && text.ends_with('…'));
        assert!(!text.contains("internal-project-id"));
    }

    #[test]
    fn hour_labels_leave_room_for_the_edge_labels() {
        assert_eq!(label_step(140., 30.), None);
        assert_eq!(label_step(280., 30.), Some(2));
        assert_eq!(label_step(560., 30.), Some(1));
        for width in 100..900 {
            let width = width as f32;
            if let Some(step) = label_step(width, 32.) {
                let left_of_second = width * step as f32 / 8. - 16.;
                assert!(left_of_second >= m::CELL_INSET + 32. + m::TIGHT);
            }
        }
    }
}
