//! A rectangle needs no allocation. Other selections use one bit per
//! canvas pixel. Build the outline once when the selection changes.

use std::sync::{Arc, atomic::AtomicBool};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

use super::bitmap::{Area, Document, Dot, Pixel, check};

#[derive(Clone)]
pub struct Selection {
    pub area: Area,
    mask: Option<Arc<Mask>>,
}

struct Mask {
    width: usize,
    bits: Vec<u8>,
    edges: Vec<(Dot, Dot)>,
    fingerprint: u64,
}

impl From<Area> for Selection {
    fn from(area: Area) -> Self {
        Self { area, mask: None }
    }
}

impl Selection {
    pub fn contains(&self, point: Dot) -> bool {
        self.area.contains(point) && self.mask.as_ref().is_none_or(|m| m.has(point))
    }

    pub fn same(&self, other: &Selection) -> bool {
        self.area == other.area
            && match (&self.mask, &other.mask) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
    }

    pub fn target(&self) -> (Area, Option<u64>) {
        (self.area, self.mask.as_ref().map(|mask| mask.fingerprint))
    }

    pub fn rectangular(&self) -> bool {
        self.mask.is_none()
    }

    pub fn edges(&self) -> &[(Dot, Dot)] {
        self.mask.as_ref().map_or(&[], |mask| mask.edges.as_slice())
    }

    pub fn snapshot(&self) -> Value {
        match &self.mask {
            Some(mask) => json!({"area":self.area,"bits":STANDARD.encode(&mask.bits)}),
            None => json!(self.area),
        }
    }

    pub fn restore(width: usize, height: usize, state: &Value) -> Option<Self> {
        if let Ok(area) = serde_json::from_value::<Area>(state.clone()) {
            let all = Area::between(Dot(0, 0), Dot(width - 1, height - 1));
            return (all.contains(area.first) && all.contains(area.last)).then(|| Area::between(area.first, area.last).into());
        }
        if let Some(encoded) = state.get("bits")?.as_str() {
            let count = (width * height).div_ceil(8);
            if encoded.len() != count.div_ceil(3) * 4 {
                return None;
            }
            let bits = STANDARD.decode(encoded).ok()?;
            if bits.len() != count {
                return None;
            }
            return Mask { width, bits, edges: Vec::new(), fingerprint: 0 }.finish(height, &AtomicBool::new(false)).ok()?;
        }
        None
    }

    pub fn ellipse(doc: &Document, area: Area, stop: &AtomicBool) -> Result<Option<Self>, String> {
        let (w, h) = (area.width() as i64, area.height() as i64);
        let mut mask = Mask::new(doc);
        for y in area.first.1..=area.last.1 {
            check(stop)?;
            let dy = (y - area.first.1) as i64 * 2 + 1 - h;
            for x in area.first.0..=area.last.0 {
                let dx = (x - area.first.0) as i64 * 2 + 1 - w;
                if (dx * h).pow(2) + (dy * w).pow(2) <= (w * h).pow(2) {
                    mask.set(Dot(x, y));
                }
            }
        }
        mask.finish(doc.height, stop)
    }

    pub fn lasso(doc: &Document, path: &[Dot], stop: &AtomicBool) -> Result<Option<Self>, String> {
        if path.len() < 3 {
            return Ok(None);
        }
        let mut mask = Mask::new(doc);
        let mut crossings = Vec::new();
        let top = path.iter().map(|p| p.1).min().unwrap();
        let bottom = path.iter().map(|p| p.1).max().unwrap();
        for y in top..bottom {
            check(stop)?;
            crossings.clear();
            for (&Dot(x1, y1), &Dot(x2, y2)) in path.iter().zip(path.iter().cycle().skip(1)) {
                if (y1 > y) != (y2 > y) {
                    let t = (y as f64 + 0.5 - y1 as f64) / (y2 as f64 - y1 as f64);
                    crossings.push((x1 as f64 + (x2 as f64 - x1 as f64) * t).round() as usize);
                }
            }
            crossings.sort_unstable();
            for pair in crossings.chunks_exact(2) {
                for x in pair[0]..pair[1] {
                    mask.set(Dot(x, y));
                }
            }
        }
        mask.finish(doc.height, stop)
    }

