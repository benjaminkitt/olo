use std::{
    io::{Cursor, Read as _},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use image::{ImageDecoder as _, RgbaImage};
use olo_kit::{RenderImage, pictures, tr};

use crate::engine::{Job, open};

const BYTES: u64 = 64 << 20;
const PIXELS: u64 = BYTES / 4;

pub(crate) struct Images {
    pub originals: [Arc<RgbaImage>; 2],
    pub regions: Vec<[u32; 4]>,
    pub threshold: u8,
    pub extent: (u32, u32),
    pub changed: usize,
    pub mask: Vec<u8>,
}

fn decode(path: &Path, job: &mut Job<'_>) -> Result<RgbaImage, String> {
    job.progress(|| tr!("Opening “{}”…", path.display()))?;
    let file = open(path)?;
    let mut data = Vec::new();
    file.take(BYTES + 1).read_to_end(&mut data).map_err(|e| e.to_string())?;
    let large = || tr!("“{}” is too large. Choose an image under 64 MiB and 16 megapixels.", path.display());
    if data.len() as u64 > BYTES {
        return Err(large());
    }
    job.check()?;
    let mut reader = image::ImageReader::new(Cursor::new(data)).with_guessed_format().map_err(|e| e.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(BYTES);
    reader.limits(limits);
    let error = |e: image::ImageError| tr!("Couldn’t read “{}” as an image. {}", path.display(), e);
    let mut decoder = reader.into_decoder().map_err(error)?;
    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > PIXELS || decoder.total_bytes() > BYTES {
        return Err(large());
    }
    let orientation = decoder.orientation().ok();
    let mut picture = image::DynamicImage::from_decoder(decoder).map_err(error)?;
    if let Some(orientation) = orientation {
        picture.apply_orientation(orientation);
    }
    job.check()?;
    Ok(picture.into_rgba8())
}

use crate::{Event, Report, Update, Workspace};
use olo_kit::{ClipboardItem, Cx, clipboard};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Default, PartialEq, Eq)]
pub(crate) enum Display {
    #[default]
    Pair,
    Reveal,
    Overlay,
    Blink,
    Difference,
}

impl Display {
    pub fn name(self) -> &'static str {
        match self {
            Self::Pair => "images",
            Self::Reveal => "reveal",
            Self::Overlay => "overlay",
            Self::Blink => "blink",
            Self::Difference => "difference",
        }
    }
    pub fn parse(s: &str) -> Self {
        match s {
            "reveal" => Self::Reveal,
            "overlay" => Self::Overlay,
            "blink" => Self::Blink,
            "difference" => Self::Difference,
            _ => Self::Pair,
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Options {
    pub kind: Display,
    pub threshold: u8,
    pub zoom: u32,
    pub center: Option<(u32, u32)>,
    pub amount: u8,
    #[serde(skip)]
    pub probe: Option<(u32, u32)>,
    #[serde(skip)]
    pub region: Option<usize>,
    #[serde(skip)]
    pub right: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self { kind: Display::Pair, threshold: 0, zoom: 100, center: None, amount: 50, probe: None, region: None, right: false }
    }
}

impl Options {
    pub fn validate(&mut self) {
        self.zoom = self.zoom.clamp(100, 3200);
        self.amount = self.amount.min(100);
    }
    pub fn reset(&mut self) {
        self.probe = None;
        self.region = None;
        self.right = false;
    }
}

pub(crate) fn compare(paths: &[PathBuf; 2], job: &mut Job<'_>) -> Result<Images, String> {
    let originals = [Arc::new(decode(&paths[0], job)?), Arc::new(decode(&paths[1], job)?)];
    let stop = job.stop;
    analyze(originals, 0, stop, |y, h| job.progress(|| tr!("Comparing pixels · {}%", 100 * y / h)))
}

// Group neighboring tiles. A checkerboard still has a bounded queue.
// Each region records the exact bounds of changed pixels inside it.
fn analyze(originals: [Arc<RgbaImage>; 2], threshold: u8, stop: &AtomicBool, mut progress: impl FnMut(u32, u32) -> Result<(), String>) -> Result<Images, String> {
    let w = originals[0].width().max(originals[1].width());
    let h = originals[0].height().max(originals[1].height());
    if u64::from(w) * u64::from(h) > PIXELS {
        return Err(tr!("The two images need more than 16 megapixels when aligned.").into());
    }
    let mut mask = Vec::with_capacity((w * h) as usize);
    let mut changed = 0;
    const TILE: u32 = 12;
    let (nx, ny) = (w.div_ceil(TILE), h.div_ceil(TILE));
    let mut tiles = vec![None; (nx * ny) as usize];
    let union = |a: [u32; 4], b: [u32; 4]| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])];
    for y in 0..h {
        crate::files::check(stop)?;
        progress(y, h)?;
        for x in 0..w {
            let a = originals[0].get_pixel_checked(x, y);
            let b = originals[1].get_pixel_checked(x, y);
            let different = match (a, b) {
                (None, None) => false,
                (Some(a), Some(b)) => a.0.iter().zip(b.0).any(|(&x, y)| x.abs_diff(y) > threshold),
                _ => true,
            };
            if different {
                changed += 1;
                let tile = &mut tiles[((y / TILE) * nx + x / TILE) as usize];
                let pixel = [x, y, x, y];
                *tile = Some(tile.map_or(pixel, |old| union(old, pixel)));
                mask.push(2);
            } else {
                mask.push(u8::from(a.is_some()));
            }
        }
    }
    let mut regions = Vec::new();
    let mut queue = Vec::new();
    for index in 0..nx * ny {
        let Some(mut bounds) = tiles[index as usize].take() else {
            continue;
        };
        queue.push(index);
        while let Some(at) = queue.pop() {
            crate::files::check(stop)?;
            let (x, y) = (at % nx, at / nx);
            for row in y.saturating_sub(1)..=(y + 1).min(ny - 1) {
                for col in x.saturating_sub(1)..=(x + 1).min(nx - 1) {
                    let next = row * nx + col;
                    if let Some(p) = tiles[next as usize].take() {
                        bounds = union(bounds, p);
                        queue.push(next);
                    }
                }
            }
        }
        regions.push(bounds);
    }
    Ok(Images { originals, extent: (w, h), changed, mask, regions, threshold })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Request {
    pub room: (u32, u32),
    pub difference: bool,
    pub zoom: u32,
    pub center: Option<(u32, u32)>,
    pub threshold: u8,
}

