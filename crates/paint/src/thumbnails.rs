//! The navigator reuses the canvas textures. Layer and history cells
//! sample the revision held by their row, including its masks and blend.

use olo_kit::{
    Bounds, ContentMask, Cx, Element, InteractiveElement as _, Painter, ParentElement as _, Pixels, Point, Styled as _, div, metrics as m, pictures, point, px, size, style, theme,
    widgets::{Cell, Column, ColumnListView},
};

use super::{Document, Dot, Workspace, bitmap::Layer, layers::Blend};

pub fn cell_preview(cell: &mut Cell, g: &mut Painter, doc: &Document, layer: Option<&Layer>) {
    let scale = g.scale_factor();
    let factor = (40. / doc.width as f32).min(28. / doc.height as f32) * scale;
    let (w, h) = ((doc.width as f32 * factor).round().max(1.) as usize, (doc.height as f32 * factor).round().max(1.) as usize);
    let mut bytes = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        for x in 0..w {
            let at = Dot((2 * x + 1) * doc.width / (2 * w), (2 * y + 1) * doc.height / (2 * h));
            let pixel = if let Some(layer) = layer {
                if layer.props.edit_mask {
                    layer.edit_pixel(doc.cols(), at)
                } else {
                    let mut p = layer.pixel(doc.cols(), at);
                    p[3] = (u16::from(p[3]) * u16::from(layer.mask_at(doc.cols(), at)) / 255) as u8;
                    p
                }
            } else {
                doc.sample(at)
            };
            let checker = if (x / 4 + y / 4) % 2 == 0 { [177, 185, 194, 255] } else { [211, 218, 226, 255] };
            let [r, g, b, a] = Blend::Normal.over(checker, pixel);
            bytes.extend_from_slice(&[b, g, r, a]);
        }
    }
    if let Some(image) = pictures::from_bgra(w as u32, h as u32, bytes) {
        let center = point(cell.bounds.left() + px(26.), cell.bounds.center().y);
        let frame = style::snap_centred(g, center, w as f32 / scale, h as f32 / scale);
        let border = style::inset(g, frame, -1.);
        style::frame_rect(g, border, style::c(theme::palette().panel_text).opacity(0.45));
        let _ = g.paint_image_nearest(frame, image);
    }
    cell.bounds.origin.x += px(46.);
    cell.bounds.size.width -= px(46.);
}

impl Workspace {
    pub(super) fn history_panel(&self, cx: &mut Cx<Self>, rail: f32) -> Element {
        let position = self.history.position();
        if self.steps.selected_row() != Some(position) {
            self.steps.select_row(position);
            self.steps.reveal(cx, position);
        }
        let list = ColumnListView::new(cx, "paint-history", &self.steps, vec![Column::new("History", rail - 22.).no_sort()], self.history.len(), |v, cell, g| {
            if let Some((name, doc, _)) = v.history.entry(&v.doc, cell.row) {
                cell_preview(cell, g, doc, None);
                cell.text(g, olo_kit::words::lookup(name).unwrap_or(name).to_owned());
            }
        })
        .no_header()
        .row_height(36.)
        .row_key(|v, i| style::key(v.history.entry(&v.doc, i).map(|(name, _, version)| (name, version))))
        .on_select(cx.listener(|v, _, cx| {
            if let Some(i) = v.steps.selected_row()
                && v.ready()
            {
                v.finish_gesture();
                v.jump_to(i);
                cx.invalidate();
            }
        }));
        div().size_full().child(list)
    }

    fn navigate(&mut self, at: Point<Pixels>, cx: &mut Cx<Self>) {
        let Some(bounds) = self.navigator.get() else {
            return;
        };
        let Some(pic) = self.picture.get() else {
            return;
        };
        let delta = at - (cx.listener_bounds().origin + bounds.center());
        let x = (f32::from(delta.x) / f32::from(bounds.size.width)).clamp(-0.5, 0.5);
        let y = (f32::from(delta.y) / f32::from(bounds.size.height)).clamp(-0.5, 0.5);
        let room = self.canvas_size.get();
        let dx = (pic.size.width - room.width).max(px(0.)) * 0.5;
        let dy = (pic.size.height - room.height).max(px(0.)) * 0.5;
        self.pan = point((-pic.size.width * x).min(dx).max(-dx), (-pic.size.height * y).min(dy).max(-dy));
        cx.invalidate_at_frame();
    }

    pub(super) fn navigator_panel(&self, cx: &Cx<Self>) -> Element {
        let map = cx
            .canvas(|v, g, b| {
                let room = style::snap(g, b.dilate(-px(m::SPACING)));
                if room.is_empty() {
                    return;
                }
                let p = theme::palette();
                style::fill_rect(g, b, style::shade(&p, p.panel_background, 1.25));
                style::sunken(g, b, &p, false);
                let scale = (f32::from(room.size.width) / v.doc.width as f32).min(f32::from(room.size.height) / v.doc.height as f32);
                let map = style::snap_centred(g, room.center(), v.doc.width as f32 * scale, v.doc.height as f32 * scale);
                v.navigator.set(Some(Bounds::new(map.origin - b.origin, map.size)));
                g.with_content_mask(Some(ContentMask { bounds: map }), |g| {
                    v.paint_stack(g, map, map);
                    let room = v.canvas_size.get();
                    if let Some(pic) = v.picture.get()
                        && (room.width < pic.size.width || room.height < pic.size.height)
                    {
                        let ratio_x = f32::from(map.size.width) / f32::from(pic.size.width);
                        let ratio_y = f32::from(map.size.height) / f32::from(pic.size.height);
                        let center = map.center() - point(v.pan.x * ratio_x, v.pan.y * ratio_y);
                        let span = size((room.width * ratio_x).min(map.size.width), (room.height * ratio_y).min(map.size.height));
                        let rect = style::snap(g, Bounds::new(center - point(span.width * 0.5, span.height * 0.5), span));
                        style::frame_rect(g, rect, style::c([16, 16, 16, 255]));
                        let inside = style::inset(g, rect, 1.);
                        if !inside.is_empty() {
                            style::frame_rect(g, inside, style::c([255; 4]));
                        }
                    }
                });
                olo_kit::agent::record(g, olo_kit::agent::Node { role: "Image", name: Some("Navigator".into()), bounds: map, enabled: v.ready(), clickable: true, ..Default::default() });
            })
            .id("paint-navigator")
            .w_full()
            .flex_1()
            .min_h_0();
        Self::inspector_picker(map, Self::navigate, cx)
    }
}
