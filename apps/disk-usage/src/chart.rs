//! The ring chart, as Haiku's DiskUsage draws it: the folder in the
//! middle, what's in it in the first ring around it (each the share of
//! the circle its size is of the folder's), what's in those in the next
//! ring, and so on outwards. Each first-ring item has a colour of its own
//! that its contents carry outwards, lighter; files are greyer.

use std::f32::consts::TAU;

use olo_kit::{
    Bounds, Hsla, Painter, Pixels, Point, point, px,
    style::{self, c},
};
use olo_theme::{Hue, Palette, Rgba, mix};

use crate::scan::{NodeId, Tree};

/// Rings drawn around the middle.
pub const RINGS: usize = 5;
/// The smallest slice drawn, in radians, ~0.7° (smaller ones are left
/// out, as Haiku does; the list still has them).
const MIN_ANGLE: f32 = 0.012;

/// One slice of a ring.
#[derive(Debug, Clone, PartialEq)]
pub struct Slice {
    pub node: NodeId,
    /// 1 for the first ring.
    pub ring: usize,
    pub start: f32,
    pub end: f32,
    pub color: Hsla,
}

/// Where the chart is and how big its rings are.
#[derive(Debug, Clone, Copy)]
pub struct Geometry {
    pub center: Point<Pixels>,
    /// The middle circle's radius; each ring is `ring` wide.
    pub hub: f32,
    pub ring: f32,
    rings: usize,
}

impl Geometry {
    /// The chart in a circle of `radius`, its middle `least_hub` across
    /// at the least (room for its words).
    pub fn fit(center: Point<Pixels>, radius: f32, least_hub: f32) -> Geometry {
        Self::fit_rings(center, radius, least_hub, RINGS)
    }

    /// In a shallow folder, let the outermost visible ring reach the edge.
    pub fn fit_rings(center: Point<Pixels>, radius: f32, least_hub: f32, rings: usize) -> Geometry {
        let rings = rings.clamp(1, RINGS);
        let count = rings as f32;
        // The middle a little wider than a ring, as Haiku has it; on a
        // small chart, the rings narrower so the middle keeps its least
        // (each a point wide at the least). In the 600 × 440 window, its
        // words ran out of a middle of 30.
        let ring = (radius / (count + 1.4)).min(((radius - least_hub) / count).max(1.0)).floor();
        Geometry { center, hub: radius - ring * count, ring, rings }
    }

    pub fn inner(&self, ring: usize) -> f32 {
        self.hub + self.ring * (ring - 1) as f32
    }

    /// The ring at `pos` (0 for the middle), and the angle, clockwise from
    /// the top.
    pub fn at(&self, pos: Point<Pixels>) -> Option<(usize, f32)> {
        let (dx, dy) = (f32::from(pos.x - self.center.x), f32::from(pos.y - self.center.y));
        let r = dx.hypot(dy);
        if r <= self.hub {
            return Some((0, 0.0));
        }
        let ring = ((r - self.hub) / self.ring).floor() as usize + 1;
        if ring > self.rings {
            return None;
        }
        Some((ring, angle(dx, dy)))
    }
}

/// Clockwise from 12 o'clock, 0..TAU.
fn angle(x: f32, y: f32) -> f32 {
    let a = x.atan2(-y);
    if a < 0.0 { a + TAU } else { a }
}

/// The look's hues for first-ring items, in turn: blue, yellow, green,
/// red, then purple, orange and teal.
const HUES: [Hue; 7] = [Hue::Blue, Hue::Yellow, Hue::Green, Hue::Red, Hue::Purple, Hue::Orange, Hue::Teal];

