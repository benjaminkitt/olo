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
    pub originals: [RgbaImage; 2],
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

pub(crate) fn compare(paths: &[PathBuf; 2], job: &mut Job<'_>) -> Result<Images, String> {
    let mut originals = [decode(&paths[0], job)?, decode(&paths[1], job)?];
    let w = originals[0].width().max(originals[1].width());
    let h = originals[0].height().max(originals[1].height());
    if u64::from(w) * u64::from(h) > PIXELS {
        return Err(tr!("The two images need more than 16 megapixels when aligned.").into());
    }
    let mut mask = Vec::with_capacity((w * h) as usize);
    let mut changed = 0;
    for y in 0..h {
        job.progress(|| tr!("Comparing pixels · {}%", 100 * y / h))?;
        for x in 0..w {
            let a = originals[0].get_pixel_checked(x, y);
            let b = originals[1].get_pixel_checked(x, y);
            // Neither image covers the corner where a wide, short image
            // meets a narrow, tall one. It contributes no changed pixels.
            let level = if a != b {
                changed += 1;
                2
            } else if a.is_some() {
                1
            } else {
                0
            };
            mask.push(level);
        }
    }
    for image in &mut originals {
        pictures::premultiply(image.as_mut());
    }
    Ok(Images { originals, extent: (w, h), changed, mask })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Request {
    pub room: (u32, u32),
    pub difference: bool,
}

pub(crate) struct Preview {
    pub request: Request,
    pub frames: Vec<Arc<RenderImage>>,
}

pub(crate) struct Fitted {
    pub extent: (u32, u32),
    pub sizes: [(u32, u32); 2],
}

impl Images {
    /// Both originals share the same scale and top-left corner.
    pub fn fitted(&self, request: Request) -> Fitted {
        let (w, h) = self.extent;
        let (rw, rh) = request.room;
        let zoom = (rw as f64 / w as f64).min(rh as f64 / h as f64).min(8.).min(16384. / w.max(h) as f64).min((PIXELS as f64 / (w * h) as f64).sqrt());
        let target = |n| (n as f64 * zoom).round().max(1.) as u32;
        let extent = (target(w), target(h));
        let sizes = if request.difference { [extent; 2] } else { self.originals.each_ref().map(|src| (target(src.width()), target(src.height()))) };
        Fitted { extent, sizes }
    }

    pub fn preview(&self, request: Request, stop: &AtomicBool) -> Option<Preview> {
        let Fitted { extent, sizes } = self.fitted(request);
        let mut frames = Vec::new();
        if request.difference {
            frames.push(self.difference(extent, stop)?);
        } else {
            for (src, size) in self.originals.iter().zip(sizes) {
                if stop.load(Ordering::Relaxed) {
                    return None;
                }
                frames.push(pictures::resampled(src.as_raw(), src.dimensions(), size)?);
            }
        }
        Some(Preview { request, frames })
    }

    fn difference(&self, (tw, th): (u32, u32), stop: &AtomicBool) -> Option<Arc<RenderImage>> {
        let (w, h) = self.extent;
        let mut image = vec![0; (tw * th) as usize];
        // A changed pixel must stay visible even in a small overview.
        // Take the maximum in each destination cell instead of averaging.
        for y in 0..h.max(th) {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            let source = y * h / h.max(th) * w;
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
