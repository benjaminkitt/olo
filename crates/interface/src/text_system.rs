mod bidi;
mod font_fallbacks;
mod font_features;
mod line;
mod line_layout;
mod line_wrapper;

// A one-line label can contain a file name or a diagnostic copied
// verbatim from a worker. Keep every UTF-8 byte offset used by text
// runs, the caret and find highlights. Wrapped text has its own path.
fn single_line(text: SharedString) -> SharedString {
    if text.contains(['\r', '\n']) { text.replace(['\r', '\n'], " ").into() } else { text }
}

pub use bidi::BidiLayout;
pub use font_fallbacks::*;
pub use font_features::*;
pub use line::*;
pub use line_layout::*;
pub use line_wrapper::*;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{Bounds, DevicePixels, Hsla, Pixels, PlatformTextSystem, Point, Result, SharedString, Size, StrikethroughStyle, UnderlineStyle, px};
use anyhow::{Context as _, anyhow};
use core::fmt;
use derive_more::{Add, Deref, FromStr, Sub};
use itertools::Itertools;
use parking_lot::{Mutex, RwLock, RwLockUpgradableReadGuard};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::{SmallVec, smallvec};
use std::{
    borrow::Cow,
    cmp,
    fmt::{Debug, Display, Formatter},
    hash::{Hash, Hasher},
    ops::{Deref, DerefMut},
    sync::Arc,
};

/// An opaque identifier for a specific font.
#[derive(Hash, PartialEq, Eq, Clone, Copy, Debug)]
#[repr(C)]
pub struct FontId(pub usize);

/// Optional adjustments to a resolved outline. The font's advances
/// and shaping stay the same. Color glyphs keep their own pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FontRaster {
    /// Keep the original stroke instead of thickening small text.
    pub no_smoothing: bool,
    /// Add weight only to a face lighter than semibold.
    pub synthesize_bold: bool,
    /// Slant an upright face.
    pub synthesize_italic: bool,
}

/// An opaque identifier for a specific font family.
#[derive(Hash, PartialEq, Eq, Clone, Copy, Debug)]
pub struct FontFamilyId(pub usize);

pub(crate) const SUBPIXEL_VARIANTS_X: u8 = 4;

pub(crate) const SUBPIXEL_VARIANTS_Y: u8 = if cfg!(target_os = "windows") || cfg!(target_os = "linux") { 1 } else { SUBPIXEL_VARIANTS_X };

/// The text rendering subsystem.
pub struct TextSystem {
    platform_text_system: Arc<dyn PlatformTextSystem>,
    font_ids_by_font: RwLock<FxHashMap<Font, Result<FontId>>>,
    font_metrics: RwLock<FxHashMap<FontId, FontMetrics>>,
    raster_bounds: RwLock<FxHashMap<RenderGlyphParams, Bounds<DevicePixels>>>,
    /// Olo: the faces, sizes, scales and renderings whose glyphs are
    /// drawn ahead of need ([`TextSystem::warm`]).
    warmed: Mutex<FxHashSet<(FontId, u32, u32, TextRendering)>>,
    /// Olo: how many glyphs of each face, size, scale and rendering frames
    /// have drawn the first time ([`TextSystem::drawn_first`]).
    first_drawn: Mutex<FxHashMap<(FontId, u32, u32, TextRendering), u32>>,
    warmer: Mutex<Option<std::sync::mpsc::Sender<Warm>>>,
    wrapper_pool: Mutex<FxHashMap<FontIdWithSize, Vec<LineWrapper>>>,
    font_runs_pool: Mutex<Vec<Vec<FontRun>>>,
    fallback_font_stack: SmallVec<[Font; 2]>,
    /// Olo: which text system this is, for what a thread keeps of it
    /// (`resolve_font`'s last font).
    serial: u64,
}

/// Olo: what the glyph-warming thread draws ahead: a face's printable
/// characters, or the glyphs of some texts (colour ones: emoji).
enum Warm {
    Face((FontId, u32, u32, TextRendering)),
    Text { font_id: FontId, size: Pixels, scale: f32, texts: Arc<[SharedString]> },
}

impl TextSystem {
    pub(crate) fn new(platform_text_system: Arc<dyn PlatformTextSystem>) -> Self {
        static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        TextSystem {
            serial: SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            platform_text_system,
            font_metrics: RwLock::default(),
            raster_bounds: RwLock::default(),
            warmed: Mutex::default(),
            first_drawn: Mutex::default(),
            warmer: Mutex::default(),
            font_ids_by_font: RwLock::default(),
            wrapper_pool: Mutex::default(),
            font_runs_pool: Mutex::default(),
            fallback_font_stack: smallvec![
                // TODO: Remove this when Linux have implemented setting fallbacks.
                font(".ZedMono"),
                font(".ZedSans"),
                font("Helvetica"),
                font("Segoe UI"),     // Windows
                font("Ubuntu"),       // Gnome (Ubuntu)
                font("Adwaita Sans"), // Gnome 47
                font("Cantarell"),    // Gnome
                font("Noto Sans"),    // KDE
                font("DejaVu Sans"),
                font("Arial"), // macOS, Windows
            ],
        }
    }

