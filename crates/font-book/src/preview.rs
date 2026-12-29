//! Shape and rasterize the selected face directly. Document font lookup
//! can substitute a different face with the same name or fill in a
//! missing character from another family. Both hide gaps in a specimen.

use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::{
    studio::{Draft, Pin},
    text::Paint,
};
use olo_kit::RenderImage;
use skrifa::MetadataProvider;
use swash::{FontRef, scale::ScaleContext};
use ttf_parser::name_id;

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
    Compare,
    Pair,
    Interface,
}

impl Mode {
    pub fn parse(value: &str) -> Self {
        match value {
            "glyphs" => Self::Glyphs,
            "info" => Self::Info,
            "compare" => Self::Compare,
            "pair" => Self::Pair,
            "interface" => Self::Interface,
            _ => Self::Specimen,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Specimen => "specimen",
            Self::Glyphs => "glyphs",
            Self::Info => "info",
            Self::Compare => "compare",
            Self::Pair => "pair",
            Self::Interface => "interface",
        }
    }
}

#[derive(Clone, PartialEq)]
pub struct Request {
    pub font: Font,
    pub mode: Mode,
    pub draft: Draft,
    pub others: Vec<(Font, Pin)>,
    pub inks: [[u8; 4]; 4],
    pub page: usize,
    pub scale: f32,
    pub ink: [u8; 4],
    pub generation: u64,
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
    pub labels: Vec<String>,
    pub unsupported: Vec<String>,
    pub missing: Vec<(char, Option<String>)>,
    pub copies: Vec<String>,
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
        let mut labels = Vec::new();
        let draft = &self.draft;
        let size = f32::from(draft.size);
        let mut glyphs = Vec::new();
        let mut context = ScaleContext::new();
        let raw = FontRef::from_index(&data.bytes, self.font.index as usize).ok_or_else(invalid)?;
        let paint = Paint { size, ink: self.ink, scale: self.scale, weight: draft.weight, options: &draft.options };
        let check = || if stop.load(Ordering::Relaxed) { Err(io::Error::from(io::ErrorKind::Interrupted)) } else { Ok(()) };
        check()?;
        match self.mode {
            Mode::Specimen => {
                let face = ttf_parser::Face::parse(&data.bytes, self.font.index).map_err(|_| invalid())?;
                let supports = |s: &str| s.chars().all(|ch| ch.is_whitespace() || face.glyph_index(ch).is_some());
                let mut rows = Vec::new();
                if !draft.samples[draft.role].is_empty() || draft.role != 0 {
                    rows.push((draft.text(draft.role).to_owned(), size));
                } else if let Some(text) = [olo_kit::words::tr(SAMPLE), SAMPLE].into_iter().find(|s| supports(s)) {
                    rows.push((text.to_owned(), size));
                }
                if "AaGg".chars().all(|c| face.glyph_index(c).is_some()) {
                    rows.extend([
                        ("Aa Bb Gg".into(), 64.),
                        (draft.text((draft.role + 1) % 4).to_owned(), 18.),
                        ("ABCDEFGHIJKLMNOPQRSTUVWXYZ".into(), 22.),
                        ("abcdefghijklmnopqrstuvwxyz".into(), 22.),
                        ("0123456789 & @ # % ? !".into(), 22.),
                    ]);
                } else if self.font.covers('🙂') {
                    rows.push(("🙂🌱⛵🐧🚲🌙".chars().filter(|&ch| self.font.covers(ch)).collect(), 56.));
                    rows.push((data.chars.iter().map(|p| p.0).filter(|&ch| olo_emoji::starts_emoji(ch, None)).take(36).collect(), 24.));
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
                    lines.push(Paint { size, ..paint }.shape(&data.bytes, self.font.index, &text, stop)?);
                }
            }
            Mode::Compare | Mode::Pair => {
                let pair = self.mode == Mode::Pair;
                let mut extra = [Vec::new(), Vec::new(), Vec::new()];
                let mut specimens = |paint: Paint<'_>, bytes: &[u8], index: u32| -> io::Result<()> {
                    if !pair {
                        let paragraph = draft.text(if draft.role == 1 { 0 } else { 1 });
                        for (row, (size, text)) in
                            extra.iter_mut().zip([(f32::from(draft.body_size), paragraph), (16., "ABCDEFGHIJKLMNOPQRSTUVWXYZ abcdefghijklmnopqrstuvwxyz"), (18., "0123456789 & @ # % ? !")])
                        {
                            check()?;
                            row.push(Paint { size, ..paint }.shape(bytes, index, text, stop)?);
                        }
                    }
                    Ok(())
                };
                let text = draft.text(if pair { 0 } else { draft.role });
                lines.push(paint.shape(&data.bytes, self.font.index, text, stop)?);
                labels.push(face_label(&self.font, draft.weight));
                specimens(paint, &data.bytes, self.font.index)?;
                for (font, pin) in self.others.iter().take(if pair { 1 } else { 3 }) {
                    check()?;
                    let bytes = if font == &self.font { None } else { Some(library::read(&font.path, Some(font.stamp))?.1) };
                    let alternate = Paint { options: &pin.options, weight: pin.weight, size: if pair { f32::from(draft.body_size) } else { size }, ..paint };
                    let copy = if pair { draft.text(1) } else { text };
                    let bytes = bytes.as_deref().unwrap_or(&data.bytes);
                    lines.push(alternate.shape(bytes, font.index, copy, stop)?);
                    specimens(alternate, bytes, font.index)?;
                    labels.push(face_label(font, pin.weight));
                }
                lines.extend(extra.into_iter().flatten());
                if pair && lines.len() == 1 {
                    lines.push(Paint { size: f32::from(draft.body_size), ..paint }.shape(&data.bytes, self.font.index, draft.text(1), stop)?);
                    labels.push(labels[0].clone());
                }
            }
            Mode::Interface => {
                let menu = ["File", "Edit", "View", "Window"].map(olo_kit::words::tr).join("     ");
                let title = if draft.samples[0].is_empty() { self.font.family.as_str() } else { draft.text(0) };
                let terminal = format!("$ {}", draft.text(3));
                for (i, copy) in [title, menu.as_str(), draft.text(2), terminal.as_str()].into_iter().enumerate() {
                    check()?;
                    let ui = Paint { size: f32::from(draft.ui_size), ink: self.inks[i], ..paint };
                    lines.push(ui.shape(&data.bytes, self.font.index, copy, stop)?);
                }
                let body = Paint { size: f32::from(draft.ui_size), ..paint };
                lines.push(body.shape(&data.bytes, self.font.index, draft.text(1), stop)?);
                lines.push(Paint { ink: self.inks[2], ..body }.shape(&data.bytes, self.font.index, olo_kit::words::tr("Show Preview"), stop)?);
            }
            Mode::Glyphs => {
                let paint = Paint { size: 26., ..paint };
                let color = crate::text::color_source(raw, self.font.index);
                let mut scaler = context.builder(raw).size(paint.size * self.scale).hint(true).variations(paint.variations()).build();
                let page = self.page.min(data.chars.len().saturating_sub(1) / PAGE);
                for &(ch, id) in data.chars.iter().skip(page * PAGE).take(PAGE) {
                    check()?;
                    glyphs.push((ch, paint.glyph(&mut scaler, id, color)));
                }
            }
            Mode::Info => {}
        }
        // Keep the missing glyphs in the actual proof. Show which
        // characters they represent beside each face, using Olo’s text.
        let unsupported = std::iter::once(&self.font)
            .chain(self.others.iter().map(|(f, _)| f))
            .zip(lines.iter().take(labels.len()))
            .map(|(font, line)| {
                let mut seen = std::collections::BTreeSet::new();
                line.text.chars().filter(|&ch| !ch.is_whitespace() && !font.covers(ch) && seen.insert(ch)).take(24).collect::<String>()
            })
            .collect();
        Ok(Sheet { data, lines, glyphs, labels, unsupported, missing: Vec::new(), copies: Vec::new() })
    }
}

