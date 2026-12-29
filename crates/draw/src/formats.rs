//! Import, rendering, clipboard conversion and export run on workers.
//! SVG readers never resolve a file or URL outside the selected data.

use super::{
    document::{Board, Drawing, Frame, HEIGHT, Ink, Kind, LIMIT, MAX_NODES, MAX_OBJECTS, Object, Pt, WIDTH, valid_label},
    paths::{Contour, Knot},
    storage::{self, cancelled},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{ImageFormat, ImageReader, RgbaImage};
use olo_kit::RenderImage;
use resvg::{
    tiny_skia::{self as sk, Pixmap, Transform},
    usvg,
};
use serde::{Deserialize, Serialize};
use std::{
    io::{self, Cursor},
    sync::{Arc, OnceLock, atomic::AtomicBool},
};

pub const PIXELS: u64 = 24_000_000;
const MAX_IMAGE: u32 = 8192;

#[derive(Serialize, Deserialize)]
pub struct Picture {
    pub png: String,
    #[serde(skip)]
    pub render: OnceLock<Arc<RenderImage>>,
}

impl Picture {
    pub fn pixels(&self) -> u64 {
        self.render.get().map_or(0, |image| {
            let size = image.size(0);
            u64::from(size.width) * u64::from(size.height)
        })
    }
}

impl std::fmt::Debug for Picture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Picture").field("bytes", &self.png.len()).finish()
    }
}
impl PartialEq for Picture {
    fn eq(&self, other: &Self) -> bool {
        self.png == other.png
    }
}

pub(super) fn invalid() -> io::Error {
    io::Error::other(olo_kit::tr!("The image is incomplete or too complex for Draw."))
}

fn dimensions(bytes: &[u8]) -> io::Result<(u32, u32)> {
    let (w, h) = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?.into_dimensions().map_err(|_| invalid())?;
    if w == 0 || h == 0 || w > MAX_IMAGE || h > MAX_IMAGE || u64::from(w) * u64::from(h) > PIXELS {
        return Err(invalid());
    }
    Ok((w, h))
}

pub(super) fn decode(bytes: &[u8]) -> io::Result<RgbaImage> {
    dimensions(bytes)?;
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE);
    limits.max_image_height = Some(MAX_IMAGE);
    limits.max_alloc = Some(PIXELS * 8);
    reader.limits(limits);
    reader.decode().map(|im| im.into_rgba8()).map_err(|_| invalid())
}

fn render(mut rgba: RgbaImage) -> Arc<RenderImage> {
    for pixel in rgba.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Arc::new(RenderImage::new([image::Frame::new(rgba)]))
}

fn picture(bytes: &[u8]) -> io::Result<Object> {
    let pixels = decode(bytes)?;
    let size = Pt::new(pixels.width() as f32, pixels.height() as f32);
    let mut png = Cursor::new(Vec::new());
    pixels.write_to(&mut png, ImageFormat::Png).map_err(io::Error::other)?;
    if png.get_ref().len() > 16 << 20 {
        return Err(invalid());
    }
    let pic = Picture { png: STANDARD.encode(png.into_inner()), render: OnceLock::from(render(pixels)) };
    let mut object = Object::new(Kind::Image, Ink { width: 0, filled: false, ..Ink::default() }, Pt::default(), size);
    object.image = Some(Arc::new(pic));
    Ok(object)
}

pub fn prepare(d: &Drawing, stop: &AtomicBool) -> io::Result<()> {
    let mut budget = PIXELS * 2;
    for image in d.pictures() {
        cancelled(stop)?;
        if image.render.get().is_some() {
            budget = budget.checked_sub(image.pixels()).ok_or_else(invalid)?;
            continue;
        }
        let bytes = STANDARD.decode(&image.png).map_err(|_| invalid())?;
        if image::guess_format(&bytes).ok() != Some(ImageFormat::Png) {
            return Err(invalid());
        }
        let (w, h) = dimensions(&bytes)?;
        budget = budget.checked_sub(u64::from(w) * u64::from(h)).ok_or_else(invalid)?;
        let _ = image.render.set(render(decode(&bytes)?));
    }
    Ok(())
}

