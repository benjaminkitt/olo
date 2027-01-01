//! Foreground, gradient endpoint and editable GIMP palette swatches.

use std::{
    cell::RefCell,
    io::Read,
    path::Path,
    sync::{Arc, atomic::AtomicBool},
};

use olo_kit::{
    Bounds, Cx, Element, InteractiveElement as _, IntoElement as _, ParentElement as _, Pixels, Point, RenderImage, Styled as _, div,
    files::{
        Identity,
        entry::{Entry, System},
    },
    metrics as m,
    parts::Part,
    pictures, point, px, style,
    widgets::{Button, ColorControl, ColorWell, Slider, StringView, heading},
};
use serde::{Deserialize, Serialize};

use super::{
    Workspace,
    bitmap::check,
    controls::{COLORS, hex, opaque},
    files::Purpose,
};

#[derive(Clone, Serialize, Deserialize)]
pub struct Palette {
    pub colors: Vec<[u8; 3]>,
    pub secondary: [u8; 3],
    pub recent: Vec<[u8; 3]>,
    pub index: usize,
    hue: f32,
}

impl Default for Palette {
    fn default() -> Self {
        Self { colors: COLORS.to_vec(), secondary: [255; 3], recent: Vec::new(), index: 12, hue: 219. }
    }
}

impl Palette {
    pub fn valid(&self) -> bool {
        !self.colors.is_empty() && self.colors.len() <= 64 && self.recent.len() <= 8 && self.index < self.colors.len() && (0. ..=360.).contains(&self.hue)
    }
    pub fn remember(&mut self, color: [u8; 3]) {
        self.recent.retain(|c| *c != color);
        self.recent.insert(0, color);
        self.recent.truncate(8);
    }

    pub fn load(path: &Path, stop: &AtomicBool) -> Result<Vec<[u8; 3]>, String> {
        const BAD: &str = "Choose a GIMP palette with up to 64 colors.";
        check(stop)?;
        let entry = Entry::open_to_read(path).map_err(|e| e.to_string())?.ok_or(BAD)?;
        let mut data = String::new();
        entry.read_file().map_err(|e| e.to_string())?.take(65537).read_to_string(&mut data).map_err(|_| BAD)?;
        if data.len() > 65536 {
            return Err(BAD.into());
        }
        let mut lines = data.lines();
        if lines.next().map(str::trim) != Some("GIMP Palette") {
            return Err(BAD.into());
        }
        let mut colors = Vec::new();
        for line in lines.map(str::trim) {
            check(stop)?;
            if line.is_empty() || line.starts_with('#') || line.starts_with("Name:") || line.starts_with("Columns:") {
                continue;
            }
            let mut parts = line.split_whitespace();
            let mut channel = || parts.next().and_then(|s| s.parse::<u8>().ok()).ok_or(BAD);
            colors.push([channel()?, channel()?, channel()?]);
            if colors.len() > 64 {
                return Err(BAD.into());
            }
        }
        if colors.is_empty() {
            return Err(BAD.into());
        }
        Ok(colors)
    }

    pub fn save(&self, path: &Path, id: Option<Identity>, stop: &AtomicBool) -> Result<(), String> {
        check(stop)?;
        let bad = "Choose a name ending in “.gpl”.";
        if !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("gpl")) {
            return Err(bad.into());
        }
        let entry = if id.is_some() {
            Entry::open(path).map_err(|e| e.to_string())?.ok_or("The destination no longer exists.")?
        } else {
            Entry::leaf(path.parent().ok_or(bad)?, path.file_name().ok_or(bad)?).map_err(|e| e.to_string())?
        };
        if id.is_some() && !entry.writable() {
            return Err("This file is read-only. Use Save As to choose another file.".into());
        }
        let mut data = String::from("GIMP Palette\nName: Paint\nColumns: 8\n#\n");
        for color in &self.colors {
            let [r, g, b] = color;
            data.push_str(&format!("{r:3} {g:3} {b:3}\t{}\n", hex(*color)));
        }
        let mut draft = entry.draft(0o600).map_err(|e| e.to_string())?;
        draft.write(data.as_bytes()).map_err(|e| e.to_string())?;
        draft.seal(None).map_err(|e| e.to_string())?;
        check(stop)?;
        match id {
            Some(id) => entry.replace(draft, &id, &System),
            None => entry.put_new(draft, &System),
        }
        .map_err(|_| "Paint couldn’t save the palette. Choose another file.")?;
        Ok(())
    }
}

