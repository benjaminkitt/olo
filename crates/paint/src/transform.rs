//! Canvas transforms map pixel centres back into the source. A selected
//! move reads the old layer even where the source and target overlap.

use std::sync::{Arc, atomic::AtomicBool};

use super::{
    bitmap::{Area, CLEAR, Document, Dot, Layer, MAX_SLOTS, Pixel, SIDE, TOO_LARGE, Tile, check},
    layers::{Blend, Lettering},
    selection::Selection,
};

#[derive(Clone, Copy)]
pub enum Transform {
    RotateLeft,
    RotateRight,
    FlipHorizontal,
    FlipVertical,
    Move(i32, i32),
    Resize(usize, usize, bool),
    Canvas(usize, usize),
    Crop(Area),
}

impl Transform {
    pub fn name(self) -> &'static str {
        match self {
            Self::RotateLeft => "Rotate Left",
            Self::RotateRight => "Rotate Right",
            Self::FlipHorizontal => "Flip Horizontal",
            Self::FlipVertical => "Flip Vertical",
            Self::Move(..) => "Move",
            Self::Resize(..) => "Resize",
            Self::Canvas(..) => "Canvas Size",
            Self::Crop(..) => "Crop",
        }
    }
    fn mapping(self, w: usize, h: usize) -> (usize, usize, [f32; 6]) {
        let (x, y) = (w as f32, h as f32);
        match self {
            Self::RotateLeft => (h, w, [0., -1., 1., 0., 0., x]),
            Self::RotateRight => (h, w, [0., 1., -1., 0., y, 0.]),
            Self::FlipHorizontal => (w, h, [-1., 0., 0., 1., x, 0.]),
            Self::FlipVertical => (w, h, [1., 0., 0., -1., 0., y]),
            Self::Move(dx, dy) => (w, h, [1., 0., 0., 1., dx as f32, dy as f32]),
            Self::Resize(a, b, _) => (a, b, [a as f32 / x, 0., 0., b as f32 / y, 0., 0.]),
            Self::Canvas(a, b) => (a, b, [1., 0., 0., 1., ((a as f32 - x) / 2.).trunc(), ((b as f32 - y) / 2.).trunc()]),
            Self::Crop(area) => (area.width(), area.height(), [1., 0., 0., 1., -(area.first.0 as f32), -(area.first.1 as f32)]),
        }
    }
}

fn apply([a, b, c, d, x, y]: [f32; 6], dot: Dot) -> (f32, f32) {
    let (u, v) = (dot.0 as f32 + 0.5, dot.1 as f32 + 0.5);
    (a * u + c * v + x, b * u + d * v + y)
}

fn compose([a, b, c, d, x, y]: [f32; 6], [e, f, g, h, u, v]: [f32; 6]) -> [f32; 6] {
    [a * e + c * f, b * e + d * f, a * g + c * h, b * g + d * h, a * u + c * v + x, b * u + d * v + y]
}

fn translation(x: f32, y: f32) -> [f32; 6] {
    [1., 0., 0., 1., x, y]
}

fn coordinate(x: f32, y: f32, width: usize, height: usize) -> Option<Dot> {
    (x >= 0. && y >= 0. && x < width as f32 && y < height as f32).then(|| Dot(x as usize, y as usize))
}

