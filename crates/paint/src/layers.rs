//! Layer effects use straight RGBA in the file, on the clipboard and
//! when sampling a colour. Apply the mask before compositing the layer.

use std::sync::{Arc, atomic::AtomicBool};

use serde::{Deserialize, Serialize};

use super::bitmap::{CLEAR, Document, Dot, Layer, MAX_TILES, Pixel, SIDE, Tile, check};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Blend {
    #[default]
    Normal,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    Difference,
    Add,
}

impl Blend {
    pub const ALL: [(Self, &'static str); 8] = [
        (Self::Normal, "Normal"),
        (Self::Multiply, "Multiply"),
        (Self::Screen, "Screen"),
        (Self::Overlay, "Overlay"),
        (Self::Darken, "Darken"),
        (Self::Lighten, "Lighten"),
        (Self::Difference, "Difference"),
        (Self::Add, "Add"),
    ];

    fn channel(self, b: u32, t: u32) -> u32 {
        match self {
            Self::Normal => t,
            Self::Multiply => (b * t + 127) / 255,
            Self::Screen => 255 - ((255 - b) * (255 - t) + 127) / 255,
            Self::Overlay if b < 128 => (2 * b * t + 127) / 255,
            Self::Overlay => 255 - (2 * (255 - b) * (255 - t) + 127) / 255,
            Self::Darken => b.min(t),
            Self::Lighten => b.max(t),
            Self::Difference => b.abs_diff(t),
            Self::Add => (b + t).min(255),
        }
    }

    pub fn over(self, below: Pixel, top: Pixel) -> Pixel {
        let a = u32::from(top[3]);
        if a == 0 {
            return below;
        }
        let background = u32::from(below[3]);
        if background == 0 || (a == 255 && self == Self::Normal) {
            return top;
        }
        let remaining = background * (255 - a);
        let alpha = a * 255 + remaining;
        let mut out = [0; 4];
        for i in 0..3 {
            let (b, t) = (u32::from(below[i]), u32::from(top[i]));
            let mixed = (255 - background) * t + background * self.channel(b, t);
            out[i] = ((mixed * a + b * remaining + alpha / 2) / alpha) as u8;
        }
        out[3] = ((alpha + 127) / 255) as u8;
        out
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Lettering {
    pub text: String,
    pub family: String,
    pub size: u16,
    pub bold: bool,
    pub italic: bool,
    pub ink: Pixel,
    /// The six coefficients map a glyph bitmap to canvas coordinates.
    pub placement: [f32; 6],
}

impl Lettering {
    pub const MAX_BYTES: usize = 4096;

    pub fn fits(text: &str) -> bool {
        text.len() <= Self::MAX_BYTES && text.lines().count() <= 64
    }

    pub fn valid(&self) -> bool {
        !self.text.trim().is_empty()
            && Self::fits(&self.text)
            && !self.text.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
            && !self.family.is_empty()
            && self.family.len() <= 256
            && !self.family.chars().any(char::is_control)
            && (1..=512).contains(&self.size)
            && self.placement.iter().all(|n| n.is_finite() && n.abs() <= 1_048_576.)
            && self.inverse().is_some()
    }

    pub fn inverse(&self) -> Option<[f32; 6]> {
        Self::invert(self.placement)
    }
    pub fn invert([a, b, c, d, x, y]: [f32; 6]) -> Option<[f32; 6]> {
        let det = a * d - b * c;
        (det.is_finite() && det.abs() > 0.00000001).then(|| [d / det, -b / det, -c / det, a / det, (c * y - d * x) / det, (b * x - a * y) / det])
    }
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Properties {
    pub blend: Blend,
    pub lock_alpha: bool,
    pub edit_mask: bool,
    pub text: Option<Lettering>,
}

impl Properties {
    pub fn valid(&self, mask: bool) -> bool {
        (!self.edit_mask || mask) && self.text.as_ref().is_none_or(Lettering::valid)
    }
}

// The pair's blend modes may have used layers below both of them.
// Keep its own alpha, then solve for the normal colour that produces
// the same visible result over that backdrop. Rounding two translucent
// layers separately can make an exact eight-bit replacement impossible.
fn merged_pixel(below: Pixel, visible: Pixel, mut pair: Pixel) -> Option<Pixel> {
    if Blend::Normal.over(below, pair) == visible {
        return Some(pair);
    }
    let opacity = i32::from(pair[3]);
    let source = opacity * 255;
    let backdrop = i32::from(below[3]) * (255 - opacity);
    let total = source + backdrop;
    if source == 0 || (total + 127) / 255 != i32::from(visible[3]) {
        return None;
    }
    for i in 0..3 {
        let contribution = i32::from(visible[i]) * total - i32::from(below[i]) * backdrop;
        pair[i] = ((contribution + source / 2) / source).clamp(0, 255) as u8;
    }
    (Blend::Normal.over(below, pair) == visible).then_some(pair)
}

pub fn grayscale(pixel: Pixel) -> Pixel {
    let [r, g, b, a] = pixel.map(u32::from);
    let v = (((r * 54 + g * 183 + b * 19) * a + 32640) / 65280) as u8;
    [v, v, v, 255]
}

impl Layer {
    pub fn mask_at(&self, cols: usize, p: Dot) -> u8 {
        self.mask.as_ref().map_or(255, |tiles| Self::read(tiles, cols, p)[0])
    }

    pub fn edit_pixel(&self, cols: usize, p: Dot) -> Pixel {
        if self.props.edit_mask {
            let v = self.mask_at(cols, p);
            [v, v, v, 255]
        } else {
            self.pixel(cols, p)
        }
    }

    pub(super) fn effective_alpha(&self, pixel: u8, mask: u8) -> u8 {
        ((u32::from(pixel) * u32::from(self.opacity) * u32::from(mask) + 12750) / 25500) as u8
    }

    pub fn composited(&self, cols: usize, p: Dot, below: Pixel) -> Pixel {
        if !self.visible || self.opacity == 0 {
            return below;
        }
        let mut top = self.pixel(cols, p);
        top[3] = self.effective_alpha(top[3], self.mask_at(cols, p));
        self.props.blend.over(below, top)
    }

    pub fn editable(&self) -> bool {
        self.visible && self.opacity > 0 && (self.props.text.is_none() || self.props.edit_mask)
    }

    /// Alpha lock protects layer pixels. Clearing the mask still paints
    /// black into the mask without changing the layer's alpha channel.
    pub fn erasable(&self) -> bool {
        self.editable() && (!self.props.lock_alpha || self.props.edit_mask)
    }

    pub fn put(&mut self, cols: usize, p: Dot, mut value: Pixel) {
        if self.props.edit_mask {
            if let Some(tiles) = self.mask.as_mut() {
                Self::write(tiles, cols, p, grayscale(value));
            }
        } else {
            if self.props.lock_alpha {
                let old = self.pixel(cols, p);
                if old[3] == 0 || value[3] == 0 {
                    return;
                }
                value[3] = old[3];
            }
            Self::write(&mut self.tiles, cols, p, value);
        }
    }

    pub fn blank_plane(count: usize, fill: Pixel) -> Vec<Arc<Tile>> {
        vec![Arc::new(Tile::new(vec![fill; SIDE * SIDE])); count]
    }
}

impl Document {
    pub fn planes(&self) -> usize {
        self.layers.len() + self.layers.iter().filter(|l| l.mask.is_some()).count()
    }

    pub fn room_for(&self, extra: usize) -> bool {
        (self.planes() + extra) * self.current().tiles.len() <= MAX_TILES
    }

    pub fn add_mask(&mut self, stop: &AtomicBool) -> Result<(), String> {
        if self.current().mask.is_some() || !self.room_for(1) {
            return Err(super::bitmap::TOO_LARGE.into());
        }
        let cols = self.cols();
        let mut plane = Layer::blank_plane(self.current().tiles.len(), [255; 4]);
        if let Some(selection) = &self.selection {
            for y in 0..self.height {
                check(stop)?;
                for x in 0..self.width {
                    if !selection.contains(Dot(x, y)) {
                        Layer::write(&mut plane, cols, Dot(x, y), [0, 0, 0, 255]);
                    }
                }
            }
        }
        self.layers[self.active].mask = Some(plane);
        self.layers[self.active].props.edit_mask = true;
        self.selection = None;
        Ok(())
    }

    pub fn apply_mask(&mut self, stop: &AtomicBool) -> Result<(), String> {
        let cols = self.cols();
        let layer = &mut self.layers[self.active];
        let Some(plane) = layer.mask.take() else {
            return Ok(());
        };
        layer.props.edit_mask = false;
        layer.props.text = None;
        for y in 0..self.height {
            check(stop)?;
            for x in 0..self.width {
                let at = Dot(x, y);
                let mut pixel = layer.pixel(cols, at);
                let alpha = Layer::read(&plane, cols, at)[0];
                pixel[3] = ((u16::from(pixel[3]) * u16::from(alpha) + 127) / 255) as u8;
                Layer::write(&mut layer.tiles, cols, at, pixel);
            }
        }
        Ok(())
    }

    pub fn merge(&mut self, flatten: bool, stop: &AtomicBool) -> Result<(), String> {
        let (from, to) = if flatten {
            (0, self.layers.len() - 1)
        } else if self.active > 0 {
            (self.active - 1, self.active)
        } else {
            return Ok(());
        };
        let cols = self.cols();
        let mut merged = Layer::solid(self.layers[from].number, self.current().tiles.len(), CLEAR);
        merged.label = self.layers[from].label.clone();
        for y in 0..self.height {
            check(stop)?;
            for x in 0..self.width {
                let p = Dot(x, y);
                let combine = |background| self.layers[from..=to].iter().fold(background, |b, l| l.composited(cols, p, b));
                let mut value = combine(CLEAR);
                if from > 0 {
                    let below = self.layers[..from].iter().fold(CLEAR, |b, l| l.composited(cols, p, b));
                    if below[3] != 0 {
                        value = merged_pixel(below, combine(below), value)
                            .ok_or_else(|| olo_kit::tr!("Merging these layers would change the picture. Flatten Image keeps the visible picture and removes hidden layers."))?;
                    }
                }
                if value != CLEAR {
                    merged.put(cols, p, value);
                }
            }
        }
        self.layers.splice(from..=to, [merged]);
        self.active = from;
        Ok(())
    }
}
