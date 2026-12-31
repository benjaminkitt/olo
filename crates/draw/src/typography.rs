//! The desktop's Noto faces can hold several weights in one file.
//! Shape and trace the same weight, including across a PDF export.

use super::{
    document::Pt,
    paths::{Contour, Knot},
};
use resvg::usvg::fontdb::{Database, Family, Query, Stretch, Style, Weight};
use ttf_parser::{GlyphId, OutlineBuilder, Tag};

struct Outline {
    origin: Pt,
    scale: f32,
    glyphs: Vec<Contour>,
    nodes: Vec<Knot>,
}

impl Outline {
    fn point(&self, x: f32, y: f32) -> Pt {
        self.origin + Pt::new(x, -y) * self.scale
    }
    fn flush(&mut self) {
        let mut nodes = std::mem::take(&mut self.nodes);
        if nodes.len() < 2 {
            return;
        }
        if nodes.len() > 2 && nodes.last().unwrap().p == nodes[0].p {
            nodes[0].incoming = nodes.pop().unwrap().incoming;
        }
        self.glyphs.push(Contour { closed: true, nodes });
    }
}

impl OutlineBuilder for Outline {
    fn move_to(&mut self, x: f32, y: f32) {
        self.flush();
        self.nodes.push(Knot::new(self.point(x, y)));
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.nodes.push(Knot::new(self.point(x, y)));
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let c = self.point(x1, y1);
        let p = self.point(x, y);
        if let Some(last) = self.nodes.last_mut() {
            last.outgoing = last.p + (c - last.p) * (2. / 3.);
            self.nodes.push(Knot { p, incoming: p + (c - p) * (2. / 3.), outgoing: p });
        }
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let a = self.point(x1, y1);
        let b = self.point(x2, y2);
        let p = self.point(x, y);
        if let Some(last) = self.nodes.last_mut() {
            last.outgoing = a;
            self.nodes.push(Knot { p, incoming: b, outgoing: p });
        }
    }
    fn close(&mut self) {
        self.flush();
    }
}

/// Coordinates are em units relative to the centre of the capitals.
/// Characters outside this face use SVG's fallback font selection.
pub fn shape(db: &Database, text: &str, family: &str, weight: u16, italic: bool) -> Option<(Vec<Contour>, f32)> {
    let weight = Weight(weight);
    let face_id = db.query(&Query { families: &[Family::Name(family)], weight, stretch: Stretch::Normal, style: if italic { Style::Italic } else { Style::Normal } })?;
    db.with_face_data(face_id, |bytes, index| {
        let mut face = rustybuzz::Face::from_slice(bytes, index)?;
        face.set_variations(&[rustybuzz::Variation { tag: Tag::from_bytes(b"wght"), value: f32::from(weight.0) }]);
        let mut run = rustybuzz::UnicodeBuffer::new();
        run.push_str(text);
        run.guess_segment_properties();
        let line = rustybuzz::shape(&face, &[], run);
        let scale = 1. / face.units_per_em() as f32;
        let width = line.glyph_positions().iter().map(|p| p.x_advance as f32 * scale).sum::<f32>();
        let mut pen = Pt::new(-width * 0.5, face.capital_height().map_or(0.357, |h| f32::from(h) * scale * 0.5));
        let mut path = Outline { origin: pen, scale, glyphs: Vec::new(), nodes: Vec::new() };
        for (glyph, pos) in line.glyph_infos().iter().zip(line.glyph_positions()) {
            if glyph.glyph_id == 0 {
                return None;
            }
            path.origin = pen + Pt::new(pos.x_offset as f32, -(pos.y_offset as f32)) * scale;
            if face.outline_glyph(GlyphId(glyph.glyph_id as u16), &mut path).is_none() && !text.get(glyph.cluster as usize..).is_some_and(|s| s.starts_with(char::is_whitespace)) {
                return None;
            }
            path.flush();
            pen = pen + Pt::new(pos.x_advance as f32, -(pos.y_advance as f32)) * scale;
        }
        (!path.glyphs.is_empty()).then_some((path.glyphs, width))
    })?
}
