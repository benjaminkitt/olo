//! Bidirectional paragraphs keep their UTF-8 offsets in reading order.
//! Wrapping uses the advances in that order. Each finished row puts
//! the same clusters on screen in the order resolved for that row.

use crate::{LineLayout, Pixels, ShapedRun, WrapBoundary, px};
use smallvec::SmallVec;
use std::{ops::Range, sync::Arc};
use unicode_bidi::{BidiClass, Level, ParagraphBidiInfo};

/// A shaped cluster may have several glyphs, including marks offset
/// from their base. Its two caret edges come from the pen's advance.
#[derive(Clone, Debug)]
struct Cluster {
    bytes: Range<usize>,
    logical: Pixels,
    x: Range<Pixels>,
    level: Level,
    reset: bool,
    space: bool,
    rtl: bool,
    starts_row: bool,
}

impl Cluster {
    fn before(&self) -> Pixels {
        if self.rtl { self.x.end } else { self.x.start }
    }

    fn after(&self) -> Pixels {
        if self.rtl { self.x.start } else { self.x.end }
    }
}

/// Resolved directions and cluster positions for a line with right-to-left text.
#[derive(Clone, Debug)]
pub struct BidiLayout {
    base: Level,
    clusters: Vec<Cluster>,
    visual: Vec<usize>,
}