fn options(text: bool) -> usvg::Options<'static> {
    static FONTS: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
    let mut opts = usvg::Options::default();
    if text {
        opts.fontdb = FONTS
            .get_or_init(|| {
                let mut fonts = usvg::fontdb::Database::new();
                if let Some(dir) = olo_xdg::fonts_dir() {
                    fonts.load_fonts_dir(dir);
                }
                for &face in olo_xdg::embedded_fonts() {
                    fonts.load_font_data(face.to_vec());
                }
                fonts.load_system_fonts();
                fonts.set_sans_serif_family("Noto Sans");
                fonts.set_monospace_family("Noto Sans Mono");
                Arc::new(fonts)
            })
            .clone();
        opts.font_family = "Noto Sans".into();
    }
    opts.image_href_resolver = usvg::ImageHrefResolver {
        resolve_string: Box::new(|_, _| None),
        resolve_data: Box::new(|_, data, _| {
            dimensions(&data).ok()?;
            Some(match image::guess_format(&data).ok()? {
                ImageFormat::Png => usvg::ImageKind::PNG(data),
                ImageFormat::Jpeg => usvg::ImageKind::JPEG(data),
                ImageFormat::Gif => usvg::ImageKind::GIF(data),
                ImageFormat::WebP => usvg::ImageKind::WEBP(data),
                _ => return None,
            })
        }),
    };
    opts
}

pub(super) fn tree(svg: &str) -> io::Result<usvg::Tree> {
    usvg::Tree::from_str(svg, &options(svg.contains("<text"))).map_err(|_| invalid())
}

pub(super) fn curves(path: &usvg::Path, transform: Transform) -> Vec<Contour> {
    use sk::PathSegment::*;
    let mut contours = Vec::new();
    let mut current = Contour::default();
    let map = |mut p: sk::Point| {
        transform.map_point(&mut p);
        Pt::new(p.x, p.y)
    };
    for part in path.data().segments() {
        match part {
            MoveTo(p) => {
                if current.nodes.len() >= 2 {
                    contours.push(current);
                }
                current = Contour::poly([map(p)], false);
            }
            LineTo(p) => current.nodes.push(Knot::new(map(p))),
            QuadTo(c, p) => {
                if let Some(last) = current.nodes.last_mut() {
                    let (p, c) = (map(p), map(c));
                    last.outgoing = last.p + (c - last.p) * (2. / 3.);
                    current.nodes.push(Knot { p, incoming: p + (c - p) * (2. / 3.), outgoing: p });
                }
            }
            CubicTo(a, b, p) => {
                if let Some(last) = current.nodes.last_mut() {
                    last.outgoing = map(a);
                    current.nodes.push(Knot { p: map(p), incoming: map(b), outgoing: map(p) });
                }
            }
            Close => {
                current.closed = true;
                if current.nodes.len() > 2 && current.nodes.last().unwrap().p == current.nodes[0].p {
                    let end = current.nodes.pop().unwrap();
                    current.nodes[0].incoming = end.incoming;
                }
            }
        }
    }
    if current.nodes.len() >= 2 {
        contours.push(current);
    }
    contours
}

fn color(c: usvg::Color) -> [u8; 3] {
    [c.red, c.green, c.blue]
}
fn stops(paint: &usvg::Paint) -> io::Result<([u8; 3], Option<[u8; 3]>)> {
    let stops = match paint {
        usvg::Paint::Color(c) => return Ok((color(*c), None)),
        usvg::Paint::LinearGradient(g) => g.stops(),
        usvg::Paint::RadialGradient(g) => g.stops(),
        usvg::Paint::Pattern(_) => return Err(invalid()),
    };
    Ok((color(stops.first().ok_or_else(invalid)?.color()), Some(color(stops.last().ok_or_else(invalid)?.color()))))
}

// SVG bounds in document coordinates enclose all four rotated corners.
// Keep the local dimensions and turn separately so the original image or
// editable text can be rotated again without stretching its contents.
fn placement(bounds: sk::Rect, tx: Transform) -> (Pt, Pt, f32) {
    let mut center = sk::Point::from_xy(bounds.left() + bounds.width() * 0.5, bounds.top() + bounds.height() * 0.5);
    tx.map_point(&mut center);
    let size = Pt::new(bounds.width() * tx.sx.hypot(tx.ky), bounds.height() * tx.kx.hypot(tx.sy));
    (Pt::new(center.x, center.y), size, tx.ky.atan2(tx.sx).to_degrees())
}

