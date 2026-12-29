//! Activity can show a pane's place in its tab. The painter receives only
//! small normalized rectangles, with no host names, IDs or terminal data.

use std::collections::HashMap;

use olo_kit::{Bounds, Hsla, Painter, Pixels, point, px, style};
use olo_rex_client::{LayerKind, LayerState, LayoutNode, WindowView};

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum Place {
    Tile,
    Float,
    Minimized,
}

#[derive(Clone, Copy, Debug, Default, Hash, PartialEq, Eq)]
struct Rect([u8; 4]);

impl Rect {
    fn inside(self, area: Bounds<Pixels>, line: Pixels) -> Bounds<Pixels> {
        let [left, top, right, bottom] = self.0;
        let axis = |start: Pixels, length: Pixels, first: u8, last: u8| {
            let edge = |p: u8| start + length * (f32::from(p) / 255.);
            let lo = edge(first).min(start + length - line * 2.);
            (lo, edge(last).max(lo + line * 2.).min(start + length))
        };
        let (x, r) = axis(area.left(), area.size.width, left, right);
        let (y, b) = axis(area.top(), area.size.height, top, bottom);
        Bounds::from_corners(point(x, y), point(r, b))
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub(super) struct Icon {
    // A 16-point icon can show only a few neighboring splits. Always
    // draw the requested pane, even when more panes share this tab.
    neighbors: [Rect; 6],
    pane: Rect,
    place: Place,
}

#[derive(Default)]
pub(super) struct Layout<'a> {
    tiles: [Rect; 6],
    panes: HashMap<&'a str, (Place, Rect)>,
}

impl<'a> Layout<'a> {
    pub(super) fn new(tab: &'a WindowView) -> Self {
        let mut map = Self::default();
        if let [layer] = tab.layers.as_slice()
            && layer.layer_kind() == LayerKind::Tiled
            && layer.layout.as_ref().is_none_or(|layout| layout.split.is_none())
        {
            return map;
        }
        for layer in &tab.layers {
            let (place, bounds) = if layer.layer_kind() == LayerKind::Tiled {
                (Place::Tile, [0., 0., 1., 1.])
            } else {
                let [x, y, w, h] = layer.bounds;
                if !layer.bounds.iter().all(|v| v.is_finite()) || w <= 0. || h <= 0. {
                    continue;
                }
                let (w, h) = (w.min(1.), h.min(1.));
                let (x, y) = (x.clamp(0., 1. - w), y.clamp(0., 1. - h));
                let place = if layer.layer_state() == LayerState::Minimized { Place::Minimized } else { Place::Float };
                (place, [x, y, x + w, y + h])
            };
            if let Some(root) = &layer.layout {
                map.visit(root, bounds, place);
            } else if let [pane] = layer.blocks.as_slice() {
                map.add(&pane.block_id, bounds, place);
            }
        }
        map
    }

    fn visit(&mut self, node: &'a LayoutNode, bounds: [f64; 4], place: Place) {
        if let Some(split) = &node.split {
            let axis = usize::from(!split.direction.is_horizontal());
            let ratio = if split.ratio > 0. && split.ratio < 1. { split.ratio } else { 0.5 };
            let edge = bounds[axis] + ratio * (bounds[axis + 2] - bounds[axis]);
            let (mut before, mut after) = (bounds, bounds);
            before[axis + 2] = edge;
            after[axis] = edge;
            self.visit(&split.before, before, place);
            self.visit(&split.after, after, place);
        } else if let Some(id) = &node.block_id {
            self.add(id, bounds, place);
        }
    }

    fn add(&mut self, id: &'a str, bounds: [f64; 4], place: Place) {
        if id.is_empty() {
            return;
        }
        let rect = Rect(bounds.map(|v| (v * 255.).round() as u8));
        if place == Place::Tile
            && let Some(slot) = self.tiles.iter_mut().find(|r| **r == Rect::default())
        {
            *slot = rect;
        }
        self.panes.insert(id, (place, rect));
    }