    /// Olo: a text system of its own, outside any app (a document set on
    /// pages in a test; a tool), with Olo's faces and the system's.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub fn standalone() -> Arc<TextSystem> {
        Arc::new(TextSystem::new(Arc::new(crate::OloTextSystem::new())))
    }

    /// Olo: lays out a line as [`WindowTextSystem::layout_line`] does,
    /// but on any thread and in no window's cache (a document set on
    /// pages for printing, on a worker). Its words are kept as shaped for
    /// the next line that has them: a secret's text goes through
    /// [`layout_secret_line`](Self::layout_secret_line).
    pub fn layout_line_now(&self, text: &str, font_size: Pixels, runs: &[TextRun]) -> LineLayout {
        self.platform_text_system.layout_line(text, font_size, &self.font_runs(runs))
    }

    /// Olo: lays out a line of a secret (a password shown on request) as
    /// [`layout_line_now`](Self::layout_line_now) does, with nothing of
    /// its text kept: the caches outlive what showed it. Paint it with
    /// [`Painter::paint_glyphs`](crate::Painter::paint_glyphs), or lay it
    /// out with [`WindowTextSystem::shape_secret_line`] and let go of that
    /// line, which holds its text, with what showed it.
    pub fn layout_secret_line(&self, text: &str, font_size: Pixels, runs: &[TextRun]) -> LineLayout {
        self.platform_text_system.layout_secret_line(text, font_size, &self.font_runs(runs))
    }

    /// `runs`, with their faces found.
    fn font_runs(&self, runs: &[TextRun]) -> Vec<FontRun> {
        let mut font_runs: Vec<FontRun> = Vec::with_capacity(runs.len());
        let mut last = None;
        for run in runs {
            let font_id = self.resolve_font_after(&run.font, &mut last);
            match font_runs.last_mut() {
                Some(last) if last.font_id == font_id && last.size == run.size => last.len += run.len,
                _ => font_runs.push(FontRun { len: run.len, font_id, size: run.size }),
            }
        }
        font_runs
    }

    /// Olo: reads the system's fonts on this thread (a worker), so that
    /// a face only the system has is there when text first asks for it.
    pub fn preload_system_fonts(&self) {
        self.platform_text_system.preload_system_fonts();
    }

    /// Look up missing characters together on a worker before laying out
    /// many short labels. Layout still chooses the faces and shapes the text.
    pub fn preload_fallbacks(&self, font: &Font, chars: &[char]) {
        if !chars.is_empty() {
            self.platform_text_system.preload_fallbacks(self.resolve_font(font), chars);
        }
    }

    /// Get a list of all available font names from the operating system.
    pub fn all_font_names(&self) -> Vec<String> {
        let mut names = self.platform_text_system.all_font_names();
        names.extend(self.fallback_font_stack.iter().map(|font| font.family.to_string()));
        names.push(".SystemUIFont".to_string());
        names.sort();
        names.dedup();
        names
    }

    /// Families whose regular face has equal printable ASCII advances.
    /// Call this on a worker because it reads font files.
    pub fn monospaced_font_names(&self) -> Vec<String> {
        self.platform_text_system.monospaced_font_names()
    }

    /// Fixed-width upright faces and named instances of a monospaced family.
    /// Call this on a worker. Use the font's own names in every language.
    pub fn monospaced_font_styles(&self, family: &str) -> Result<FontFamilyStyles> {
        self.platform_text_system.monospaced_font_styles(family)
    }

    /// Add a font's data to the text system.
    pub fn add_fonts(&self, fonts: Vec<Cow<'static, [u8]>>) -> Result<()> {
        self.platform_text_system.add_fonts(fonts)
    }

    /// Get the FontId for the configure font family and style.
    fn font_id(&self, font: &Font) -> Result<FontId> {
        fn clone_font_id_result(font_id: &Result<FontId>) -> Result<FontId> {
            match font_id {
                Ok(font_id) => Ok(*font_id),
                Err(err) => Err(anyhow!("{err}")),
            }
        }

        let font_id = self.font_ids_by_font.read().get(font).map(clone_font_id_result);
        if let Some(font_id) = font_id {
            font_id
        } else {
            let font_id = self.platform_text_system.font_id(font);
            self.font_ids_by_font.write().insert(font.clone(), clone_font_id_result(&font_id));
            font_id
        }
    }

    /// Get the Font for the Font Id.
    pub fn get_font_for_id(&self, id: FontId) -> Option<Font> {
        let lock = self.font_ids_by_font.read();
        lock.iter()
            .filter_map(|(font, result)| match result {
                Ok(font_id) if *font_id == id => Some(font.clone()),
                _ => None,
            })
            .next()
    }

    /// [`Self::resolve_font`] for the runs of a line, one after another:
    /// the last run's font and id kept in `last`, so a run in the same font
    /// (a line's highlighted words, each its own colour) takes them again
    /// without the lock and the hash. (Olo: Logs' resize spent 9% of its
    /// instructions here, every run of every row looked up each frame.)
    pub(crate) fn resolve_font_after(&self, font: &Font, last: &mut Option<(Font, FontId)>) -> FontId {
        if let Some((f, id)) = last.as_ref()
            && f == font
        {
            return *id;
        }
        let id = self.resolve_font(font);
        *last = Some((font.clone(), id));
        id
    }

    /// Resolves the specified font, falling back to the default font stack if
    /// the font fails to load.
    ///
    /// # Panics
    ///
    /// Panics if the font and none of the fallbacks can be resolved.
    pub fn resolve_font(&self, font: &Font) -> FontId {
        // (The thread's last, again: a label's font is the one before
        // it's nearly always, and the same font is the same id for good,
        // as fonts are never let go. Looked up each time, under the map's
        // lock and by the font's hash, every label painted did it: 2% of
        // a list's live resize.)
        thread_local! {
            static LAST: std::cell::RefCell<Option<(u64, Font, FontId)>> = const { std::cell::RefCell::new(None) };
        }
        if let Some(id) = LAST.with_borrow(|last| last.as_ref().filter(|(serial, f, _)| *serial == self.serial && f == font).map(|(_, _, id)| *id)) {
            return id;
        }
        let id = self.resolve_font_now(font);
        LAST.with_borrow_mut(|last| *last = Some((self.serial, font.clone(), id)));
        id
    }

    fn resolve_font_now(&self, font: &Font) -> FontId {
        if let Ok(font_id) = self.font_id(font) {
            return font_id;
        }
        for fallback in &self.fallback_font_stack {
            if let Ok(font_id) = self.font_id(fallback) {
                return font_id;
            }
        }

        panic!("failed to resolve font '{}' or any of the fallbacks: {}", font.family, self.fallback_font_stack.iter().map(|fallback| &fallback.family).join(", "));
    }

    /// Resolve a drawing variant after shaping. Use the resulting ID
    /// when painting each glyph, including those from a fallback face.
    pub fn raster_face(&self, id: FontId, raster: FontRaster) -> FontId {
        self.platform_text_system.raster_face(id, raster)
    }

    /// Get the bounding box for the given font and font size.
    /// A font's bounding box is the smallest rectangle that could enclose all glyphs
    /// in the font. superimposed over one another.
    pub fn bounding_box(&self, font_id: FontId, font_size: Pixels) -> Bounds<Pixels> {
        self.read_metrics(font_id, |metrics| metrics.bounding_box(font_size))
    }

    /// Get the typographic bounds for the given character, in the given font and size.
    pub fn typographic_bounds(&self, font_id: FontId, font_size: Pixels, character: char) -> Result<Bounds<Pixels>> {
        let glyph_id = self.platform_text_system.glyph_for_char(font_id, character).with_context(|| format!("glyph not found for character '{character}'"))?;
        let bounds = self.platform_text_system.typographic_bounds(font_id, glyph_id)?;
        Ok(self.read_metrics(font_id, |metrics| (bounds / metrics.units_per_em as f32 * font_size.0).map(px)))
    }

    /// Olo: the font's own glyph for `ch`, if it has one (no shaping, no
    /// fallback: a terminal placing each character in its own cell).
    pub fn glyph_for_char(&self, font_id: FontId, ch: char) -> Option<GlyphId> {
        self.platform_text_system.glyph_for_char(font_id, ch)
    }

    /// Get the advance width for the given character, in the given font and size.
    pub fn advance(&self, font_id: FontId, font_size: Pixels, ch: char) -> Result<Size<Pixels>> {
        let glyph_id = self.platform_text_system.glyph_for_char(font_id, ch).with_context(|| format!("glyph not found for character '{ch}'"))?;
        let result = self.platform_text_system.advance(font_id, glyph_id)? / self.units_per_em(font_id) as f32;

        Ok(result * font_size)
    }

    /// Returns the width of an `em`.
    ///
    /// Uses the width of the `m` character in the given font and size.
    pub fn em_width(&self, font_id: FontId, font_size: Pixels) -> Result<Pixels> {
        Ok(self.typographic_bounds(font_id, font_size, 'm')?.size.width)
    }

    /// Returns the advance width of an `em`.
    ///
    /// Uses the advance width of the `m` character in the given font and size.
    pub fn em_advance(&self, font_id: FontId, font_size: Pixels) -> Result<Pixels> {
        Ok(self.advance(font_id, font_size, 'm')?.width)
    }

    /// Returns the width of an `ch`.
    ///
    /// Uses the width of the `0` character in the given font and size.
    pub fn ch_width(&self, font_id: FontId, font_size: Pixels) -> Result<Pixels> {
        Ok(self.typographic_bounds(font_id, font_size, '0')?.size.width)
    }

    /// Returns the advance width of an `ch`.
    ///
    /// Uses the advance width of the `0` character in the given font and size.
    pub fn ch_advance(&self, font_id: FontId, font_size: Pixels) -> Result<Pixels> {
        Ok(self.advance(font_id, font_size, '0')?.width)
    }

    /// Get the number of font size units per 'em square',
    /// Per MDN: "an abstract square whose height is the intended distance between
    /// lines of type in the same type size"
    pub fn units_per_em(&self, font_id: FontId) -> u32 {
        self.read_metrics(font_id, |metrics| metrics.units_per_em)
    }

    /// Get the height of a capital letter in the given font and size.
    pub fn cap_height(&self, font_id: FontId, font_size: Pixels) -> Pixels {
        self.read_metrics(font_id, |metrics| metrics.cap_height(font_size))
    }

    /// Get the height of the x character in the given font and size.
    pub fn x_height(&self, font_id: FontId, font_size: Pixels) -> Pixels {
        self.read_metrics(font_id, |metrics| metrics.x_height(font_size))
    }

    /// Get the recommended distance from the baseline for the given font
    pub fn ascent(&self, font_id: FontId, font_size: Pixels) -> Pixels {
        self.read_metrics(font_id, |metrics| metrics.ascent(font_size))
    }

    /// Get the recommended distance below the baseline for the given font,
    /// in single spaced text.
    pub fn descent(&self, font_id: FontId, font_size: Pixels) -> Pixels {
        self.read_metrics(font_id, |metrics| metrics.descent(font_size))
    }

    /// Get the recommended baseline offset for the given font and line height.
    pub fn baseline_offset(&self, font_id: FontId, font_size: Pixels, line_height: Pixels) -> Pixels {
        let ascent = self.ascent(font_id, font_size);
        let descent = self.descent(font_id, font_size);
        let padding_top = (line_height - ascent - descent) / 2.;
        padding_top + ascent
    }

    fn read_metrics<T>(&self, font_id: FontId, read: impl FnOnce(&FontMetrics) -> T) -> T {
        let lock = self.font_metrics.upgradable_read();

        if let Some(metrics) = lock.get(&font_id) {
            read(metrics)
        } else {
            let mut lock = RwLockUpgradableReadGuard::upgrade(lock);
            let metrics = lock.entry(font_id).or_insert_with(|| self.platform_text_system.font_metrics(font_id));
            read(metrics)
        }
    }

    /// Returns a handle to a line wrapper, for the given font and font size.
    pub fn line_wrapper(self: &Arc<Self>, font: Font, font_size: Pixels) -> LineWrapperHandle {
        let lock = &mut self.wrapper_pool.lock();
        let font_id = self.resolve_font(&font);
        let wrappers = lock.entry(FontIdWithSize { font_id, font_size }).or_default();
        let wrapper = wrappers.pop().unwrap_or_else(|| LineWrapper::new(font_id, font_size, self.platform_text_system.clone()));

        LineWrapperHandle { wrapper: Some(wrapper), text_system: self.clone() }
    }

    /// Get the rasterized size and location of a specific, rendered glyph.
    pub(crate) fn raster_bounds(&self, params: &RenderGlyphParams) -> Result<Bounds<DevicePixels>> {
        if let Some(bounds) = self.raster_bounds.read().get(params) {
            return Ok(*bounds);
        }
        // (Drawn without holding the map: glyphs drawn ahead on another
        // thread go in as this thread looks others up.)
        let bounds = self.platform_text_system.glyph_raster_bounds(params)?;
        self.raster_bounds.write().insert(params.clone(), bounds);
        Ok(bounds)
    }

    pub(crate) fn rasterize_glyph(&self, params: &RenderGlyphParams) -> Result<(Size<DevicePixels>, Vec<u8>)> {
        let raster_bounds = self.raster_bounds(params)?;
        self.platform_text_system.rasterize_glyph(params, raster_bounds)
    }

    /// Olo: a frame drew a glyph of `font_id` at `font_size` the first
    /// time. Once it has drawn a few dozen, the face is running text (a
    /// list's, a message's, a field's), whose other glyphs are drawn ahead
    /// ([`TextSystem::warm`]); a face that only ever shows a few (a
    /// heading, initials, digits) isn't.
    pub(crate) fn drawn_first(self: &Arc<Self>, font_id: FontId, font_size: Pixels, scale_factor: f32, rendering: TextRendering) {
        // (Glyphs at each subpixel offset counted apart.)
        const RUNNING_TEXT: u32 = 32;
        let key = (font_id, font_size.0.to_bits(), scale_factor.to_bits(), rendering);
        let mut first_drawn = self.first_drawn.lock();
        let drawn = first_drawn.entry(key).or_default();
        *drawn += 1;
        if *drawn == RUNNING_TEXT {
            drop(first_drawn);
            self.warm(font_id, font_size, scale_factor, rendering);
        }
    }

    /// Olo: draws `font_id`'s printable characters (Latin text and its
    /// punctuation) at `font_size`, for `scale_factor` and `rendering`, at
    /// every subpixel offset, off the UI thread, once: a frame that shows
    /// them then only copies them into its atlas, where drawing a glyph
    /// the first time costs it ~12 µs. (Their pixels wait in the platform
    /// text system until a frame takes them.) One thread takes the faces
    /// in turn, so a frame shaping text waits at most a glyph for the
    /// text system; it leaves after 10 s with nothing to do.
    pub(crate) fn warm(self: &Arc<Self>, font_id: FontId, font_size: Pixels, scale_factor: f32, rendering: TextRendering) {
        let key = (font_id, font_size.0.to_bits(), scale_factor.to_bits(), rendering);
        if !self.warmed.lock().insert(key) {
            return;
        }
        self.to_warmer(Warm::Face(key));
    }

    /// Olo: draws the colour glyphs (emoji) of `texts` in `font_id` at
    /// `font_size`, for `scale_factor`, ahead of need on the same
    /// thread, in the order given: drawing one the first time costs a
    /// frame ~60 µs, and they're kept for every window after (a picker's
    /// grid of them, opened again and again).
    pub(crate) fn warm_text(self: &Arc<Self>, font_id: FontId, font_size: Pixels, scale_factor: f32, texts: Arc<[SharedString]>) {
        self.to_warmer(Warm::Text { font_id, size: font_size, scale: scale_factor, texts });
    }

    /// Olo: lets go of the colour glyphs kept for every window (an app
    /// that drew many, done with them for a while).
    pub fn forget_kept_glyphs(&self) {
        self.platform_text_system.forget_kept();
    }

    fn to_warmer(self: &Arc<Self>, job: Warm) {
        let mut worker = self.warmer.lock();
        let job = match worker.as_ref() {
            Some(tx) => match tx.send(job) {
                Ok(()) => return,
                Err(std::sync::mpsc::SendError(job)) => job,
            },
            None => job,
        };
        let (tx, rx) = std::sync::mpsc::channel::<Warm>();
        let _ = tx.send(job);
        *worker = Some(tx);
        drop(worker);
        let this = Arc::downgrade(self);
        let _ = std::thread::Builder::new().name("glyph-warm".into()).spawn(move || {
            loop {
                let job = match rx.recv_timeout(std::time::Duration::from_secs(10)) {
                    Ok(job) => job,
                    Err(_) => {
                        // Idle: gone (started again for the next face),
                        // unless one came as it gave up waiting (sent
                        // with the lock held).
                        let Some(this) = this.upgrade() else { return };
                        let mut worker = this.warmer.lock();
                        match rx.try_recv() {
                            Ok(job) => job,
                            Err(_) => {
                                worker.take();
                                return;
                            }
                        }
                    }
                };
                let Some(this) = this.upgrade() else { return };
                match job {
                    Warm::Face((font_id, size, scale, rendering)) => {
                        let chars: Vec<char> = (' '..='~').chain("…–—‘’“”•·°".chars()).collect();
                        let drawn = this.platform_text_system.draw_ahead(font_id, Pixels(f32::from_bits(size)), f32::from_bits(scale), rendering, &chars);
                        let mut bounds = this.raster_bounds.write();
                        for (params, b) in drawn {
                            bounds.entry(params).or_insert(b);
                        }
                    }
                    Warm::Text { font_id, size, scale, texts } => {
                        // A few at a time, so the first are ready soonest
                        // and a frame shaping text waits on at most one.
                        for chunk in texts.chunks(16) {
                            let mut params = Vec::new();
                            for text in chunk {
                                let layout = this.platform_text_system.layout_line(text, size, &[FontRun { len: text.len(), font_id, size: None }]);
                                for run in &layout.runs {
                                    for g in run.glyphs.iter().filter(|g| g.is_emoji) {
                                        params.push(RenderGlyphParams {
                                            font_id: run.font_id,
                                            glyph_id: g.id,
                                            font_size: size,
                                            subpixel_variant: Default::default(),
                                            scale_factor: scale,
                                            is_emoji: true,
                                            rendering: TextRendering::default(),
                                        });
                                    }
                                }
                            }
                            let drawn = this.platform_text_system.draw_glyphs_ahead(&params);
                            let mut bounds = this.raster_bounds.write();
                            for (params, b) in drawn {
                                bounds.entry(params).or_insert(b);
                            }
                        }
                    }
                }
            }
        });
    }
}