/// The slices for `folder`, through `rings` rings, in `p`'s hues.
pub fn layout(tree: &Tree, folder: NodeId, p: &Palette, rings: usize, hosted: bool) -> Vec<Slice> {
    // With night light the gray in a blue folder can cancel out its hue.
    // Keep a file distinct while still showing which folder it belongs to.
    let gray = if hosted && p.is_dark() { 0.18 } else { 0.55 };
    let hue = |i: usize| p.hue(HUES[i % HUES.len()]);
    let mut out = Vec::new();
    let total = tree.nodes[folder as usize].size.max(1) as f64;
    let min = (total * MIN_ANGLE as f64 / TAU as f64) as u64;
    let mut start = 0.0f32;
    for (i, child) in tree.children(folder, min.max(1)).into_iter().enumerate() {
        let sweep = (tree.nodes[child as usize].size as f64 / total * TAU as f64) as f32;
        place(tree, child, 1, rings, start, sweep, hue(i), min.max(1), p, gray, &mut out);
        start += sweep;
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn place(tree: &Tree, node: NodeId, ring: usize, rings: usize, start: f32, sweep: f32, base: Rgba, min: u64, p: &Palette, gray: f32, out: &mut Vec<Slice>) {
    let n = &tree.nodes[node as usize];
    // Softer with each ring outwards (toward the ground it sits on);
    // files greyer.
    let mut color = mix(base, p.document_background, 0.16 * (ring - 1) as f32);
    if !n.dir {
        color = mix(color, p.hue(Hue::Gray), gray);
    }
    out.push(Slice { node, ring, start, end: start + sweep, color: c(color) });
    if ring >= rings || !n.dir || n.size == 0 {
        return;
    }
    let mut at = start;
    for child in tree.children(node, min) {
        let s = (tree.nodes[child as usize].size as f64 / n.size as f64 * sweep as f64) as f32;
        place(tree, child, ring + 1, rings, at, s, base, min, p, gray, out);
        at += s;
    }
}

/// The slice at `pos`, if any.
pub fn hit(slices: &[Slice], g: &Geometry, pos: Point<Pixels>) -> Option<usize> {
    let (ring, a) = g.at(pos)?;
    slices.iter().position(|s| s.ring == ring && a >= s.start && a < s.end)
}

fn at(g: &Geometry, r: f32, a: f32) -> Point<Pixels> {
    point(g.center.x + px(a.sin() * r), g.center.y - px(a.cos() * r))
}

/// A third of the way to white: a slice under the pointer, or chosen.
fn lighter(color: Hsla) -> Hsla {
    let c = olo_kit::Rgba::from(color);
    let up = |v: f32| v + (1.0 - v) / 3.0;
    olo_kit::Rgba { r: up(c.r), g: up(c.g), b: up(c.b), a: c.a }.into()
}

/// Paints the rings: slices with a hairline between them in `line`, and
/// `hover` lighter. Each slice is one sector drawn on the GPU (no path to
/// tessellate or rasterise); the slices are one layer and the lines over
/// them another, so the scene orders two things, not hundreds.
pub fn paint(gx: &mut Painter, g: &Geometry, slices: &[Slice], hover: Option<usize>, selected: Option<NodeId>, line: Hsla) {
    let reach = px(g.inner(g.rings) + g.ring + 1.0);
    let bounds = Bounds::from_corners(point(g.center.x - reach, g.center.y - reach), point(g.center.x + reach, g.center.y + reach));
    gx.paint_layer(bounds, |gx| {
        for (i, s) in slices.iter().enumerate() {
            let color = if Some(i) == hover || Some(s.node) == selected { lighter(s.color) } else { s.color };
            let r0 = g.inner(s.ring);
            gx.paint_sector(g.center, px(r0), px(r0 + g.ring), s.start, s.end - s.start, color);
        }
    });
    // Hairlines between slices and round each ring's outer edge, a device
    // pixel wide (one at 12 o'clock is straight up). All the lines, then
    // all the edges: each line touches an edge, so drawn in turn they were
    // a draw each, and one colour comes out the same in either order.
    let w = style::hairline(gx);
    gx.paint_layer(bounds, |gx| {
        for s in slices {
            let (r0, r1) = (g.inner(s.ring), g.inner(s.ring) + g.ring);
            // Slices thinner than a few pixels share one edge, or a run of
            // small files becomes hatching.
            if (s.end - s.start) * r1 >= 6.0 {
                gx.paint_segment(at(g, r0, s.start), at(g, r1, s.start), w, false, line);
            }
        }
        for s in slices {
            let r1 = g.inner(s.ring) + g.ring;
            if (s.end - s.start) * r1 >= 2.0 {
                gx.paint_sector(g.center, px(r1) - w / 2.0, px(r1) + w / 2.0, s.start, s.end - s.start, line);
            }
        }
    });
}

/// Keep the selected slice the same colour as its bar in the list.
pub fn outline(gx: &mut Painter, g: &Geometry, s: &Slice) {
    let width = f32::from(style::hairline(gx));
    let inner = g.inner(s.ring);
    let sweep = s.end - s.start;
    if g.ring < 4. * width {
        return;
    }
    // Two edges would meet in a narrow slice. A full circle has no seam.
    let sides = sweep * inner >= 6. * width && sweep < TAU - 0.0001;
    for (inset, color) in [(0., c(olo_theme::BLACK)), (width, c(olo_theme::WHITE))] {
        let (r0, r1) = (inner + inset, inner + g.ring - inset);
        let cut = if sides { (inset + 0.5 * width) / r0 } else { 0. };
        let start = s.start + cut;
        let arc = sweep - 2. * cut;
        gx.paint_sector(g.center, px(r0), px(r0 + width), start, arc, color);
        gx.paint_sector(g.center, px(r1 - width), px(r1), start, arc, color);
        if sides {
            for angle in [start, start + arc] {
                gx.paint_segment(at(g, r0, angle), at(g, r1, angle), px(width), false, color);
            }
        }
    }
}

/// The middle: the folder itself, a hairline round it.
pub fn paint_hub(gx: &mut Painter, g: &Geometry, fill: Hsla, line: Hsla) {
    let w = style::hairline(gx);
    gx.paint_sector(g.center, px(0.0), px(g.hub), 0.0, TAU, fill);
    gx.paint_sector(g.center, px(g.hub) - w, px(g.hub), 0.0, TAU, line);
}

/// The middle of `ring` at angle `a`.
pub fn to_pos(g: &Geometry, ring: usize, a: f32) -> Point<Pixels> {
    at(g, g.inner(ring) + g.ring / 2.0, a)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::ROOT;
    use olo_kit::{point, px};

    fn pos2(x: f32, y: f32) -> Point<Pixels> {
        point(px(x), px(y))
    }

    fn tree(sizes: &[(u64, bool, u32)]) -> Tree {
        Tree::sample(std::path::Path::new("/x"), sizes.iter().enumerate().map(|(i, &(size, dir, parent))| (format!("n{}", i + 1), size, dir, parent)))
    }

    #[test]
    fn files_in_a_dark_map_keep_their_parent_hue() {
        let t = tree(&[(100, true, ROOT), (100, false, 1)]);
        let p = Palette::dark();
        let standalone = layout(&t, ROOT, &p, RINGS, false);
        let hosted = layout(&t, ROOT, &p, RINGS, true);
        assert_eq!(hosted[0], standalone[0]);
        assert_ne!(hosted[1].color, hosted[0].color);
        let blue = |slice: &Slice| {
            let ink = olo_kit::Rgba::from(slice.color);
            ink.b - ink.r
        };
        assert!(blue(&hosted[1]) > blue(&standalone[1]));
        assert!(blue(&hosted[1]) > blue(&hosted[0]) * 0.6);
    }

    #[test]
    fn slices_share_the_circle_by_size() {
        // A folder of 300 (with a file of 100 in it) and a file of 100.
        let t = tree(&[(100, false, 0), (300, true, 0), (100, false, 2)]);
        let s = layout(&t, ROOT, &Palette::light(), RINGS, false);
        assert_eq!(s.len(), 3);
        assert_eq!(layout(&t, ROOT, &Palette::light(), 1, true), [s[0].clone(), s[2].clone()], "the list alone keeps the same first-ring colours");
        assert_eq!((s[0].node, s[0].ring), (2, 1), "largest first");
        assert!((s[0].end - TAU * 0.75).abs() < 1e-4);
        assert_eq!((s[1].node, s[1].ring), (3, 2));
        assert!((s[1].end - s[1].start - TAU * 0.25).abs() < 1e-4, "a third of its folder");
        assert_eq!((s[2].node, s[2].ring), (1, 1));
        let g = Geometry::fit(pos2(100.0, 100.0), 90.0, 30.0);
        // Right of the middle, in the first ring: the folder (3 o'clock).
        assert_eq!(hit(&s, &g, pos2(100.0 + g.hub + 2.0, 100.0)), Some(0));
        // Left, first ring: the file (9 o'clock is within 270°..360°).
        assert_eq!(hit(&s, &g, pos2(100.0 - g.hub - 2.0, 100.0 - 1.0)), Some(2));
        assert_eq!(g.at(pos2(100.0, 100.0)), Some((0, 0.0)));
        assert_eq!(g.at(pos2(300.0, 100.0)), None);
        let fitted = Geometry::fit_rings(g.center, 90., 30., 2);
        for (i, slice) in s.iter().enumerate() {
            let center = to_pos(&fitted, slice.ring, (slice.start + slice.end) / 2.);
            assert_eq!(hit(&s, &fitted, center), Some(i));
        }
    }

    #[test]
    fn the_middle_keeps_room_for_its_words() {
        // Roomy: a ring and two fifths, as it was.
        let g = Geometry::fit(pos2(0.0, 0.0), 177.0, 40.0);
        assert_eq!((g.ring, g.hub), (27.0, 42.0));
        // The least window's chart: narrower rings, the middle its least.
        let g = Geometry::fit(pos2(0.0, 0.0), 115.0, 40.0);
        assert_eq!(g.ring, 15.0);
        assert!(g.hub >= 40.0, "{}", g.hub);
        // Smaller than any window makes it: rings a point wide.
        let g = Geometry::fit(pos2(0.0, 0.0), 30.0, 40.0);
        assert_eq!((g.ring, g.hub), (1.0, 25.0));
    }

    #[test]
    fn the_outer_ring_fills_the_hosted_chart_and_responds_to_its_edge() {
        for (depth, count) in [(0, 1), (1, 1), (2, 2), (RINGS, RINGS), (usize::MAX, RINGS)] {
            let g = Geometry::fit_rings(pos2(0., 0.), 149.5, 40., depth);
            assert!(g.hub >= 40.);
            assert_eq!(g.inner(count) + g.ring, 149.5);
            assert_eq!(g.at(pos2(149., 0.)).unwrap().0, count);
            assert_eq!(g.at(pos2(150., 0.)), None);
        }
    }

    #[test]
    fn tiny_slices_are_left_out() {
        let t = tree(&[(1_000_000, false, 0), (10, false, 0)]);
        assert_eq!(layout(&t, ROOT, &Palette::light(), RINGS, false).len(), 1);
    }
}
