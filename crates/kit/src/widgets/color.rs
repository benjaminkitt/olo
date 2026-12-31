//! BColorControl: grey, red, green and blue ramps from black, each with
//! a marker you click or drag (grey sets all three; the lane pressed in
//! keeps the drag, wherever it wanders), and Red/Green/Blue number fields
//! beside them, their text following the colour unless being typed in.
//! [`ColorWell`] is its sample.
//!
//! Give each control in a view its own id, for example
//! `ColorControl::new("accent", rgb).on_change(..).build(cx)`.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use olo_interface::{
    Bounds, Child, Cx, Element, Hsla, InteractiveElement as _, IntoElement, MouseButton, Painter, ParentElement as _, Pixels, SharedString, Styled as _, View, WindowCx, agent, canvas, div, point, px,
    rgb as hex,
};
use olo_kit_base::metrics as m;

use super::{TextControl, TextField, TextFieldEvent, divider_for};
use crate::{style, theme};

const LABELS: [&str; 3] = ["Red:", "Green:", "Blue:"];
/// The well has room for three digits and both text insets.
const VALUE_WIDTH: f32 = 40.0;
/// Three rows of fields: the control's height.
fn height() -> f32 {
    3.0 * m::CONTROL_HEIGHT + 2.0 * m::TIGHT
}

type OnChange = Rc<dyn Fn(&[u8; 3], &mut WindowCx)>;

/// The view keeps its three fields across redraws. Typing in any field
/// calls the most recent handler. A drag stays in the lane it started in.
struct ColorState {
    fields: [Child<TextField>; 3],
    lane: Cell<Option<usize>>,
    rgb: Cell<[u8; 3]>,
    on_change: RefCell<Option<OnChange>>,
}

pub struct ColorControl {
    id: SharedString,
    rgb: [u8; 3],
    ramp_width: f32,
    enabled: bool,
    on_change: Option<OnChange>,
}

impl ColorControl {
    pub fn new(id: impl Into<SharedString>, rgb: [u8; 3]) -> Self {
        ColorControl { id: id.into(), rgb, ramp_width: 256.0 + 4.0, enabled: true, on_change: None }
    }

    /// The width to reserve beside the ramps for all three labeled fields.
    pub fn fields_width() -> f32 {
        (divider_for(&LABELS) + VALUE_WIDTH).max(96.0)
    }