impl TextSystem {
    /// Olo: a line of text in `font` at `font_size`, `scale` device
    /// pixels to a point, drawn on the CPU as a coverage mask (a byte a
    /// device pixel, grey-scale; hinted under 2×, as on screen): for a
    /// picture made off screen (a drag's). Its size, the mask, and its
    /// baseline from the top. Colour glyphs (emoji) are left out.
    pub fn line_mask(&self, text: &str, font: &Font, font_size: Pixels, scale: f32) -> Option<(Size<DevicePixels>, Vec<u8>, i32)> {
        let font_id = self.resolve_font(font);
        let layout = self.platform_text_system.layout_line(text, font_size, &[FontRun { len: text.len(), font_id, size: None }]);
        let rendering = if scale < 2.0 { TextRendering::Hinted } else { TextRendering::Unhinted };
        let ascent = (f32::from(layout.ascent) * scale).ceil() as i32;
        let height = ascent + (f32::from(layout.descent) * scale).ceil() as i32;
        let width = (f32::from(layout.width) * scale).ceil() as i32 + 2;
        if width <= 2 || height <= 0 {
            return None;
        }
        let mut mask = vec![0u8; (width * height) as usize];
        for run in &layout.runs {
            for glyph in run.glyphs.iter().filter(|g| !g.is_emoji) {
                let x = f32::from(glyph.position.x) * scale;
                let params = RenderGlyphParams {
                    font_id: run.font_id,
                    glyph_id: glyph.id,
                    font_size,
                    subpixel_variant: Point { x: (x.fract() * SUBPIXEL_VARIANTS_X as f32).floor() as u8, y: 0 },
                    scale_factor: scale,
                    is_emoji: false,
                    rendering,
                };
                let Ok(bounds) = self.raster_bounds(&params) else {
                    continue;
                };
                if bounds.size.width.0 <= 0 || bounds.size.height.0 <= 0 {
                    continue;
                }
                let Ok((size, bytes)) = self.rasterize_glyph(&params) else {
                    continue;
                };
                let (gw, gh) = (size.width.0, size.height.0);
                if bytes.len() < (gw * gh) as usize {
                    continue;
                }
                let (ox, oy) = (x.floor() as i32 + bounds.origin.x.0, ascent + bounds.origin.y.0);
                for gy in 0..gh {
                    for gx in 0..gw {
                        let (tx, ty) = (ox + gx, oy + gy);
                        if tx < 0 || ty < 0 || tx >= width || ty >= height {
                            continue;
                        }
                        let at = &mut mask[(ty * width + tx) as usize];
                        *at = at.saturating_add(bytes[(gy * gw + gx) as usize]);
                    }
                }
            }
        }
        Some((crate::size(DevicePixels(width), DevicePixels(height)), mask, ascent))
    }
}