impl Default for Request {
    fn default() -> Self {
        Self { room: (1, 1), difference: false, zoom: 100, center: None, threshold: 0 }
    }
}

pub(crate) struct Preview {
    pub request: Request,
    pub frames: Vec<Arc<RenderImage>>,
}

pub(crate) struct Fitted {
    pub extent: (u32, u32),
    pub origin: (u32, u32),
    pub crop: (u32, u32),
    pub sizes: [(u32, u32); 2],
}

impl Images {
    pub fn fitted(&self, request: Request) -> Fitted {
        let (w, h) = self.extent;
        let (cx, cy) = request.center.unwrap_or((w / 2, h / 2));
        let (cw, ch) = ((w * 100).div_ceil(request.zoom).min(w), (h * 100).div_ceil(request.zoom).min(h));
        let (x, y) = (cx.saturating_sub(cw / 2).min(w - cw), cy.saturating_sub(ch / 2).min(h - ch));
        let (rw, rh) = request.room;
        let scale = (rw as f64 / cw as f64).min(rh as f64 / ch as f64).min(64.).min(16384. / cw.max(ch) as f64).min((PIXELS as f64 / (cw * ch) as f64).sqrt());
        let target = |n: u32| if n == 0 { 0 } else { (n as f64 * scale).round().max(1.) as u32 };
        let extent = (target(cw), target(ch));
        let sizes = if request.difference { [extent; 2] } else { self.originals.each_ref().map(|src| (target(src.width().saturating_sub(x).min(cw)), target(src.height().saturating_sub(y).min(ch)))) };
        Fitted { extent, sizes, origin: (x, y), crop: (cw, ch) }
    }

    pub fn preview(&self, request: Request, stop: &AtomicBool) -> Option<Preview> {
        let fit = self.fitted(request);
        let mut frames = Vec::new();
        if request.difference {
            frames.push(self.difference(&fit, stop)?);
        } else {
            let (x, y) = fit.origin;
            for (src, size) in self.originals.iter().zip(fit.sizes) {
                if stop.load(Ordering::Relaxed) {
                    return None;
                }
                let (w, h) = (src.width().saturating_sub(x).min(fit.crop.0), src.height().saturating_sub(y).min(fit.crop.1));
                if w == 0 || h == 0 {
                    frames.push(pictures::from_bgra(1, 1, vec![0; 4])?);
                    continue;
                }
                let mut crop = image::imageops::crop_imm(src.as_ref(), x, y, w, h).to_image();
                pictures::premultiply(crop.as_mut());
                frames.push(pictures::resampled(crop.as_raw(), (w, h), size)?);
            }
        }
        Some(Preview { request, frames })
    }

    fn difference(&self, fit: &Fitted, stop: &AtomicBool) -> Option<Arc<RenderImage>> {
        let (tw, th) = fit.extent;
        let (w, h) = fit.crop;
        let (ox, oy) = fit.origin;
        let mut image = vec![0; (tw * th) as usize];
        // Preserve even a single changed pixel when zooming out.
        for y in 0..h.max(th) {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            let source = (oy + y * h / h.max(th)) * self.extent.0 + ox;
            let dest = y * th / h.max(th) * tw;
            for x in 0..w.max(tw) {
                let at = (source + x * w / w.max(tw)) as usize;
                let dst = (dest + x * tw / w.max(tw)) as usize;
                image[dst] = image[dst].max(self.mask[at]);
            }
        }
        let pixels = image
            .into_iter()
            .flat_map(|level| match level {
                0 => [0; 4],
                1 => [0, 0, 0, 255],
                _ => [255; 4],
            })
            .collect();
        pictures::from_bgra(tw, th, pixels)
    }
}

