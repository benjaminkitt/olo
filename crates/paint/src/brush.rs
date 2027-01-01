//! Strokes sample the pressure of each input event. The next dab keeps
//! its distance along the path when moves arrive at uneven intervals.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;

use serde::{Deserialize, Serialize};

use super::{
    Drag,
    bitmap::{Document, Dot, Pixel, SIDE, Tool, check},
    layers::Blend,
};

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(default)]
pub struct Brush {
    pub hardness: u8,
    pub spacing: u8,
    pub opacity: u8,
    pub smoothing: u8,
    pub pressure: bool,
    pub tolerance: u8,
}

impl Default for Brush {
    fn default() -> Self {
        Self { hardness: 100, spacing: 15, opacity: 100, smoothing: 0, pressure: true, tolerance: 24 }
    }
}

impl Brush {
    pub fn valid(self) -> bool {
        self.hardness <= 100 && self.opacity <= 100 && (1..=200).contains(&self.spacing) && self.smoothing <= 95
    }
}

#[derive(Default)]
pub struct Trail {
    next: f32,
    previous: Option<(f32, f32, f32)>,
    coverage: HashMap<usize, Box<[u8; SIDE * SIDE]>>,
    carried: Option<Pixel>,
}

// A transparent pixel carries no color. Mixing its RGB directly into
// a smudge would leave a dark fringe when the layer is shown over white.
fn mix(a: Pixel, b: Pixel, strength: u8) -> Pixel {
    let left = u32::from(a[3]) * u32::from(255 - strength);
    let right = u32::from(b[3]) * u32::from(strength);
    let weight = left + right;
    if weight < 128 {
        return [0; 4];
    }
    let mut out = [0; 4];
    for c in 0..3 {
        out[c] = ((u32::from(a[c]) * left + u32::from(b[c]) * right + weight / 2) / weight) as u8;
    }
    out[3] = ((weight + 127) / 255) as u8;
    out
}

fn alpha(pixel: Pixel, strength: u8) -> Pixel {
    let mut value = pixel;
    value[3] = ((u16::from(pixel[3]) * u16::from(strength) + 127) / 255) as u8;
    value
}

impl Drag {
    pub fn paint_to(&mut self, doc: &mut Document, to: Dot, pressure: Option<f32>, end: bool) {
        let nib = self.nib;
        let brush = self.brush;
        let pressure = pressure.filter(|v| brush.pressure && v.is_finite());
        let simple = brush.hardness == 100 && brush.opacity == 100 && brush.spacing <= 15 && brush.smoothing == 0 && pressure.is_none() && self.trail.previous.is_none();
        if nib.tool == Tool::Pixel || (simple && matches!(nib.tool, Tool::Brush | Tool::Erase | Tool::Line | Tool::Box)) {
            doc.stroke(self.last, to, nib);
            self.last = to;
            return;
        }
        let (mut x, mut y) = (to.0 as f32, to.1 as f32);
        let first = self.trail.previous.is_none();
        let pressure = pressure.unwrap_or(1.).clamp(0.01, 1.);
        let (u, v, prior) = self.trail.previous.unwrap_or((self.last.0 as f32, self.last.1 as f32, pressure));
        // The pen can press harder without moving. Keep the spacing along
        // the path intact and let the airbrush timer control its build-up.
        if !first && !end && self.last == to {
            self.trail.previous = Some((u, v, pressure));
            if pressure > prior && !matches!(nib.tool, Tool::Smudge | Tool::Airbrush) {
                self.dab(doc, u, v, pressure);
            }
            return;
        }
        // The release frame carries zero pressure. Finish smoothing with
        // the last sample taken while the tip was touching the tablet.
        let pressure = if end { prior } else { pressure };
        if !end {
            let smoothing = f32::from(brush.smoothing) * 0.01;
            x += (u - x) * smoothing;
            y += (v - y) * smoothing;
        }
        self.trail.previous = Some((x, y, pressure));
        let distance = (x - u).hypot(y - v);
        let spacing = (nib.width as f32 * f32::from(brush.spacing) * 0.01).max(1.);
        while self.trail.next <= distance {
            let t = if distance == 0. { 1. } else { self.trail.next / distance };
            self.dab(doc, u + t * (x - u), v + t * (y - v), prior + t * (pressure - prior));
            self.trail.next += spacing;
        }
        if !first && end && brush.smoothing > 0 && distance > 0. && self.trail.next - distance < spacing * 0.9 {
            self.dab(doc, x, y, pressure);
        }
        self.trail.next -= distance;
        self.last = to;
    }

    pub fn spray(&mut self, doc: &mut Document) {
        if let Some((x, y, p)) = self.trail.previous {
            self.dab(doc, x, y, p);
        }
    }

