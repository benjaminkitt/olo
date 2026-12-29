//! Worker-side font lookup and rasterization for editable text layers.
//! The painter keeps the text and the face name. Pixels can be regenerated
//! at the document's resolution without a window or a display connection.

use std::{
    collections::{BTreeMap, HashMap},
    io,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use olo_kit::{pictures, tr};
use serde::{Deserialize, Serialize};
use swash::{
    FontRef,
    scale::{Render, ScaleContext, Scaler, Source, StrikeWith, image::Content},
};
use ttf_parser::Tag;

use crate::{
    library::{self, Font, Source as Origin},
    preview::{Item, Line, Picture},
};

/// Keep the exact face selected by the user for layered colour glyphs.
pub(crate) fn color_source<'a>(raw: FontRef<'a>, index: u32) -> Option<(&'a [u8], u32)> {
    raw.table(u32::from_be_bytes(*b"COLR")).map(|_| (raw.data, index))
}

/// Straight alpha in RGBA byte order. Pixel coordinates start at the top left.
pub struct Raster {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

static CATALOG: Mutex<(Vec<Font>, Option<library::Monitor>)> = Mutex::new((Vec::new(), None));
static CHANGED: AtomicBool = AtomicBool::new(true);

fn fonts() -> Vec<Font> {
    let mut cache = CATALOG.lock().unwrap_or_else(|e| e.into_inner());
    if CHANGED.swap(false, Ordering::AcqRel) || cache.1.is_none() {
        let roots = library::roots().into_iter().filter(|(_, origin)| *origin != Origin::Removed).collect();
        let (fonts, monitor) = &mut *cache;
        let old = std::mem::take(fonts);
        if monitor.is_none() {
            *monitor = library::Monitor::new(|| CHANGED.store(true, Ordering::Release));
        }
        library::scan(roots, old, &AtomicBool::new(false), monitor.as_mut(), |batch| fonts.extend(batch.entries));
    }
    cache.0.clone()
}

/// Enumerate available families on a worker. A directory watch invalidates
/// the index when a font is added, replaced, moved or removed.
pub fn families() -> Vec<String> {
    library::families(&fonts(), 0, "").into_iter().map(|f| f.name).collect()
}

/// Shape a multiline text layer at its final pixel size. Call from a worker.
pub fn rasterize(family: &str, text: &str, size: f32, bold: bool, italic: bool, color: [u8; 4]) -> Result<Raster, String> {
    let target = if bold { 700 } else { 400 };
    let font = fonts()
        .into_iter()
        .filter(|f| f.family.eq_ignore_ascii_case(family))
        .min_by_key(|f| (f.sloped != italic, if f.weights.contains(&target) { 0 } else { f.weight.abs_diff(target) }, f.source))
        .ok_or_else(|| tr!("This font family is unavailable.").to_string())?;
    let mut options = Options::default();
    options.synthetic_bold = bold && font.weight < 600 && !font.weights.contains(&700);
    options.synthetic_italic = italic && !font.sloped;
    let paint = Paint { size, scale: 1., ink: color, weight: target, options: &options };
    bitmap(&font, text, paint, &AtomicBool::new(false)).map_err(|e| e.to_string())
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub(crate) struct Options {
    pub axes: BTreeMap<String, f32>,
    pub ligatures: bool,
    pub alternate: String,
    pub numerals: String,
    #[serde(skip)]
    synthetic_bold: bool,
    #[serde(skip)]
    synthetic_italic: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self { axes: BTreeMap::new(), ligatures: true, alternate: String::new(), numerals: String::new(), synthetic_bold: false, synthetic_italic: false }
    }
}

impl Options {
    fn features(&self) -> Vec<rustybuzz::Feature> {
        let mut list = Vec::new();
        let mut set = |name: &[u8; 4], enable: bool| {
            list.push(rustybuzz::Feature::new(Tag::from_bytes(name), u32::from(enable), ..));
        };
        set(b"liga", self.ligatures);
        set(b"clig", self.ligatures);
        for tag in [&self.alternate, &self.numerals] {
            if let Ok(name) = tag.as_bytes().try_into() {
                set(name, true);
            }
        }
        list
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Paint<'a> {
    pub size: f32,
    pub scale: f32,
    pub ink: [u8; 4],
    pub weight: u16,
    pub options: &'a Options,
}

fn invalid() -> io::Error {
    io::Error::other(tr!("This font can’t be read."))
}

fn too_large() -> io::Error {
    io::Error::other(tr!("This text layer is too large. Reduce the size or shorten the text."))
}

impl Paint<'_> {
    pub fn variations(&self) -> Vec<(u32, f32)> {
        let mut settings = vec![(u32::from_be_bytes(*b"wght"), self.weight.into())];
        for (tag, &value) in &self.options.axes {
            if tag != "wght"
                && value.is_finite()
                && let Ok(bytes) = tag.as_bytes().try_into()
            {
                settings.push((u32::from_be_bytes(bytes), value));
            }
        }
        settings
    }

