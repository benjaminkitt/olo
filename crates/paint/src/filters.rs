//! Adjustments are evaluated against one immutable source. A mask or a
//! selection changes the destination pixels without contaminating samples.

use std::sync::atomic::AtomicBool;

use super::bitmap::{Document, Dot, Pixel, check};

#[derive(Clone, Copy)]
pub enum Filter {
    Brightness(i16),
    Contrast(i16),
    Saturation(i16),
    Levels(u8, u8, u16),
    Curve([u8; 5]),
    Blur(usize),
    Sharpen(usize),
    Pixelate(usize),
    Grayscale,
    Invert,
    Posterize(u8),
}

impl Filter {
    pub fn name(self) -> &'static str {
        match self {
            Self::Brightness(_) => "Brightness",
            Self::Contrast(_) => "Contrast",
            Self::Saturation(_) => "Saturation",
            Self::Levels(..) => "Levels",
            Self::Curve(_) => "Curves",
            Self::Blur(_) => "Blur",
            Self::Sharpen(_) => "Sharpen",
            Self::Pixelate(_) => "Pixelate",
            Self::Grayscale => "Grayscale",
            Self::Invert => "Invert Colors",
            Self::Posterize(_) => "Posterize",
        }
    }

    pub const ALL: [Self; 11] = [
        Self::Brightness(12),
        Self::Contrast(15),
        Self::Saturation(20),
        Self::Levels(12, 242, 100),
        Self::Curve([0, 58, 128, 200, 255]),
        Self::Blur(3),
        Self::Sharpen(100),
        Self::Pixelate(8),
        Self::Posterize(8),
        Self::Grayscale,
        Self::Invert,
    ];

    pub fn controls(self) -> Vec<(&'static str, i16, i16, i16)> {
        match self {
            Self::Brightness(v) => vec![("Brightness", v, -255, 255)],
            Self::Contrast(v) => vec![("Contrast", v, -100, 100)],
            Self::Saturation(v) => vec![("Saturation", v, -100, 200)],
            Self::Levels(a, b, c) => vec![("Black point", a.into(), 0, i16::from(b) - 1), ("White point", b.into(), i16::from(a) + 1, 255), ("Gamma × 100", c as i16, 10, 500)],
            Self::Curve(v) => ["Black", "Shadows", "Midtones", "Highlights", "White"].into_iter().zip(v).map(|(name, value)| (name, i16::from(value), 0, 255)).collect(),
            Self::Blur(v) => vec![("Radius", v as i16, 1, 128)],
            Self::Sharpen(v) => vec![("Amount", v as i16, 1, 500)],
            Self::Pixelate(v) => vec![("Block size", v as i16, 2, 256)],
            Self::Posterize(v) => vec![("Colors per channel", v.into(), 2, 64)],
            _ => Vec::new(),
        }
    }

    pub fn set(&mut self, index: usize, value: i16) {
        match self {
            Self::Brightness(n) | Self::Contrast(n) | Self::Saturation(n) => *n = value,
            Self::Levels(a, b, c) => match index {
                0 => *a = value as u8,
                1 => *b = value as u8,
                _ => *c = value as u16,
            },
            Self::Curve(curve) => curve[index] = value as u8,
            Self::Blur(n) | Self::Sharpen(n) | Self::Pixelate(n) => *n = value as usize,
            Self::Posterize(n) => *n = value as u8,
            _ => {}
        }
    }

    pub fn table(self) -> [u8; 256] {
        std::array::from_fn(|i| {
            let x = i as f32;
            let value = match self {
                Self::Brightness(b) => x + f32::from(b),
                Self::Contrast(c) => {
                    let c = f32::from(c.clamp(-100, 100)) * 2.55;
                    128. + 259. * (c + 255.) * (x - 128.) / (255. * (259. - c))
                }
                Self::Levels(black, white, gamma) => {
                    let t = ((x - f32::from(black)) / f32::from(white.saturating_sub(black).max(1))).clamp(0., 1.);
                    255. * t.powf(100. / f32::from(gamma.max(1)))
                }
                Self::Curve(points) => {
                    let knots = [0., 64., 128., 192., 255.];
                    let k = (i / 64).min(3);
                    let t = (x - knots[k]) / (knots[k + 1] - knots[k]);
                    let p = points.map(f32::from);
                    let (a, b, c, d) = (p[k.saturating_sub(1)], p[k], p[k + 1], p[(k + 2).min(4)]);
                    let slope = |u: f32, v: f32| if u * v <= 0. { 0. } else { 2. * u * v / (u + v) };
                    let left = if k == 0 { c - b } else { slope(b - a, c - b) };
                    let right = if k == 3 { c - b } else { slope(c - b, d - c) };
                    b + (c - b) * t * t * (3. - 2. * t) + t * (1. - t) * ((1. - t) * left - t * right)
                }
                Self::Invert => 255. - x,
                Self::Posterize(n) => {
                    let bins = f32::from(n.max(2) - 1);
                    (x * bins / 255.).round() * 255. / bins
                }
                _ => x,
            };
            value.round() as u8
        })
    }
}