    fn dab(&mut self, doc: &mut Document, x: f32, y: f32, pressure: f32) {
        let nib = self.nib;
        let cols = doc.cols();
        let center = Dot((x.round() as usize).min(doc.width - 1), (y.round() as usize).min(doc.height - 1));
        let radius = (nib.width as f32 * 0.5 * pressure.sqrt()).max(0.5);
        let hardness = if nib.tool == Tool::Airbrush { 0. } else { f32::from(self.brush.hardness) * 0.01 };
        let strength = f32::from(self.brush.opacity) * 0.01 * pressure * if nib.tool == Tool::Airbrush { 0.15 } else { 1. };
        if nib.tool == Tool::Smudge {
            let source = doc.current().edit_pixel(cols, center);
            self.trail.carried = Some(self.trail.carried.map_or(source, |p| mix(p, source, 36)));
        }
        let radius_i = radius.ceil() as usize;
        for row in center.1.saturating_sub(radius_i).max(nib.clip.first.1)..=(center.1 + radius_i).min(nib.clip.last.1) {
            for col in center.0.saturating_sub(radius_i).max(nib.clip.first.0)..=(center.0 + radius_i).min(nib.clip.last.0) {
                let at = Dot(col, row);
                if !doc.selected(at) {
                    continue;
                }
                let distance = (col as f32 - x).hypot(row as f32 - y);
                let weight = if radius <= 0.5 && at == center { 1. } else { ((radius + 0.5 - distance) / ((1. - hardness) * radius + 1.)).clamp(0., 1.) };
                let power = (strength * weight * 255.).round() as u8;
                if power == 0 {
                    continue;
                }
                let build = matches!(nib.tool, Tool::Airbrush | Tool::Smudge);
                let old = if build {
                    doc.current().edit_pixel(cols, at)
                } else {
                    let tile = self.trail.coverage.entry((row / SIDE) * cols + col / SIDE).or_insert_with(|| Box::new([0; SIDE * SIDE]));
                    let value = &mut tile[row % SIDE * SIDE + col % SIDE];
                    if *value >= power {
                        continue;
                    }
                    *value = power;
                    self.before.current().edit_pixel(cols, at)
                };
                let pixel = match nib.tool {
                    Tool::Erase => alpha(old, 255 - power),
                    Tool::Clone => {
                        let Some(anchor) = self.clone_source else {
                            return;
                        };
                        let source = Dot((col + anchor.0).wrapping_sub(self.start.0), (row + anchor.1).wrapping_sub(self.start.1));
                        if !self.before.area().contains(source) {
                            continue;
                        }
                        Blend::Normal.over(old, alpha(self.before.sample(source), power))
                    }
                    Tool::Smudge => mix(old, self.trail.carried.unwrap_or(old), power),
                    _ => Blend::Normal.over(old, alpha(nib.ink, power)),
                };
                doc.layers[doc.active].put(cols, at, pixel);
            }
        }
    }

    pub fn shape(&mut self, doc: &mut Document, to: Dot) {
        *doc = self.before.clone();
        self.last = self.start;
        self.trail = Trail::default();
        self.brush.smoothing = 0;
        if self.nib.tool == Tool::Box {
            let mut line = self.nib;
            line.tool = Tool::Line;
            self.nib = line;
            for p in [Dot(self.start.0, to.1), to, Dot(to.0, self.start.1), self.start] {
                self.paint_to(doc, p, None, true);
            }
            self.nib.tool = Tool::Box;
            self.last = to;
        } else {
            self.paint_to(doc, to, None, true);
        }
    }
}

impl Document {
    pub fn gradient(&mut self, from: Dot, to: Dot, first: Pixel, last: Pixel, opacity: u8, stop: &AtomicBool) -> Result<(), String> {
        let (dx, dy) = (to.0 as f32 - from.0 as f32, to.1 as f32 - from.1 as f32);
        let length = (dx * dx + dy * dy).max(1.);
        let area = self.bounds();
        let cols = self.cols();
        for y in area.first.1..=area.last.1 {
            check(stop)?;
            for x in area.first.0..=area.last.0 {
                let dot = Dot(x, y);
                if !self.selected(dot) {
                    continue;
                }
                let t = ((x as f32 - from.0 as f32) * dx + (y as f32 - from.1 as f32) * dy) / length;
                let ink = mix(first, last, (t.clamp(0., 1.) * 255.).round() as u8);
                let old = self.current().edit_pixel(cols, dot);
                self.layers[self.active].put(cols, dot, Blend::Normal.over(old, alpha(ink, ((u16::from(opacity) * 255 + 50) / 100) as u8)));
            }
        }
        Ok(())
    }
}
