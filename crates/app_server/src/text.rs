//! Window tabs, overlays and badges. Cosmic-text shapes each line and
//! Swash draws its glyphs onto tiny-skia pixmaps.
//!
//! Each thread that draws or measures text has a font system of its own
//! (made the first time from one database of the fonts, found once), so
//! none ever waits on another's: the main loop measuring a new tab's
//! title once waited on the tab worker drawing five others (a held lock,
//! the loop stalled up to 13 ms as windows opened).

use std::{cell::RefCell, collections::HashMap, sync::OnceLock};

use cosmic_text::{Attrs, Buffer, CacheKey, Family, FontSystem, Metrics, Shaping, SwashContent, SwashImage, Weight};
use swash::{
    scale::{Render, ScaleContext, Source, StrikeWith},
    zeno::Vector,
};
use tiny_skia::Pixmap;

struct Fonts {
    system: FontSystem,
    context: ScaleContext,
    images: HashMap<(CacheKey, u32), Option<SwashImage>>,
    tables: HashMap<[u8; 4], [u8; 256]>,
    ui_family: String,
}

/// The fonts, found once (scanning the system's takes a while: `warm_up`
/// does it off the loop): their database and locale, and the family tabs
/// are in.
struct Base {
    locale: String,
    db: cosmic_text::fontdb::Database,
    ui_family: String,
}

fn base() -> &'static Base {
    static BASE: OnceLock<Base> = OnceLock::new();
    BASE.get_or_init(|| {
        let (locale, mut db) = font_db();
        let ui_family = olo_theme::fonts::UI.iter().find(|name| db.faces().any(|f| f.families.iter().any(|(fam, _)| fam == *name))).map(|s| s.to_string()).unwrap_or_else(|| "sans-serif".into());
        // The tab family's faces read once and shared by every thread's
        // font system (mapped, not copied each time).
        let ids: Vec<_> = db.faces().filter(|f| f.families.iter().any(|(fam, _)| *fam == ui_family)).map(|f| f.id).collect();
        for id in ids {
            // SAFETY: font files aren't changed under a running
            // app_server (Olo's own are its install's).
            unsafe { db.make_shared_face_data(id) };
        }
        tracing::info!(font = ui_family, "tab font");
        Base { locale, db, ui_family }
    })
}

thread_local! {
    static FONTS: RefCell<Option<Fonts>> = const { RefCell::new(None) };
}

/// This thread's fonts (made from `base` the first time).
fn with_fonts<R>(f: impl FnOnce(&mut Fonts) -> R) -> R {
    FONTS.with(|cell| {
        let mut slot = cell.borrow_mut();
        let fonts = slot.get_or_insert_with(|| {
            let b = base();
            Fonts {
                system: FontSystem::new_with_locale_and_db(b.locale.clone(), b.db.clone()),
                context: ScaleContext::new(),
                images: HashMap::new(),
                tables: HashMap::new(),
                ui_family: b.ui_family.clone(),
            }
        });
        f(fonts)
    })
}

/// The system's fonts, with Olo's own (data/fonts) in place of the
/// system's copies of the same families: tabs in the faces the kit draws
/// in, whatever the system has.
fn font_db() -> (String, cosmic_text::fontdb::Database) {
    let (locale, mut db) = FontSystem::new().into_locale_and_db();
    if let Some(dir) = olo_xdg::fonts_dir() {
        let mut own = cosmic_text::fontdb::Database::new();
        own.load_fonts_dir(&dir);
        let ours: std::collections::HashSet<&str> = own.faces().flat_map(|f| f.families.iter().map(|(name, _)| name.as_str())).collect();
        let theirs: Vec<_> = db.faces().filter(|f| f.families.iter().any(|(name, _)| ours.contains(name.as_str()))).map(|f| f.id).collect();
        for id in theirs {
            db.remove_face(id);
        }
        db.load_fonts_dir(&dir);
    }
    (locale, db)
}

/// Find the fonts on a background thread so the first window doesn't
/// stall.
pub fn warm_up() {
    std::thread::spawn(|| {
        base();
    });
}

