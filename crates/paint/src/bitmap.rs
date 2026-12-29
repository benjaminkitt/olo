//! Copy a tile the first time a stroke touches it. A saved revision and
//! the file worker can keep using the other tiles while the person paints.

use std::sync::{
    Arc, LazyLock, OnceLock,
    atomic::{AtomicBool, Ordering},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use olo_kit::{RenderImage, pictures};
use serde::{Deserialize, Serialize};

use super::{layers::Properties, selection::Selection};

pub type Pixel = [u8; 4];
pub const CLEAR: Pixel = [0; 4];
pub const SIDE: usize = 64;
// Keep the decoder and transforms within the original single-image limit.
// A 3840 × 2160 canvas takes 2040 slots. Its empty overlay and mask share
// fill tiles until the first stroke changes them.
pub const MAX_TILES: usize = 2048;
pub(super) const MAX_SLOTS: usize = 3 * MAX_TILES;
const MAX_PAINTED_TILES: usize = 2304;
// At most 48.01 MiB of Base64 pixels leaves room for the selection and
// 12 MiB of undo records in OTalk’s 64 MiB private handoff.
const FILLS: [Pixel; 3] = [CLEAR, [255; 4], [0, 0, 0, 255]];
pub(super) const MAX_BLOCKS: usize = MAX_PAINTED_TILES + FILLS.len();
static SHARED: LazyLock<[Arc<Tile>; FILLS.len()]> = LazyLock::new(|| FILLS.map(|pixel| Arc::new(Tile::new(vec![pixel; SIDE * SIDE]))));
const TILE_BYTES: usize = SIDE * SIDE * 4;
const MAX_SIDE: usize = 4096;
pub const TOO_LARGE: &str = "Paint can open images up to 4,096 pixels per side with up to 36 MiB of layer pixels.";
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

    pub fn width(self) -> usize {
        self.last.0 - self.first.0 + 1
    }
    pub fn height(self) -> usize {
        self.last.1 - self.first.1 + 1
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
    Move,
    Ellipse,
    Lasso,
    Wand,
    Color,
    Gradient,
    Airbrush,
    Clone,
    Smudge,
    Text,
    Pan,
}

impl Tool {
    pub const ALL: [(Self, &'static str, &'static str, &'static str); 19] = [
        (Self::Brush, "brush", "Brush", "b"),
        (Self::Pixel, "pixel", "Pencil", "p"),
        (Self::Line, "line", "Line", "l"),
        (Self::Box, "box", "Rectangle", "r"),
        (Self::Erase, "erase", "Eraser", "e"),
        (Self::Fill, "fill", "Fill", "f"),
        (Self::Pick, "pick", "Pick color", "i"),
        (Self::Select, "select", "Select", "s"),
        (Self::Move, "move", "Move", "m"),
        (Self::Ellipse, "ellipse", "Ellipse", "o"),
        (Self::Lasso, "lasso", "Lasso", "a"),
        (Self::Wand, "wand", "Magic wand", "w"),
        (Self::Color, "color", "Select by color", "c"),
        (Self::Gradient, "gradient", "Gradient", "g"),
        (Self::Airbrush, "airbrush", "Airbrush", "j"),
        (Self::Clone, "clone", "Clone stamp", "k"),
        (Self::Smudge, "smudge", "Smudge", "u"),
        (Self::Text, "text", "Text", "t"),
        (Self::Pan, "pan", "Pan", "h"),
    ];
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.iter().find(|a| a.1 == name).map(|a| a.0)
    }
    pub fn label(self) -> &'static str {
        Self::ALL.iter().find(|a| a.0 == self).unwrap().2
    }
    pub fn selection(self) -> bool {
        matches!(self, Self::Select | Self::Ellipse | Self::Lasso | Self::Wand | Self::Color)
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
    alpha: OnceLock<Alpha>,
    image: OnceLock<Option<Arc<RenderImage>>>,
    text: OnceLock<String>,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Alpha {
    Empty,
    Binary,
    Partial,
}

impl Clone for Tile {
    fn clone(&self) -> Self {
        Self::new(self.pixels.clone())
    }
}

impl Tile {
    pub fn new(pixels: Vec<Pixel>) -> Self {
        Self { pixels, alpha: OnceLock::new(), image: OnceLock::new(), text: OnceLock::new() }
    }

    pub(super) fn alpha(&self) -> Alpha {
        *self.alpha.get_or_init(|| {
            let mut coverage = Alpha::Empty;
            for pixel in &self.pixels {
                match pixel[3] {
                    0 => {}
                    255 => coverage = Alpha::Binary,
                    _ => return Alpha::Partial,
                }
            }
            coverage
        })
    }

    pub fn image(&self) -> Option<&Arc<RenderImage>> {
        self.image
            .get_or_init(|| {
                if self.alpha() == Alpha::Empty {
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

    pub(super) fn fill(pixel: Pixel) -> Arc<Self> {
        match FILLS.iter().position(|&p| p == pixel) {
            Some(i) => SHARED[i].clone(),
            None => Arc::new(Self::new(vec![pixel; SIDE * SIDE])),
        }
    }

    pub fn from_text(value: &str) -> Option<Arc<Self>> {
        if value.len() == 8 {
            let pixel = Pixel::try_from(STANDARD.decode(value).ok()?).ok()?;
            return Some(Self::fill(pixel));
        }
        if value.len() != TILE_BYTES.div_ceil(3) * 4 {
            return None;
        }
        let bytes = STANDARD.decode(value).ok()?;
        if bytes.len() != TILE_BYTES {
            return None;
        }
        Some(Arc::new(Self::new(bytes.as_chunks::<4>().0.to_vec())))
    }

    fn edit(&mut self) -> &mut [Pixel] {
        self.alpha.take();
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
    pub mask: Option<Vec<Arc<Tile>>>,
    pub props: Properties,
}

impl Layer {
    pub fn solid(number: u32, count: usize, pixel: Pixel) -> Self {
        Self { number, label: String::new(), visible: true, opacity: 100, tiles: Self::blank_plane(count, pixel), mask: None, props: Properties::default() }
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

    pub fn pixel(&self, cols: usize, p: Dot) -> Pixel {
        Self::read(&self.tiles, cols, p)
    }

    pub fn write(tiles: &mut [Arc<Tile>], cols: usize, Dot(x, y): Dot, ink: Pixel) {
        let tile = &mut tiles[(y / SIDE) * cols + x / SIDE];
        let offset = (y % SIDE) * SIDE + x % SIDE;
        if tile.pixels[offset] != ink {
            Arc::make_mut(tile).edit()[offset] = ink;
        }
    }

    pub fn read(tiles: &[Arc<Tile>], cols: usize, Dot(x, y): Dot) -> Pixel {
        tiles[(y / SIDE) * cols + x / SIDE].pixels[(y % SIDE) * SIDE + x % SIDE]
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
        Self::compact(&mut layer.tiles, width, height);
        layer
    }

    // A PNG has no padding. Ignore the unused end of a partial tile so
    // white masks also share the last row when a painting is reopened.
    fn compact(tiles: &mut [Arc<Tile>], width: usize, height: usize) {
        let cols = width.div_ceil(SIDE);
        for (id, tile) in tiles.iter_mut().enumerate() {
            let pixel = tile.pixels[0];
            let Some(index) = FILLS.iter().position(|&p| p == pixel) else { continue };
            let shared = &SHARED[index];
            if Arc::ptr_eq(tile, shared) {
                continue;
            }
            let w = (width - id % cols * SIDE).min(SIDE);
            let h = (height - id / cols * SIDE).min(SIDE);
            if tile.pixels.chunks_exact(SIDE).take(h).all(|row| row[..w].iter().all(|&p| p == pixel)) {
                *tile = shared.clone();
            }
        }
    }

    // A duplicated layer shares allocations until edited. Reserve room
    // for both PNGs because the file stores the layers independently.
    fn painted_tiles(&self) -> usize {
        let fills = &*SHARED;
        self.tiles.iter().chain(self.mask.iter().flatten()).filter(|t| !fills.iter().any(|fill| Arc::ptr_eq(t, fill))).count()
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
    pub selection: Option<Selection>,
    pub composite: super::compositor::Composite,
}

impl Document {
    pub fn fits(width: usize, height: usize, layers: usize) -> bool {
        if !(1..=MAX_SIDE).contains(&width) || !(1..=MAX_SIDE).contains(&height) || !(1..=16).contains(&layers) {
            return false;
        }
        let count = width.div_ceil(SIDE) * height.div_ceil(SIDE);
        count <= MAX_TILES && count * layers <= MAX_SLOTS
    }

    pub fn new(width: usize, height: usize) -> Self {
        assert!(Self::fits(width, height, 2));
        let count = width.div_ceil(SIDE) * height.div_ceil(SIDE);
        let layers = vec![Layer::solid(0, count, [255; 4]), Layer::solid(1, count, CLEAR)];
        Self { width, height, layers, active: 1, selection: None, composite: Default::default() }
    }

    pub fn cols(&self) -> usize {
        self.width.div_ceil(SIDE)
    }

    pub fn area(&self) -> Area {
        Area { first: Dot(0, 0), last: Dot(self.width - 1, self.height - 1) }
    }

    pub fn bounds(&self) -> Area {
        self.selection.as_ref().map_or_else(|| self.area(), |s| s.area)
    }
    pub fn selected(&self, point: Dot) -> bool {
        self.selection.as_ref().is_none_or(|s| s.contains(point))
    }

    pub fn current(&self) -> &Layer {
        &self.layers[self.active]
    }

    pub(super) fn fits_pixels(&self) -> bool {
        self.planes() * self.current().tiles.len() <= MAX_PAINTED_TILES || self.layers.iter().map(Layer::painted_tiles).sum::<usize>() <= MAX_PAINTED_TILES
    }

    pub(super) fn prepare_edit(&mut self, stop: &AtomicBool) -> Result<(), String> {
        if self.planes() * self.current().tiles.len() > MAX_PAINTED_TILES {
            for layer in &mut self.layers {
                check(stop)?;
                Layer::compact(&mut layer.tiles, self.width, self.height);
                if let Some(mask) = &mut layer.mask {
                    Layer::compact(mask, self.width, self.height);
                }
            }
            if !self.fits_pixels() {
                return Err(TOO_LARGE.into());
            }
        }
        self.prepare_tiles(stop)
    }

    pub fn prepare_tiles(&self, stop: &AtomicBool) -> Result<(), String> {
        for layer in &self.layers {
            for tile in layer.tiles.iter().chain(layer.mask.iter().flatten()) {
                check(stop)?;
                tile.image();
                tile.text();
            }
        }
        for id in 0..self.current().tiles.len() {
            check(stop)?;
            if self.composite_needed(id) {
                self.composite_tile(id);
            }
        }
        Ok(())
    }

    pub fn can_add(&self) -> bool {
        self.layers.len() < 16 && self.room_for(1)
    }

    pub(super) fn can_duplicate(&self, at: usize) -> bool {
        let layer = &self.layers[at];
        let extra = if layer.mask.is_some() { 2 } else { 1 };
        self.layers.len() < 16
            && self.room_for(extra)
            && ((self.planes() + extra) * layer.tiles.len() <= MAX_PAINTED_TILES || self.layers.iter().map(Layer::painted_tiles).sum::<usize>() + layer.painted_tiles() <= MAX_PAINTED_TILES)
    }

    pub fn add(&mut self, duplicate: bool) {
        if !self.can_add() || (duplicate && !self.can_duplicate(self.active)) {
            return;
        }
        let number = (1..).find(|n| !self.layers.iter().any(|layer| layer.number == *n)).unwrap();
        let layer = if duplicate { Layer { number, label: String::new(), ..self.current().clone() } } else { Layer::solid(number, self.current().tiles.len(), CLEAR) };
        self.active += 1;
        self.layers.insert(self.active, layer);
    }

    pub fn sample(&self, at: Dot) -> Pixel {
        let cols = self.cols();
        self.layers.iter().fold(CLEAR, |below, layer| layer.composited(cols, at, below))
    }

    fn span(&mut self, cols: usize, y: usize, left: usize, right: usize, ink: Pixel) {
        let props = &self.current().props;
        if !props.lock_alpha && !props.edit_mask && self.selection.as_ref().is_none_or(Selection::rectangular) {
            self.layers[self.active].span(cols, y, left, right, ink);
        } else {
            for x in left..=right {
                if self.selected(Dot(x, y)) {
                    self.layers[self.active].put(cols, Dot(x, y), ink);
                }
            }
        }
    }

    pub fn stroke(&mut self, a: Dot, b: Dot, nib: Nib) {
        if !self.current().editable() {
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
            self.span(cols, low + offset, left.max(nib.clip.first.0), right.min(nib.clip.last.0), ink);
        }
    }

    pub fn clear(&mut self, area: Area, stop: &AtomicBool) -> Result<(), String> {
        let cols = self.cols();
        for y in area.first.1..=area.last.1 {
            check(stop)?;
            self.span(cols, y, area.first.0, area.last.0, CLEAR);
        }
        Ok(())
    }

    pub fn fill(&mut self, at: Dot, nib: Nib, stop: &AtomicBool) -> Result<(), String> {
        if !self.current().editable() || !self.selected(at) || !nib.clip.contains(at) {
            return Ok(());
        }
        let cols = self.cols();
        let mut view = self.clone();
        if view.selection.is_none() {
            view.selection = Some(nib.clip.into());
        }
        let Some(region) = Selection::color(&view, at, 0, true, true, stop)? else {
            return Ok(());
        };
        let old = self.selection.replace(region);
        let area = self.bounds();
        for y in area.first.1..=area.last.1 {
            check(stop)?;
            self.span(cols, y, area.first.0, area.last.0, nib.ink);
        }
        self.selection = old;
        Ok(())
    }

    // Bound retained history by the tiles a revision keeps alive, even
    // when a whole layer is removed or a region is filled at once.
    pub(super) fn difference(&self, other: &Self) -> usize {
        let fills = &*SHARED;
        let mut edited = false;
        let mut cost = 0;
        for layer in &self.layers {
            let next = other.layers.iter().find(|l| l.number == layer.number);
            let mut changed = |tiles: &[Arc<Tile>], others: Option<&[Arc<Tile>]>| {
                let others = others.unwrap_or_default();
                for (i, tile) in tiles.iter().enumerate() {
                    if others.get(i).is_none_or(|b| !Arc::ptr_eq(tile, b)) {
                        edited = true;
                        cost += usize::from(!fills.iter().any(|fill| Arc::ptr_eq(tile, fill)));
                    }
                }
            };
            changed(&layer.tiles, next.map(|l| l.tiles.as_slice()));
            changed(layer.mask.as_deref().unwrap_or_default(), next.and_then(|l| l.mask.as_deref()));
        }
        // Adding a blank plane is still an edit and must be undoable.
        cost.max(usize::from(edited))
    }
}

pub fn check(stop: &AtomicBool) -> Result<(), String> {
    if stop.load(Ordering::Relaxed) { Err(CANCELLED.to_owned()) } else { Ok(()) }
}

#[derive(Clone)]
pub(super) struct Step {
    pub(super) name: String,
    pub(super) document: Document,
    pub(super) revision: u64,
    pub(super) cost: usize,
}

#[derive(Clone, Default)]
pub struct History {
    pub(super) undo: Vec<Step>,
    pub(super) redo: Vec<Step>,
    pub(super) revision: u64,
    pub(super) seq: u64,
    pub(super) saved: Option<u64>,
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

    pub fn record(&mut self, mut old: Document, current: &Document, name: &'static str) {
        let cost = old.difference(current).max(current.difference(&old));
        if cost == 0
            && old.width == current.width
            && old.height == current.height
            && old.layers.iter().zip(&current.layers).all(|(a, b)| (a.number, &a.label, a.visible, a.opacity, &a.props) == (b.number, &b.label, b.visible, b.opacity, &b.props))
        {
            return;
        }
        old.composite = Default::default();
        self.redo.clear();
        self.undo.push(Step { name: name.to_owned(), document: old, revision: self.revision, cost });
        // Retain at least the last operation, even for a full-canvas resize.
        while self.undo.len() > 80 || self.undo.len() > 1 && self.undo.iter().map(|s| s.cost).sum::<usize>() > MAX_TILES {
            self.undo.remove(0);
        }
        self.seq += 1;
        self.revision = self.seq;
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn position(&self) -> usize {
        self.undo.len()
    }
    pub fn len(&self) -> usize {
        self.undo.len() + 1 + self.redo.len()
    }
    pub fn entry<'a>(&'a self, current: &'a Document, i: usize) -> Option<(&'a str, &'a Document, u64)> {
        let (doc, version) = if i < self.position() {
            let s = self.undo.get(i)?;
            (&s.document, s.revision)
        } else if i == self.position() {
            (current, self.revision)
        } else {
            let s = self.redo.iter().rev().nth(i - self.position() - 1)?;
            (&s.document, s.revision)
        };
        // A bounded history may have dropped the original painting,
        // including when only the nearest steps fit in an upgrade.
        let name = if i == 0 {
            if version == 0 { "Original" } else { "Earlier" }
        } else if i <= self.position() {
            self.undo[i - 1].name.as_str()
        } else {
            self.redo.iter().rev().nth(i - self.position() - 1)?.name.as_str()
        };
        Some((name, doc, version))
    }

    pub fn step(&mut self, current: &mut Document, forward: bool) {
        let (from, to) = if forward { (&mut self.redo, &mut self.undo) } else { (&mut self.undo, &mut self.redo) };
        if let Some(mut step) = from.pop() {
            std::mem::swap(&mut step.document, current);
            std::mem::swap(&mut step.revision, &mut self.revision);
            // Undoing a stroke leaves most surfaces valid. Carry the
            // cache forward and let the compositor check each stack.
            let cache = std::mem::take(&mut step.document.composite);
            if (step.document.width, step.document.height) == (current.width, current.height) {
                current.composite = cache;
            }
            to.push(step);
        }
    }
}