fn import_group(group: &usvg::Group, board: &mut Board, opacity: f32, weights: &std::collections::HashMap<&str, u16>, stop: &AtomicBool) -> io::Result<()> {
    let opacity = opacity * group.opacity().get();
    if group.clip_path().is_some() || group.mask().is_some() || !group.filters().is_empty() {
        return Err(io::Error::other(olo_kit::tr!("Convert SVG masks, clips and filters to paths before importing.")));
    }
    for node in group.children() {
        cancelled(stop)?;
        if board.objects.len() >= MAX_OBJECTS {
            return Err(invalid());
        }
        let mut object = match node {
            usvg::Node::Group(g) => {
                import_group(g, board, opacity, weights, stop)?;
                continue;
            }
            usvg::Node::Path(p) if p.is_visible() => {
                let mut ink = Ink { width: 0, filled: false, ..Ink::default() };
                if let Some(f) = p.fill() {
                    let (start, end) = stops(f.paint())?;
                    ink.filled = true;
                    ink.nonzero = f.rule() == usvg::FillRule::NonZero;
                    ink.fill_rgb = Some(start);
                    ink.gradient = end;
                    ink.opacity = (f.opacity().get() * 100.).round() as u8;
                }
                if let Some(s) = p.stroke() {
                    ink.stroke_rgb = Some(stops(s.paint())?.0);
                    ink.width = (s.width().get() * p.abs_transform().get_scale().0).round().clamp(1., 128.) as u8;
                    ink.dashed = s.dasharray().is_some();
                    if !ink.filled {
                        ink.opacity = (s.opacity().get() * 100.).round() as u8;
                    }
                }
                let contours = curves(p, p.abs_transform());
                if contours.is_empty() {
                    continue;
                }
                Object::from_contours(ink, contours).ok_or_else(invalid)?
            }
            usvg::Node::Image(im) if im.is_visible() => {
                let bytes = match im.kind() {
                    usvg::ImageKind::JPEG(data) | usvg::ImageKind::PNG(data) | usvg::ImageKind::GIF(data) | usvg::ImageKind::WEBP(data) => data,
                    usvg::ImageKind::SVG(_) => return Err(invalid()),
                };
                let mut o = picture(bytes)?;
                let (center, size, angle) = placement(im.bounding_box(), im.abs_transform());
                o.a = center - size * 0.5;
                o.b = center + size * 0.5;
                o.angle = angle;
                o
            }
            usvg::Node::Text(text) => {
                let label = text.chunks().iter().map(|c| c.text()).collect::<String>();
                if !valid_label(&label) || label.trim().is_empty() {
                    return Err(invalid());
                }
                let tx = text.abs_transform();
                let (center, size, angle) = placement(text.bounding_box(), tx);
                let mut o = Object::new(Kind::Text, Ink { width: 0, filled: false, ..Ink::default() }, center - size * 0.5, center + size * 0.5);
                o.angle = angle;
                o.label = label;
                if let Some(chunk) = text.chunks().first()
                    && let Some(span) = chunk.spans().first()
                {
                    o.text.size = (span.font_size().get() * tx.kx.hypot(tx.sy)).round().clamp(1., 1024.) as u16;
                    if let Some(usvg::FontFamily::Named(name)) = span.font().families().first()
                        && !name.eq_ignore_ascii_case(olo_kit::style::UI_FONT)
                        && !name.eq_ignore_ascii_case(olo_kit::style::MONO_FONT)
                        && valid_label(name)
                    {
                        o.text.family = name.trim().to_owned();
                    }
                    o.text.set_weight(weights.get(text.id()).copied().unwrap_or_else(|| span.font().weight()));
                    o.text.italic = span.font().style() != usvg::FontStyle::Normal;
                    o.text.mono = span.font().families().iter().any(|family| match family {
                        usvg::FontFamily::Monospace => true,
                        usvg::FontFamily::Named(name) => name.eq_ignore_ascii_case("Noto Sans Mono"),
                        _ => false,
                    });
                    o.text.align = match chunk.anchor() {
                        usvg::TextAnchor::Start => -1,
                        usvg::TextAnchor::Middle => 0,
                        usvg::TextAnchor::End => 1,
                    };
                    if let Some(f) = span.fill() {
                        o.ink.stroke_rgb = Some(stops(f.paint())?.0);
                        o.ink.opacity = (f.opacity().get() * 100.).round() as u8;
                    }
                }
                // Draw includes an inset inside its text frame. Recreate
                // that space around the imported glyphs before fitting.
                let room = o.label_room();
                let size = size.scaled(Pt::new(size.x / room.x.max(0.01), 1_f32.max(o.nominal() / room.y.max(0.01))));
                o.a = center - size * 0.5;
                o.b = center + size * 0.5;
                o
            }
            _ => continue,
        };
        object.ink.opacity = (f32::from(object.ink.opacity) * opacity).round() as u8;
        board.objects.push(object);
        if board.data_size() > 24 << 20 || board.pixels() > PIXELS * 2 {
            return Err(invalid());
        }
    }
    Ok(())
}

