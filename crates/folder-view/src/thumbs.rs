//! Pictures made small, as the views show them: what a file is made small
//! as ([`Of`]), the picture ([`Thumb`]) and its sizes. Made by the app
//! that holds the views ([`crate::Holder::thumb`]: Tracker's maker and
//! cache, for files on this computer); nothing is made of a remote one.

use std::{os::unix::fs::MetadataExt as _, sync::Arc};

use olo_kit::RenderImage;

/// The listing worker already has the target's metadata. Include its
/// identity and change time even when the editor preserved the file date.
pub fn version(meta: &std::fs::Metadata) -> u64 {
    olo_kit::style::key((meta.dev(), meta.ino(), meta.size(), meta.mtime(), meta.mtime_nsec(), meta.ctime(), meta.ctime_nsec()))
}

/// What a file is, to make it small.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Of {
    Picture,
    /// A frame of it (the first it can show).
    Video,
    Project(olo_kit_base::files::Kind),
}

/// A picture made small, and its size in device pixels.
#[derive(Clone)]
pub struct Thumb {
    pub image: Arc<RenderImage>,
    pub size: (u32, u32),
    /// Device pixels a pixel of it takes, drawn (nearest: a tiny picture
    /// kept as it is, `TINY`); 1 for the rest.
    pub whole: u32,
    /// Document facts decoded with the thumbnail for the last column.
    pub summary: Option<Arc<str>>,
}

/// A picture this many pixels a side or fewer is tiny: kept as it is and
/// drawn whole times its size, each pixel a square of device pixels (as
/// near 32 points as that goes: 16 × 16 is 2, 3 and 4 device pixels a
/// pixel at 1, 1.5 and 2×), sharp; made smooth, it was blurred, then blown
/// up (Opus's look and a review, 2026-11-28).
pub const TINY: u32 = 32;

/// The longest side of a thumbnail, in points (the icon box is 48).
pub const THUMB: f32 = 40.0;

/// How many device pixels a pixel of a tiny picture `w` by `h` takes at
/// `scale` (`TINY`): 1 for one that isn't tiny.
pub fn whole_times((w, h): (u32, u32), scale: f32) -> u32 {
    let longest = w.max(h).max(1);
    if longest > TINY {
        return 1;
    }
    let points = (TINY / longest).max(1) as f32;
    // (Never past `THUMB`: 32 × 32 at 1.5× was two device pixels a
    // pixel, 42.7 points.)
    let most = (THUMB * scale / longest as f32).floor();
    (points * scale).round().min(most).max(1.0) as u32
}

/// The least a small picture's narrower side may be, in points, for it
/// to stand for its file: under it, its kind's icon does. A 1200 × 40
/// strip made 48 points wide is a sliver 1.6 points tall, next to nothing
/// on a dark ground (QA, 2026-11-28).
pub const LEAST_SIDE: f32 = 4.0;

/// Whether a small picture `size` device pixels across, drawn `whole`
/// device pixels a pixel, is big enough to show at `scale`
/// (`LEAST_SIDE`): judged as drawn (a tiny square one was taken for a
/// sliver before it was made bigger).
pub fn shows((w, h): (u32, u32), whole: u32, scale: f32) -> bool {
    (w.min(h) * whole.max(1)) as f32 / scale.max(0.1) >= LEAST_SIDE
}

/// The size in device pixels a picture `w` by `h` is drawn at in a box
/// `px` device pixels a side at `scale`: fitted to the box, its shape
/// kept; one smaller than the box in points is drawn a point a pixel
/// (the same size on every display, not half of it at 2×).
pub fn drawn((w, h): (u32, u32), px: u32, scale: f32) -> (u32, u32) {
    let scale = scale.max(0.1);
    let fit = (px as f32 / scale / w.max(h).max(1) as f32).min(1.0);
    let side = |v: u32| ((v as f32 * fit * scale).round() as u32).clamp(1, px.max(1));
    (side(w), side(h))
}

/// The listed file made small for a box `px` device pixels a side at
/// `scale` ([`drawn`]): None while it's made (the windows are drawn again
/// then), if it can't be, or if the app makes none.
pub fn of(entry: &crate::Entry, of: Of, px: u32, scale: f32) -> Option<Thumb> {
    crate::holder().thumb(entry, of, px, scale)
}

/// The listed picture, `px` device pixels at most on a side (the column
/// view's preview): its own pixels, never made bigger.
pub fn get(entry: &crate::Entry, px: u32) -> Option<Arc<RenderImage>> {
    of(entry, Of::Picture, px, 1.0).map(|t| t.image)
}

/// How many pictures have been made: part of the key of a drawing of one
/// (it's drawn again once its picture is ready).
pub fn made() -> u64 {
    crate::holder().thumbs_made()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture whose small picture would be too thin to make out shows
    /// as its kind's icon; others as themselves, at every scale.
    #[test]
    fn thin_pictures_show_as_their_kind() {
        for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            let px = (48.0 * scale).round() as u32;
            // A 1200 × 40 strip: 48 × 1.6 points.
            assert!(!shows(drawn((1200, 40), px, scale), 1, scale), "at {scale}×");
            // 16 × 16: tiny, drawn about 32 points.
            assert!(shows((16, 16), whole_times((16, 16), scale), scale), "at {scale}×");
            // 3 × 3: tiny, not a sliver as drawn.
            assert!(shows((3, 3), whole_times((3, 3), scale), scale), "at {scale}×");
            // A photo, and 1000 × 100 (48 × 4.8 points).
            assert!(shows(drawn((4032, 3024), px, scale), 1, scale), "at {scale}×");
            assert!(shows(drawn((1000, 100), px, scale), 1, scale), "at {scale}×");
        }
    }
}