    pub fn color(doc: &Document, at: Dot, tolerance: u8, connected: bool, clip: bool, stop: &AtomicBool) -> Result<Option<Self>, String> {
        let mut mask = Mask::new(doc);
        let layer = doc.current();
        let cols = doc.cols();
        let read = |p| if clip { layer.edit_pixel(cols, p) } else { doc.sample(p) };
        let reference = read(at);
        let similar = |p: Dot| {
            if clip && !doc.selected(p) {
                return false;
            }
            let value: Pixel = read(p);
            (value[3] == 0 && reference[3] == 0) || value.iter().zip(reference).all(|(c, v)| c.abs_diff(v) <= tolerance)
        };
        if connected && similar(at) {
            // Visit a full horizontal run, then queue a single seed for
            // each adjacent run. The mask doubles as the visited set.
            let mut pending = vec![(at.0 as u16, at.1 as u16)];
            while let Some((x, y)) = pending.pop() {
                check(stop)?;
                let (x, y) = (x as usize, y as usize);
                if mask.has(Dot(x, y)) {
                    continue;
                }
                let mut left = x;
                while left > 0 && !mask.has(Dot(left - 1, y)) && similar(Dot(left - 1, y)) {
                    left -= 1;
                }
                let mut above = false;
                let mut below = false;
                for x in left..doc.width {
                    let p = Dot(x, y);
                    if mask.has(p) || !similar(p) {
                        break;
                    }
                    mask.set(p);
                    for (row, in_run) in [(y.wrapping_sub(1), &mut above), (y + 1, &mut below)] {
                        let adjacent = Dot(x, row);
                        let yes = row < doc.height && !mask.has(adjacent) && similar(adjacent);
                        if yes && !*in_run {
                            pending.push((x as u16, row as u16));
                        }
                        *in_run = yes;
                    }
                }
            }
        } else if !connected {
            for y in 0..doc.height {
                check(stop)?;
                for x in 0..doc.width {
                    if similar(Dot(x, y)) {
                        mask.set(Dot(x, y));
                    }
                }
            }
        }
        mask.finish(doc.height, stop)
    }

    pub fn by(doc: &Document, mut include: impl FnMut(Dot) -> bool, stop: &AtomicBool) -> Result<Option<Self>, String> {
        let mut mask = Mask::new(doc);
        for y in 0..doc.height {
            check(stop)?;
            for x in 0..doc.width {
                if include(Dot(x, y)) {
                    mask.set(Dot(x, y));
                }
            }
        }
        mask.finish(doc.height, stop)
    }
}

impl Mask {
    fn new(doc: &Document) -> Self {
        Self { width: doc.width, bits: vec![0; (doc.width * doc.height).div_ceil(8)], edges: Vec::new(), fingerprint: 0 }
    }

    fn has(&self, Dot(x, y): Dot) -> bool {
        let i = y * self.width + x;
        self.bits[i / 8] & (1 << (i % 8)) != 0
    }

    fn set(&mut self, Dot(x, y): Dot) {
        let i = y * self.width + x;
        self.bits[i / 8] |= 1 << (i % 8);
    }

    fn finish(mut self, height: usize, stop: &AtomicBool) -> Result<Option<Selection>, String> {
        let (mut left, mut right, mut top, mut bottom) = (self.width, 0, height, 0);
        let mut count = 0;
        for y in 0..height {
            check(stop)?;
            for x in 0..self.width {
                if !self.has(Dot(x, y)) {
                    continue;
                }
                left = left.min(x);
                right = right.max(x);
                top = top.min(y);
                bottom = bottom.max(y);
                count += 1;
            }
        }
        if count == 0 {
            return Ok(None);
        }
        let area = Area::between(Dot(left, top), Dot(right, bottom));
        if count == area.width() * area.height() {
            return Ok(Some(area.into()));
        }
        // Coalesce collinear edges. For very noisy masks bound the
        // number of paint calls and show a bounding frame instead.
        'outline: for horizontal in [true, false] {
            let (x0, x1, y0, y1) = if horizontal { (left, right, top, bottom) } else { (top, bottom, left, right) };
            let point = |u, v| if horizontal { Dot(u, v) } else { Dot(v, u) };
            for v in y0..=y1 + 1 {
                check(stop)?;
                let mut start = None;
                for u in x0..=x1 + 1 {
                    let edge = u <= x1 && ((v > y0 && self.has(point(u, v - 1))) != (v <= y1 && self.has(point(u, v))));
                    if edge && start.is_none() {
                        start = Some(u);
                    }
                    if !edge && let Some(from) = start.take() {
                        self.edges.push((point(from, v), point(u, v)));
                        if self.edges.len() > 8192 {
                            self.edges.clear();
                            break 'outline;
                        }
                    }
                }
            }
        }
        // A pending edit applies to these exact pixels. Cache the key
        // once, when the worker finishes building the selection.
        self.fingerprint = olo_kit::style::key(&self.bits);
        Ok(Some(Selection { area, mask: Some(Arc::new(self)) }))
    }
}
