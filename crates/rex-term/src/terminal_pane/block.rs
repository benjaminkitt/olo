//! Draw the block over the row, then put the ink it covered back at
//! its original baseline. The row can contain a prediction or a ligature
//! spanning the block. Neither can be reconstructed from one VT cell.

use super::*;

pub(super) struct Block {
    pub(super) fill: olo_kit::PaintQuad,
    pub(super) ink: Hsla,
}

// Keep the outline on the same two cells when the pane loses focus.
pub(super) fn cell_bounds(mut cell: Bounds<Pixels>, wide: CellWide) -> Bounds<Pixels> {
    if wide == CellWide::SpacerTail {
        cell.origin.x -= cell.size.width;
    }
    if matches!(wide, CellWide::Wide | CellWide::SpacerTail) {
        cell.size.width *= 2.;
    }
    cell
}

pub(super) fn outline(g: &mut Painter, rect: Bounds<Pixels>, color: Hsla, line_px: f32, look: CursorLook) {
    let t = line_px.max(0.5);
    let radius = look.radius(rect.size.width.into(), rect.size.height.into());
    g.paint_quad(olo_kit::outline(rect.inset(px(t * 0.5)), color, olo_kit::BorderStyle::Solid).border_widths(px(2. * t)).corner_radii(radius));
}

impl Block {
    pub(super) fn new(cell: Bounds<Pixels>, wide: CellWide, cursor: Rgb, ink: Rgb, minimum: f32, look: CursorLook) -> Self {
        let bounds = cell_bounds(cell, wide);
        let radius = look.radius(bounds.size.width.into(), bounds.size.height.into());
        let fill = olo_kit::fill(bounds, hsla(cursor)).corner_radii(radius);
        let ink = hsla(themes::visible_ink(ink, cursor, minimum.max(settings::MINIMUM_CONTRAST)));
        Self { fill, ink }
    }
}

// Only the row with the block needs an index. Glyphs can arrive out of
// order from the ASCII table, shaping and emoji fallback. Reuse the
// index across blinks, horizontal motion and scrolling.
#[derive(Default)]
pub(super) struct Index {
    pub(super) row: Option<(RowId, u64)>,
    // (column, first column of the cluster, position in shapes then glyphs)
    slots: Vec<(u16, u16, usize)>,
}

impl Index {
    pub(super) fn prepare(&mut self, id: RowId, row: &CachedRow, cw: f32) {
        let key = (id, row.revision);
        if self.row == Some(key) {
            return;
        }
        // A prediction has no revision. It is a fresh row for this frame.
        self.row = (row.revision != 0).then_some(key);
        self.slots.clear();
        let mut add = |(start, end): (u16, u16), part| {
            self.slots.extend((start..end).map(|col| (col, start, part)));
        };
        for (i, shape) in row.shapes.iter().enumerate() {
            let (left, right) = shape.extent();
            let start = (left / cw).floor() as u16;
            let end = (right / cw).ceil() as u16;
            add((start, end.max(start.saturating_add(1))), i);
        }
        for (i, glyph) in row.glyphs.iter().enumerate() {
            add(glyph.cols, row.shapes.len() + i);
        }
        self.slots.sort_unstable();
    }

    pub(super) fn paint(&self, g: &mut Painter, row: &CachedRow, rect: Bounds<Pixels>, x: f32, m: &Metrics, ink: Hsla) {
        let y = f32::from(rect.top());
        let base = point(px(x), px(y + m.baseline));
        // A gliding block can cover parts of two letters. Keep their
        // origins fixed and clip to the block as it passes.
        let column = |at: Pixels| ((f32::from(at) - x) * m.scale).round() / m.device_cell().0 as f32;
        let first = column(rect.left()).floor() as u16;
        let end = column(rect.right()).ceil() as u16;
        let from = self.slots.partition_point(|&(col, ..)| col < first);
        g.with_content_mask(Some(ContentMask { bounds: rect }), |g| {
            for &(col, start, i) in &self.slots[from..] {
                if col >= end {
                    break;
                }
                if col > first && start < col {
                    continue; // A wide cluster already painted at its first visible cell.
                }
                if let Some(shape) = row.shapes.get(i) {
                    shape.paint(g, (x, y), Some(ink));
                } else {
                    let glyph = &row.glyphs[i - row.shapes.len()];
                    let at = base + glyph.offset;
                    if glyph.emoji {
                        let _ = g.paint_emoji(at, glyph.font, glyph.id, px(glyph.size));
                    } else {
                        let _ = g.paint_glyph(at, glyph.font, glyph.id, px(glyph.size), ink);
                    }
                }
            }
        });
    }
}