fn face_label(font: &Font, weight: u16) -> String {
    if font.weights.len() > 1 { format!("{} {} · {weight}", font.family, font.style) } else { format!("{} {}", font.family, font.style) }
}

impl Sheet {
    pub fn check_coverage(&mut self, fonts: &[Font], draft: &Draft, stop: &AtomicBool) {
        let selected = &self.data.font;
        let mut missing = std::collections::BTreeSet::new();
        let custom = if self.lines.is_empty() { draft.text(draft.role) } else { &self.lines[0].text };
        for c in custom.chars().filter(|c| !c.is_whitespace()) {
            if stop.load(Ordering::Relaxed) || self.missing.len() >= 64 {
                break;
            }
            if !selected.covers(c) && missing.insert(c) {
                let fallback = fonts
                    .iter()
                    .filter(|font| font.source != library::Source::Removed && font.covers(c))
                    .min_by_key(|f| (f.mono != selected.mono, f.class != selected.class, f.weight.abs_diff(draft.weight), f.source));
                self.missing.push((c, fallback.map(|f| face_label(f, f.weight))));
            }
        }
        self.copies = fonts.iter().filter(|font| font.key == selected.key && font.path != selected.path).take(16).map(|font| font.path.to_string_lossy().into_owned()).collect();
    }
}

pub fn unicode(ch: char) -> String {
    let code = format!("U+{:04X}", ch as u32);
    unicode_names2::name(ch).map_or_else(|| code.clone(), |name| format!("{code} · {name}"))
}

impl Loaded {
    pub fn find(&self, query: &str, after: Option<char>, stop: &AtomicBool) -> Option<(char, usize)> {
        let query = query.trim();
        if query.is_empty() {
            return None;
        }
        let prefix = query.strip_prefix("U+").or_else(|| query.strip_prefix("u+")).or_else(|| query.strip_prefix("0x"));
        let exact = if query.chars().count() == 1 {
            query.chars().next()
        } else if prefix.is_some() || (query.len() >= 4 && query.bytes().all(|c| c.is_ascii_hexdigit()) && query.bytes().any(|c| c.is_ascii_digit())) {
            u32::from_str_radix(prefix.unwrap_or(query), 16).ok().and_then(char::from_u32)
        } else {
            unicode_names2::character(query)
        };
        if let Some(ch) = exact {
            return self.chars.binary_search_by_key(&ch, |&(c, _)| c).ok().map(|i| (ch, i));
        }
        let upper = query.to_uppercase();
        let words: Vec<_> = upper.split_whitespace().collect();
        let start = after.map_or(0, |ch| self.chars.partition_point(|&(c, _)| c <= ch));
        for i in (start..self.chars.len()).chain(0..start) {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            let ch = self.chars[i].0;
            if let Some(name) = unicode_names2::name(ch) {
                let name = name.to_string();
                if words.iter().all(|w| name.contains(w)) {
                    return Some((ch, i));
                }
            }
        }
        None
    }
}
