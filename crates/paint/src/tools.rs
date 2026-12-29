//! The glyphs share an 18 point drawing area. A second column keeps
//! the entire tool set visible beside a shorter canvas.

use olo_kit::{Bounds, Cx, Element, IntoElement as _, Painter, ParentElement as _, Pixels, Styled as _, div, metrics as m, parts::Part, point, px, style, theme, widgets::control};

use super::{Tool, Workspace};

const TOOL_SIZE: f32 = m::CONTROL_HEIGHT + 2.;

/// Return the tool key and its label from Paint’s toolbox.
pub fn tool_name(key: &str) -> Option<(&'static str, &'static str)> {
    Tool::ALL.into_iter().find(|entry| entry.1 == key).map(|entry| (entry.1, entry.2))
}

/// Draw the centered 18 point glyph without mounting a tool button.
pub fn paint_tool(g: &mut Painter, bounds: Bounds<Pixels>, key: &str) {
    if let Some(tool) = Tool::parse(key) {
        draw(g, bounds, tool);
    }
}

fn draw(g: &mut Painter, b: Bounds<Pixels>, tool: Tool) {
    let p = theme::palette();
    let color = style::c(p.panel_text);
    let at = |x: f32, y: f32| b.center() + point(px(x - 9.), px(y - 9.));
    let line = |g: &mut Painter, path: &[(i32, i32)]| {
        for pair in path.windows(2) {
            let (x, y) = pair[0];
            let (u, v) = pair[1];
            g.paint_segment(at(x as f32, y as f32), at(u as f32, v as f32), px(1.5), true, color);
        }
    };
    let dot = |g: &mut Painter, x: f32, y: f32, d: f32| {
        g.paint_quad(olo_kit::fill(Bounds::new(at(x - d * 0.5, y - d * 0.5), olo_kit::size(px(d), px(d))), color).corner_radii(px(d * 0.5)));
    };
    match tool {
        Tool::Brush => {
            line(g, &[(6, 10), (14, 2), (16, 4), (8, 12), (6, 10), (4, 10), (2, 16), (7, 15), (8, 12)]);
            line(g, &[(4, 14), (6, 12)]);
        }
        Tool::Pixel => {
            line(g, &[(2, 16), (3, 12), (13, 2), (16, 5), (6, 15), (2, 16), (3, 13), (5, 15)]);
            line(g, &[(11, 4), (14, 7)]);
        }
        Tool::Line => {
            line(g, &[(3, 15), (15, 3)]);
            dot(g, 3., 15., 3.);
            dot(g, 15., 3., 3.);
        }
        Tool::Box => line(g, &[(2, 4), (16, 4), (16, 14), (2, 14), (2, 4)]),
        Tool::Erase => {
            line(g, &[(5, 15), (2, 12), (11, 3), (16, 8), (9, 15), (5, 15), (15, 15)]);
            line(g, &[(6, 8), (11, 13)]);
        }
        Tool::Fill => {
            line(g, &[(2, 10), (9, 3), (15, 9), (8, 16), (2, 10), (13, 10)]);
            line(g, &[(5, 1), (9, 7)]);
            dot(g, 15., 14., 3.);
        }
        Tool::Pick => {
            line(g, &[(2, 16), (4, 11), (10, 5), (13, 8), (7, 14), (2, 16)]);
            line(g, &[(8, 4), (14, 10)]);
            line(g, &[(11, 5), (14, 2), (16, 4), (13, 7)]);
        }
        Tool::Select => {
            for i in [2, 7, 12] {
                for j in [2, 15] {
                    line(g, &[(i, j), (i + 3, j)]);
                    line(g, &[(j, i), (j, i + 3)]);
                }
            }
        }
        Tool::Move => {
            line(g, &[(2, 9), (16, 9), (13, 6)]);
            line(g, &[(16, 9), (13, 12)]);
            line(g, &[(5, 6), (2, 9), (5, 12)]);
            line(g, &[(9, 2), (9, 16), (6, 13)]);
            line(g, &[(9, 16), (12, 13)]);
            line(g, &[(6, 5), (9, 2), (12, 5)]);
        }
        Tool::Ellipse => {
            let pos = |n: f32| {
                let a = n * std::f32::consts::TAU / 36.;
                at(9. + 7. * a.cos(), 9. + 6. * a.sin())
            };
            for i in (0..36).step_by(3) {
                g.paint_segment(pos(i as f32), pos((i + 2) as f32), px(1.5), true, color);
            }
        }
        Tool::Lasso => {
            line(g, &[(5, 12), (2, 9), (3, 5), (8, 2), (14, 3), (16, 7), (13, 11), (6, 12), (4, 14), (6, 16), (9, 15), (7, 12), (4, 10)]);
            line(g, &[(9, 15), (14, 16)]);
        }
        Tool::Wand => {
            line(g, &[(2, 16), (11, 7)]);
            line(g, &[(8, 2), (8, 4)]);
            line(g, &[(13, 5), (15, 3)]);
            line(g, &[(14, 9), (16, 9)]);
            line(g, &[(4, 6), (6, 7)]);
            line(g, &[(12, 12), (13, 14)]);
        }
        Tool::Color => {
            dot(g, 6., 6., 7.);
            dot(g, 13., 7., 4.);
            dot(g, 5., 14., 3.);
            line(g, &[(10, 14), (12, 16), (16, 11)]);
        }
        Tool::Gradient => {
            line(g, &[(2, 3), (16, 3), (16, 15), (2, 15), (2, 3)]);
            for i in 0..12 {
                g.paint_segment(at(3. + i as f32, 4.), at(3. + i as f32, 14.), px(1.), false, color.opacity((i + 1) as f32 / 12.));
            }
        }
        Tool::Airbrush => {
            line(g, &[(4, 16), (4, 7), (10, 7), (10, 16), (4, 16), (4, 7), (6, 4), (8, 4), (10, 7)]);
            line(g, &[(6, 2), (9, 2)]);
            for (x, y) in [(12., 3.), (15., 1.), (15., 5.), (13., 8.), (16., 10.)] {
                dot(g, x, y, 1.8);
            }
        }
        Tool::Clone => {
            line(g, &[(2, 13), (3, 10), (7, 9), (6, 5), (7, 2), (11, 2), (12, 5), (11, 9), (15, 10), (16, 13), (2, 13)]);
            line(g, &[(3, 16), (15, 16)]);
        }
        Tool::Smudge => {
            line(g, &[(2, 5), (11, 5), (14, 7), (14, 10), (11, 12), (6, 12), (3, 15)]);
            line(g, &[(4, 8), (10, 8)]);
            line(g, &[(13, 13), (16, 16)]);
        }
        Tool::Text => {
            line(g, &[(3, 6), (3, 3), (15, 3), (15, 6)]);
            line(g, &[(9, 3), (9, 15)]);
            line(g, &[(6, 15), (12, 15)]);
        }
        Tool::Pan => {
            line(g, &[(2, 9), (4, 9), (6, 11), (5, 4), (7, 4), (8, 9), (8, 2), (10, 2), (11, 9), (12, 3), (14, 4), (13, 10), (16, 6), (15, 13), (12, 16), (7, 16), (2, 9)]);
        }
    }
}