// Interpolate premultiplied colour so the transparent edge of an icon
// cannot darken a white outline.
fn interpolate(x: f32, y: f32, area: Area, pixel: impl Fn(Dot) -> Pixel) -> Pixel {
    let x = (x - 0.5).clamp(area.first.0 as f32, area.last.0 as f32);
    let y = (y - 0.5).clamp(area.first.1 as f32, area.last.1 as f32);
    let (dx, dy) = (x.fract(), y.fract());
    let (u, v) = (x as usize, y as usize);
    let (s, t) = ((u + 1).min(area.last.0), (v + 1).min(area.last.1));
    let mut accum = [0.; 4];
    for (dot, weight) in [(Dot(u, v), (1. - dx) * (1. - dy)), (Dot(s, v), dx * (1. - dy)), (Dot(u, t), (1. - dx) * dy), (Dot(s, t), dx * dy)] {
        let color = pixel(dot);
        let alpha = weight * f32::from(color[3]);
        for c in 0..3 {
            accum[c] += f32::from(color[c]) * alpha;
        }
        accum[3] += alpha;
    }
    if accum[3] < 0.5 {
        return CLEAR;
    }
    let mut out = CLEAR;
    for c in 0..3 {
        out[c] = (accum[c] / accum[3]).round() as u8;
    }
    out[3] = accum[3].round() as u8;
    out
}

fn transform_plane(old: &Document, source: &[Arc<Tile>], size: (usize, usize), inverse: [f32; 6], smooth: bool, fill: Pixel, stop: &AtomicBool) -> Result<Vec<Arc<Tile>>, String> {
    let (width, height) = size;
    let cols = width.div_ceil(SIDE);
    let mut plane = Layer::blank_plane(cols * height.div_ceil(SIDE), fill);
    let pixel = |dot| Layer::read(source, old.cols(), dot);
    for y in 0..height {
        check(stop)?;
        for x in 0..width {
            let to = Dot(x, y);
            let (u, v) = apply(inverse, to);
            if let Some(from) = coordinate(u, v, old.width, old.height) {
                let value = if smooth { interpolate(u, v, old.area(), pixel) } else { pixel(from) };
                if value != fill {
                    Layer::write(&mut plane, cols, to, value);
                }
            }
        }
    }
    Ok(plane)
}

impl Document {
    pub fn transform(&mut self, op: Transform, selected: bool, stop: &AtomicBool) -> Result<(), String> {
        if selected {
            return self.transform_selection(op, stop);
        }
        let (w, h, map) = op.mapping(self.width, self.height);
        if !Self::fits(w, h, self.layers.len()) || w.div_ceil(SIDE) * h.div_ceil(SIDE) * self.planes() > MAX_SLOTS {
            return Err(TOO_LARGE.into());
        }
        let inverse = Lettering::invert(map).ok_or(TOO_LARGE)?;
        let smooth = matches!(op, Transform::Resize(_, _, true));
        let mut layers = self.layers.clone();
        for layer in &mut layers {
            layer.tiles = transform_plane(self, &layer.tiles, (w, h), inverse, smooth, CLEAR, stop)?;
            if let Some(mask) = &layer.mask {
                layer.mask = Some(transform_plane(self, mask, (w, h), inverse, smooth, [255; 4], stop)?);
            }
            if let Some(text) = &mut layer.props.text {
                text.placement = compose(map, text.placement);
                if !text.valid() {
                    return Err(TOO_LARGE.into());
                }
            }
        }
        self.width = w;
        self.height = h;
        self.layers = layers;
        self.selection = None;
        Ok(())
    }