/// The text layout subsystem.
#[derive(Deref)]
pub struct WindowTextSystem {
    line_layout_cache: LineLayoutCache,
    #[deref]
    text_system: Arc<TextSystem>,
}

impl WindowTextSystem {
    /// Olo: [`TextSystem::drawn_first`].
    pub(crate) fn drawn_first(&self, font_id: FontId, font_size: Pixels, scale_factor: f32, rendering: TextRendering) {
        self.text_system.drawn_first(font_id, font_size, scale_factor, rendering);
    }

    /// Olo: [`TextSystem::warm_text`].
    pub(crate) fn warm_text(&self, font_id: FontId, font_size: Pixels, scale_factor: f32, texts: Arc<[SharedString]>) {
        self.text_system.warm_text(font_id, font_size, scale_factor, texts);
    }

    pub(crate) fn new(text_system: Arc<TextSystem>) -> Self {
        Self { line_layout_cache: LineLayoutCache::new(text_system.platform_text_system.clone()), text_system }
    }

    /// Olo: whether anything kept of the lines laid out holds `text`: a
    /// window's lines (this frame's, the last's and older ones) or the
    /// program's shaped words. For the test of what shows a secret.
    #[cfg(any(test, feature = "test-support"))]
    pub fn keeps_text(&self, text: &str) -> bool {
        self.line_layout_cache.keeps_text(text)
    }

    /// Shape the given line, at the given font_size, for painting to the screen.
    /// Subsets of the line can be styled independently with the `runs` parameter.
    ///
    /// A carriage return or newline occupies a space on this line.
    /// Use [`Self::shape_text`] to lay out multiple lines.
    pub fn shape_line(&self, text: SharedString, font_size: Pixels, runs: &[TextRun], force_width: Option<Pixels>) -> ShapedLine {
        let text = single_line(text);

        let layout = self.layout_line_as(&text, font_size, runs, force_width);

        ShapedLine { layout, text, decoration_runs: Self::decorations(runs) }
    }

    /// Olo: [`shape_line`](Self::shape_line) for a line of a secret (a
    /// password shown on request): laid out by
    /// [`TextSystem::layout_secret_line`], so no cache keeps its text. The
    /// line itself holds it: let go of it with what showed the secret.
    pub fn shape_secret_line(&self, text: SharedString, font_size: Pixels, runs: &[TextRun]) -> ShapedLine {
        let text = single_line(text);

        let layout = Arc::new(self.layout_secret_line(&text, font_size, runs));

        ShapedLine { layout, text, decoration_runs: Self::decorations(runs) }
    }

    /// What `runs` say of a line besides its glyphs, neighbours alike as one.
    fn decorations(runs: &[TextRun]) -> line::DecorationRuns {
        // (Room for them all at once: a coloured line's list isn't grown
        // run by run.)
        let mut decoration_runs = line::DecorationRuns::with_capacity(runs.len());
        for run in runs {
            if let Some(last_run) = decoration_runs.last_mut()
                && last_run.color == run.color
                && last_run.underline == run.underline
                && last_run.strikethrough == run.strikethrough
                && last_run.background_color == run.background_color
            {
                last_run.len += run.len as u32;
                continue;
            }
            decoration_runs.push(DecorationRun { len: run.len as u32, color: run.color, background_color: run.background_color, underline: run.underline, strikethrough: run.strikethrough });
        }
        decoration_runs
    }