impl Workspace {
    pub(super) fn tool_button(&self, key: &str, cx: &Cx<Self>) -> Option<Element> {
        let (tool, name, label, key) = Tool::ALL.into_iter().find(|entry| entry.1 == key)?;
        let active = self.tool == tool;
        let tip = format!("{}  ({})", olo_kit::words::tr(label), key.to_ascii_uppercase());
        let button = control(format!("paint-tool-{name}"), TOOL_SIZE, TOOL_SIZE, move |g, b, state| {
            if active || state.pressed || state.hovered {
                let plate = style::inset(g, b, 1.);
                if active || state.pressed {
                    style::selection_plate(g, plate.dilate(-px(m::SELECTION_PAD)), &theme::palette());
                } else {
                    style::frame_rect(g, plate, style::c(theme::palette().panel_text).opacity(0.4));
                }
            }
            draw(g, b, tool);
        })
        .agent("Button", label, Some(active))
        .look((tool, active))
        .tip(tip)
        .enabled(self.ready())
        .on_click(cx.listener(move |v, _, cx| {
            v.tool_named(name, cx);
        }));
        Some(button.into_element())
    }

    pub(super) fn tool_strip(&self, part: &Part, height: f32, cx: &Cx<Self>) -> Option<Element> {
        let count = part.children.len();
        let fits = ((height - m::CONTROL_HEIGHT - m::STACK) / TOOL_SIZE).floor().max(0.) as usize;
        if count == 0 || fits == 0 || count > fits * 2 {
            return None;
        }
        let rows = if fits >= count { count } else { count.div_ceil(2) };
        let mut both = div().flex().flex_shrink_0();
        for tools in part.children.chunks(rows) {
            let mut col = div().flex().flex_col().flex_shrink_0();
            for child in tools {
                if child.kind == "BitmapTool"
                    && let Some(button) = self.tool_button(child.string("tool"), cx)
                {
                    col = col.child(button);
                }
            }
            both = both.child(col);
        }
        Some(both)
    }
}