pub fn import(bytes: &[u8], vector: bool, stop: &AtomicBool) -> io::Result<Board> {
    cancelled(stop)?;
    let mut board = Board::default();
    if vector {
        let source = std::str::from_utf8(bytes).map_err(|_| invalid())?;
        let xml = roxmltree::Document::parse_with_options(source, roxmltree::ParsingOptions { allow_dtd: false, nodes_limit: 32_768 }).map_err(|_| invalid())?;
        let mut nodes = 0;
        let mut weights = std::collections::HashMap::new();
        for n in xml.descendants().filter(|n| n.is_element()) {
            cancelled(stop)?;
            if n.ancestors().take(97).count() > 96 {
                return Err(invalid());
            }
            // usvg resolves the CSS 2 weights 100, 200, …, 900. Keep
            // finer explicit settings from a variable face as well.
            if n.has_tag_name("text")
                && !n.has_attribute("style")
                && let Some(id) = n.attribute("id").filter(|s| !s.is_empty())
                && let Some(weight) = n.attribute("font-weight").and_then(|s| s.parse::<u16>().ok())
                && (1..=1000).contains(&weight)
                && (weight % 100 != 0 || weight == 1000)
            {
                weights.insert(id, weight);
            }
            if n.tag_name().name() == "image" && !n.attributes().any(|a| a.name() == "href" && a.value().starts_with("data:image/")) {
                return Err(io::Error::other(olo_kit::tr!("Embed the linked images in the SVG before importing.")));
            }
            if let Some(d) = n.attribute("d") {
                for part in svgtypes::PathParser::from(d) {
                    if part.is_err() {
                        return Err(invalid());
                    }
                    nodes += 1;
                    if nodes > MAX_NODES * 2 {
                        return Err(invalid());
                    }
                }
            }
        }
        let svg = tree(source)?;
        board.width = svg.size().width().clamp(48., LIMIT);
        board.height = svg.size().height().clamp(48., LIMIT);
        import_group(svg.root(), &mut board, 1., &weights, stop)?;
    } else {
        let mut obj = picture(bytes)?;
        let scale = (WIDTH / obj.b.x).min(HEIGHT / obj.b.y).min(1.);
        obj.b = obj.b * scale;
        board.width = obj.b.x.max(48.);
        board.height = obj.b.y.max(48.);
        board.objects.push(obj);
    }
    if board.objects.is_empty() || !board.valid() {
        return Err(invalid());
    }
    Ok(board)
}

pub fn fit_to_page(board: &mut Board, size: Pt, center: bool) -> Pt {
    let frame = (0..board.objects.len()).map(|i| board.object_frame(i)).reduce(Frame::union).unwrap_or(Frame(Pt::default(), board.size()));
    let scale = (size.x * 0.90 / frame.size().x.max(1.)).min(size.y * 0.90 / frame.size().y.max(1.)).min(1.);
    if center || scale < 1. || frame.1.x > size.x || frame.1.y > size.y || frame.0.x < 0. || frame.0.y < 0. {
        for o in &mut board.objects {
            o.a = (o.a - frame.center()) * scale;
            o.b = (o.b - frame.center()) * scale;
            if o.ink.width != 0 {
                o.ink.width = (f32::from(o.ink.width) * scale).round().max(1.) as u8;
            }
            if o.text.size != 0 {
                o.text.size = (f32::from(o.text.size) * scale).round().max(1.) as u16;
            }
        }
        size * 0.5
    } else {
        frame.limit_move(Pt::new(12., 12.), size)
    }
}