    /// Shape a multi line string of text, at the given font_size, for painting to the screen.
    /// Subsets of the text can be styled independently with the `runs` parameter.
    /// If `wrap_width` is provided, the line breaks will be adjusted to fit within the given width.
    pub fn shape_text(&self, text: SharedString, font_size: Pixels, runs: &[TextRun], wrap_width: Option<Pixels>, line_clamp: Option<usize>) -> Result<SmallVec<[WrappedLine; 1]>> {
        if line_clamp == Some(0) {
            return Ok(SmallVec::new());
        }
        let mut runs = runs.iter().filter(|run| run.len > 0).cloned().peekable();
        let mut font_runs = self.font_runs_pool.lock().pop().unwrap_or_default();
        let mut last_font = None;

        let mut lines = SmallVec::new();
        let mut line_start = 0;
        // Rows laid out so far: each line's first and its wraps. Once
        // `line_clamp` of them are, the lines after are left out (they
        // had each been given rows of their own, and the count of rows
        // left went below nothing when a line came back with more wraps
        // than it was allowed).
        let mut rows = 0usize;

        let text_len = text.len();
        let mut process_line = |line_text: SharedString| {
            let rows_left = line_clamp.map(|clamp| clamp - rows);
            font_runs.clear();
            let line_end = line_start + line_text.len();
            let following = line_end < text_len;

            let mut decoration_runs = line::DecorationRuns::new();
            let mut run_start = line_start;
            while run_start < line_end {
                let Some(run) = runs.peek_mut() else {
                    break;
                };

                let run_len_within_line = cmp::min(line_end, run_start + run.len) - run_start;

                let decoration_changed = if let Some(last_run) = decoration_runs.last_mut()
                    && last_run.color == run.color
                    && last_run.underline == run.underline
                    && last_run.strikethrough == run.strikethrough
                    && last_run.background_color == run.background_color
                {
                    last_run.len += run_len_within_line as u32;
                    false
                } else {
                    decoration_runs.push(DecorationRun {
                        len: run_len_within_line as u32,
                        color: run.color,
                        background_color: run.background_color,
                        underline: run.underline,
                        strikethrough: run.strikethrough,
                    });
                    true
                };

                let font_id = self.resolve_font_after(&run.font, &mut last_font);
                if let Some(font_run) = font_runs.last_mut()
                    && font_id == font_run.font_id
                    && font_run.size == run.size
                    && !decoration_changed
                {
                    font_run.len += run_len_within_line;
                } else {
                    font_runs.push(FontRun { len: run_len_within_line, font_id, size: run.size });
                }

                if run_len_within_line == run.len {
                    runs.next();
                } else {
                    // Preserve the remainder of the run for the next line
                    run.len -= run_len_within_line;
                }
                run_start += run_len_within_line;
            }

            let next_color = runs.peek().map(|run| run.color);
            if font_runs.is_empty()
                && rows_left == Some(1)
                && following
                && let Some(run) = runs.peek()
            {
                let font_id = self.resolve_font_after(&run.font, &mut last_font);
                font_runs.push(FontRun { len: 0, font_id, size: run.size });
            }
            let layout = self.line_layout_cache.layout_wrapped_line(&line_text, font_size, &font_runs, wrap_width, rows_left, following);
            let clipped = layout.is_clipped();
            if clipped {
                let last_visible = layout.runs().iter().rev().flat_map(|run| run.glyphs.iter().rev()).find(|glyph| glyph.index < line_text.len());
                let at = last_visible.map_or(0, |glyph| glyph.index);
                let color = decoration_runs
                    .iter()
                    .scan(0, |end, run| {
                        *end += run.len as usize;
                        Some((*end, run.color))
                    })
                    .find(|(end, _)| at < *end)
                    .map(|(_, color)| color)
                    .or(next_color);
                decoration_runs.push(DecorationRun { len: "…".len() as u32, color: color.unwrap_or_else(crate::black), background_color: None, underline: None, strikethrough: None });
            }
            rows += 1 + layout.wrap_boundaries.len();

            lines.push(WrappedLine { layout, decoration_runs, text: line_text });

            // Skip `\n` character.
            line_start = line_end + 1;
            if following && let Some(run) = runs.peek_mut() {
                run.len -= 1;
                if run.len == 0 {
                    runs.next();
                }
            }
            !clipped && line_clamp.is_none_or(|clamp| rows < clamp)
        };

        let mut paragraphs = text.split('\n');
        let first = paragraphs.next().unwrap_or_default();
        if first.len() == text_len {
            process_line(text);
        } else {
            for paragraph in std::iter::once(first).chain(paragraphs) {
                if !process_line(SharedString::new(paragraph)) {
                    break;
                }
            }
        }

        self.font_runs_pool.lock().push(font_runs);

        Ok(lines)
    }

    pub(crate) fn finish_frame(&self) {
        self.line_layout_cache.finish_frame()
    }

    /// Layout the given line of text, at the given font_size.
    /// Subsets of the line can be styled independently with the `runs` parameter.
    /// Generally, you should prefer to use [`Self::shape_line`] instead, which
    /// can be painted directly.
    pub fn layout_line(&self, text: &str, font_size: Pixels, runs: &[TextRun], force_width: Option<Pixels>) -> Arc<LineLayout> {
        self.layout_line_as(line_layout::Lent(text), font_size, runs, force_width)
    }

    /// [`Self::layout_line`] for text as it's held: looked up by what it
    /// says, and made shared only when its layout is new and kept (a
    /// `&SharedString` is cloned then, a `&str` copied: through a
    /// `SharedString` made for every call, as it was, each line shaped
    /// allocated and copied its text to find a layout that was there).
    fn layout_line_as<Text>(&self, text: Text, font_size: Pixels, runs: &[TextRun], force_width: Option<Pixels>) -> Arc<LineLayout>
    where
        Text: AsRef<str>,
        SharedString: From<Text>,
    {
        let mut last_run = None::<&TextRun>;
        let mut last_font = None;
        let mut font_runs = self.font_runs_pool.lock().pop().unwrap_or_default();
        font_runs.clear();

        for run in runs.iter() {
            let decoration_changed = if let Some(last_run) = last_run
                && last_run.color == run.color
                && last_run.underline == run.underline
                && last_run.strikethrough == run.strikethrough
            // we do not consider differing background color relevant, as it does not affect glyphs
            // && last_run.background_color == run.background_color
            {
                false
            } else {
                last_run = Some(run);
                true
            };

            // Olo: a run joins the last only in the same face (upstream
            // compared the last face with itself, so a bold word the
            // same colour as its neighbours was laid out regular).
            let font_id = self.resolve_font_after(&run.font, &mut last_font);
            if let Some(font_run) = font_runs.last_mut()
                && font_run.font_id == font_id
                && font_run.size == run.size
                && !decoration_changed
            {
                font_run.len += run.len;
            } else {
                font_runs.push(FontRun { len: run.len, font_id, size: run.size });
            }
        }

        let layout = self.line_layout_cache.layout_line(text, font_size, &font_runs, force_width);

        self.font_runs_pool.lock().push(font_runs);

        layout
    }
}

#[derive(Hash, Eq, PartialEq)]
struct FontIdWithSize {
    font_id: FontId,
    font_size: Pixels,
}

/// A handle into the text system, which can be used to compute the wrapped layout of text
pub struct LineWrapperHandle {
    wrapper: Option<LineWrapper>,
    text_system: Arc<TextSystem>,
}

impl Drop for LineWrapperHandle {
    fn drop(&mut self) {
        let mut state = self.text_system.wrapper_pool.lock();
        let wrapper = self.wrapper.take().unwrap();
        state.get_mut(&FontIdWithSize { font_id: wrapper.font_id, font_size: wrapper.font_size }).unwrap().push(wrapper);
    }
}

impl Deref for LineWrapperHandle {
    type Target = LineWrapper;

    fn deref(&self) -> &Self::Target {
        self.wrapper.as_ref().unwrap()
    }
}

impl DerefMut for LineWrapperHandle {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.wrapper.as_mut().unwrap()
    }
}

/// The degree of blackness or stroke thickness of a font. This value ranges from 100.0 to 900.0,
/// with 400.0 as normal.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, Serialize, Deserialize, Add, Sub, FromStr)]
#[serde(transparent)]
pub struct FontWeight(pub f32);

impl Display for FontWeight {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<f32> for FontWeight {
    fn from(weight: f32) -> Self {
        FontWeight(weight)
    }
}

impl Default for FontWeight {
    #[inline]
    fn default() -> FontWeight {
        FontWeight::NORMAL
    }
}

impl Hash for FontWeight {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u32(u32::from_be_bytes(self.0.to_be_bytes()));
    }
}

impl Eq for FontWeight {}

impl FontWeight {
    /// Thin weight (100), the thinnest value.
    pub const THIN: FontWeight = FontWeight(100.0);
    /// Extra light weight (200).
    pub const EXTRA_LIGHT: FontWeight = FontWeight(200.0);
    /// Light weight (300).
    pub const LIGHT: FontWeight = FontWeight(300.0);
    /// Normal (400).
    pub const NORMAL: FontWeight = FontWeight(400.0);
    /// Medium weight (500, higher than normal).
    pub const MEDIUM: FontWeight = FontWeight(500.0);
    /// Semibold weight (600).
    pub const SEMIBOLD: FontWeight = FontWeight(600.0);
    /// Bold weight (700).
    pub const BOLD: FontWeight = FontWeight(700.0);
    /// Extra-bold weight (800).
    pub const EXTRA_BOLD: FontWeight = FontWeight(800.0);
    /// Black weight (900), the thickest value.
    pub const BLACK: FontWeight = FontWeight(900.0);