impl BidiLayout {
    /// Keep plain text on the usual shaping path, including accented
    /// Latin and CJK text without any right-to-left characters.
    pub(crate) fn resolve(text: &str) -> Option<ParagraphBidiInfo<'_>> {
        use BidiClass::*;
        if text.is_ascii() || !text.chars().any(|c| c >= '\u{590}' && matches!(unicode_bidi::bidi_class(c), R | AL | RLE | RLO | RLI | AN)) {
            return None;
        }
        Some(ParagraphBidiInfo::new(text, None))
    }

    pub(crate) fn new(info: ParagraphBidiInfo<'_>, starts: Vec<(usize, Pixels)>, width: Pixels, runs: &mut [ShapedRun]) -> Arc<Self> {
        use BidiClass::*;
        let mut clusters = Vec::with_capacity(starts.len());
        for (i, &(byte, x)) in starts.iter().enumerate() {
            let (end, right) = starts.get(i + 1).copied().unwrap_or((info.text.len(), width));
            let reset = matches!(info.original_classes[byte], WS | B | S | LRI | RLI | FSI | PDI | BN | RLE | LRE | RLO | LRO | PDF);
            let space = info.text.as_bytes()[byte] == b' ';
            clusters.push(Cluster { bytes: byte..end, logical: x, x: x..right, level: info.levels[byte], reset, space, rtl: false, starts_row: false });
        }
        let mut layout = Self { base: info.paragraph_level, clusters, visual: Vec::new() };
        layout.place(runs, &[], width);
        Arc::new(layout)
    }

    fn at(&self, byte: usize) -> usize {
        self.clusters.partition_point(|c| c.bytes.start < byte)
    }

    /// Whether the paragraph's trailing spaces sit on the left.
    pub fn is_rtl(&self) -> bool {
        self.base.is_rtl()
    }

    /// The editor wraps the same clusters itself to allow for tabs,
    /// pictures and justification. Given a range of cluster indices,
    /// return them from left to right and say which way each reads.
    pub fn visual_order(&self, row: Range<usize>) -> Vec<(usize, bool)> {
        let clusters = &self.clusters[row.clone()];
        if clusters.is_empty() {
            return Vec::new();
        }
        // UAX #9 L1 resets trailing whitespace to the paragraph level
        // at each soft break, before L2 reorders that row.
        let mut levels: Vec<_> = clusters.iter().map(|c| c.level).collect();
        for (level, cluster) in levels.iter_mut().zip(clusters).rev() {
            if !cluster.reset {
                break;
            }
            *level = self.base;
        }
        ParagraphBidiInfo::reorder_visual(&levels).into_iter().map(|i| (row.start + i, levels[i].is_rtl())).collect()
    }

    fn place(&mut self, runs: &mut [ShapedRun], wraps: &[WrapBoundary], width: Pixels) {
        if self.clusters.is_empty() {
            self.visual.clear();
            return;
        }
        let mut shifts = vec![px(0.0); self.clusters.len()];
        self.visual.clear();
        let mut start = 0;
        for boundary in wraps.iter().map(Some).chain([None]) {
            let end = boundary.map_or(self.clusters.len(), |b| self.at(runs[b.run_ix].glyphs[b.glyph_ix].index));
            if start == end {
                continue;
            }
            let mut pen = self.clusters[start].logical;
            let mut right = self.clusters.get(end).map_or(width, |c| c.logical);
            // Spaces after a word hang beyond the wrap margin. Here
            // they hang on the left, so the first letter still fits.
            if boundary.is_some() && self.is_rtl() {
                for space in self.clusters[start..end].iter().rev().take_while(|c| c.space) {
                    pen -= right - space.logical;
                    right = space.logical;
                }
            }
            for (index, rtl) in self.visual_order(start..end) {
                let next = self.clusters.get(index + 1).map_or(width, |c| c.logical);
                let c = &mut self.clusters[index];
                shifts[index] = pen - c.x.start;
                c.rtl = rtl;
                c.starts_row = index == start;
                let edge = if self.visual.len() + 1 == end { right } else { pen + (next - c.logical) };
                c.x = pen..edge;
                pen = edge;
                self.visual.push(index);
            }
            start = end;
        }
        let mut i = 0;
        for glyph in runs.iter_mut().flat_map(|r| &mut r.glyphs) {
            while self.clusters.get(i + 1).is_some_and(|c| c.bytes.start <= glyph.index) {
                i += 1;
            }
            glyph.position.x += shifts[i];
        }
    }

    pub(crate) fn wrapped(&self, runs: &mut [ShapedRun], wraps: &[WrapBoundary], width: Pixels, cut: Option<(usize, Pixels)>) -> Arc<Self> {
        let mut layout = self.clone();
        if let Some((len, x)) = cut {
            layout.clusters.retain(|c| c.logical < x);
            if width > x {
                layout.clusters.push(Cluster { bytes: len..len, logical: x, x: x..width, level: self.base, reset: true, space: false, rtl: self.base.is_rtl(), starts_row: false });
            }
        }
        layout.place(runs, wraps, width);
        Arc::new(layout)
    }

    pub(crate) fn tracked(&self, runs: &mut [ShapedRun], spacing: Pixels, width: Pixels) -> Arc<Self> {
        let mut layout = self.clone();
        for (i, c) in layout.clusters.iter_mut().enumerate() {
            c.logical += spacing * i as f32;
        }
        layout.place(runs, &[], width);
        Arc::new(layout)
    }

    /// The pen edges of the cluster at the given source position.
    pub fn cluster_bounds(&self, byte: usize) -> Option<Range<Pixels>> {
        self.clusters.get(self.at(byte)).map(|c| c.x.clone())
    }

    /// Clusters in a horizontal strip of an unwrapped line, from left to
    /// right. Their source byte ranges need not be in reading order.
    pub fn visible_clusters(&self, strip: Range<Pixels>) -> impl Iterator<Item = (Range<usize>, Range<Pixels>)> + '_ {
        let first = if strip.is_empty() { self.visual.len() } else { self.visual.partition_point(|&i| self.clusters[i].x.end <= strip.start) };
        self.visual[first..]
            .iter()
            .map(move |&i| &self.clusters[i])
            .take_while(move |c| c.x.start < strip.end)
            .filter(|c| !c.bytes.is_empty() && !c.x.is_empty())
            .map(|c| (c.bytes.clone(), c.x.clone()))
    }

    pub(crate) fn len(&self) -> usize {
        self.clusters.len()
    }

    pub(crate) fn caret(&self, byte: usize, trailing: bool) -> Pixels {
        let i = self.at(byte);
        let before = i.checked_sub(1).map(|k| &self.clusters[k]);
        let Some(next) = self.clusters.get(i) else { return before.map_or(px(0.0), Cluster::after) };
        if let Some(prev) = before && (trailing || (!next.starts_row && prev.level < next.level)) {
            return prev.after();
        }
        next.before()
    }

    pub(crate) fn hit(&self, x: Pixels, range: Range<usize>, closest: bool) -> usize {
        let end = self.at(range.end);
        let end = end + usize::from(self.clusters.get(end).is_some_and(|c| c.bytes.is_empty()));
        let visual = &self.visual[self.at(range.start)..end];
        if visual.is_empty() {
            return range.start;
        }
        let i = visual.partition_point(|&index| self.clusters[index].x.end <= x).min(visual.len() - 1);
        let cluster = &self.clusters[visual[i]];
        let after = if cluster.rtl { x - cluster.x.start < cluster.x.end - x } else { x - cluster.x.start > cluster.x.end - x };
        if closest && after { cluster.bytes.end } else { cluster.bytes.start }
    }
}