impl Workspace {
    pub(super) fn request(&self, scale: f32) -> Option<Request> {
        let width = (f32::from(self.canvas.width) * scale).round() as u32;
        let height = (f32::from(self.canvas.height) * scale).round() as u32;
        (width != 0 && height != 0).then_some(Request {
            room: (width, height),
            difference: self.image.kind == Display::Difference,
            zoom: self.image.zoom,
            center: self.image.center,
            threshold: self.image.threshold,
        })
    }

    pub(super) fn fit(&mut self, cx: &mut Cx<Self>) {
        let Some(Report::Images(images)) = &self.report else { return };
        let Some(request) = self.request(cx.scale_factor()) else { return };
        if self.sizing {
            return;
        }
        let task = self.task;
        if images.threshold != self.image.threshold {
            self.sizing = true;
            let originals = images.originals.clone();
            let stop = self.stop.clone();
            let threshold = self.image.threshold;
            cx.work(
                move || analyze(originals, threshold, &stop, |_, _| Ok(())),
                move |images| {
                    Update(
                        task,
                        Event::Apply(Box::new(move |v, _| {
                            v.sizing = false;
                            if let Ok(images) = images
                                && v.image.threshold == images.threshold
                            {
                                v.report = Some(Report::Images(Arc::new(images)));
                            }
                        })),
                    )
                },
            );
            return;
        }
        if self.preview.as_ref().is_some_and(|p| p.request == request) {
            return;
        }
        self.sizing = true;
        let (images, stop) = (images.clone(), self.stop.clone());
        cx.work(move || images.preview(request, &stop), move |preview| Update(task, Event::Preview(preview)));
    }

    pub(super) fn blink(&mut self, cx: &mut Cx<Self>) {
        if let Some(timer) = self.blink_timer.take() {
            cx.cancel(timer);
        }
        if self.image.kind == Display::Blink && self.visible && matches!(self.report, Some(Report::Images(_))) {
            self.blink_timer = Some(cx.after_do(std::time::Duration::from_millis(620), |v, cx| {
                v.blink_timer = None;
                v.image.right = !v.image.right;
                v.blink(cx);
                cx.invalidate();
            }));
        }
    }

    pub(super) fn zoom(&mut self, command: &str, cx: &mut Cx<Self>) {
        self.image.zoom = match command {
            "zoom-in" => (self.image.zoom * 2).min(3200),
            "zoom-out" => (self.image.zoom / 2).max(100),
            _ => 100,
        };
        if self.image.zoom == 100 {
            self.image.center = None;
        } else if let Some(pixel) = self.image.probe {
            self.image.center = Some(pixel);
        }
        self.fit(cx);
        cx.invalidate();
    }

    pub(super) fn region(&mut self, next: bool, cx: &mut Cx<Self>) {
        let Some(Report::Images(images)) = &self.report else { return };
        let count = images.regions.len();
        if count == 0 {
            return;
        }
        let n = if next { self.image.region.map_or(0, |i| (i + 1) % count) } else { self.image.region.map_or(count - 1, |i| (i + count - 1) % count) };
        let [l, t, r, b] = images.regions[n];
        self.image.region = Some(n);
        self.image.center = Some(((l + r) / 2, (t + b) / 2));
        self.image.probe = self.image.center;
        let (w, h) = images.extent;
        self.image.zoom = (w * 80 / (r - l + 1)).min(h * 80 / (b - t + 1)).clamp(100, 3200);
        self.fit(cx);
        self.notice = Some(tr!("Region {} of {} · ({}, {}) to ({}, {})", n + 1, count, l, t, r, b));
        cx.invalidate();
    }

    pub(super) fn threshold(&mut self, threshold: u8, cx: &mut Cx<Self>) {
        self.image.threshold = threshold;
        self.image.region = None;
        self.fit(cx);
        cx.invalidate();
    }

    pub(super) fn copy_image(&mut self, side: usize, cx: &mut Cx<Self>) {
        let Some(Report::Images(images)) = &self.report else { return };
        let image = images.originals[side].clone();
        self.background(
            tr!("Copying image…"),
            move |stop, _| {
                let mut out = Cursor::new(Vec::new());
                image.write_to(&mut out, image::ImageFormat::Png).map_err(|e| e.to_string())?;
                crate::files::check(stop)?;
                Ok(out.into_inner())
            },
            |_, png, _| clipboard::write(ClipboardItem::new_data("image/png", png)),
            cx,
        );
    }
}
