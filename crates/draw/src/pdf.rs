//! Translate the exported scene into PDF paths. Font outlines, colour
//! gradients and opacity stay vector data even on pages with photos.
//! Embedded images keep their source pixels and a separate alpha mask.

use super::{
    document::{Drawing, Pt},
    formats::{curves, decode, invalid, tree},
    paths::Contour,
    storage::{cancelled, rendered_scene},
};
use flate2::{Compression, write::ZlibEncoder};
use pdf_writer::{Content, Filter, Finish, Name, Pdf, Rect, Ref, types::FunctionShadingType};
use resvg::{
    tiny_skia::{Point, Transform},
    usvg,
};
use std::{
    collections::BTreeMap,
    io::{self, Write as _},
    sync::atomic::AtomicBool,
};

fn rgb(c: usvg::Color) -> [f32; 3] {
    [c.red, c.green, c.blue].map(|v| f32::from(v) / 255.)
}

fn mapped(t: Transform, x: f32, y: f32) -> Pt {
    let mut point = Point::from_xy(x, y);
    t.map_point(&mut point);
    Pt::new(point.x, point.y)
}

fn name(id: Ref) -> String {
    format!("R{}", id.get())
}

struct Page<'a> {
    pdf: &'a mut Pdf,
    next: &'a mut Ref,
    stop: &'a AtomicBool,
    opacity: BTreeMap<(u8, u8), Ref>,
    shadings: Vec<Ref>,
    images: Vec<Ref>,
    content: Content,
}

impl Page<'_> {
    fn alpha(&mut self, fill: f32, stroke: f32) {
        let key = ((fill * 255.).round() as u8, (stroke * 255.).round() as u8);
        if key == (255, 255) {
            return;
        }
        let id = *self.opacity.entry(key).or_insert_with(|| {
            let id = self.next.bump();
            self.pdf.ext_graphics(id).non_stroking_alpha(fill).stroking_alpha(stroke);
            id
        });
        self.content.set_parameters(Name(name(id).as_bytes()));
    }

    fn image(&mut self, image: &usvg::Image, alpha: f32) -> io::Result<()> {
        let bytes = match image.kind() {
            usvg::ImageKind::JPEG(data) | usvg::ImageKind::PNG(data) | usvg::ImageKind::GIF(data) | usvg::ImageKind::WEBP(data) => data,
            usvg::ImageKind::SVG(svg) => return self.group(svg.root(), image.abs_transform(), alpha),
        };
        let pixels = decode(bytes)?;
        let (w, h) = pixels.dimensions();
        let mut colors = ZlibEncoder::new(Vec::new(), Compression::fast());
        let mut mask = ZlibEncoder::new(Vec::new(), Compression::fast());
        let mut line = Vec::with_capacity(w as usize * 3);
        let mut opacity = Vec::with_capacity(w as usize);
        let mut transparent = false;
        for row in pixels.rows() {
            cancelled(self.stop)?;
            line.clear();
            opacity.clear();
            for p in row {
                line.extend_from_slice(&p.0[..3]);
                opacity.push(p.0[3]);
                transparent |= p.0[3] != 255;
            }
            colors.write_all(&line)?;
            mask.write_all(&opacity)?;
        }
        let id = self.next.bump();
        let mask_id = if transparent {
            let mid = self.next.bump();
            let bytes = mask.finish()?;
            let mut m = self.pdf.image_xobject(mid, &bytes);
            m.filter(Filter::FlateDecode);
            m.width(w as i32).height(h as i32).bits_per_component(8);
            m.color_space().device_gray();
            m.finish();
            Some(mid)
        } else {
            None
        };
        let bytes = colors.finish()?;
        let mut picture = self.pdf.image_xobject(id, &bytes);
        picture.filter(Filter::FlateDecode);
        picture.width(w as i32).height(h as i32).bits_per_component(8);
        picture.color_space().device_rgb();
        if let Some(mask) = mask_id {
            picture.s_mask(mask);
        }
        picture.finish();
        self.images.push(id);

        let tx = image.abs_transform();
        let a = mapped(tx, 0., h as f32);
        let dx = mapped(tx, w as f32, h as f32) - a;
        let dy = mapped(tx, 0., 0.) - a;
        self.content.save_state();
        self.alpha(alpha, alpha);
        self.content.transform([dx.x, dx.y, dy.x, dy.y, a.x, a.y]).x_object(Name(name(id).as_bytes())).restore_state();
        Ok(())
    }

    fn outline(&mut self, contours: &[Contour]) {
        for c in contours {
            let start = c.nodes[0].p;
            self.content.move_to(start.x, start.y);
            for (a, b) in c.edges() {
                if a.p == a.outgoing && b.p == b.incoming {
                    self.content.line_to(b.p.x, b.p.y);
                } else {
                    self.content.cubic_to(a.outgoing.x, a.outgoing.y, b.incoming.x, b.incoming.y, b.p.x, b.p.y);
                }
            }
            if c.closed {
                self.content.close_path();
            }
        }
    }

    fn gradient(&mut self, g: &usvg::LinearGradient, rule: usvg::FillRule, tx: Transform, contours: &[Contour]) -> io::Result<()> {
        let start = rgb(g.stops().first().ok_or_else(invalid)?.color());
        let end = rgb(g.stops().last().ok_or_else(invalid)?.color());
        let transform = tx.pre_concat(g.transform());
        let a = mapped(transform, g.x1(), g.y1());
        let b = mapped(transform, g.x2(), g.y2());
        let function = self.next.bump();
        self.pdf.exponential_function(function).domain([0., 1.]).c0(start).c1(end).n(1.);
        let id = self.next.bump();
        let mut shading = self.pdf.function_shading(id);
        shading.shading_type(FunctionShadingType::Axial).function(function).coords([a.x, a.y, b.x, b.y]).extend([true, true]);
        shading.color_space().device_rgb();
        shading.finish();
        self.shadings.push(id);
        self.content.save_state();
        self.outline(contours);
        match rule {
            usvg::FillRule::NonZero => self.content.clip_nonzero(),
            usvg::FillRule::EvenOdd => self.content.clip_even_odd(),
        };
        self.content.end_path().shading(Name(name(id).as_bytes())).restore_state();
        Ok(())
    }

    fn shape(&mut self, path: &usvg::Path, tx: Transform, opacity: f32) -> io::Result<()> {
        let contours = curves(path, tx);
        self.content.save_state();
        self.alpha(opacity * path.fill().map_or(1., |f| f.opacity().get()), opacity * path.stroke().map_or(1., |s| s.opacity().get()));
        let mut fill = None;
        if let Some(f) = path.fill() {
            match f.paint() {
                usvg::Paint::LinearGradient(g) => self.gradient(g, f.rule(), tx, &contours)?,
                usvg::Paint::Color(c) => {
                    let [r, g, b] = rgb(*c);
                    self.content.set_fill_rgb(r, g, b);
                    fill = Some(f.rule());
                }
                _ => return Err(invalid()),
            }
        }
        if let Some(s) = path.stroke() {
            let usvg::Paint::Color(c) = s.paint() else { return Err(invalid()) };
            let [r, g, b] = rgb(*c);
            self.content.set_stroke_rgb(r, g, b).set_line_width(s.width().get());
            if let Some(pattern) = s.dasharray() {
                self.content.set_dash_pattern(pattern.iter().copied(), s.dashoffset());
            }
        }
        if fill.is_some() || path.stroke().is_some() {
            self.outline(&contours);
            match (fill, path.stroke().is_some()) {
                (Some(usvg::FillRule::EvenOdd), true) => self.content.fill_even_odd_and_stroke(),
                (Some(_), true) => self.content.fill_nonzero_and_stroke(),
                (Some(usvg::FillRule::EvenOdd), false) => self.content.fill_even_odd(),
                (Some(_), false) => self.content.fill_nonzero(),
                _ => self.content.stroke(),
            };
        }
        self.content.restore_state();
        Ok(())
    }

    fn group(&mut self, group: &usvg::Group, parent: Transform, opacity: f32) -> io::Result<()> {
        let tx = parent.pre_concat(group.transform());
        let opacity = opacity * group.opacity().get();
        for node in group.children() {
            cancelled(self.stop)?;
            match node {
                usvg::Node::Group(g) => self.group(g, tx, opacity)?,
                usvg::Node::Text(t) => self.group(t.flattened(), tx, opacity)?,
                usvg::Node::Image(im) => self.image(im, opacity)?,
                usvg::Node::Path(path) => self.shape(path, tx, opacity)?,
            }
        }
        Ok(())
    }
}

