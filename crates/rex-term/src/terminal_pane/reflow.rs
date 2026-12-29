//! Keep only the replaced rows during a short terminal reflow.
//! Input, the caret and the terminal itself already use the new grid.

use super::{Bounds, CachedRow, ContentMask, Hsla, Metrics, Painter, PaneStyle, RowCache, paint_ink, point, px, size};
use crate::frame::Frame;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Grid {
    cols: usize,
    rows: usize,
}

impl Grid {
    fn of(frame: &Frame) -> Option<Self> {
        let cols = frame.rows.get(frame.order.first()?)?.row.cells.len();
        Some(Self { cols, rows: frame.order.len() })
    }

    fn destination(self, next: Self, index: usize, bottom: bool) -> Option<usize> {
        let row = if bottom { (index + next.rows).checked_sub(self.rows)? } else { index };
        (row < next.rows).then_some(row)
    }

    // Wrapped text enters the following row on the left when the grid
    // narrows. Limit the travel to two cells even on a very large jump.
    fn shift(self, next: Self, continued: bool) -> f32 {
        if continued { (self.cols as f32 - next.cols as f32).clamp(-2., 2.) } else { 0. }
    }
}

struct Strip {
    at: usize,
    shift: f32,
    row: CachedRow,
}

pub(super) struct Blend {
    old: Grid,
    new: Grid,
    rows: Vec<Strip>,
    cursor: Option<(u16, u16)>,
    start: Instant,
    duration: Duration,
}

impl RowCache {
    pub(super) fn begin_reflow(&mut self, frame: &Frame, style: &PaneStyle, enabled: bool, rebuild: bool) {
        let Some(duration) = style.resize_motion.filter(|d| enabled && !d.is_zero()) else {
            self.grid = None;
            self.blend = None;
            return;
        };
        if !rebuild && self.revision == frame.revision && self.grid.is_some() {
            return;
        }
        self.blend = None;
        let previous = self.grid.take();
        let Some(new) = Grid::of(frame) else { return };
        if frame.order.iter().any(|id| frame.rows[id].row.selection.is_some()) {
            return;
        }
        self.grid = Some(new);
        let Some(old) = previous.filter(|old| !rebuild && old != &new) else { return };
        let mut rows = Vec::new();
        for (index, id) in self.order.iter().enumerate() {
            let Some(id) = id else { continue };
            let Some(at) = old.destination(new, index, style.terminal_anchor_bottom) else { continue };
            // Leave unchanged row IDs in the normal cache. Move the rest
            // out before the new frame would replace or drop them.
            if let Some(kept) = frame.rows.get(id)
                && self.by_id.get(id).is_some_and(|row| row.revision == kept.revision)
            {
                continue;
            }
            if let Some(row) = self.by_id.remove(id) {
                let wrapped = row.continued || frame.rows[&frame.order[at]].row.wrap_continuation;
                rows.push(Strip { at, shift: old.shift(new, wrapped), row });
            }
        }
        if !rows.is_empty() {
            let cursor = frame.header.as_ref().and_then(|(_, cursor)| cursor.viewport_pos);
            self.blend = Some(Blend { old, new, rows, cursor, start: Instant::now(), duration });
        }
    }

    pub(super) fn finish_reflow(&mut self) {
        if let Some(blend) = &mut self.blend {
            // Row IDs can all change when a page is rewrapped. Skip lines
            // whose ink and background stayed exactly where they were.
            blend.rows.retain(|strip| {
                let Some(new) = self.order[strip.at].and_then(|id| self.by_id.get(&id)) else { return false };
                let old = &strip.row;
                old.glyphs != new.glyphs || old.bgs != new.bgs || old.shapes != new.shapes
            });
            if blend.rows.is_empty() {
                self.blend = None;
            }
        }
    }

    pub(super) fn blend_phase(&mut self, cursor: Option<(u16, u16)>, term: &olo_rex_vt::GhosttyTerminal) -> Option<f32> {
        let blend = self.blend.as_ref()?;
        let (cols, rows) = term.size();
        if cursor == blend.cursor
            && blend.new.cols == usize::from(cols)
            && blend.new.rows == usize::from(rows)
            && let Some(phase) = phase(blend.start.elapsed(), blend.duration)
        {
            return Some(phase);
        }
        self.blend = None;
        None
    }
}

fn phase(age: Duration, duration: Duration) -> Option<f32> {
    if age >= duration {
        return None;
    }
    let left = 1. - age.as_secs_f32() / duration.as_secs_f32();
    Some(1. - left * left)
}

impl Blend {
    pub(super) fn paint(&self, g: &mut Painter, origin: (f32, f32), m: &Metrics, paper: Hsla, phase: f32) {
        let (cw, ch) = m.cell;
        let grid = Bounds::new(point(px(origin.0), px(origin.1)), size(px(cw * self.new.cols as f32), px(ch * self.new.rows as f32)));
        let width = self.old.cols as f32 * cw;
        // The new rows are already in place. Fade their predecessors over
        // them in a separate layer, including the paper between color runs.
        g.with_content_mask(Some(ContentMask { bounds: grid }), |g| {
            g.with_element_opacity(Some(1. - phase), |g| {
                g.paint_layer(grid, |g| {
                    for strip in &self.rows {
                        let x = origin.0 + (strip.shift * phase * cw * m.scale).round() / m.scale;
                        let y = origin.1 + strip.at as f32 * ch;
                        let mut fill = |left: f32, right: f32, color: Hsla| {
                            if left < right {
                                g.paint_quad(olo_kit::fill(Bounds::new(point(px(x + left), px(y)), size(px(right - left), px(ch))), color));
                            }
                        };
                        let mut edge = 0.;
                        for bg in &strip.row.bgs {
                            fill(edge, bg.x, paper);
                            edge = bg.x + bg.width;
                            fill(bg.x, edge, bg.color);
                        }
                        fill(edge, width, paper);
                        paint_ink(g, &strip.row, x, y, m.baseline);
                    }
                });
            });
        });
        g.paint_again_within(0.);
    }
}

#[cfg(test)]
mod tests;