    /// All of the font weights, in order from thinnest to thickest.
    pub const ALL: [FontWeight; 9] = [Self::THIN, Self::EXTRA_LIGHT, Self::LIGHT, Self::NORMAL, Self::MEDIUM, Self::SEMIBOLD, Self::BOLD, Self::EXTRA_BOLD, Self::BLACK];
}

impl schemars::JsonSchema for FontWeight {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "FontWeight".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        use schemars::json_schema;
        json_schema!({
            "type": "number",
            "minimum": Self::THIN,
            "maximum": Self::BLACK,
            "default": Self::default(),
            "description": "Font weight value between 100 (thin) and 900 (black)"
        })
    }
}

/// Allows italic or oblique faces to be selected.
#[derive(Clone, Copy, Eq, PartialEq, Debug, Hash, Default, Serialize, Deserialize, JsonSchema)]
pub enum FontStyle {
    /// A face that is neither italic not obliqued.
    #[default]
    Normal,
    /// A form that is generally cursive in nature.
    Italic,
    /// A typically-sloped version of the regular face.
    Oblique,
}

impl Display for FontStyle {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        Debug::fmt(self, f)
    }
}

/// A styled run of text, for use in [`crate::TextLayout`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextRun {
    /// A number of utf8 bytes
    pub len: usize,
    /// The font to use for this run.
    pub font: Font,
    /// The color
    pub color: Hsla,
    /// The background color (if any)
    pub background_color: Option<Hsla>,
    /// The underline style (if any)
    pub underline: Option<UnderlineStyle>,
    /// The strikethrough style (if any)
    pub strikethrough: Option<StrikethroughStyle>,
    /// Olo: this run's own size, where it isn't the text's (a code span
    /// a point smaller in a paragraph; a styled document's runs).
    pub size: Option<Pixels>,
}

#[cfg(all(target_os = "macos", test))]
impl TextRun {
    fn with_len(&self, len: usize) -> Self {
        let mut this = self.clone();
        this.len = len;
        this
    }
}

/// An identifier for a specific glyph, as returned by [`WindowTextSystem::layout_line`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(C)]
pub struct GlyphId(pub(crate) u32);

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RenderGlyphParams {
    pub(crate) font_id: FontId,
    pub(crate) glyph_id: GlyphId,
    pub(crate) font_size: Pixels,
    pub(crate) subpixel_variant: Point<u8>,
    pub(crate) scale_factor: f32,
    pub(crate) is_emoji: bool,
    pub(crate) rendering: TextRendering,
}

/// Olo: how a window's text is drawn, chosen for the display it's on
/// (its density and subpixel layout; app_server says which, and
/// Preferences ▸ Display can say otherwise).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TextRendering {
    /// Grey-scale, hinted vertically ("light"): stems and the baseline on
    /// device pixels. For displays between low and Retina density.
    #[default]
    Hinted,
    /// Grey-scale, unhinted: the outlines as designed, as macOS draws
    /// them, for Retina density, where pixels are too small to need it.
    Unhinted,
    /// A coverage for each of a pixel's red, green and blue stripes
    /// (ClearType's way, with FreeType's LCD filter), tripling the
    /// horizontal resolution: for low-density LCDs with stripes in
    /// this order, behind an opaque window.
    Subpixel(SubpixelLayout),
}

static DISPLAY_TEXT_RENDERING: std::sync::LazyLock<parking_lot::RwLock<rustc_hash::FxHashMap<String, TextRendering>>> = std::sync::LazyLock::new(Default::default);

/// Olo: the person's choice of how text is drawn on the display named
/// `name` (its connector, "DP-2"), from Preferences ▸ Display (`None`:
/// Olo's own). Windows on it draw again the next time they draw.
pub fn set_display_text_rendering(name: &str, rendering: Option<TextRendering>) -> bool {
    let mut chosen = DISPLAY_TEXT_RENDERING.write();
    let changed = match rendering {
        Some(r) => chosen.insert(name.to_owned(), r) != Some(r),
        None => chosen.remove(name).is_some(),
    };
    if changed {
        DISPLAY_TEXT_RENDERING_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    changed
}

/// Bumped when the person's choices change: windows choose again.
pub(crate) static DISPLAY_TEXT_RENDERING_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) fn display_text_rendering(name: &str) -> Option<TextRendering> {
    DISPLAY_TEXT_RENDERING.read().get(name).copied()
}

/// Olo: the displays (by their names, as `wl_output` gives them) whose
/// HDR is on, as the compositor says (the kit follows app_server's):
/// a window on one may draw HDR pictures as HDR (`Window::on_hdr_display`).
static DISPLAYS_HDR: parking_lot::RwLock<Vec<String>> = parking_lot::RwLock::new(Vec::new());

/// Olo: display `name`'s HDR is on or off; whether that changed.
pub fn set_display_hdr(name: &str, on: bool) -> bool {
    let mut displays = DISPLAYS_HDR.write();
    let was = displays.iter().any(|d| d == name);
    if on && !was {
        displays.push(name.to_owned());
    } else if !on && was {
        displays.retain(|d| d != name);
    }
    on != was
}

pub(crate) fn display_hdr(name: &str) -> bool {
    DISPLAYS_HDR.read().iter().any(|d| d == name)
}

/// The order of a display's colour stripes, as the window sees them
/// (the display's rotation taken into account).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SubpixelLayout {
    /// Red, green, blue, left to right.
    Rgb,
    /// Blue, green, red, left to right.
    Bgr,
}

impl Eq for RenderGlyphParams {}

impl Hash for RenderGlyphParams {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.font_id.0.hash(state);
        self.glyph_id.0.hash(state);
        self.font_size.0.to_bits().hash(state);
        self.subpixel_variant.hash(state);
        self.scale_factor.to_bits().hash(state);
        self.is_emoji.hash(state);
        self.rendering.hash(state);
    }
}

/// The configuration details for identifying a specific font.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct Font {
    /// The font family name.
    ///
    /// The special name ".SystemUIFont" is used to identify the system UI font, which varies based on platform.
    pub family: SharedString,

    /// The font features to use.
    pub features: FontFeatures,

    /// The fallbacks fonts to use.
    pub fallbacks: Option<FontFallbacks>,

    /// The font weight.
    pub weight: FontWeight,

    /// The font style.
    pub style: FontStyle,

    /// An exact upright face or named variable instance within the family.
    pub face_style: Option<SharedString>,
}

/// An upright style declared by a font file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FontFaceStyle {
    pub name: String,
    pub weight: FontWeight,
    pub(crate) other_axes: Vec<(String, u32)>,
    pub(crate) default_axes: bool,
}

/// A family's upright styles, ordered by increasing weight.
#[derive(Clone, Debug)]
pub struct FontFamilyStyles {
    pub family: String,
    pub styles: Vec<FontFaceStyle>,
}

pub struct FontStyleSelection<'a> {
    pub normal: &'a FontFaceStyle,
    pub bold: &'a FontFaceStyle,
    pub missing: bool,
}