fn rgb(h: f32, s: f32, v: f32) -> [u8; 3] {
    let c = v * s;
    let x = c * (1. - ((h / 60.).rem_euclid(2.) - 1.).abs());
    let channels = match (h / 60.) as i32 {
        0 | 6 => [c, x, 0.],
        1 => [x, c, 0.],
        2 => [0., c, x],
        3 => [0., x, c],
        4 => [x, 0., c],
        _ => [c, 0., x],
    };
    channels.map(|a| ((a + v - c) * 255.).round() as u8)
}

fn hsv(color: [u8; 3], fallback: f32) -> [f32; 3] {
    let [r, g, b] = color.map(|x| f32::from(x) / 255.);
    let v = r.max(g).max(b);
    let d = v - r.min(g).min(b);
    if d == 0. {
        return [fallback, 0., v];
    }
    let hue = if v == r {
        (g - b) / d
    } else if v == g {
        2. + (b - r) / d
    } else {
        4. + (r - g) / d
    };
    [hue.rem_euclid(6.) * 60., d / v, v]
}

fn wheel(edge: u32) -> Option<Arc<RenderImage>> {
    thread_local! {static WHEEL:RefCell<Option<(u32,Arc<RenderImage>)>>=const{RefCell::new(None)};}
    WHEEL.with_borrow_mut(|cache| {
        if let Some((old, image)) = cache
            && *old == edge
        {
            return Some(image.clone());
        }
        let radius = edge as f32 / 2.;
        let mut pixels = Vec::with_capacity((edge * edge * 4) as usize);
        for y in 0..edge {
            for x in 0..edge {
                let (x, y) = (x as f32 + 0.5 - radius, y as f32 + 0.5 - radius);
                let r = x.hypot(y);
                let [red, green, blue] = rgb(y.atan2(x).to_degrees().rem_euclid(360.), (r / radius).min(1.), 1.);
                pixels.extend_from_slice(&[blue, green, red, ((radius + 0.5 - r).clamp(0., 1.) * 255.) as u8]);
            }
        }
        let image = pictures::from_bgra(edge, edge, pixels)?;
        *cache = Some((edge, image.clone()));
        Some(image)
    })
}

impl Workspace {
    pub(super) fn palette_command(&mut self, command: &str, cx: &mut Cx<Self>) {
        self.panel(if command == "paint-palette-save" { Purpose::SavePalette } else { Purpose::LoadPalette }, cx);
    }

    fn set_hsv(&mut self, [h, s, v]: [f32; 3]) {
        self.palette.hue = h;
        self.rgb = rgb(h, s, v);
    }

    fn point_color(&mut self, position: Point<Pixels>, cx: &mut Cx<Self>) {
        if !self.ready() {
            return;
        }
        let bounds = cx.listener_bounds();
        let delta = position - bounds.center();
        let (x, y) = (f32::from(delta.x), f32::from(delta.y));
        let angle = y.atan2(x).to_degrees().rem_euclid(360.);
        let s = (x.hypot(y) * 2. / f32::from(bounds.size.height)).min(1.);
        let value = hsv(self.rgb, self.palette.hue)[2];
        self.set_hsv([angle, s, if value == 0. { 1. } else { value }]);
        cx.invalidate_at_frame();
    }