fn shaped(fonts: &mut Fonts, text: &str, size: f32, bold: bool) -> Buffer {
    let Fonts { system, ui_family, .. } = fonts;
    let mut buffer = Buffer::new(system, Metrics::new(size, size * 1.25));
    let mut b = buffer.borrow_with(system);
    b.set_size(None, None);
    let family = ui_family.clone();
    let attrs = Attrs::new().family(Family::Name(&family)).weight(if bold { Weight::BOLD } else { Weight::NORMAL });
    b.set_text(text, &attrs, Shaping::Advanced, None);
    b.shape_until_scroll(true);
    buffer
}

/// Hit a single line after shaping it once, including ligatures.
pub(crate) fn hit_line(text: &str, size: f32, x: f32) -> usize {
    with_fonts(|fonts| shaped(fonts, text, size, false).hit(x, size / 2.).map_or(text.len(), |c| c.index))
}

/// Break a single public label at the display edge. The caller paints
/// the lines independently so the tip can never grow past the screen.
pub(crate) fn wrap_label(text: &str, size: f32, bold: bool, width: f32, limit: usize) -> Vec<&str> {
    with_fonts(|fonts| {
        let mut buffer = shaped(fonts, text, size, bold);
        let mut b = buffer.borrow_with(&mut fonts.system);
        b.set_size(Some(width), None);
        b.shape_until_scroll(true);
        let mut lines = Vec::new();
        let mut start = 0;
        for run in buffer.layout_runs() {
            if lines.len() + 1 == limit {
                break;
            }
            let Some(end) = run.glyphs.iter().map(|g| g.end).max() else { continue };
            if end > start {
                lines.push(text[start..end].trim_end());
                start = end;
            }
        }
        if start < text.len() {
            lines.push(&text[start..]);
        }
        lines
    })
}

/// Width in pixels of `text` at `size` pixels.
pub fn measure(text: &str, size: f32, bold: bool) -> f32 {
    with_fonts(|fonts| {
        let buffer = shaped(fonts, text, size, bold);
        buffer.layout_runs().map(|r| r.line_w).fold(0.0, f32::max)
    })
}

/// Where to `draw` text at `size` pixels so its capitals are centred on
/// `centre` (pixels down the pixmap), its baseline on a whole pixel: from
/// the face's own ascent and cap height, so whichever font the UI is in
/// sits in the middle of a tab or badge.
pub fn top_for_centre(centre: f32, size: f32, bold: bool) -> f32 {
    with_fonts(|fonts| {
        let buffer = shaped(fonts, "H", size, bold);
        let Some(run) = buffer.layout_runs().next() else {
            return (centre - size * 0.625).round();
        };
        let cap = run
            .glyphs
            .first()
            .and_then(|g| fonts.system.get_font(g.font_id, g.font_weight))
            .map(|f| {
                let m = f.as_swash().metrics(&[]);
                m.cap_height / f32::from(m.units_per_em)
            })
            .unwrap_or(0.7);
        // `draw` puts the baseline at the top plus `line_y`, cut to a pixel.
        (centre + cap * size / 2.0).round() - run.line_y.trunc()
    })
}

