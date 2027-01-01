//! Shape tools show a compact outline and the same checked state and key
//! as the Tools menu. The menu stays available below the strip's height.

use super::Workspace;
use olo_kit::{Bounds, Cx, Element, Painter, ParentElement as _, PathBuilder, Pixels, Styled as _, div, metrics as m, point, px, style, theme, widgets::control, words};

pub const TOOLS: [(&str, &str, &str); 13] = [
    ("select", "Select", "V"),
    ("nodes", "Edit Nodes", "N"),
    ("pen", "Pen", "P"),
    ("rectangle", "Rectangle", "R"),
    ("ellipse", "Ellipse", "O"),
    ("diamond", "Diamond", "D"),
    ("line", "Line", "L"),
    ("arrow", "Arrow", "A"),
    ("elbow", "Connector", "C"),
    ("text", "Text", "T"),
    ("guides", "Place Guide", "G"),
    ("pan", "Pan", "H"),
    ("library", "Shapes", "S"),
];

/// Resolve one palette entry, including constrained tools such as Square.
pub fn palette_tool(key: &str, mode: &str) -> Option<(&'static str, &'static str, bool)> {
    let &(id, label, _) = TOOLS.iter().find(|t| t.0 == key)?;
    let tool = mode.split_once(':').map_or(mode, |(tool, _)| tool);
    Some((id, label, Workspace::base_mode(tool) == id))
}

/// Draw only the palette symbol. Selection and input belong to the caller.
pub fn paint_tool(g: &mut Painter, bounds: Bounds<Pixels>, key: &str) {
    let p = theme::palette();
    let color = style::c(p.panel_text);
    let at = |x: f32, y: f32| bounds.center() + point(px(x - 9.), px(y - 9.));
    let lines = |g: &mut Painter, points: &[(u8, u8)]| {
        for w in points.windows(2) {
            let [(x, y), (u, v)] = w else { continue };
            g.paint_segment(at(*x as f32, *y as f32), at(*u as f32, *v as f32), px(1.45), true, color);
        }
    };
    let node = |g: &mut Painter, x: f32, y: f32| {
        let b = style::snap_centred(g, at(x, y), 4., 4.);
        style::fill_rect(g, b, style::c(p.panel_background));
        style::frame_rect(g, b, color);
    };
    match key {
        "select" => lines(g, &[(3, 2), (3, 15), (7, 11), (10, 16), (13, 14), (10, 9), (16, 9), (3, 2)]),
        "rectangle" => lines(g, &[(2, 4), (16, 4), (16, 14), (2, 14), (2, 4)]),
        "ellipse" => {
            let mut edge = PathBuilder::stroke(px(1.45));
            edge.move_to(at(2., 9.));
            for x in [16., 2.] {
                edge.arc_to(point(px(7.), px(5.75)), px(0.), false, true, at(x, 9.));
            }
            edge.close();
            if let Ok(path) = edge.build() {
                g.paint_path(path, color);
            }
        }
        "diamond" => lines(g, &[(9, 1), (17, 9), (9, 17), (1, 9), (9, 1)]),
        "line" => {
            lines(g, &[(3, 15), (15, 3)]);
            node(g, 3., 15.);
            node(g, 15., 3.);
        }
        "arrow" => lines(g, &[(2, 16), (16, 2), (9, 2), (16, 2), (16, 9)]),
        "elbow" => lines(g, &[(2, 3), (8, 3), (8, 14), (16, 14), (13, 11), (16, 14), (13, 17)]),
        "text" => {
            lines(g, &[(3, 6), (3, 3), (15, 3), (15, 6)]);
            lines(g, &[(9, 3), (9, 15), (6, 15), (12, 15)]);
        }
        "nodes" => {
            let mut edge = PathBuilder::stroke(px(1.5));
            edge.move_to(at(2., 15.));
            edge.cubic_bezier_to(at(16., 3.), at(11., 16.), at(7., 2.));
            if let Ok(path) = edge.build() {
                g.paint_path(path, color);
            }
            node(g, 2., 15.);
            node(g, 9., 9.);
            node(g, 16., 3.);
        }
        "pen" => {
            lines(g, &[(2, 16), (5, 6), (12, 3), (15, 6), (12, 13), (2, 16), (8, 10)]);
            lines(g, &[(10, 4), (14, 8)]);
            style::dot(g, at(8., 10.), 3., color);
        }
        "guides" => {
            lines(g, &[(1, 2), (17, 2), (17, 6), (1, 6), (1, 2)]);
            for x in [4, 8, 12] {
                lines(g, &[(x, 4), (x, 6)]);
            }
            for y in [8, 12, 16] {
                lines(g, &[(8, y), (8, y + 1)]);
            }
        }
        "pan" => {
            lines(g, &[(2, 9), (16, 9), (13, 6), (16, 9), (13, 12)]);
            lines(g, &[(5, 6), (2, 9), (5, 12)]);
            lines(g, &[(9, 2), (9, 16), (6, 13), (9, 16), (12, 13)]);
            lines(g, &[(6, 5), (9, 2), (12, 5)]);
        }
        "library" => {
            lines(g, &[(2, 3), (9, 3), (9, 10), (2, 10), (2, 3)]);
            lines(g, &[(11, 6), (16, 11), (11, 16), (6, 11)]);
        }
        _ => {}
    }
}

impl Workspace {
    pub fn tool_strip(&self, palette: &olo_kit::parts::Part, cx: &Cx<Self>, room: f32) -> Option<Element> {
        let tools: Vec<_> = super::composition::parts(palette).filter(|p| p.kind == "VectorTool").filter_map(|p| TOOLS.iter().find(|&&(name, _, _)| name == p.string("tool")).copied()).collect();
        if tools.is_empty() {
            return None;
        }
        let side = m::CONTROL_HEIGHT + 2.;
        let n = if room >= side * tools.len() as f32 { tools.len() } else { tools.len().div_ceil(2) };
        if room < side * n as f32 {
            return None;
        }
        let mut strip = div().flex().flex_shrink_0().pr(px(m::TIGHT));
        for tools in tools.chunks(n) {
            let mut col = div().flex().flex_col().flex_shrink_0();
            for &(mode, label, key) in tools {
                let selected = self.mode == mode;
                let button = control(format!("draw-{mode}"), side, side, move |g, b, state| {
                    let p = theme::palette();
                    let plate = style::inset(g, b, 1.);
                    if selected || state.pressed {
                        style::selection_plate(g, plate, &p);
                    } else if state.hovered {
                        style::frame_rect(g, plate, style::c(p.panel_text).opacity(0.45));
                    }
                    paint_tool(g, b, mode);
                })
                .agent("Button", label, Some(selected))
                .look((mode, selected))
                .tip(format!("{}  ({key})", words::tr(label)))
                .on_click(cx.listener(move |v, _, cx| {
                    v.choose_mode(mode, true, cx);
                    v.focus.focus(cx);
                }));
                col = col.child(button);
            }
            strip = strip.child(col);
        }
        Some(strip)
    }
}
