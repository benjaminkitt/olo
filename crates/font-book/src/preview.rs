//! Shape and rasterize the selected face directly. Document font lookup
//! can substitute a different face with the same name or fill in a
//! missing character from another family. Both hide gaps in a specimen.

use std::{
    collections::HashMap,
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use olo_kit::{RenderImage, pictures};
use skrifa::MetadataProvider;
use swash::{
    FontRef,
    scale::{Render, ScaleContext, Scaler, Source, StrikeWith, image::Content},
};
use ttf_parser::{Tag, name_id};

use crate::library::{self, Font};

pub const PAGE: usize = 96;
pub const SIZES: &[u16] = &[10, 12, 14, 16, 18, 20, 24, 28, 32, 36, 42, 48, 56, 64, 72, 96];
pub const SAMPLE: &str = "Sphinx of black quartz, judge my vow.";

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Specimen,
    Glyphs,
    Info,
}

impl Mode {
    pub fn parse(value: &str) -> Self {
        match value {
            "glyphs" => Self::Glyphs,
            "info" => Self::Info,
            _ => Self::Specimen,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Specimen => "specimen",
            Self::Glyphs => "glyphs",
            Self::Info => "info",
        }
    }
}

#[derive(Clone, PartialEq)]
pub struct Request {
    pub font: Font,
    pub mode: Mode,
    pub sample: String,
    pub size: u16,
    pub weight: u16,
    pub page: usize,
    pub scale: f32,
    pub ink: [u8; 4],
}