fn adjusted(p: Pixel, effect: Filter, table: &[u8; 256]) -> Pixel {
    if p[3] == 0 {
        return p;
    }
    let mut value = p;
    match effect {
        Filter::Saturation(_) | Filter::Grayscale => {
            let factor = if let Filter::Saturation(delta) = effect { 1. + f32::from(delta) * 0.01 } else { 0. };
            let luma = f32::from(p[0]) * 0.2126 + f32::from(p[1]) * 0.7152 + f32::from(p[2]) * 0.0722;
            for channel in &mut value[..3] {
                *channel = (luma + (f32::from(*channel) - luma) * factor).round() as u8;
            }
        }
        _ => {
            for channel in &mut value[..3] {
                *channel = table[*channel as usize];
            }
        }
    }
    value
}

#[derive(Default)]
struct Average {
    sum: [i64; 4],
    n: i64,
}
impl Average {
    fn add(&mut self, p: Pixel, delta: i64) {
        let a = i64::from(p[3]) * delta;
        for (i, c) in p[..3].iter().enumerate() {
            self.sum[i] += i64::from(*c) * a;
        }
        self.sum[3] += a;
        self.n += delta;
    }
    fn pixel(&self) -> Pixel {
        let [r, g, b, a] = self.sum;
        if a <= 0 {
            return [0; 4];
        }
        [((r + a / 2) / a) as u8, ((g + a / 2) / a) as u8, ((b + a / 2) / a) as u8, ((a + self.n / 2) / self.n) as u8]
    }
}

impl Document {
    pub fn filter(&mut self, effect: Filter, stop: &AtomicBool) -> Result<(), String> {
        if !self.current().editable() {
            return Err("Choose a visible pixel layer or mask.".into());
        }
        let base = self.current().clone();
        let cols = self.cols();
        let source = |p| base.edit_pixel(cols, p);
        let area = self.bounds();
        if let Filter::Pixelate(size) = effect {
            let size = size.clamp(1, 256);
            for top in (area.first.1..=area.last.1).step_by(size) {
                for left in (area.first.0..=area.last.0).step_by(size) {
                    check(stop)?;
                    let rows = top..(top + size).min(area.last.1 + 1);
                    let columns = left..(left + size).min(area.last.0 + 1);
                    let mut sum = Average::default();
                    for y in rows.clone() {
                        for x in columns.clone() {
                            sum.add(source(Dot(x, y)), 1);
                        }
                    }
                    let value = sum.pixel();
                    for y in rows {
                        for x in columns.clone() {
                            let dot = Dot(x, y);
                            if self.selected(dot) {
                                self.layers[self.active].put(cols, dot, value);
                            }
                        }
                    }
                }
            }
            return Ok(());
        }
        if matches!(effect, Filter::Blur(_) | Filter::Sharpen(_)) {
            // Two sliding passes keep the work independent of the radius.
            let radius = if let Filter::Blur(r) = effect { r.clamp(1, 128) } else { 1 };
            let mut rows = vec![[0; 4]; self.width * self.height];
            for y in 0..self.height {
                check(stop)?;
                let mut sum = Average::default();
                for x in 0..radius.min(self.width) {
                    sum.add(source(Dot(x, y)), 1);
                }
                for x in 0..self.width {
                    if x + radius < self.width {
                        sum.add(source(Dot(x + radius, y)), 1);
                    }
                    if x > radius {
                        sum.add(source(Dot(x - radius - 1, y)), -1);
                    }
                    rows[y * self.width + x] = sum.pixel();
                }
            }
            for x in area.first.0..=area.last.0 {
                check(stop)?;
                let mut sum = Average::default();
                for y in 0..radius.min(self.height) {
                    sum.add(rows[y * self.width + x], 1);
                }
                for y in 0..self.height {
                    if y + radius < self.height {
                        sum.add(rows[(y + radius) * self.width + x], 1);
                    }
                    if y > radius {
                        sum.add(rows[(y - radius - 1) * self.width + x], -1);
                    }
                    let at = Dot(x, y);
                    if !self.selected(at) {
                        continue;
                    }
                    let mut value = sum.pixel();
                    if let Filter::Sharpen(amount) = effect {
                        let old = source(at);
                        for i in 0..3 {
                            let p = i32::from(old[i]);
                            value[i] = (p + (p - i32::from(value[i])) * amount.min(500) as i32 / 100).clamp(0, 255) as u8;
                        }
                        value[3] = old[3];
                    }
                    self.layers[self.active].put(cols, at, value);
                }
            }
            return Ok(());
        }
        let table = effect.table();
        for y in area.first.1..=area.last.1 {
            check(stop)?;
            for x in area.first.0..=area.last.0 {
                let at = Dot(x, y);
                if self.selected(at) {
                    self.layers[self.active].put(cols, at, adjusted(source(at), effect, &table));
                }
            }
        }
        Ok(())
    }
}