    pub fn shape(self, bytes: &[u8], index: u32, text: &str, stop: &AtomicBool) -> io::Result<Line> {
        let mut face = rustybuzz::Face::from_slice(bytes, index).ok_or_else(invalid)?;
        let vars = self.variations();
        face.set_variations(&vars.iter().map(|&(tag, value)| rustybuzz::Variation { tag: Tag(tag), value }).collect::<Vec<_>>());
        let mut buffer = rustybuzz::UnicodeBuffer::new();
        buffer.push_str(text);
        buffer.guess_segment_properties();
        let shaped = rustybuzz::shape(&face, &self.options.features(), buffer);
        let factor = self.size / face.units_per_em() as f32;
        let raw = FontRef::from_index(bytes, index as usize).ok_or_else(invalid)?;
        let color = color_source(raw, index);
        let mut context = ScaleContext::new();
        let mut scaler = context.builder(raw).size(self.size * self.scale).hint(true).variations(vars).build();
        let mut seen = HashMap::new();
        let mut items = Vec::new();
        let mut memory = 0;
        for (glyph, pos) in shaped.glyph_infos().iter().zip(shaped.glyph_positions()) {
            if stop.load(Ordering::Relaxed) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let id = glyph.glyph_id as u16;
            let image = seen
                .entry(id)
                .or_insert_with(|| {
                    let picture = self.glyph(&mut scaler, id, color)?;
                    memory += picture.image.as_bytes(0)?.len();
                    Some(picture)
                })
                .clone();
            if memory > 64 << 20 {
                return Err(too_large());
            }
            items.push(Item {
                space: text.get(glyph.cluster as usize..).is_some_and(|s| s.starts_with(char::is_whitespace)),
                advance: pos.x_advance as f32 * factor,
                dx: pos.x_offset as f32 * factor,
                dy: pos.y_offset as f32 * factor,
                image,
            });
        }
        Ok(Line { text: text.into(), size: self.size, items })
    }