    fn wheel(&self, diameter: f32, cx: &Cx<Self>) -> Element {
        let [h, s, _] = hsv(self.rgb, self.palette.hue);
        let picker = olo_kit::canvas(move |g, b: Bounds<Pixels>| {
            let scale = g.scale_factor();
            let edge = (diameter * scale).round().clamp(1., 768.) as u32;
            let length = edge as f32 / scale;
            let bounds = style::snap_centred(g, b.center(), length, length);
            if let Some(image) = wheel(edge) {
                let _ = g.paint_image_nearest(bounds, image);
            }
            let angle = h.to_radians();
            let at = bounds.center() + point(px(angle.cos() * s * length * 0.5), px(angle.sin() * s * length * 0.5));
            let box1 = style::snap_centred(g, at, 8., 8.);
            style::frame_rect(g, box1, style::c([0, 0, 0, 255]));
            let box2 = style::inset(g, box1, 1.);
            style::frame_rect(g, box2, style::c([255; 4]));
            olo_kit::agent::record(g, olo_kit::agent::Node { role: "Image", name: Some("Color wheel".into()), bounds, clickable: true, enabled: true, ..Default::default() });
        })
        .w(px(diameter))
        .h(px(diameter))
        .id("paint-wheel");
        Self::inspector_picker(picker, Self::point_color, cx)
    }

    pub(super) fn color_option(&self, part: &Part, width: f32, height: f32, cx: &mut Cx<Self>) -> Option<Element> {
        let swatch = (width / 16.).floor() * 2.;
        Some(match part.kind.as_str() {
            "BitmapInks" => div()
                .flex()
                .items_center()
                .gap(px(m::TIGHT))
                .child(ColorWell::new(style::c(opaque(self.rgb)), m::MARK_ROW))
                .child(div().flex_1().child(StringView::new(hex(self.rgb)).mono(true)))
                .child(Button::new("Swap").min_width(48.).enabled(self.ready()).on_click(cx.listener(|v, _, cx| {
                    std::mem::swap(&mut v.rgb, &mut v.palette.secondary);
                    cx.invalidate();
                })))
                .child(ColorWell::new(style::c(opaque(self.palette.secondary)), m::MARK_ROW)),
            "HueWheel" => {
                let diameter = (height - 424.).clamp(86., 148.).min(width - 8.).max(1.);
                div().w_full().flex().justify_center().child(self.wheel(diameter, cx))
            }
            "InkChannel" => {
                let [h, s, v] = hsv(self.rgb, self.palette.hue);
                let (index, label, amount, max) = match part.string("channel") {
                    "hue" => (0, "Hue", h, 360.),
                    "saturation" => (1, "Saturation", s * 100., 100.),
                    "value" => (2, "Value", v * 100., 100.),
                    _ => return None,
                };
                Slider::new(format!("paint-hsv-{index}"), amount, 0. ..=max)
                    .width(width)
                    .label(label)
                    .value_text(format!("{amount:.0}"))
                    .step(1.)
                    .enabled(self.ready())
                    .on_change(cx.listener(move |v, n: &f32, cx| {
                        let mut channels = hsv(v.rgb, v.palette.hue);
                        channels[index] = if index == 0 { *n } else { *n / 100. };
                        v.set_hsv(channels);
                        cx.invalidate();
                    }))
                    .into_element()
            }
            "InkPalette" => {
                let row = div().flex().items_center().gap(px(m::TIGHT)).child(div().flex_1().min_w_0().child(heading("Palette").cut(true))).child(
                    Button::new("Replace").min_width(52.).enabled(self.ready()).tip("Replace the selected swatch").on_click(cx.listener(|v, _, cx| {
                        v.palette.colors[v.palette.index] = v.rgb;
                        cx.invalidate();
                    })),
                );
                div().flex().flex_col().gap(px(m::STACK)).child(row).child(self.swatches(&self.palette.colors, 0, swatch, cx))
            }
            "RecentInks" if !self.palette.recent.is_empty() => {
                div().flex().flex_col().gap(px(m::STACK)).child(heading("Recent").cut(true)).child(self.swatches(&self.palette.recent, usize::MAX, swatch, cx))
            }
            "InkRamps" => ColorControl::new("paint-rgb", self.rgb)
                .ramp_width((width - ColorControl::fields_width() - m::SPACING).max(m::TIGHT))
                .enabled(self.ready())
                .on_change(cx.listener(|v, rgb: &[u8; 3], cx| {
                    v.rgb = *rgb;
                    cx.invalidate();
                }))
                .build(cx),
            _ => return None,
        })
    }
}