pub struct Loaded {
    pub font: Font,
    bytes: Vec<u8>,
    pub chars: Vec<(char, u16)>,
    pub details: Vec<(&'static str, String)>,
}

pub struct Sheet {
    pub data: Arc<Loaded>,
    pub lines: Vec<Line>,
    pub glyphs: Vec<(char, Option<Picture>)>,
}

pub struct Line {
    pub text: String,
    pub size: f32,
    pub items: Vec<Item>,
}

pub struct Item {
    pub space: bool,
    pub advance: f32,
    pub dx: f32,
    pub dy: f32,
    pub image: Option<Picture>,
}

#[derive(Clone)]
pub struct Picture {
    pub image: Arc<RenderImage>,
    pub width: f32,
    pub height: f32,
    pub left: f32,
    pub top: f32,
}

fn invalid() -> io::Error {
    io::Error::other(olo_kit::tr!("This font can’t be read."))
}

impl Loaded {
    fn open(font: Font) -> io::Result<Self> {
        let (_, bytes) = library::read(&font.path, Some(font.stamp))?;
        let face = ttf_parser::Face::parse(&bytes, font.index).map_err(|_| invalid())?;
        let real = skrifa::FontRef::from_index(&bytes, font.index).map_err(|_| invalid())?;
        let chars = real
            .charmap()
            .mappings()
            .filter_map(|(code, glyph)| {
                let ch = char::from_u32(code)?;
                let id = u16::try_from(glyph.to_u32()).ok()?;
                (!ch.is_control() && id < font.glyphs).then_some((ch, id))
            })
            .take(0x110000)
            .collect();
        let mut details = Vec::new();
        for (field, id) in [
            ("Full name", name_id::FULL_NAME),
            ("PostScript name", name_id::POST_SCRIPT_NAME),
            ("Version", name_id::VERSION),
            ("Designer", name_id::DESIGNER),
            ("Manufacturer", name_id::MANUFACTURER),
            ("License", name_id::LICENSE_URL),
        ] {
            if let Some(value) = library::name(&face, id) {
                details.push((field, value));
            }
        }
        details.push(("Units per em", face.units_per_em().to_string()));
        details.push(("Ascender", face.ascender().to_string()));
        details.push(("Descender", face.descender().to_string()));
        for axis in face.variation_axes().into_iter().take(16) {
            let label = library::name(&face, axis.name_id).unwrap_or_else(|| axis.tag.to_string());
            details.push(("Axis", format!("{label}  {} … {}  ({})", axis.min_value, axis.max_value, axis.def_value)));
        }
        Ok(Self { font, bytes, chars, details })
    }
}

impl Request {
    pub fn render(&self, cached: Option<Arc<Loaded>>, stop: &AtomicBool) -> io::Result<Sheet> {
        let data = match cached.filter(|d| d.font == self.font) {
            Some(data) => data,
            None => Arc::new(Loaded::open(self.font.clone())?),
        };
        let mut lines = Vec::new();
        let mut glyphs = Vec::new();
        let mut context = ScaleContext::new();
        let raw = FontRef::from_index(&data.bytes, self.font.index as usize).ok_or_else(invalid)?;
        let weight = f32::from(self.weight);
        let check = || if stop.load(Ordering::Relaxed) { Err(io::Error::from(io::ErrorKind::Interrupted)) } else { Ok(()) };
        check()?;
        match self.mode {
            Mode::Specimen => {
                let mut face = rustybuzz::Face::from_slice(&data.bytes, self.font.index).ok_or_else(invalid)?;
                face.set_variations(&[rustybuzz::Variation { tag: Tag::from_bytes(b"wght"), value: weight }]);
                let supports = |s: &str| s.chars().all(|ch| ch.is_whitespace() || face.glyph_index(ch).is_some());
                let mut rows = Vec::new();
                if !self.sample.is_empty() {
                    rows.push((self.sample.clone(), f32::from(self.size)));
                } else if let Some(text) = [olo_kit::words::tr(SAMPLE), SAMPLE].into_iter().find(|s| supports(s)) {
                    rows.push((text.to_owned(), f32::from(self.size)));
                }
                if "AaGg".chars().all(|c| face.glyph_index(c).is_some()) {
                    rows.extend([("Aa Bb Gg".into(), 72.), ("ABCDEFGHIJKLMNOPQRSTUVWXYZ".into(), 24.), ("abcdefghijklmnopqrstuvwxyz".into(), 24.), ("0123456789 & @ # % ? !".into(), 24.)]);
                } else {
                    let mut chars = data.chars.iter().map(|(c, _)| *c).filter(|ch| !ch.is_whitespace());
                    rows.push((chars.by_ref().take(6).collect(), 56.));
                    rows.push((chars.take(36).collect(), 24.));
                }
                for (text, size) in rows {
                    check()?;
                    if text.is_empty() {
                        continue;
                    }
                    let mut buffer = rustybuzz::UnicodeBuffer::new();
                    buffer.push_str(&text);
                    buffer.guess_segment_properties();
                    let shaped = rustybuzz::shape(&face, &[], buffer);
                    let factor = size / face.units_per_em() as f32;
                    let mut scaler = context.builder(raw).size(size * self.scale).hint(true).variations([("wght", weight)]).build();
                    let mut seen = HashMap::new();
                    let mut items = Vec::new();
                    for (glyph, pos) in shaped.glyph_infos().iter().zip(shaped.glyph_positions()).take(1024) {
                        check()?;
                        let id = glyph.glyph_id as u16;
                        let image = seen.entry(id).or_insert_with(|| self.rasterize(&mut scaler, id)).clone();
                        items.push(Item {
                            space: text.get(glyph.cluster as usize..).is_some_and(|s| s.starts_with(char::is_whitespace)),
                            advance: pos.x_advance as f32 * factor,
                            dx: pos.x_offset as f32 * factor,
                            dy: pos.y_offset as f32 * factor,
                            image,
                        });
                    }
                    lines.push(Line { text, size, items });
                }
            }
            Mode::Glyphs => {
                let mut scaler = context.builder(raw).size(26. * self.scale).hint(true).variations([("wght", weight)]).build();
                let page = self.page.min(data.chars.len().saturating_sub(1) / PAGE);
                for &(ch, id) in data.chars.iter().skip(page * PAGE).take(PAGE) {
                    check()?;
                    glyphs.push((ch, self.rasterize(&mut scaler, id)));
                }
            }
            Mode::Info => {}
        }
        Ok(Sheet { data, lines, glyphs })
    }

    fn rasterize(&self, scaler: &mut Scaler<'_>, id: u16) -> Option<Picture> {
        let glyph = Render::new(&[Source::ColorOutline(0), Source::ColorBitmap(StrikeWith::BestFit), Source::Outline]).default_color(self.ink).render(scaler, id)?;
        let p = glyph.placement;
        if p.width == 0 || p.height == 0 || p.width > 1024 || p.height > 1024 {
            return None;
        }
        let bytes = match glyph.content {
            Content::Mask => {
                let [r, g, b, _] = self.ink;
                glyph.data.iter().flat_map(|&a| [b, g, r, a]).collect()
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
