//! The disk map: a disk from start to end as a bar, each partition and
//! stretch of free space to scale when there is room, colored
//! by what is on it, as in Haiku's DriveSetup.

use olo_kit::{
    Bounds, FontWeight, Painter, Pixels, Point,
    files::format_size,
    point, px,
    style::{self, c},
    theme,
};
use olo_system::disks::{Disk, Segment, Volume};
use olo_theme::{Hue, Palette, mix};

use crate::{Item, volume_content, volume_title};

/// Reserve this much width for each segment when the map has room.
const MIN_W: f32 = 48.0;
/// Encryption shows as a band along the top of what is inside it.
const BAND: f32 = 6.0;

/// The look's hue for content of `kind` (by family: Linux, Windows and
/// everywhere, encrypted, swap, other, nothing).
fn hue(content: &str) -> Hue {
    match content {
        "ext2" | "ext3" | "ext4" | "btrfs" | "xfs" | "f2fs" | "nilfs2" => Hue::Blue,
        "vfat" | "exfat" | "ntfs" => Hue::Yellow,
        "crypto_LUKS" => Hue::Purple,
        "swap" => Hue::Red,
        "" => Hue::Gray,
        _ => Hue::Teal,
    }
}

/// A segment's fill: its hue, softened toward the document colour so
/// the document's text reads on it in either mode.
fn fill(p: &Palette, content: &str) -> [u8; 4] {
    mix(p.hue(hue(content)), p.document_background, 0.5)
}

/// The disk's segments, start to end: what each is and its size (a disk
/// without partitions or content is one empty stretch).
fn segments(disk: &Disk) -> Vec<(Item, u64)> {
    let mut out: Vec<(Item, u64)> = disk
        .segments()
        .into_iter()
        .map(|s| match s {
            Segment::Volume(i) => (Item::Volume(disk.volumes[i].path.clone()), disk.volumes[i].size),
            Segment::Free { offset, size } => (Item::Free { disk: disk.path.clone(), offset, size }, size),
        })
        .collect();
    if out.is_empty() {
        out.push((Item::Disk(disk.path.clone()), disk.size));
    }
    out
}

/// Each segment's place in the map at `rect`, on device pixels at
/// `scale` (as drawn, and as a click is found).
fn places(scale: f32, rect: Bounds<Pixels>, sizes: &[u64]) -> (Bounds<Pixels>, Vec<Bounds<Pixels>>) {
    // Use the same snapped bevel for drawing and hit testing.
    let snap = |v: Pixels| px((f32::from(v) * scale).round() / scale);
    let edge = px(2.0 * style::line_pixels(scale) / scale);
    let top_left = point(snap(rect.left()) + edge, snap(rect.top()) + edge);
    let bottom_right = point((snap(rect.right()) - edge).max(top_left.x), (snap(rect.bottom()) - edge).max(top_left.y));
    let inner = Bounds::from_corners(top_left, bottom_right);

    // Reserve 48 points per segment when possible. On a crowded disk
    // divide the available width evenly. Round cumulative boundaries,
    // so the last partitions keep their share even at fractional scales.
    let width = f32::from(inner.size.width);
    let n = sizes.len() as f32;
    let minimum = MIN_W.min(width / n);
    let spare = (width - minimum * n).max(0.0);
    let total: f64 = sizes.iter().map(|&size| size as f64).sum();
    let mut used = 0.0;
    let mut x = inner.left();
    let places = sizes
        .iter()
        .enumerate()
        .map(|(i, &size)| {
            used += size as f64;
            let count = (i + 1) as f32;
            let share = if total == 0.0 { count / n } else { (used / total) as f32 };
            let end = inner.left() + px(minimum * count + spare * share);
            let right = if i + 1 == sizes.len() { inner.right() } else { snap(end).max(x).min(inner.right()) };
            let r = Bounds::from_corners(point(x, inner.top()), point(right, inner.bottom()));
            x = right;
            r
        })
        .collect();
    (inner, places)
}

/// What of `disk` is at `at` in its map drawn in `rect`.
pub fn item_at(scale: f32, rect: Bounds<Pixels>, disk: &Disk, at: Point<Pixels>) -> Option<Item> {
    let segments = segments(disk);
    let sizes: Vec<u64> = segments.iter().map(|s| s.1).collect();
    let (_, places) = places(scale, rect, &sizes);
    let i = places.iter().position(|r| r.contains(&at) && at.x < r.right())?;
    segments.into_iter().nth(i).map(|s| s.0)
}