fn raster(board: &Board, paper: bool, edge: u32, measured: bool) -> io::Result<Pixmap> {
    let scale = edge as f32 / board.width.max(board.height);
    let w = (board.width * scale).round().max(1.) as u32;
    let h = (board.height * scale).round().max(1.) as u32;
    if u64::from(w) * u64::from(h) > PIXELS {
        return Err(invalid());
    }
    let mut pix = Pixmap::new(w, h).ok_or_else(invalid)?;
    let tree = tree(&storage::rendered_scene(board, paper, measured))?;
    resvg::render(&tree, Transform::from_scale(w as f32 / board.width, h as f32 / board.height), &mut pix.as_mut());
    Ok(pix)
}

pub fn png(board: &Board, transparent: bool, stop: &AtomicBool) -> io::Result<Vec<u8>> {
    cancelled(stop)?;
    let edge = board.width.max(board.height).round().max(1.) as u32;
    let pix = raster(board, !transparent, edge, true)?;
    cancelled(stop)?;
    pix.encode_png().map_err(io::Error::other)
}

pub fn preview(bytes: &[u8], edge: u32) -> Option<(Vec<u8>, u32, u32, String)> {
    if bytes.len() > storage::MAX_BYTES as usize || edge == 0 {
        return None;
    }
    let d = storage::parse(bytes).ok()?;
    let pix = raster(&d, true, edge.min(2048), false).ok()?;
    let (w, h) = (pix.width(), pix.height());
    let pages = d.pages.len();
    let objects = d.pages.iter().map(|b| b.objects.len()).sum::<usize>();
    let pages = olo_kit::words::count(pages as u64, "{n} page", "{n} pages");
    let objects = olo_kit::words::count(objects as u64, "{n} object", "{n} objects");
    let metadata = format!("{} × {} pt · {pages} · {objects}", d.width, d.height);
    Some((pix.take(), w, h, metadata))
}

/// A label outline is independent of page position, zoom and rotation.
/// Keep the shaped text at one em so turning a handle is a transform.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Label {
    text: String,
    family: String,
    mono: bool,
    weight: u16,
    italic: bool,
}

impl Label {
    pub fn for_object(obj: &Object) -> Self {
        Self { text: obj.label.clone(), family: obj.text.family().into(), mono: obj.text.mono, weight: obj.text.weight(), italic: obj.text.italic }
    }

    pub fn shaped(&self) -> Option<(Vec<Contour>, f32)> {
        super::typography::shape(&options(true).fontdb, &self.text, &self.family, self.weight, self.italic)
    }

    pub fn outline(&self) -> Vec<Contour> {
        if let Some((curves, _)) = self.shaped() {
            return curves;
        }
        let family = storage::font_attribute(&self.family, self.mono);
        let weight = self.weight;
        let style = if self.italic { "italic" } else { "normal" };
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="16384" height="256"><text x="0" y="128" font-size="100" font-family="{family}" font-style="{style}" font-weight="{weight}" xml:space="preserve">{}</text></svg>"#,
            storage::escape(&self.text)
        );
        let Ok(tree) = tree(&svg) else { return Vec::new() };
        let Some(usvg::Node::Text(label)) = tree.root().children().first() else { return Vec::new() };
        let mut paths = Vec::new();
        let bounds = label.flattened().bounding_box();
        let center = Pt::new(bounds.left() + bounds.width() * 0.5, bounds.top() + bounds.height() * 0.5);
        for child in label.flattened().children() {
            let usvg::Node::Path(path) = child else { return Vec::new() };
            paths.extend(curves(path, path.abs_transform()).into_iter().map(|c| c.map(|p| (p - center) * 0.01)));
        }
        paths
    }
}