    pub fn glyph(self, scaler: &mut Scaler<'_>, id: u16, color: Option<(&[u8], u32)>) -> Option<Picture> {
        let [r, g, b, opacity] = self.ink;
        if let Some((data, index)) = color
            && let Some((mut glyph, top)) = olo_emoji::ColorFont::render_glyph(data, index, id.into(), self.size * self.scale, [r, g, b, 255])
        {
            // The colour renderer produces premultiplied RGBA. The
            // specimen and text-layer compositor read straight BGRA.
            for pixel in glyph.rgba.chunks_exact_mut(4) {
                let a = u32::from(pixel[3]);
                if a > 0 && a < 255 {
                    for c in &mut pixel[..3] {
                        *c = ((u32::from(*c) * 255 + a / 2) / a).min(255) as u8;
                    }
                }
                pixel.swap(0, 2);
                pixel[3] = ((a * u32::from(opacity) + 127) / 255) as u8;
            }
            let image = pictures::from_bgra(glyph.width, glyph.height, glyph.rgba)?;
            return Some(Picture { image, width: glyph.width as f32 / self.scale, height: glyph.height as f32 / self.scale, left: 0., top: top / self.scale });
        }
        let mut render = Render::new(&[Source::ColorOutline(0), Source::ColorBitmap(StrikeWith::BestFit), Source::Outline]);
        if self.options.synthetic_bold {
            render.embolden((self.size * self.scale / 32.).max(0.5));
        }
        if self.options.synthetic_italic {
            render.transform(Some(swash::zeno::Transform::new(1., 0., 0.21, 1., 0., 0.)));
        }
        let glyph = render.default_color(self.ink).render(scaler, id)?;
        let p = glyph.placement;
        if p.width == 0 || p.height == 0 || p.width > 2048 || p.height > 2048 {
            return None;
        }
        let bytes = match glyph.content {
            Content::Mask => {
                let [r, g, b, alpha] = self.ink;
                glyph.data.iter().map(|&a| (u16::from(a) * u16::from(alpha) / 255) as u8).flat_map(|a| [b, g, r, a]).collect()
            }
            Content::Color => {
                let mut data = glyph.data;
                for rgba in data.chunks_exact_mut(4) {
                    rgba.swap(0, 2);
                }
                data
            }
            Content::SubpixelMask => return None,
        };
        let image = pictures::from_bgra(p.width, p.height, bytes)?;
        Some(Picture { image, width: p.width as f32 / self.scale, height: p.height as f32 / self.scale, left: p.left as f32 / self.scale, top: p.top as f32 / self.scale })
    }
}

pub(crate) fn bitmap(font: &Font, text: &str, paint: Paint<'_>, stop: &AtomicBool) -> io::Result<Raster> {
    if !(1.0..=1024.).contains(&paint.size) || text.len() > 32_768 || text.lines().count() > 512 {
        return Err(too_large());
    }
    let (_, bytes) = library::read(&font.path, Some(font.stamp))?;
    let mut raster = Raster { width: 1, height: 1, rgba: vec![0; 4] };
    let mut y = 0_u32;
    for row in text.split('\n') {
        let line = paint.shape(&bytes, font.index, row.trim_end_matches('\r'), stop)?;
        let layout = line.layout(f32::INFINITY);
        let width = raster.width.max(layout.width.ceil() as u32);
        let height = y.saturating_add(layout.height.ceil() as u32);
        if height > 32768 || width > 32768 || u64::from(width) * u64::from(height) > 16 << 20 {
            return Err(too_large());
        }
        let pitch = 4 * width as usize;
        let old = 4 * raster.width as usize;
        raster.rgba.resize(pitch * height as usize, 0);
        if width > raster.width {
            for row in (0..y as usize).rev() {
                raster.rgba.copy_within(row * old..(row + 1) * old, row * pitch);
                raster.rgba[row * pitch + old..(row + 1) * pitch].fill(0);
            }
        }
        raster.width = width;
        raster.height = height;
        for (index, x, top) in layout.positions {
            if let Some(picture) = &line.items[index].image {
                raster.blit(picture, x.round() as u32, y + top.round() as u32);
            }
        }
        y = height;
    }
    Ok(raster)
}

pub(crate) struct Layout {
    pub positions: Vec<(usize, f32, f32)>,
    pub width: f32,
    pub height: f32,
    pub pitch: f32,
}

impl Line {
    pub fn layout(&self, width: f32) -> Layout {
        let mut positions = Vec::with_capacity(self.items.len());
        let (mut above, mut below) = (self.size * 0.93, self.size * 0.31);
        for item in &self.items {
            if let Some(pic) = &item.image {
                above = above.max(pic.top + item.dy);
                below = below.max(pic.height - pic.top - item.dy);
            }
        }
        let pitch = (above + below).ceil();
        let (mut min, mut max) = (0_f32, 1_f32);
        let mut x = 0.;
        let mut y = above;
        for (i, item) in self.items.iter().enumerate() {
            // A run of spaces can straddle a soft wrap. The second line
            // starts at the first character, even after several spaces.
            if item.space && x == 0. && y > above {
                continue;
            }
            if item.space && x > 0. && width.is_finite() {
                let word_width = self.items[i + 1..].iter().take_while(|g| !g.space).map(|g| g.advance).sum::<f32>();
                if x + item.advance + word_width > width {
                    x = 0.;
                    y += pitch;
                    continue;
                }
            }
            if x > 0. && x + item.advance > width {
                x = 0.;
                y += pitch;
            }
            if let Some(pic) = &item.image {
                let left = x + item.dx + pic.left;
                min = min.min(left);
                max = max.max(left + pic.width);
                positions.push((i, left, y - item.dy - pic.top));
            }
            x += item.advance;
            max = max.max(x);
        }
        if min != 0. {
            for (_, x, _) in &mut positions {
                *x -= min;
            }
        }
        Layout { positions, width: max - min, height: (y + below).ceil(), pitch }
    }
}

impl Raster {
    fn blit(&mut self, picture: &Picture, x: u32, y: u32) {
        let Some(bytes) = picture.image.as_bytes(0) else { return };
        let w = picture.width.round() as u32;
        if w == 0 || x >= self.width || y >= self.height {
            return;
        }
        for (dy, row) in bytes.chunks_exact(4 * w as usize).take((self.height - y) as usize).enumerate() {
            let start = 4 * ((y as usize + dy) * self.width as usize + x as usize);
            for (src, dst) in row.chunks_exact(4).zip(self.rgba[start..].chunks_exact_mut(4)).take((self.width - x) as usize) {
                let a = u32::from(src[3]);
                if a == 0 {
                    continue;
                }
                let b = (255 - a) * u32::from(dst[3]) / 255;
                for (i, &component) in src[..3].iter().rev().enumerate() {
                    dst[i] = ((u32::from(component) * a + u32::from(dst[i]) * b) / (a + b)) as u8;
                }
                dst[3] = (a + b) as u8;
            }
        }
    }
}

impl Layout {
    /// Make a strip of whole baselines at the requested device resolution.
    /// A long paragraph can go to several pages without a page-sized cache.
    pub fn strip(&self, line: &Line, top: f32, height: f32, scale: f32) -> io::Result<Raster> {
        let w = (self.width * scale).ceil().max(1.) as u32;
        let h = (height * scale).ceil().max(1.) as u32;
        if u64::from(w) * u64::from(h) > 16 << 20 {
            return Err(too_large());
        }
        let mut raster = Raster { width: w, height: h, rgba: vec![0; 4 * w as usize * h as usize] };
        for &(i, x, y) in &self.positions {
            if y < top || y >= top + height {
                continue;
            }
            if let Some(pic) = &line.items[i].image {
                let scaled = Picture { width: pic.width * scale, height: pic.height * scale, ..pic.clone() };
                raster.blit(&scaled, (x * scale).round() as u32, ((y - top) * scale).round() as u32);
            }
        }
        Ok(raster)
    }
}