/// Paints the map of `disk` in `rect` (`selected` washed).
pub fn paint(g: &mut Painter, rect: Bounds<Pixels>, disk: &Disk, selected: Option<&Item>) {
    let p = theme::palette();
    let p = &*p;
    let segments = segments(disk);
    let sizes: Vec<u64> = segments.iter().map(|s| s.1).collect();
    let (inner, places) = places(g.scale_factor(), rect, &sizes);
    style::fill_rect(g, inner, c(p.document_background));
    let line = c(mix(p.document_text, p.document_background, 0.55));
    let n = segments.len();
    for (i, ((item, size), r)) in segments.iter().zip(places.iter().copied()).enumerate() {
        if r.size.width <= px(0.0) {
            continue;
        }
        let volume = match item {
            Item::Volume(path) => disk.volumes.iter().find(|v| &v.path == path),
            _ => None,
        };
        let (title, detail) = match volume {
            Some(v) => paint_volume(g, p, r, v),
            None => {
                paint_free(g, p, r);
                (olo_kit::words::tr(if matches!(item, Item::Disk(_)) { "Empty" } else { "Free" }).to_owned(), format_size(*size))
            }
        };
        if i + 1 < n && r.size.width > style::hairline(g) {
            style::vline_left_of(g, r.right(), r.top(), r.bottom(), line);
        }
        if selected == Some(item) || selected.is_some_and(|s| matches!((s, volume), (Item::Volume(p), Some(v)) if v.cleartext.as_ref().is_some_and(|c| &c.path == p))) {
            style::selection_wash(g, r, p);
        }
        // Where a segment after the first starts follows the sizes, not
        // the window's grid.
        if i > 0 {
            olo_kit::review::own_grid(g, r);
        }
        // Words when they fit.
        if f32::from(r.size.width) >= 44.0 {
            let color = c(p.document_text);
            let mid = r.center().y;
            // Inset as the list's cells are, so the first lines up with
            // its names.
            let inset = px(olo_kit::metrics::CELL_INSET);
            let w = r.size.width - inset * 2.0;
            style::label_fit(g, r.left() + inset, mid - px(7.0), style::Align::Left, title, style::PLAIN_SIZE - 1.0, style::ui_font(FontWeight::BOLD), color, w);
            style::label_fit(g, r.left() + inset, mid + px(7.0), style::Align::Left, detail, style::DETAIL_SIZE, style::ui_font(FontWeight::NORMAL), color, w);
        }
    }
    style::sunken(g, rect, p, false);
}

/// A volume: its colour (an encrypted one unlocked shows what is inside,
/// under a band); its title and detail.
fn paint_volume(g: &mut Painter, p: &Palette, r: Bounds<Pixels>, v: &Volume) -> (String, String) {
    let shown = v.cleartext.as_deref().unwrap_or(v);
    let content = if shown.content.is_empty() && !shown.usage.is_empty() { "?" } else { shown.content.as_str() };
    style::fill_rect(g, r, c(fill(p, content)));
    if v.cleartext.is_some() {
        style::fill_rect(g, Bounds::from_corners(r.origin, point(r.right(), r.top() + px(BAND))), c(fill(p, "crypto_LUKS")));
    }
    // A thin lighter edge along the top, as raised.
    style::hline(g, r.left(), r.right(), r.top(), c(p.gloss));
    (volume_title(v), format!("{} {}", format_size(v.size), volume_content(shown)))
}

/// Free space: hatched (one layer for all its lines).
fn paint_free(g: &mut Painter, p: &Palette, r: Bounds<Pixels>) {
    let hatch = c(mix(p.document_text, p.document_background, 0.82));
    let w = style::hairline(g).max(px(1.0));
    g.with_content_mask(Some(olo_kit::ContentMask { bounds: r }), |g| {
        g.paint_layer(r, |g| {
            let h = r.size.height;
            let mut x = r.left() - h;
            while x < r.right() {
                g.paint_segment(point(x, r.bottom()), point(x + h, r.top()), w, false, hatch);
                x += px(7.0);
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MIB;

    #[test]
    fn a_click_can_reach_each_partition_in_a_vertical_third() {
        let rect = Bounds::new(point(px(21.0), px(53.0)), olo_kit::size(px(375.0), px(52.0)));
        for count in [3, 9, 127] {
            let mut disk = Disk { table: Some("gpt".into()), ..Default::default() };
            let mut offset = MIB;
            for i in 0..count {
                let size = if i % 2 == 0 { 512 } else { 10 * MIB };
                disk.volumes.push(Volume { path: format!("p{i}"), offset, size, ..Default::default() });
                offset += size;
            }
            disk.size = offset + MIB;
            for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
                let click = |x| item_at(scale, rect, &disk, point(px(x), rect.center().y));
                let first = (f32::from(rect.left()) * scale).round() as i32;
                let last = (f32::from(rect.right()) * scale).round() as i32;
                let mut reached: Vec<_> = (first..last).filter_map(|x| click((x as f32 + 0.5) / scale)).collect();
                reached.dedup();
                let expected: Vec<_> = disk.volumes.iter().map(|v| Item::Volume(v.path.clone())).collect();
                assert_eq!(reached, expected, "{count} partitions at {scale}×");
                assert_eq!(click(f32::from(rect.right()) + 1.0), None);
                if count == 3 {
                    // Even a one-sector partition gets a full click target.
                    assert_eq!(click(f32::from(rect.left()) + MIN_W), Some(expected[0].clone()));
                    assert_eq!(click(f32::from(rect.right()) - MIN_W), Some(expected[2].clone()));
                    assert_eq!(click(f32::from(rect.center().x)), Some(expected[1].clone()));
                }
            }
        }
    }
}
