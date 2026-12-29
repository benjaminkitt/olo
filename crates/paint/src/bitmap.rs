//! Copy a tile the first time a stroke touches it. A saved revision and
//! the file worker can keep using the other tiles while the person paints.

use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use olo_kit::{RenderImage, pictures};
use serde::{Deserialize, Serialize};

pub type Pixel = [u8; 4];
pub const CLEAR: Pixel = [0; 4];
pub const SIDE: usize = 64;
pub const MAX_TILES: usize = 2048;
const TILE_BYTES: usize = SIDE * SIDE * 4;
const MAX_SIDE: usize = 4096;
pub const TOO_LARGE: &str = "Paint can open images up to 4,096 pixels per side with up to 32 MiB of layer pixels.";
pub const CANCELLED: &str = "Cancelled";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Dot(pub usize, pub usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Area {
    pub first: Dot,
    pub last: Dot,
}

impl Area {
    pub fn between(Dot(x, y): Dot, Dot(u, v): Dot) -> Self {
        Self { first: Dot(x.min(u), y.min(v)), last: Dot(x.max(u), y.max(v)) }
    }

    pub fn contains(self, Dot(x, y): Dot) -> bool {
        (self.first.0..=self.last.0).contains(&x) && (self.first.1..=self.last.1).contains(&y)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tool {
    Brush,
    Pixel,
    Line,
    Box,
    Erase,
    Fill,
    Pick,
    Select,
}

impl Tool {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "brush" => Self::Brush,
            "pixel" => Self::Pixel,
            "line" => Self::Line,
            "box" => Self::Box,
            "erase" => Self::Erase,
            "fill" => Self::Fill,
            "pick" => Self::Pick,
            "select" => Self::Select,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy)]
pub struct Nib {
    pub tool: Tool,
    pub width: usize,
    pub ink: Pixel,
    pub clip: Area,
}

pub struct Tile {
    pixels: Vec<Pixel>,
    image: OnceLock<Option<Arc<RenderImage>>>,
    text: OnceLock<String>,
}

impl Clone for Tile {
    fn clone(&self) -> Self {
        Self::new(self.pixels.clone())
    }
}

impl Tile {
    fn new(pixels: Vec<Pixel>) -> Self {
        Self { pixels, image: OnceLock::new(), text: OnceLock::new() }
    }

    pub fn image(&self) -> Option<&Arc<RenderImage>> {
        self.image
            .get_or_init(|| {
                if self.pixels.iter().all(|p| p[3] == 0) {
                    return None;
                }
                let mut bytes = self.pixels.as_flattened().to_vec();
                for p in bytes.chunks_exact_mut(4) {
                    p.swap(0, 2);
                }
                pictures::from_bgra(SIDE as u32, SIDE as u32, bytes)
            })
            .as_ref()
    }

    pub fn text(&self) -> &str {
        self.text.get_or_init(|| {
            let first = self.pixels[0];
            if self.pixels.iter().all(|p| *p == first) { STANDARD.encode(first) } else { STANDARD.encode(self.pixels.as_flattened()) }
        })
    }

    pub fn from_text(value: &str) -> Option<Self> {
        if value.len() == 8 {
            let pixel = Pixel::try_from(STANDARD.decode(value).ok()?).ok()?;
            return Some(Self::new(vec![pixel; SIDE * SIDE]));
        }
        if value.len() != TILE_BYTES.div_ceil(3) * 4 {
            return None;
        }
        let bytes = STANDARD.decode(value).ok()?;
        if bytes.len() != TILE_BYTES {
            return None;
        }
        Some(Self::new(bytes.as_chunks::<4>().0.to_vec()))
    }

    fn edit(&mut self) -> &mut [Pixel] {
        self.image.take();
        self.text.take();
        &mut self.pixels
    }
}

#[derive(Clone)]
pub struct Layer {
    pub number: u32,
    pub label: String,
    pub visible: bool,
    pub opacity: u8,
    pub tiles: Vec<Arc<Tile>>,
}

impl Layer {
    fn solid(number: u32, count: usize, pixel: Pixel) -> Self {
        let block = Arc::new(Tile::new(vec![pixel; SIDE * SIDE]));
        Self { number, label: String::new(), visible: true, opacity: 100, tiles: vec![block; count] }
    }

    pub fn valid_label(text: &str) -> bool {
        text.chars().count() <= 48 && !text.chars().any(char::is_control)
    }

    pub fn name(&self) -> String {
        if !self.label.is_empty() {
            return self.label.clone();
        }
        match self.number {
            0 => olo_kit::words::tr_keyed("Paint Background", "Background").to_string(),
            n => olo_kit::tr!("Layer {}", n).to_string(),
        }
    }

    pub fn pixel(&self, cols: usize, Dot(x, y): Dot) -> Pixel {
        self.tiles[(y / SIDE) * cols + x / SIDE].pixels[(y % SIDE) * SIDE + x % SIDE]
    }

    pub fn from_pixels(width: usize, height: usize, rgba: &[Pixel]) -> Self {
        let cols = width.div_ceil(SIDE);
        let mut layer = Layer::solid(1, cols * height.div_ceil(SIDE), CLEAR);
        for (y, row) in rgba.chunks_exact(width).enumerate() {
            for (x, part) in row.chunks(SIDE).enumerate() {
                // Most of a layer can be empty. Keep those tiles shared
                // all the way through an import and the upgrade handoff.
                if part.iter().all(|pixel| *pixel == CLEAR) {
                    continue;
                }
                let tile = Arc::make_mut(&mut layer.tiles[(y / SIDE) * cols + x]);
                let start = (y % SIDE) * SIDE;
                tile.edit()[start..start + part.len()].copy_from_slice(part);
            }
        }
        layer
    }

    fn span(&mut self, cols: usize, y: usize, mut x: usize, end: usize, ink: Pixel) {
        while x <= end {
            let tile = &mut self.tiles[(y / SIDE) * cols + x / SIDE];
            let count = (SIDE - x % SIDE).min(end - x + 1);
            let offset = (y % SIDE) * SIDE + x % SIDE;
            let range = offset..offset + count;
            if tile.pixels[range.clone()].iter().any(|p| *p != ink) {
                Arc::make_mut(tile).edit()[range].fill(ink);
            }
            x += count;
        }
    }
}

#[derive(Clone)]
pub struct Document {
    pub width: usize,
    pub height: usize,
    pub layers: Vec<Layer>,
    pub active: usize,
}

impl Document {
    pub fn fits(width: usize, height: usize, layers: usize) -> bool {
        (1..=MAX_SIDE).contains(&width) && (1..=MAX_SIDE).contains(&height) && (1..=16).contains(&layers) && width.div_ceil(SIDE) * height.div_ceil(SIDE) * layers <= MAX_TILES
    }

    pub fn new(width: usize, height: usize) -> Self {
        assert!(Self::fits(width, height, 2));
        let count = width.div_ceil(SIDE) * height.div_ceil(SIDE);
        let layers = vec![Layer::solid(0, count, [255; 4]), Layer::solid(1, count, CLEAR)];
        Self { width, height, layers, active: 1 }
    }

    pub fn cols(&self) -> usize {
        self.width.div_ceil(SIDE)
    }

    pub fn area(&self) -> Area {
        Area { first: Dot(0, 0), last: Dot(self.width - 1, self.height - 1) }
    }

    pub fn current(&self) -> &Layer {
        &self.layers[self.active]
    }

    pub fn prepare_tiles(&self, stop: &AtomicBool) -> Result<(), String> {
        for layer in &self.layers {
            for tile in &layer.tiles {
                check(stop)?;
                tile.image();
                tile.text();
            }
        }
        Ok(())
    }

    pub fn can_add(&self) -> bool {
        Self::fits(self.width, self.height, self.layers.len() + 1)
    }

    pub fn add(&mut self, duplicate: bool) {
        if !self.can_add() {
            return;
        }
        let number = (1..).find(|n| !self.layers.iter().any(|layer| layer.number == *n)).unwrap();
        let layer = if duplicate { Layer { number, label: String::new(), ..self.current().clone() } } else { Layer::solid(number, self.current().tiles.len(), CLEAR) };
        self.active += 1;
        self.layers.insert(self.active, layer);
    }

    pub fn sample(&self, at: Dot) -> Pixel {
        let mut below = CLEAR;
        let cols = self.cols();
        for layer in self.layers.iter().filter(|l| l.visible && l.opacity > 0) {
            let top = layer.pixel(cols, at);
            let a = (u32::from(top[3]) * u32::from(layer.opacity) + 50) / 100;
            if a == 0 {
                continue;
            }
            let b = u32::from(below[3]) * (255 - a);
            let alpha = a * 255 + b;
            for c in 0..3 {
                below[c] = ((u32::from(top[c]) * a * 255 + u32::from(below[c]) * b + alpha / 2) / alpha) as u8;
            }
            below[3] = ((alpha + 127) / 255) as u8;
        }
        below
    }

    pub fn stroke(&mut self, a: Dot, b: Dot, nib: Nib) {
        if !self.current().visible {
            return;
        }
        if nib.tool == Tool::Box {
            let corners = [a, Dot(a.0, b.1), b, Dot(b.0, a.1), a];
            for pair in corners.windows(2) {
                self.segment(pair[0], pair[1], nib);
            }
        } else {
            self.segment(a, b, nib);
        }
    }

    // Combine overlapping dabs into one span per scanline, including
    // both ends of a fast drag and the round caps of a wide brush.
    fn segment(&mut self, a: Dot, b: Dot, nib: Nib) {
        let radius = if nib.tool == Tool::Pixel { 0 } else { nib.width / 2 };
        let ink = if nib.tool == Tool::Erase { CLEAR } else { nib.ink };
        let cols = self.cols();
        let low = a.1.min(b.1).saturating_sub(radius).max(nib.clip.first.1);
        let high = (a.1.max(b.1) + radius).min(nib.clip.last.1);
        if low > high {
            return;
        }
        let mut spans = vec![(usize::MAX, 0); high - low + 1];
        let mut extent = [0; 25];
        for (dy, value) in extent.iter_mut().enumerate().take(radius + 1) {
            *value = (radius * radius + radius - dy * dy).isqrt();
        }
        let steps = a.0.abs_diff(b.0).max(a.1.abs_diff(b.1)).max(1);
        for i in 0..=steps {
            let x = (a.0 * (steps - i) + b.0 * i + steps / 2) / steps;
            let y = (a.1 * (steps - i) + b.1 * i + steps / 2) / steps;
            for row in y.saturating_sub(radius).max(low)..=(y + radius).min(high) {
                let dx = extent[row.abs_diff(y)];
                let (left, right) = &mut spans[row - low];
                *left = (*left).min(x.saturating_sub(dx));
                *right = (*right).max(x + dx);
            }
        }
        for (offset, (left, right)) in spans.into_iter().enumerate() {
            self.layers[self.active].span(cols, low + offset, left.max(nib.clip.first.0), right.min(nib.clip.last.0), ink);
        }
    }

    pub fn clear(&mut self, area: Area, stop: &AtomicBool) -> Result<(), String> {
        let cols = self.cols();
        for y in area.first.1..=area.last.1 {
            check(stop)?;
            self.layers[self.active].span(cols, y, area.first.0, area.last.0, CLEAR);
        }
        Ok(())
    }

    // A pixel changes colour before it enters the queue, so no pixel
    // can enter twice, even when the fill surrounds an island.
    pub fn fill(&mut self, at: Dot, nib: Nib, stop: &AtomicBool) -> Result<(), String> {
        let cols = self.cols();
        let layer = &mut self.layers[self.active];
        let old = layer.pixel(cols, at);
        if !layer.visible || old == nib.ink || !nib.clip.contains(at) {
            return Ok(());
        }
        let mut queue = Vec::new();
        let visit = |q: &mut Vec<(u16, u16)>, x, y| {
            q.push((x as u16, y as u16));
        };
        visit(&mut queue, at.0, at.1);
        layer.span(cols, at.1, at.0, at.0, nib.ink);
        let mut processed = 0usize;
        while let Some((x, y)) = queue.pop() {
            if processed.is_multiple_of(4096) {
                check(stop)?;
            }
            processed += 1;
            let (x, y) = (usize::from(x), usize::from(y));
            for p in [Dot(x.wrapping_sub(1), y), Dot(x + 1, y), Dot(x, y.wrapping_sub(1)), Dot(x, y + 1)] {
                if nib.clip.contains(p) && layer.pixel(cols, p) == old {
                    layer.span(cols, p.1, p.0, p.0, nib.ink);
                    visit(&mut queue, p.0, p.1);
                }
            }
        }
        Ok(())
    }

    // Bound retained history by the tiles a revision keeps alive, even
    // when a whole layer is removed or a region is filled at once.
    fn difference(&self, other: &Self) -> usize {
        self.layers
            .iter()
            .map(|layer| match other.layers.iter().find(|l| l.number == layer.number) {
                None => layer.tiles.len(),
                Some(l) => layer.tiles.iter().zip(&l.tiles).filter(|(a, b)| !Arc::ptr_eq(a, b)).count(),
            })
            .sum()
    }
}

pub fn check(stop: &AtomicBool) -> Result<(), String> {
    if stop.load(Ordering::Relaxed) { Err(CANCELLED.to_owned()) } else { Ok(()) }
}

struct Step {
    document: Document,
    revision: u64,
    cost: usize,
}

#[derive(Default)]
pub struct History {
    undo: Vec<Step>,
    redo: Vec<Step>,
    revision: u64,
    seq: u64,
    saved: Option<u64>,
}

impl History {
    pub fn new(dirty: bool) -> Self {
        Self { saved: (!dirty).then_some(0), ..Self::default() }
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }
    pub fn dirty(&self) -> bool {
        self.saved != Some(self.revision)
    }
    pub fn saved(&mut self) {
        self.saved = Some(self.revision);
    }

    pub fn record(&mut self, old: Document, current: &Document) {
        let cost = old.difference(current).max(current.difference(&old));
        if cost == 0 && old.layers.iter().zip(&current.layers).all(|(a, b)| (a.number, &a.label, a.visible, a.opacity) == (b.number, &b.label, b.visible, b.opacity)) {
            return;
        }
        self.redo.clear();
        self.undo.push(Step { document: old, revision: self.revision, cost });
        while self.undo.len() > 80 || self.undo.iter().map(|s| s.cost).sum::<usize>() > MAX_TILES {
            self.undo.remove(0);
        }
        self.seq += 1;
        self.revision = self.seq;
    }

    pub fn step(&mut self, current: &mut Document, forward: bool) {
        let (from, to) = if forward { (&mut self.redo, &mut self.undo) } else { (&mut self.undo, &mut self.redo) };
        if let Some(mut step) = from.pop() {
            std::mem::swap(&mut step.document, current);
            std::mem::swap(&mut step.revision, &mut self.revision);
            to.push(step);
        }
    }
}