    /// Preferred width of the ramps. In a narrower row the ramps shrink
    /// so the three fields keep their full width.
    pub fn ramp_width(mut self, w: f32) -> Self {
        self.ramp_width = w;
        self
    }

    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }

    /// Told each new colour, as a marker is dragged or a number typed
    /// (`cx.msg_with(|rgb: &[u8; 3]| Msg::Colour(*rgb))`).
    pub fn on_change(mut self, f: impl Fn(&[u8; 3], &mut WindowCx) + 'static) -> Self {
        self.on_change = Some(Rc::new(f));
        self
    }

    /// Builds the control with the fields its view keeps under this id.
    pub fn build<V: View>(self, cx: &mut Cx<V>) -> Element {
        let ColorControl { id, rgb, ramp_width, enabled, on_change } = self;
        let mut first = false;
        let state = cx.keyed_view_state(id, |cx| {
            first = true;
            ColorState { fields: std::array::from_fn(|_| cx.new_view(|_| TextField::new().max_len(3))), lane: Cell::new(None), rgb: Cell::new(rgb), on_change: RefCell::new(None) }
        });
        // Subscribe only when creating the fields. A hidden control keeps them.
        if first {
            for i in 0..3 {
                let typed = Rc::downgrade(&state);
                cx.subscribe_to(&state.fields[i], move |e: &TextFieldEvent, cx| {
                    let Some(st) = typed.upgrade() else { return };
                    if !matches!(e, TextFieldEvent::Changed) {
                        return;
                    }
                    let Ok(v) = st.fields[i].read(cx).text().trim().parse::<u32>() else { return };
                    let mut rgb = st.rgb.get();
                    rgb[i] = v.min(255) as u8;
                    let f = st.on_change.borrow().clone();
                    if rgb != st.rgb.get()
                        && let Some(f) = f
                    {
                        st.rgb.set(rgb);
                        f(&rgb, cx);
                    }
                });
            }
        }
        // The fields follow the colour unless one is being typed in.
        state.rgb.set(rgb);
        *state.on_change.borrow_mut() = on_change;
        for (i, field) in state.fields.iter().enumerate() {
            let focused = field.is_focused(cx);
            field.update(cx, |f, cx| {
                if !focused && f.text() != rgb[i].to_string() {
                    f.set_text(rgb[i].to_string(), cx);
                }
                f.set_enabled(enabled, cx);
            });
        }
        // The value under the pointer at `x`, the ramps at `b`.
        let value_at = |b: Bounds<Pixels>, x: Pixels, scale: f32| {
            let line = 2.0 * style::line_pixels(scale) / scale;
            let (left, width) = (f32::from(b.left()) + line, f32::from(b.size.width) - 2.0 * line);
            (((f32::from(x) - left) / (width - 1.0)).clamp(0.0, 1.0) * 255.0).round() as u8
        };
        let set = {
            let st = state.clone();
            move |lane: usize, v: u8, cx: &mut WindowCx| {
                let mut to = rgb;
                match lane {
                    0 => to = [v; 3],
                    l => to[l - 1] = v,
                }
                let f = st.on_change.borrow().clone();
                if to != rgb
                    && let Some(f) = f
                {
                    f(&to, cx);
                }
            }
        };
        // A pane can end up narrower than its first measurement. Keep room
        // for the sunken border and the two ends of the draggable ramp.
        let mut ramps = canvas(move |g, b| paint_ramps(g, b, rgb, enabled)).paint_key(style::key((rgb, enabled))).w(px(ramp_width)).min_w(px(m::TIGHT)).h(px(height())).flex_shrink();
        if enabled {
            let (down, moved, up) = (state.clone(), state.clone(), state.clone());
            let (pressed, dragged) = (set.clone(), set);
            ramps = ramps
                .on_mouse_down(MouseButton::Left, move |e, cx| {
                    let b = cx.listener_bounds();
                    let lane = (0..4).find(|i| e.position.y < lanes(b, cx.scale_factor())[*i].bottom()).unwrap_or(3);
                    down.lane.set(Some(lane));
                    pressed(lane, value_at(b, e.position.x, cx.scale_factor()), cx);
                })
                .on_drag_move(move |e, cx| {
                    if !e.dragging() {
                        return;
                    }
                    if let Some(lane) = moved.lane.get() {
                        dragged(lane, value_at(cx.listener_bounds(), e.position.x, cx.scale_factor()), cx);
                    }
                })
                .on_window_mouse_up(move |_, _| up.lane.set(None));
        }
        let width = Self::fields_width();
        let numbers = div()
            .flex()
            .flex_col()
            .gap(px(m::TIGHT))
            .w(px(width))
            .flex_shrink_0()
            .children(state.fields.iter().zip(LABELS).map(|(f, label)| TextControl::new(cx, f).label(label).divider(width - VALUE_WIDTH).width(width).into_element()).collect::<Vec<_>>());
        div().flex().flex_row().min_w_0().gap(px(m::SPACING)).child(ramps).child(numbers)
    }
}

/// The four lanes in the ramps' bounds `b`: whole device pixels tall,
/// the last taking what's left.
fn lanes(b: Bounds<Pixels>, s: f32) -> [Bounds<Pixels>; 4] {
    let line = 2.0 * style::line_pixels(s) / s;
    let snap = |v: Pixels| px((f32::from(v) * s).round() / s);
    let inner = Bounds::from_corners(point(snap(b.left()) + px(line), snap(b.top()) + px(line)), point(snap(b.right()) - px(line), snap(b.bottom()) - px(line)));
    let row = (f32::from(inner.size.height) * s / 4.0).floor() / s;
    std::array::from_fn(|i| {
        let top = inner.top() + px(i as f32 * row);
        let bottom = if i == 3 { inner.bottom() } else { top + px(row) };
        Bounds::from_corners(point(inner.left(), top), point(inner.right(), bottom))
    })
}

fn paint_ramps(g: &mut Painter, b: Bounds<Pixels>, rgb: [u8; 3], enabled: bool) {
    let p = theme::palette();
    let s = g.scale_factor();
    let lanes = lanes(b, s);
    let ends: [Hsla; 4] = [hex(0xffffff).into(), hex(0xff0000).into(), hex(0x00ff00).into(), hex(0x0000ff).into()];
    let black: Hsla = hex(0x000000).into();
    for (i, lane) in lanes.iter().enumerate() {
        let end = if enabled { ends[i] } else { ends[i].opacity(0.4) };
        style::hgradient(g, *lane, black, end);
        // The marker: where the value is (grey only when it is one).
        let v = match i {
            0 if rgb[0] == rgb[1] && rgb[1] == rgb[2] => Some(rgb[0]),
            0 => None,
            l => Some(rgb[l - 1]),
        };
        if let Some(v) = v {
            // A black line with a white one either side, on device pixels.
            let line = style::hairline(g);
            let x = px(((f32::from(lane.left()) + v as f32 / 255.0 * f32::from(lane.size.width - line)) * s).floor() / s);
            let mark = Bounds::from_corners(point(x - line, lane.top()), point(x + line * 2.0, lane.bottom()));
            style::fill_rect(g, mark, hex(0xffffff).into());
            style::vline(g, x, lane.top(), lane.bottom(), black);
        }
    }
    style::sunken(g, b, &p, false);
    g.agent(agent::Node {
        role: "ColorWell",
        name: Some("Color".into()),
        value: Some(format!("{} {} {}", rgb[0], rgb[1], rgb[2]).into()),
        bounds: b,
        enabled,
        clickable: enabled,
        ..Default::default()
    });
}

