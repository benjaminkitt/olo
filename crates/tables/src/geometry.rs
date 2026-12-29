//! Each axis stores only changes from the default size. Frozen headers,
//! cells, hit testing and scrolling all use these same cumulative edges.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use crate::{
    sheet::{COLS, ROWS},
    workbook::Layout,
};

#[derive(Clone, Copy)]
pub struct Span {
    pub index: usize,
    pub start: f32,
    pub extent: f32,
    pub clip: f32,
}

pub struct Axis {
    default: f32,
    count: usize,
    pinned: usize,
    breaks: Arc<Vec<(usize, f32)>>,
}

impl Axis {
    fn new(default: f32, count: usize, pinned: usize, sizes: &BTreeMap<usize, u16>, hidden: &BTreeSet<usize>, excluded: Option<&BTreeSet<usize>>) -> Self {
        let mut all = sizes.clone();
        for &i in hidden.iter().chain(excluded.into_iter().flatten()) {
            all.insert(i, 0);
        }
        let mut delta = 0.;
        let breaks = all
            .into_iter()
            .map(|(i, n)| {
                delta += f32::from(n) - default;
                (i + 1, delta)
            })
            .collect();
        Self { default, count, pinned, breaks: Arc::new(breaks) }
    }

    pub fn edge(&self, index: usize) -> f32 {
        let n = self.breaks.partition_point(|&(i, _)| i <= index);
        self.default * (index as f32) + if n == 0 { 0. } else { self.breaks[n - 1].1 }
    }

    pub fn extent(&self, index: usize) -> f32 {
        self.edge(index + 1) - self.edge(index)
    }
    pub fn total(&self) -> f32 {
        self.edge(self.count)
    }

    pub fn freeze(&self, room: f32) -> f32 {
        let pinned = self.edge(self.pinned);
        if room - pinned >= self.default.min(48.) { pinned } else { 0. }
    }

    pub fn find(&self, dist: f32) -> usize {
        if self.breaks.is_empty() {
            return ((dist / self.default) as usize).min(self.count - 1);
        }
        let mut lo = 0;
        let mut hi = self.count;
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.edge(mid + 1) <= dist {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo.min(self.count - 1)
    }

    pub fn visible(&self, room: f32, offset: f32) -> Vec<Span> {
        let pinned = self.freeze(room);
        let mut spans = Vec::new();
        for (clip, end, shift) in [(0., pinned, 0.), (pinned, room, offset)] {
            if end <= clip {
                continue;
            }
            let mut index = self.find(clip + shift);
            while index < self.count {
                let start = self.edge(index) - shift;
                if start >= end {
                    break;
                }
                let extent = self.extent(index);
                if extent <= 0. {
                    let next = self.find(self.edge(index));
                    if next <= index {
                        break;
                    }
                    index = next;
                    continue;
                }
                spans.push(Span { index, start, extent, clip });
                index += 1;
            }
        }
        spans
    }

    pub fn locate(&self, pos: f32, room: f32, offset: f32) -> (usize, f32) {
        let shift = if pos < self.freeze(room) { 0. } else { offset };
        let index = self.find((pos + shift).max(0.));
        (index, self.edge(index + 1) - shift - pos)
    }

    pub fn on_screen(&self, index: usize, room: f32, offset: f32) -> bool {
        let pinned = self.freeze(room);
        let start = self.edge(index);
        start < pinned || (start < room + offset && self.edge(index + 1) > pinned + offset)
    }

    pub fn reveal(&self, index: usize, room: f32) -> Option<(f32, f32)> {
        if room <= 0. {
            return None;
        }
        let pinned = self.freeze(room);
        let start = self.edge(index);
        if start < pinned {
            return None;
        }
        Some((start - pinned, self.edge(index + 1).min(start + (room - pinned))))
    }

    pub fn skip(&self, from: usize, delta: isize) -> usize {
        let next = from.saturating_add_signed(delta).min(self.count - 1);
        if delta == 0 || self.extent(next) > 0. {
            return next;
        }
        let pos = self.edge(next);
        let next = self.find(if delta < 0 { (pos - 1.).max(0.) } else { pos });
        if self.extent(next) > 0. { next } else { from }
    }
}

pub struct Grid {
    pub cols: Axis,
    pub rows: Axis,
}

impl Grid {
    pub fn new(layout: &Layout, filtered: Option<&BTreeSet<usize>>) -> Self {
        Self {
            cols: Axis::new(112., COLS, layout.freeze.col, &layout.widths, &layout.hidden_cols, None),
            rows: Axis::new(24., ROWS, layout.freeze.row, &layout.heights, &layout.hidden_rows, filtered),
        }
    }
}

impl Default for Grid {
    fn default() -> Self {
        Self::new(&Layout::default(), None)
    }
}