impl FontFamilyStyles {
    /// Match the saved name exactly, or use the older weight setting if
    /// the name is empty. A missing style falls back to Regular or the
    /// upright face closest to regular weight.
    pub fn select(&self, name: &str, legacy_weight: FontWeight) -> Option<FontStyleSelection<'_>> {
        let regular = self.styles.iter().find(|s| s.name.eq_ignore_ascii_case("Regular")).or_else(|| self.styles.iter().min_by_key(|s| (s.weight.0 - 400.0).abs().to_bits()))?;
        let requested = if name.is_empty() {
            if legacy_weight == FontWeight::NORMAL { Some(regular) } else { self.styles.iter().filter(|s| s.weight == legacy_weight).min_by_key(|s| (!s.default_axes, s.name.len())) }
        } else {
            self.styles.iter().find(|s| s.name == name)
        };
        let normal = requested.unwrap_or(regular);
        // Keep the contrast of Regular (400) and Bold (700). At equal
        // distances choose the heavier weight, then match the other axes.
        let target = normal.weight.0 + 300.0;
        let bold =
            self.styles.iter().filter(|s| s.weight > normal.weight).min_by_key(|s| ((s.weight.0 - target).abs().to_bits(), s.weight.0 < target, s.other_axes != normal.other_axes)).unwrap_or(normal);
        Some(FontStyleSelection { normal, bold, missing: requested.is_none() && (!name.is_empty() || legacy_weight != FontWeight::NORMAL) })
    }
}

impl FontFaceStyle {
    pub fn font(&self, family: impl Into<SharedString>) -> Font {
        Font { weight: self.weight, face_style: Some(self.name.clone().into()), ..font(family) }
    }
}

/// Get a [`Font`] for a given name.
pub fn font(family: impl Into<SharedString>) -> Font {
    Font { family: family.into(), features: FontFeatures::default(), weight: FontWeight::default(), style: FontStyle::default(), fallbacks: None, face_style: None }
}

impl Font {
    /// Set this Font to be bold
    pub fn bold(mut self) -> Self {
        self.weight = FontWeight::BOLD;
        self.face_style = None;
        self
    }

    /// Set this Font to be italic
    pub fn italic(mut self) -> Self {
        self.style = FontStyle::Italic;
        self.face_style = None;
        self
    }
}

/// A struct for storing font metrics.
/// It is used to define the measurements of a typeface.
#[derive(Clone, Copy, Debug)]
pub struct FontMetrics {
    /// The number of font units that make up the "em square",
    /// a scalable grid for determining the size of a typeface.
    pub(crate) units_per_em: u32,

    /// The vertical distance from the baseline of the font to the top of the glyph covers.
    pub(crate) ascent: f32,

    /// The vertical distance from the baseline of the font to the bottom of the glyph covers.
    pub(crate) descent: f32,

    /// The recommended additional space to add between lines of type.
    pub(crate) line_gap: f32,

    /// The suggested position of the underline.
    pub(crate) underline_position: f32,

    /// The suggested thickness of the underline.
    pub(crate) underline_thickness: f32,

    /// The height of a capital letter measured from the baseline of the font.
    pub(crate) cap_height: f32,

    /// The height of a lowercase x.
    pub(crate) x_height: f32,

    /// The outer limits of the area that the font covers.
    /// Corresponds to the xMin / xMax / yMin / yMax values in the OpenType `head` table
    pub(crate) bounding_box: Bounds<f32>,
}

impl FontMetrics {
    /// Returns the vertical distance from the baseline of the font to the top of the glyph covers in pixels.
    pub fn ascent(&self, font_size: Pixels) -> Pixels {
        Pixels((self.ascent / self.units_per_em as f32) * font_size.0)
    }

    /// Returns the vertical distance from the baseline of the font to the bottom of the glyph covers in pixels.
    pub fn descent(&self, font_size: Pixels) -> Pixels {
        Pixels((self.descent / self.units_per_em as f32) * font_size.0)
    }

    /// Returns the recommended additional space to add between lines of type in pixels.
    pub fn line_gap(&self, font_size: Pixels) -> Pixels {
        Pixels((self.line_gap / self.units_per_em as f32) * font_size.0)
    }

    /// Returns the suggested position of the underline in pixels.
    pub fn underline_position(&self, font_size: Pixels) -> Pixels {
        Pixels((self.underline_position / self.units_per_em as f32) * font_size.0)
    }

    /// Returns the suggested thickness of the underline in pixels.
    pub fn underline_thickness(&self, font_size: Pixels) -> Pixels {
        Pixels((self.underline_thickness / self.units_per_em as f32) * font_size.0)
    }

    /// Returns the height of a capital letter measured from the baseline of the font in pixels.
    pub fn cap_height(&self, font_size: Pixels) -> Pixels {
        Pixels((self.cap_height / self.units_per_em as f32) * font_size.0)
    }

    /// Returns the height of a lowercase x in pixels.
    pub fn x_height(&self, font_size: Pixels) -> Pixels {
        Pixels((self.x_height / self.units_per_em as f32) * font_size.0)
    }

    /// Returns the outer limits of the area that the font covers in pixels.
    pub fn bounding_box(&self, font_size: Pixels) -> Bounds<Pixels> {
        (self.bounding_box / self.units_per_em as f32 * font_size.0).map(px)
    }
}

#[allow(unused)]
pub(crate) fn font_name_with_fallbacks<'a>(name: &'a str, system: &'a str) -> &'a str {
    // Note: the "Zed Plex" fonts were deprecated as we are not allowed to use "Plex"
    // in a derived font name. They are essentially indistinguishable from IBM Plex/Lilex,
    // and so retained here for backward compatibility.
    match name {
        ".SystemUIFont" => system,
        ".ZedSans" | "Zed Plex Sans" => "IBM Plex Sans",
        ".ZedMono" | "Zed Plex Mono" => "Lilex",
        _ => name,
    }
}

#[cfg(all(test, target_os = "linux"))]
mod olo_shaping_speed {
    use super::*;

    #[test]
    fn bidi_words_cross_font_boundaries_and_carets_follow_the_letters() {
        let ts = WindowTextSystem::new(TextSystem::standalone());
        let run = |len, family| TextRun { len, font: crate::font(family), color: crate::black(), background_color: None, underline: None, strikethrough: None, size: None };
        for text in ["אב גד", "اب جد"] {
            let line = ts.shape_line(text.into(), px(16.0), &[run(4, "Noto Sans"), run(1, "Noto Sans Mono"), run(4, "Noto Sans")], None);
            let mut glyphs: Vec<_> = line.runs.iter().flat_map(|r| &r.glyphs).collect();
            glyphs.sort_by(|a, b| a.position.x.0.total_cmp(&b.position.x.0));
            assert_eq!(glyphs.iter().map(|g| g.index).collect::<Vec<_>>(), [7, 5, 4, 2, 0], "{text}");
            assert_eq!(line.x_for_index(0), line.width);
            assert_eq!(line.x_for_index(text.len()), px(0.0));
            for at in text.char_indices().map(|(i, _)| i).chain([text.len()]) {
                assert_eq!(line.closest_index_for_x(line.x_for_index(at)), at, "{text} at {at}");
            }
        }
    }