/// Keep the end of a path, window number or distinguishing suffix.
pub(crate) fn middle(value: &str, size: f32, bold: bool, available: i32) -> String {
    use unicode_segmentation::UnicodeSegmentation;
    let width = |s: &str| measure(s, size, bold).ceil() as i32;
    if width(value) <= available {
        return value.to_owned();
    }
    if available < width("…") {
        return String::new();
    }
    let chars: Vec<_> = value.graphemes(true).collect();
    let both = |n: usize| format!("{}…{}", chars[..n / 2].concat(), chars[chars.len() - n.div_ceil(2)..].concat());
    // No need to shape a long title over and over. Grow the part
    // we keep until it reaches the edge, then narrow the interval.
    let (mut lo, mut hi) = (0, chars.len().min(8));
    while hi < chars.len() && width(&both(hi)) <= available {
        lo = hi;
        hi = (hi * 2).min(chars.len());
    }
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if width(&both(mid)) <= available {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    both(lo)
}

/// Truncate with an ellipsis so the text fits in `max_width` pixels.
pub fn ellipsize(text: &str, size: f32, bold: bool, max_width: f32) -> String {
    if measure(text, size, bold) <= max_width {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let (mut lo, mut hi) = (0usize, chars.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let candidate: String = chars[..mid].iter().collect::<String>() + "…";
        if measure(&candidate, size, bold) <= max_width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    chars[..lo].iter().collect::<String>() + "…"
}

/// The kit's stem darkening, in device pixels. A 24-pixel glyph might
/// be 12 pt on a 2× display or 24 pt on a 1× display.
fn darkening(size: f32, scale: f32) -> f32 {
    olo_xdg::text_darkening(size / scale) * scale
}

/// Map mask coverage to alpha once per ink. These are the DirectWrite
/// ratios for gamma 1.8 in blade_renderer.rs and the contrast and alpha
/// corrections in shaders.wgsl. Contrast compensates for thin dark ink.
fn coverage_table([r, g, b, opacity]: [u8; 4]) -> [u8; 256] {
    let brightness = (0.30 * f32::from(r) + 0.59 * f32::from(g) + 0.11 * f32::from(b)) / 255.;
    let contrast = (4. * (0.75 - brightness)).clamp(0., 1.);
    const N13: f32 = 65536. / (255. * 255.);
    const N24: f32 = 256. / 255.;
    let slope = 0.1469 * N13 * brightness - 0.8911 * N24;
    let intercept = 1.4644 * N13 * brightness - 0.3234 * N24;
    std::array::from_fn(|i| {
        let sample = i as f32 / 255.;
        let a = sample * (contrast + 1.) / (sample * contrast + 1.);
        let corrected = a + a * (1. - a) * (slope * a + intercept);
        (corrected * f32::from(opacity) + 0.5) as u8
    })
}

/// Keep cosmic-text's hinted weight, fractional position and colour
/// sources. Only a monochrome outline gets a wider stroke.
fn rasterize(system: &mut FontSystem, context: &mut ScaleContext, key: CacheKey, stroke: f32) -> Option<SwashImage> {
    let font = system.get_font(key.font_id, key.font_weight)?;
    // Replace every coordinate. The previous face's weight can occupy
    // the same slot as this face's width in the shared scale context.
    let face = font.as_swash();
    let coords = face.variations().normalized_coords([("wght", f32::from(key.font_weight.0))]);
    let mut scaler = context.builder(face).size(f32::from_bits(key.font_size_bits)).hint(true).normalized_coords(coords).build();
    let offset = Vector::new(key.x_bin.as_float(), key.y_bin.as_float());
    if let Some(color) = Render::new(&[Source::ColorOutline(0), Source::ColorBitmap(StrikeWith::BestFit)]).offset(offset).render(&mut scaler, key.glyph_id) {
        return Some(color);
    }
    // Swash expands each edge by its strength and shifts the whole
    // outline up and right by that much. Keep the stroke centred.
    let reach = stroke / 2.;
    Render::new(&[Source::Outline]).embolden(reach).offset(offset - Vector::new(reach, reach)).render(&mut scaler, key.glyph_id)
}

pub(crate) fn draw_tab_title(pixmap: &mut Pixmap, title: &str, x: f32, centre: f32, (size, scale): (f32, f64), ink: [u8; 4]) {
    if !title.chars().any(|c| matches!(c, '\u{0900}'..='\u{097f}' | '\u{a8e0}'..='\u{a8ff}' | '\u{11b00}'..='\u{11b5f}')) {
        let top = top_for_centre(centre, size, true);
        return draw(pixmap, title, x, top, (size, scale), true, ink);
    }
    // A Devanagari face can put its headline and vowel signs above
    // the Latin capitals. Centre the ink of the whole shaped title.
    with_fonts(|fonts| {
        let buffer = shaped(fonts, title, size, true);
        let stroke = Some(darkening(size, scale as f32));
        let (mut top, mut bottom) = (i32::MAX, i32::MIN);
        for_each_glyph(fonts, &buffer, stroke, ink, |image, (_, y), _| {
            let p = image.placement;
            if p.height > 0 {
                top = top.min(y - p.top);
                bottom = bottom.max(y - p.top + p.height as i32);
            }
        });
        if top < bottom {
            let y = (centre - (top + bottom) as f32 / 2.).round();
            draw_with(fonts, pixmap, &buffer, x, y, stroke, ink);
        }
    });
}

/// Draw at the top left of the line box. The size is in device pixels
/// at this display's scale. Colour is straight-alpha RGBA.
pub fn draw(pixmap: &mut Pixmap, text: &str, x: f32, y: f32, (size, scale): (f32, f64), bold: bool, rgba: [u8; 4]) {
    with_fonts(|fonts| {
        let buffer = shaped(fonts, text, size, bold);
        draw_with(fonts, pixmap, &buffer, x, y, Some(darkening(size, scale as f32)), rgba);
    });
}

fn draw_with(fonts: &mut Fonts, pixmap: &mut Pixmap, buffer: &Buffer, x: f32, y: f32, stroke: Option<f32>, rgba: [u8; 4]) {
    for_each_glyph(fonts, buffer, stroke, rgba, |image, (gx, gy), table| {
        paint_glyph(pixmap, image, (x as i32 + gx, y as i32 + gy), rgba, table);
    });
}

fn for_each_glyph(fonts: &mut Fonts, buffer: &Buffer, stroke: Option<f32>, rgba: [u8; 4], mut visit: impl FnMut(&SwashImage, (i32, i32), Option<&[u8; 256]>)) {
    let Fonts { system, context, images, tables, .. } = fonts;
    // Window marks keep their original coverage, even for an outline fallback.
    let table = stroke.map(|_| tables.entry(rgba).or_insert_with(|| coverage_table(rgba)));
    let stroke = stroke.unwrap_or_default();
    for run in buffer.layout_runs() {
        for glyph in run.glyphs {
            let physical = glyph.physical((0., run.line_y), 1.);
            let key = physical.cache_key;
            let image = images.entry((key, stroke.to_bits())).or_insert_with(|| rasterize(system, context, key, stroke));
            let Some(image) = image else { continue };
            visit(image, (physical.x, physical.y), table.as_deref());
        }
    }
}

fn paint_glyph(pixmap: &mut Pixmap, image: &SwashImage, (x, y): (i32, i32), rgba: [u8; 4], table: Option<&[u8; 256]>) {
    let (pw, ph) = (pixmap.width() as i32, pixmap.height() as i32);
    let data = pixmap.data_mut();
    let p = image.placement;
    let left = x + p.left;
    let top = y - p.top;
    // Swash has already blended the COLR layers onto transparency.
    // PNG strikes have straight RGB. The mask table includes opacity.
    let premultiplied = matches!(image.source, Source::ColorOutline(_));
    let opacity = if matches!(image.content, SwashContent::Color) { u32::from(rgba[3]) } else { 255 };
    for py in top.max(0)..(top + p.height as i32).min(ph) {
        for px in left.max(0)..(left + p.width as i32).min(pw) {
            let i = (py - top) as usize * p.width as usize + (px - left) as usize;
            let [r, g, b, a] = match image.content {
                SwashContent::Mask => {
                    let coverage = image.data[i];
                    let alpha = table.map_or(coverage, |t| t[coverage as usize]);
                    [rgba[0], rgba[1], rgba[2], alpha]
                }
                SwashContent::Color => image.data[4 * i..4 * i + 4].try_into().unwrap(),
                SwashContent::SubpixelMask => continue,
            };
            let a = (u32::from(a) * opacity + 127) / 255;
            if a == 0 {
                continue;
            }
            // tiny-skia stores premultiplied RGBA.
            let j = (py as usize * pw as usize + px as usize) * 4;
            let inv = 255 - a;
            let weight = if premultiplied { opacity } else { a };
            let blend = |src: u8, dst: u8| ((u32::from(src) * weight + u32::from(dst) * inv) / 255) as u8;
            data[j] = blend(r, data[j]);
            data[j + 1] = blend(g, data[j + 1]);
            data[j + 2] = blend(b, data[j + 2]);
            data[j + 3] = (a + u32::from(data[j + 3]) * inv / 255) as u8;
        }
    }
}

/// A bitmap or outline fallback must draw the whole sequence as one mark.
pub(crate) fn window_glyph(sequence: &str, side: u32, ink: u8) -> Option<Pixmap> {
    with_fonts(|fonts| {
        for height in (1..=side).rev() {
            let size = height as f32;
            let buffer = shaped(fonts, sequence, size, false);
            let run = buffer.layout_runs().next()?;
            let mut visible = run.glyphs.iter().filter(|g| g.w > 0.);
            if visible.next()?.glyph_id == 0 || visible.next().is_some() {
                return None;
            }
            let mut canvas = Pixmap::new(3 * side, 3 * side)?;
            draw_with(fonts, &mut canvas, &buffer, side as f32, side as f32, None, [ink, ink, ink, 255]);
            let (mut x, mut y, mut r, mut b) = (canvas.width(), canvas.height(), 0, 0);
            for (i, pixel) in canvas.pixels().iter().enumerate() {
                if pixel.alpha() > 0 {
                    let (col, row) = (i as u32 % canvas.width(), i as u32 / canvas.width());
                    x = x.min(col);
                    y = y.min(row);
                    r = r.max(col + 1);
                    b = b.max(row + 1);
                }
            }
            if r == 0 {
                return None;
            }
            if r - x <= side && b - y <= side {
                return canvas.clone_rect(tiny_skia::IntRect::from_xywh(x as i32, y as i32, r - x, b - y)?);
            }
        }
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_glyph_keeps_its_own_axes_after_bold_text() {
        use cosmic_text::fontdb::{Database, Source};

        // Give the fallback a different first axis in memory. Its arrow
        // still has real outline deltas, so a stale coordinate changes it.
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/fonts");
        let mut symbols = std::fs::read(dir.join("NotoSansSymbols[wght].ttf")).unwrap();
        for tag in symbols.as_chunks_mut::<4>().0 {
            if tag == b"wght" {
                *tag = *b"wdth";
            }
        }
        let mut db = Database::new();
        let mut key = |bytes: Vec<u8>, ch: char, weight| {
            let glyph = swash::FontRef::from_index(&bytes, 0).unwrap().charmap().map(ch);
            assert_ne!(glyph, 0);
            let id = db.load_font_source(Source::Binary(std::sync::Arc::new(bytes)))[0];
            CacheKey::new(id, glyph, 24., (0., 0.), weight, cosmic_text::CacheKeyFlags::empty()).0
        };
        let bold = key(std::fs::read(dir.join("NotoSans[wght].ttf")).unwrap(), 'A', Weight::BOLD);
        let arrow = key(symbols, '↗', Weight::NORMAL);
        let mut system = FontSystem::new_with_locale_and_db("en".into(), db);
        let cold = rasterize(&mut system, &mut ScaleContext::new(), arrow, 0.).unwrap();
        let mut context = ScaleContext::new();
        rasterize(&mut system, &mut context, bold, 0.).unwrap();
        let warm = rasterize(&mut system, &mut context, arrow, 0.).unwrap();
        let bounds = |p: swash::zeno::Placement| (p.left, p.top, p.width, p.height);
        assert_eq!(bounds(warm.placement), bounds(cold.placement));
        assert_eq!(warm.data, cold.data);
    }

    // Keep the hinted outline at 24 device pixels. Only the point size
    // changes. The H has two straight stems above its crossbar.
    #[cfg(feature = "udev")]
    fn stem_width(scale: f64) -> f32 {
        let mut pm = Pixmap::new(48, 40).unwrap();
        draw(&mut pm, "H", 4., 0., (24., scale), false, [0, 0, 0, 255]);
        let mut rows = pm.pixels().as_chunks::<48>().0.iter().filter(|row| row.iter().any(|p| p.alpha() > 128));
        let row = rows.nth(3).unwrap();
        row.iter().map(|p| f32::from(p.alpha())).sum::<f32>() / (2. * 255.)
    }

    #[cfg(feature = "udev")]
    #[test]
    fn chrome_darkening_follows_point_size_and_scale() {
        crate::test_panels::isolated("text::tests::chrome_darkening_follows_point_size_and_scale", || {
            let plain = stem_width(1.);
            // Allow for rounding and the contrast curve at the two edges.
            for (scale, expected) in [(1.25, 0.05), (1.5, 0.10), (1.75, 0.15), (2., 0.20), (3., 0.30)] {
                let gain = stem_width(scale) - plain;
                assert!((gain - expected).abs() < 0.035, "{scale}× grew by {gain} pixels, expected {expected}");
            }
            assert_eq!(stem_width(1.), plain);
        });
    }

    #[cfg(feature = "udev")]
    #[test]
    fn chrome_darkening_honours_the_environment() {
        crate::test_panels::isolated_with_env("text::tests::chrome_darkening_honours_the_environment", &[("OLO_TEXT_DARKEN", "0.2")], || {
            let gain = stem_width(2.) - stem_width(1.);
            assert!((gain - 0.4).abs() < 0.05, "12 pt at 2× grew by {gain} pixels");
        });
    }

    #[test]
    fn chrome_edges_match_the_kits_gamma_and_contrast() {
        // Find a half-covered pixel in an outline large enough to have
        // no stem darkening. Use the kit shader's results at 50% coverage.
        let (size, i) = with_fonts(|fonts| {
            let mut cache = cosmic_text::SwashCache::new();
            for size in 24..=48 {
                let mut edge = None;
                shaped(fonts, "O", size as f32, false).draw(&mut fonts.system, &mut cache, cosmic_text::Color::rgb(0, 0, 0), |x, y, _, _, c| {
                    if c.a().abs_diff(128) <= 1 && (0..64).contains(&x) && (0..72).contains(&y) {
                        edge = Some((y * 64 + x) as usize);
                    }
                });
                if let Some(i) = edge {
                    return (size as f32, i);
                }
            }
            panic!("no half-covered edge");
        });
        for (ink, ground, expected) in [([0, 0, 0, 255], 255, 137), ([255; 4], 0, 177), ([0, 255, 0, 128], 0, 81)] {
            let mut pm = Pixmap::new(64, 72).unwrap();
            pm.fill(tiny_skia::Color::from_rgba8(ground, ground, ground, 255));
            draw(&mut pm, "O", 0., 0., (size, 1.), false, ink);
            let pixel = pm.pixels()[i];
            assert!(pixel.green().abs_diff(expected) <= 2, "{ink:?} on {ground}, got {pixel:?}");
            assert_eq!(pixel.alpha(), 255);
        }
    }

    #[test]
    fn overview_shortens_titles_without_splitting_accents_or_joined_emoji() {
        let title = "e\u{301}👩🏽‍💻".repeat(6);
        for width in (8..140).step_by(4) {
            let shown = middle(&title, 12., false, width);
            assert!(measure(&shown, 12., false) <= width as f32);
            assert!(shown.replace("e\u{301}", "").replace("👩🏽‍💻", "").trim_matches('…').is_empty(), "{shown}");
        }
        assert_eq!(middle(&title, 12., false, 70).matches('…').count(), 1);
    }

    /// Tabs' titles at every scale, light and dark, bold and plain,
    /// written out to look at (`cargo test -p app_server --lib
    /// titles_to_look_at -- --ignored`; `OLO_CAPS_SHEET` says where, as
    /// for `caps_to_look_at`).
    #[test]
    #[ignore]
    fn titles_to_look_at() {
        let Some(dir) = std::env::var_os("OLO_CAPS_SHEET") else { return };
        let titles = ["Erase the Disk", "Terminal — ~/src/olo", "Preferences", "Keyboard Shortcuts…", "Mail (3 unread)"];
        // A focused tab's yellow with black, a dark look's grey with white.
        let looks = [([255u8, 203, 0], [0u8, 0, 0, 255]), ([58, 58, 64], [236, 236, 236, 255])];
        for s in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            let size = olo_theme::fonts::TAB_SIZE * s;
            let (line, half) = ((21.0 * s).round() as u32, (260.0 * s).round() as u32);
            let mut sheet = Pixmap::new(half * 2, line * (titles.len() * looks.len()) as u32).unwrap();
            for (l, (ground, ink)) in looks.into_iter().enumerate() {
                for (i, title) in titles.iter().enumerate() {
                    let y = (l * titles.len() + i) as u32 * line;
                    let row = tiny_skia::Rect::from_xywh(0.0, y as f32, (half * 2) as f32, line as f32).unwrap();
                    let paint = tiny_skia::Paint { shader: tiny_skia::Shader::SolidColor(tiny_skia::Color::from_rgba8(ground[0], ground[1], ground[2], 255)), ..Default::default() };
                    sheet.fill_rect(row, &paint, tiny_skia::Transform::identity(), None);
                    for (j, bold) in [true, false].into_iter().enumerate() {
                        let top = top_for_centre(y as f32 + line as f32 / 2.0, size, bold);
                        draw(&mut sheet, title, (j as u32 * half) as f32 + (6.0 * s).round(), top, (size, f64::from(s)), bold, ink);
                    }
                }
            }
            sheet.save_png(std::path::Path::new(&dir).join(format!("titles-{s}.png"))).unwrap();
        }
    }

    #[test]
    fn a_colour_glyph_keeps_its_edge_and_obeys_the_titles_opacity() {
        // Swash blends COLR layers into transparent pixels. Its PNG
        // decoder supplies straight RGBA for the same half-covered edge.
        let edges = [(Source::ColorOutline(0), [128, 64, 0, 128]), (Source::ColorBitmap(StrikeWith::BestFit), [255, 128, 0, 128])];
        for (source, pixel) in edges {
            let image = SwashImage {
                source,
                content: SwashContent::Color,
                placement: swash::zeno::Placement { left: 0, top: 0, width: 1, height: 1 },
                data: pixel.to_vec(),
            };
            for (opacity, expected) in [(255, [128, 64, 0, 128]), (128, [64, 32, 0, 64]), (0, [0; 4])] {
                let mut page = Pixmap::new(1, 1).unwrap();
                let ink = [0, 0, 0, opacity];
                paint_glyph(&mut page, &image, (0, 0), ink, Some(&coverage_table(ink)));
                assert_eq!(page.data(), expected);
            }
        }
    }

    #[test]
    fn a_devanagari_tab_centres_the_ink_of_its_fallback_face() {
        // Stand in for a font with a taller ascent. The host running
        // this test needn't have a Devanagari font installed.
        let title = "क";
        for scale in [1., 1.25, 1.5, 1.75, 2.] {
            let size = olo_theme::fonts::TAB_SIZE * scale;
            let line = (21.0 * scale).round() as u32;
            let height = (14.0 * scale).round() as u32;
            let centre = line as f32 / 2.;
            let mut tab = Pixmap::new(64, line).unwrap();
            let (key, old) = with_fonts(|fonts| {
                let buffer = shaped(fonts, title, size, true);
                let run = buffer.layout_runs().next().unwrap();
                let key = (run.glyphs[0].physical((0., run.line_y), 1.).cache_key, darkening(size, scale).to_bits());
                let image = SwashImage {
                    placement: swash::zeno::Placement { left: 0, top: height as i32, width: 1, height },
                    data: vec![255; height as usize],
                    ..Default::default()
                };
                (key, fonts.images.insert(key, Some(image)))
            });
            draw_tab_title(&mut tab, title, 4., centre, (size, scale.into()), [0, 0, 0, 255]);
            with_fonts(|fonts| {
                fonts.images.remove(&key);
                if let Some(old) = old {
                    fonts.images.insert(key, old);
                }
            });
            let rows: Vec<_> = tab.data().chunks_exact(64 * 4).enumerate().filter(|(_, row)| row.iter().any(|&v| v != 0)).map(|(row, _)| row).collect();
            assert_eq!(rows.len(), height as usize, "clipped at {scale}×");
            let middle = (rows[0] + rows[rows.len() - 1] + 1) as f32 / 2.;
            assert!((middle - centre).abs() <= 0.5, "ink centred at {middle}, tab centred at {centre} at {scale}×");
        }
    }

    /// A capital drawn at `top_for_centre` has its middle there, give or
    /// take the half pixel the baseline is rounded to, at every scale.
    #[test]
    fn capitals_centre_where_asked() {
        for s in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            let size = olo_theme::fonts::TAB_SIZE * s;
            let (w, h) = (40u32, (21.0 * s).round() as u32);
            let centre = h as f32 / 2.0;
            let mut pm = Pixmap::new(w, h).unwrap();
            draw(&mut pm, "H", 2.0, top_for_centre(centre, size, true), (size, f64::from(s)), true, [0, 0, 0, 255]);
            // The stem: the column with the most ink, weighed by coverage.
            let alpha = |x: u32, y: u32| f32::from(pm.data()[((y * w + x) * 4 + 3) as usize]) / 255.0;
            let stem = (0..w).max_by(|&a, &b| {
                let sum = |x| (0..h).map(|y| alpha(x, y)).sum::<f32>();
                sum(a).total_cmp(&sum(b))
            });
            let x = stem.unwrap();
            let ink: f32 = (0..h).map(|y| alpha(x, y)).sum();
            let middle = (0..h).map(|y| (y as f32 + 0.5) * alpha(x, y)).sum::<f32>() / ink;
            assert!((middle - centre).abs() <= 0.5, "at {s}×, the H's middle is {middle}, asked {centre}");
        }
    }
}