pub fn export(drawing: &Drawing, stop: &AtomicBool) -> io::Result<Vec<u8>> {
    let mut pdf = Pdf::new();
    let pages = Ref::new(2);
    pdf.catalog(Ref::new(1)).pages(pages);
    let mut next = Ref::new(3);
    let ids: Vec<_> = drawing.pages.iter().map(|_| next.bump()).collect();
    pdf.pages(pages).kids(ids.iter().copied()).count(ids.len() as i32);
    for (board, id) in drawing.pages.iter().zip(ids) {
        cancelled(stop)?;
        let source = tree(&rendered_scene(board, true, true))?;
        let stream = next.bump();
        let mut page = Page { pdf: &mut pdf, next: &mut next, stop, opacity: BTreeMap::new(), shadings: Vec::new(), images: Vec::new(), content: Content::new() };
        page.content.transform([1., 0., 0., -1., 0., board.height]);
        page.group(source.root(), Transform::identity(), 1.)?;
        let mut page_dict = page.pdf.page(id);
        page_dict.parent(pages).media_box(Rect::new(0., 0., board.width, board.height)).contents(stream);
        let mut resources = page_dict.resources();
        if !page.opacity.is_empty() {
            let mut states = resources.ext_g_states();
            for &id in page.opacity.values() {
                states.pair(Name(name(id).as_bytes()), id);
            }
        }
        if !page.shadings.is_empty() {
            let mut shadings = resources.shadings();
            for id in page.shadings {
                shadings.pair(Name(name(id).as_bytes()), id);
            }
        }
        if !page.images.is_empty() {
            let mut images = resources.x_objects();
            for id in page.images {
                images.pair(Name(name(id).as_bytes()), id);
            }
        }
        resources.finish();
        page_dict.finish();
        page.pdf.stream(stream, &page.content.finish());
    }
    Ok(pdf.finish())
}