    fn transform_selection(&mut self, op: Transform, stop: &AtomicBool) -> Result<(), String> {
        let source = self.bounds();
        let (w, h, relative) = op.mapping(source.width(), source.height());
        if !Self::fits(w, h, 1) {
            return Err(TOO_LARGE.into());
        }
        let (x, y) = (source.first.0 as f32, source.first.1 as f32);
        let matrix = compose(translation(x, y), compose(relative, translation(-x, -y)));
        let inverse = Lettering::invert(matrix).ok_or(TOO_LARGE)?;
        let layer = self.current();
        let cols = self.cols();
        let whole = self.selection.is_none();
        let mut next = layer.clone();
        if whole && !layer.props.edit_mask {
            next.tiles = transform_plane(self, &layer.tiles, (self.width, self.height), inverse, false, CLEAR, stop)?;
            if let Some(mask) = &layer.mask {
                next.mask = Some(transform_plane(self, mask, (self.width, self.height), inverse, false, [255; 4], stop)?);
            }
            if let Some(text) = &mut next.props.text {
                text.placement = compose(matrix, text.placement);
                if !text.valid() {
                    return Err(TOO_LARGE.into());
                }
            }
            self.layers[self.active] = next;
            return Ok(());
        }
        if !layer.editable() || (layer.props.lock_alpha && !layer.props.edit_mask) {
            return Err("Unlock alpha or rasterize the text before moving selected pixels.".into());
        }
        let from = |dot| {
            let (u, v) = apply(inverse, dot);
            coordinate(u, v, self.width, self.height).filter(|p| self.selected(*p))
        };
        let selection = Selection::by(self, |p| from(p).is_some(), stop)?;
        if selection.is_none() {
            return Err("The selection would be outside the canvas.".into());
        }
        for y in 0..self.height {
            check(stop)?;
            for x in 0..self.width {
                let dot = Dot(x, y);
                let old = layer.edit_pixel(cols, dot);
                let dest = if self.selected(dot) { CLEAR } else { old };
                let value = if let Some(origin) = from(dot) {
                    let src = if matches!(op, Transform::Resize(_, _, true)) {
                        let (u, v) = apply(inverse, dot);
                        interpolate(u, v, source, |p| if self.selected(p) { layer.edit_pixel(cols, p) } else { CLEAR })
                    } else {
                        layer.edit_pixel(cols, origin)
                    };
                    Blend::Normal.over(dest, src)
                } else {
                    dest
                };
                if old != value {
                    next.put(cols, dot, value);
                }
            }
        }
        self.layers[self.active] = next;
        // Moving the mask alone uses the whole canvas as its source.
        // The uncovered strip remains editable without a Deselect.
        if !whole {
            self.selection = selection;
        }
        Ok(())
    }

    pub fn text_layer(&mut self, text: Lettering, new: bool, stop: &AtomicBool) -> Result<(), String> {
        if !text.valid() {
            return Err("Enter text, a font and a size from 1 to 512 pixels.".into());
        }
        if new && !self.can_add() {
            return Err(TOO_LARGE.into());
        }
        check(stop)?;
        // The saved pixels include the resampling already applied to
        // this text. Rebuilding an unchanged layer loses those edges.
        if !new && self.current().props.text.as_ref() == Some(&text) {
            return Ok(());
        }
        let raster = olo_font_book::text::rasterize(&text.family, &text.text, f32::from(text.size), text.bold, text.italic, text.ink)?;
        let inverse = text.inverse().ok_or(TOO_LARGE)?;
        let cols = self.cols();
        let mut tiles = Layer::blank_plane(self.current().tiles.len(), CLEAR);
        let pixels = raster.rgba.as_chunks::<4>().0;
        let mut painted = false;
        for y in 0..self.height {
            check(stop)?;
            for x in 0..self.width {
                let dot = Dot(x, y);
                let (u, v) = apply(inverse, dot);
                if let Some(Dot(a, b)) = coordinate(u, v, raster.width as usize, raster.height as usize)
                    && let Some(&value) = pixels.get(b * raster.width as usize + a)
                    && value[3] > 0
                {
                    painted = true;
                    Layer::write(&mut tiles, cols, dot, value);
                }
            }
        }
        if !painted {
            return Err("Place the text inside the canvas.".into());
        }
        if new {
            self.add(false);
        }
        let layer = &mut self.layers[self.active];
        if new || layer.props.text.as_ref().is_some_and(|t| layer.label == text_label(&t.text)) {
            layer.label = text_label(&text.text);
        }
        layer.tiles = tiles;
        layer.props.text = Some(text);
        layer.props.edit_mask = false;
        Ok(())
    }
}

fn text_label(text: &str) -> String {
    text.lines().next().unwrap_or_default().trim().chars().filter(|c| !c.is_control()).take(48).collect()
}