/// A colour swatch in a sunken well (BColorControl's sample).
pub struct ColorWell {
    color: Hsla,
    size: f32,
}

impl ColorWell {
    /// `size` points square.
    pub fn new(color: Hsla, size: f32) -> Self {
        ColorWell { color, size }
    }
}

impl IntoElement for ColorWell {
    fn into_element(self) -> Element {
        let color = self.color;
        canvas(move |g, b| style::paint_swatch(g, b, color, &theme::palette())).paint_key(style::key(style::ink_key(Some(color)))).w(px(self.size)).h(px(self.size)).flex_shrink_0()
    }
}

/// The control's height (three rows of fields), for a well beside it.
pub fn color_control_height() -> f32 {
    height()
}

#[cfg(all(test, feature = "lint"))]
mod tests {
    use super::*;
    use crate::{WindowOptions, lint, open_window};

    struct Picker([u8; 3]);

    impl View for Picker {
        type Message = ();

        fn body(&mut self, cx: &mut Cx<Self>) -> Element {
            let picker = ColorControl::new("paint", self.0).ramp_width(116.).on_change(cx.listener(|view, rgb: &[u8; 3], cx| {
                view.0 = *rgb;
                cx.invalidate();
            }));
            div().size_full().p(px(m::WINDOW_INSET)).child(picker.build(cx))
        }
    }

    #[test]
    fn side_by_side_previews_keep_their_own_rgb_fields_and_edits() {
        struct Comparison([Child<Picker>; 2]);

        impl View for Comparison {
            type Message = ();

            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                div().size_full().flex().flex_row().children(self.0.iter().map(|p| div().w(px(256.)).h_full().child(p.element())))
            }
        }

        let _lint = lint::Lint::new();
        let window = open_window(WindowOptions::new("Comparison", 512., 116.), |cx| Comparison([cx.new_view(|_| Picker([26, 98, 214])), cx.new_view(|_| Picker([9, 102, 75]))]));
        let nodes = || lint::drawn(&window, |cx| crate::agent::tree(cx).nodes);
        let fields = |left: bool| {
            let mut fields: Vec<_> = nodes().into_iter().filter(|n| n.role == "TextInput" && (n.x < 256.) == left).collect();
            fields.sort_by(|a, b| a.y.total_cmp(&b.y));
            fields.into_iter().map(|n| n.value.unwrap().parse::<u8>().unwrap()).collect::<Vec<_>>()
        };
        assert_eq!(fields(true), [26, 98, 214]);
        assert_eq!(fields(false), [9, 102, 75]);

        let well = nodes().into_iter().find(|n| n.role == "ColorWell" && n.x < 256.).unwrap();
        let red = point(px(well.x + well.width * 0.5), px(well.y + well.height * 0.375));
        for down in [true, false] {
            lint::drawn(&window, move |cx| cx.headless_button(red, MouseButton::Left, down)).recv_timeout(lint::DRAWN_GUARD).unwrap();
        }
        let left = fields(true);
        assert!((120..=136).contains(&left[0]));
        assert_eq!(left[1..], [98, 214]);
        assert_eq!(fields(false), [9, 102, 75]);
        window.close();
    }

    #[test]
    fn portuguese_rgb_fields_line_up_and_fit_three_digits_in_paint() {
        crate::test_language::in_language("pt-BR", || {
            let _lint = lint::Lint::new();
            let window = open_window(WindowOptions::new("Paint", 256., 116.), |_| Picker([255, 180, 128]));
            for scale in [1., 1.25, 1.5, 1.75, 2.] {
                lint::drawn(&window, move |cx| cx.set_headless_scale(scale));
                lint::until_drawn(&window, "the scaled RGB fields", move |_, cx| cx.scale_factor() == scale);
                let fields: Vec<_> = lint::nodes(&window).into_iter().filter(|n| n.role == "TextInput").collect();
                assert_eq!(fields.len(), 3);
                let right = 256. - m::WINDOW_INSET - m::TEXT_INSET;
                for field in &fields {
                    assert_eq!(field.x, fields[0].x, "{scale}×");
                    assert!(field.width >= 24. && (field.x + field.width - right).abs() <= 1., "{field:?} at {scale}×");
                }
            }
            window.close();
        });
    }
}