    pub(super) fn icon(&self, id: &str) -> Option<Icon> {
        let &(place, pane) = self.panes.get(id)?;
        (place != Place::Tile || self.panes.len() > 1).then_some(Icon { neighbors: self.tiles, pane, place })
    }
}

impl Icon {
    pub(super) fn paint(self, g: &mut Painter, icon: Bounds<Pixels>, ground: Hsla, ink: Hsla) {
        let line = style::hairline(g);
        let area = style::snap_centred(g, point(icon.center().x, icon.center().y + px(1.)), 16., 10.);
        let inner = style::inset(g, area, 1.);
        style::frame_rect(g, area, ink.opacity(0.55));
        for neighbor in self.neighbors {
            if neighbor == Rect::default() {
                break;
            }
            let r = style::snap(g, neighbor.inside(inner, line));
            style::fill_rect(g, Bounds::from_corners(r.origin, point(r.right() - line, r.bottom() - line)), ink.opacity(0.2));
        }
        let r = style::snap(g, self.pane.inside(inner, line));
        if self.place != Place::Tile {
            let halo = style::inset(g, r, -1.);
            style::fill_rect(g, halo, ground);
        }
        if self.place == Place::Minimized {
            style::frame_rect(g, r, ink);
            let bottom = icon.bottom();
            style::fill_rect(g, Bounds::from_corners(point(r.left(), bottom - line), point(r.right(), bottom)), ink);
        } else {
            style::fill_rect(g, r, ink);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rows_keep_the_panes_location_in_nested_splits_and_minimized_floats() {
        let tab: WindowView = serde_json::from_value(json!({"window_id":"test","layers":[
            {"layer_id":"a","kind":"tiled","layout":{"split":{"split_id":"s","direction":"horizontal","ratio":0.5,
                "before":{"block_id":"left"},"after":{"split":{"split_id":"t","direction":"vertical","ratio":0.25,
                "before":{"block_id":"top"},"after":{"block_id":"bottom"}}}}}},
            {"layer_id":"b","kind":"floating","bounds":[0.25,0.25,0.5,0.5],"blocks":[{"block_id":"float"}]},
            {"layer_id":"c","kind":"floating","bounds":[0.5,0.25,0.5,0.5],"state":"minimized","layout":{"block_id":"small"}}
        ]}))
        .unwrap();
        let map = Layout::new(&tab);
        assert_eq!(map.icon("left").unwrap().pane, Rect([0, 0, 128, 255]));
        assert_eq!(map.icon("top").unwrap().pane, Rect([128, 0, 255, 64]));
        assert_eq!(map.icon("bottom").unwrap().pane, Rect([128, 64, 255, 255]));
        assert_eq!(map.icon("float").unwrap().place, Place::Float);
        assert_eq!(map.icon("small").unwrap().place, Place::Minimized);
        assert_eq!(map.icon("small").unwrap().pane, Rect([128, 64, 255, 191]));
        assert!(map.icon("absent").is_none());
    }

    #[test]
    fn a_single_pane_keeps_its_icon_and_small_tiles_stay_inside_the_well() {
        let tab: WindowView = serde_json::from_value(json!({"window_id":"test","layers":[
            {"layer_id":"a","kind":"tiled","layout":{"block_id":"one"}}
        ]}))
        .unwrap();
        assert!(Layout::new(&tab).icon("one").is_none());
        let area = Bounds::from_corners(point(px(1.), px(3.)), point(px(15.), px(11.)));
        for scale in [1., 1.25, 1.5, 1.75, 2.] {
            let tile = Rect([254, 254, 255, 255]).inside(area, px(1. / scale));
            assert!(tile.left() >= area.left() && tile.right() <= area.right());
            assert!(tile.top() >= area.top() && tile.bottom() <= area.bottom());
            assert!(tile.size.width >= px(1. / scale) && tile.size.height >= px(1. / scale));
        }
    }
}