impl LineLayout {
    /// Directional layout, present only for text with right-to-left runs.
    pub fn bidi(&self) -> Option<&Arc<BidiLayout>> {
        self.bidi.as_ref()
    }

    /// Distance through the text before a byte in source order, used to
    /// measure a row before its words are put in visual order.
    pub fn logical_x_for_index(&self, byte: usize) -> Pixels {
        match &self.bidi {
            None => self.x_for_index(byte),
            Some(b) => b.clusters.get(b.at(byte)).map_or(self.width, |c| c.logical),
        }
    }

    /// Last source boundary that fits before a trailing ellipsis. In
    /// right-to-left text a hit test at this x finds a different byte.
    pub fn prefix_for_width(&self, width: Pixels) -> usize {
        let Some(bidi) = &self.bidi else { return self.index_for_x(width).unwrap_or(self.len) };
        if width >= self.width {
            return self.len;
        }
        let through = bidi.clusters.partition_point(|c| c.logical <= width);
        bidi.clusters.get(through.saturating_sub(1)).map_or(0, |c| c.bytes.start)
    }

    pub(crate) fn wrap_x(&self, b: WrapBoundary) -> Pixels {
        let glyph = self.glyph(b);
        if self.bidi.is_some() { self.logical_x_for_index(glyph.index) } else { glyph.position.x }
    }

    /// A continuous selection in the text may leave gaps on screen
    /// where a differently directed run starts or ends.
    pub fn x_ranges(&self, bytes: Range<usize>) -> SmallVec<[Range<Pixels>; 2]> {
        let mut result = SmallVec::<[Range<Pixels>; 2]>::new();
        if bytes.is_empty() {
            return result;
        }
        let Some(bidi) = &self.bidi else {
            result.push(self.x_for_index(bytes.start)..self.x_for_index(bytes.end));
            return result;
        };
        // Visit only the selected bytes. A drag over a long paragraph
        // asks for one range per row.
        let start = bidi.clusters.partition_point(|c| c.bytes.end <= bytes.start);
        for c in &bidi.clusters[start..bidi.at(bytes.end)] {
            if c.bytes.is_empty() || c.x.is_empty() {
                continue;
            }
            if let Some(last) = result.last_mut() && last.end == c.x.start {
                last.end = c.x.end;
            } else if let Some(last) = result.last_mut() && last.start == c.x.end {
                last.start = c.x.start;
            } else {
                result.push(c.x.clone());
            }
        }
        if result.len() > 1 {
            result.sort_by(|a, b| a.start.0.total_cmp(&b.start.0));
            result.dedup_by(|next, previous| {
                let adjacent = previous.end == next.start;
                if adjacent {
                    previous.end = next.end;
                }
                adjacent
            });
        }
        result
    }
}