    #[test]
    fn bidi_selection_skips_unselected_digits_and_wraps_in_reading_order() {
        let ts = WindowTextSystem::new(TextSystem::standalone());
        let shape = |text: &'static str, width, limit| {
            let run = TextRun { len: text.len(), font: crate::font("Noto Sans"), color: crate::black(), background_color: None, underline: None, strikethrough: None, size: None };
            ts.shape_text(text.into(), px(16.0), &[run], width, limit).unwrap().remove(0)
        };
        let rects = |line: &WrappedLine, bytes| line.range_rects(crate::point(px(0.), px(0.)), px(20.), crate::TextAlign::Left, None, bytes);
        let line = shape("ab אב 12", None, None);
        let selected = rects(&line, 1..7);
        let digits = rects(&line, 8..10);
        assert_eq!(selected.len(), 2, "{selected:?}");
        assert!(selected.iter().all(|r| r.size.width > px(0.) && !r.contains(&digits[0].center())));
        let room = shape("אב גד", None, None).width() + px(0.1);
        let text = "אב גד הו";
        let line = shape(text, Some(room), None);
        let starts: Vec<_> = line.wrap_boundaries().iter().map(|b| line.runs()[b.run_ix].glyphs[b.glyph_ix].index).collect();
        assert_eq!(starts, [10]);
        for (start, y) in [(0, 0.0), (10, 20.0)] {
            let first = rects(&line, start..start + 2)[0];
            let second = rects(&line, start + 2..start + 4)[0];
            assert!(first.left() > second.left() && first.top() == px(y), "{first:?}, {second:?}");
            assert!(first.right() <= room, "{first:?} exceeds {room:?}");
            let at = crate::point(first.right() - px(0.2), first.center().y);
            assert_eq!(line.closest_index_for_position(at, px(20.0)), Ok(start));
        }
        let cut = shape(text, Some(room), Some(1));
        let first = rects(&cut, 0..2)[0];
        let hit = |x| cut.index_for_position(crate::point(x, first.center().y), px(20.0));
        assert_eq!(hit(first.right() - px(0.2)), Ok(0));
        assert_eq!(hit(px(0.2)), Err(text.len()), "the ellipsis is on the left");
        assert!(rects(&cut, 10..text.len()).is_empty());
    }

    /// Olo: plain ASCII shaped by words places every glyph where shaping
    /// the line whole does (a non-ASCII letter at the end makes it go
    /// whole), in Noto Sans and Noto Sans Mono.
    #[test]
    fn words_shape_as_the_whole_line() {
        let ts = TextSystem::standalone();
        for family in ["Noto Sans", "Noto Sans Mono"] {
            let font = crate::font(family);
            let run = |len: usize| vec![TextRun { len, font: font.clone(), color: crate::black(), background_color: None, underline: None, strikethrough: None, size: None }];
            for row in ["Nov 02 03:11:11 kernel[42]: usb 3-1: new high-speed USB device", "AVATAR Wave To, office  ffi  T.  Yo'Ld \"\"(x)", "  leading and trailing  "] {
                let words = ts.layout_line_now(row, px(12.0), &run(row.len()));
                let whole_text = format!("{row}é");
                let whole = ts.layout_line_now(&whole_text, px(12.0), &run(whole_text.len()));
                let a: Vec<_> = words.runs.iter().flat_map(|r| r.glyphs.iter()).map(|g| (g.id, g.index, (g.position.x.0 * 100.0).round())).collect();
                let b: Vec<_> = whole.runs.iter().flat_map(|r| r.glyphs.iter()).filter(|g| g.index < row.len()).map(|g| (g.id, g.index, (g.position.x.0 * 100.0).round())).collect();
                assert_eq!(a, b, "{family}: {row}");
            }
        }
    }

    /// Olo: text cut to so many rows keeps to them, whatever was laid
    /// out before it. The line cache once handed a link preview's
    /// description, cut to four rows, the layout of the same text uncut,
    /// and Telegram crashed counting the rows left; text with line breaks
    /// also took a row a line past its limit.
    #[test]
    fn a_clamp_keeps_to_its_rows() {
        let font = crate::font("Noto Sans");
        let words = "a long paragraph of words that wraps onto many rows at this width";
        let text: SharedString = format!("{words}\n{words}\n{words}").into();
        let run = vec![TextRun { len: text.len(), font, color: crate::black(), background_color: None, underline: None, strikethrough: None, size: None }];
        for (first, second) in [(None, Some(4)), (Some(4), None)] {
            let ts = WindowTextSystem::new(TextSystem::standalone());
            let rows = |clamp| {
                let lines = ts.shape_text(text.clone(), px(12.0), &run, Some(px(120.0)), clamp).unwrap();
                let actual: usize = lines.iter().map(|l| l.wrap_boundaries().len() + 1).sum();
                if let Some(clamp) = clamp {
                    assert_eq!(actual, clamp);
                } else {
                    assert!(actual > 6, "the uncut text has {actual} rows");
                }
            };
            rows(first);
            rows(second);
        }
    }

    #[test]
    fn locale_figures_keep_their_units_on_the_last_row() {
        let ts = WindowTextSystem::new(TextSystem::standalone());
        let run = |len| TextRun { len, font: crate::font("Noto Sans"), color: crate::black(), background_color: None, underline: None, strikethrough: None, size: None };
        let shape = |s: &'static str| ts.shape_line(s.into(), px(12.0), &[run(s.len())], None);
        for (text, room, expected) in [("CPU 12 345,6 % busy", "CPU 12 345,6 %", "CPU…"), ("Used 120 MB today", "Used 120 MB", "Used…"), ("1234567890 today", "12345…", "12345…")] {
            let cut = ts.shape_text(text.into(), px(12.0), &[run(text.len())], Some(shape(room).width + px(0.1)), Some(1)).unwrap();
            let actual: Vec<_> = cut[0].runs().iter().flat_map(|r| r.glyphs.iter().map(|g| g.id)).collect();
            let drawn: Vec<_> = shape(expected).runs.iter().flat_map(|r| r.glyphs.iter().map(|g| g.id)).collect();
            assert_eq!(actual, drawn, "{text} should read {expected}");
        }
    }

    #[test]
    fn a_clamped_hard_break_draws_an_ellipsis_without_a_wrap_width() {
        let ts = WindowTextSystem::new(TextSystem::standalone());
        let run = |len| TextRun { len, font: crate::font("Noto Sans"), color: crate::black(), background_color: None, underline: None, strikethrough: None, size: None };
        let font_size = px(12.0);
        let expected = ts.shape_line("Map…".into(), font_size, &[run("Map…".len())], None);
        let full = ts.shape_text("Map".into(), font_size, &[run(3)], None, Some(1)).unwrap();
        let multiline = "Map  \nDirections";
        let cut = ts.shape_text(multiline.into(), font_size, &[run(multiline.len())], None, Some(1)).unwrap();
        assert_eq!(cut.len(), 1);
        let actual: Vec<_> = cut[0].runs().iter().flat_map(|r| r.glyphs.iter().map(|g| g.id)).collect();
        let drawn: Vec<_> = expected.runs.iter().flat_map(|r| r.glyphs.iter().map(|g| g.id)).collect();
        assert_eq!(actual, drawn, "the last allowed row ends in a drawn ellipsis");
        assert_eq!(cut[0].width(), expected.width);
        assert!(full[0].width() < cut[0].width(), "no ellipsis when there is no text after the row");
    }

    /// Olo: how long shaping takes, a screen of log rows in the UI face
    /// (`cargo test -p olo-interface --release --lib shaping_speed -- --ignored
    /// --nocapture`).
    #[test]
    #[ignore]
    fn shaping_speed() {
        let ts = TextSystem::standalone();
        let font = crate::font("Noto Sans");
        let rows: Vec<String> = (0..140)
            .map(|i| format!("Nov 02 03:{i:02}:11 kernel[{i}]: usb 3-1: new high-speed USB device number {i} using xhci_hcd; idVendor=05ac, idProduct=12a8, bcdDevice=12.01 (attempt {i})"))
            .collect();
        let glyphs: usize = rows.iter().map(|r| r.len()).sum();
        // (The first time loads the face.)
        let run = |r: &String| vec![TextRun { len: r.len(), font: font.clone(), color: crate::black(), background_color: None, underline: None, strikethrough: None, size: None }];
        let _ = ts.layout_line_now(&rows[0], px(12.0), &run(&rows[0]));
        let t = std::time::Instant::now();
        for r in &rows {
            let _ = ts.layout_line_now(r, px(12.0), &run(r));
        }
        let took = t.elapsed();
        println!("{} rows, {glyphs} characters: {:.2} ms, {:.0} ns a character", rows.len(), took.as_secs_f64() * 1000.0, took.as_nanos() as f64 / glyphs as f64);
        let one = rows.join(" ");
        let t = std::time::Instant::now();
        let _ = ts.layout_line_now(&one, px(12.0), &run(&one));
        let took = t.elapsed();
        println!("one line of them: {:.2} ms, {:.0} ns a character", took.as_secs_f64() * 1000.0, took.as_nanos() as f64 / one.len() as f64);
    }
}
