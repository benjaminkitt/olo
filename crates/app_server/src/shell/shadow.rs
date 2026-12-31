//! A menu's shadow: any popup a program opens whose surface is all of it
//! (no margin of its own round what it shows: a kit menu, a tip, a
//! field's suggestions; not a toolkit's popup that draws its own shadow
//! in a margin) throws a soft one, a little down and right of it, as a
//! raised surface does over what's under it. Drawn under the popup from
//! eight pieces made for it once for a scale and a look (kept with its
//! surface: a texture's id is its element's, so a menu and its submenu
//! open together have pieces of their own each) and drawn one to one
//! (`render::exact`): a square at each corner, painted, and down the
//! sides and along the top and bottom a one-pixel strip of the falloff
//! stretched along the edge; nothing under the middle, which the popup
//! covers. A rectangle blurred is its blur across times its blur down,
//! so a corner is the two falloffs multiplied and an edge the one: the
//! pieces are the same for a popup of any size (each way at least two
//! of [`reach`]'s: a smaller one throws none).

use std::cell::RefCell;

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            ImportMem, Renderer,
            element::{
                Kind,
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
            },
        },
    },
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Buffer, Logical, Physical, Rectangle, Size, Transform},
};

use crate::render::Exact;

/// How far down and right of the popup it falls (points).
const DROP: f64 = 2.0;

/// How far past a popup's edge its shadow reaches at most, in points
/// (its drop and its falloff): what culling counts as drawn there.
pub const REACH: i32 = (DROP + BLUR) as i32;
/// How soft it is: from wholly dark to nothing over twice this, centred
/// on its edge (points).
const BLUR: f64 = 6.0;
/// How dark it is at its darkest, in a light look and a dark one (a
/// dark desktop needs more for it to show).
const PEAK_LIGHT: f32 = 0.25;
const PEAK_DARK: f32 = 0.5;

/// What the pieces were made for: the drop and the blur in device
/// pixels, and the peak's bits.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Key {
    drop: i32,
    blur: i32,
    peak: u32,
}

impl Key {
    /// How far round the popup the pieces reach, and how far into it the
    /// corners do (device pixels): its drop and its blur.
    fn reach(self) -> i32 {
        self.drop + self.blur
    }
}

struct Pieces {
    key: Key,
    /// Top left, top right, bottom left, bottom right: each `2 × reach`
    /// square, its middle on the popup's corner.
    corners: [MemoryRenderBuffer; 4],
    /// Left and right: `reach` wide, a pixel tall; top and bottom: a
    /// pixel wide, `reach` tall.
    left: MemoryRenderBuffer,
    right: MemoryRenderBuffer,
    top: MemoryRenderBuffer,
    bottom: MemoryRenderBuffer,
}

/// A popup's pieces, kept with its surface: a few, one for each scale
/// (and look) it's drawn at, so a menu over two displays of different
/// scales keeps both, rather than making each again as each display draws
/// it, its elements new each time (Astra's review, 2026-11-28).
#[derive(Default)]
struct Own(RefCell<Vec<Pieces>>);

/// The most scales (and looks) a popup's pieces are kept for at once.
const KEPT: usize = 3;

/// The falloff across the shadow's edge, `t` device pixels out from it
/// (less than 0: inside): wholly dark a blur in, half at the edge,
/// nothing a blur out.
fn falloff(t: f32, blur: f32) -> f32 {
    let u = ((t + blur) / (2.0 * blur)).clamp(0.0, 1.0);
    1.0 - u * u * (3.0 - 2.0 * u)
}

/// Premultiplied black (`Abgr8888`), `w` × `h`, each pixel's darkness
/// from `at(x, y)` (its centre, from the piece's top left).
fn paint(w: i32, h: i32, peak: f32, at: impl Fn(f32, f32) -> f32) -> MemoryRenderBuffer {
    let mut data = Vec::with_capacity((w * h * 4).max(0) as usize);
    for y in 0..h {
        for x in 0..w {
            let a = (peak * at(x as f32 + 0.5, y as f32 + 0.5)).clamp(0.0, 1.0);
            data.extend_from_slice(&[0, 0, 0, (255.0 * a).round() as u8]);
        }
    }
    let size: Size<i32, Buffer> = (w.max(1), h.max(1)).into();
    MemoryRenderBuffer::from_slice(&data, Fourcc::Abgr8888, size, 1, Transform::Normal, None)
}

impl Pieces {
    fn make(key: Key) -> Pieces {
        let (d, b, m) = (key.drop as f32, key.blur as f32, key.reach() as f32);
        let peak = f32::from_bits(key.peak);
        let f = |t: f32| falloff(t, b);
        // Out from the shadow's edges, the popup's corner at (m, m) in a
        // corner's square: its left and top edges `d` in from the popup's,
        // its right and bottom `d` out.
        let (from_left, from_top) = (|x: f32| f(m + d - x), |y: f32| f(m + d - y));
        let (from_right, from_bottom) = (|x: f32| f(x - m - d), |y: f32| f(y - m - d));
        let side = 2 * key.reach();
        Pieces {
            corners: [
                paint(side, side, peak, |x, y| from_left(x) * from_top(y)),
                paint(side, side, peak, |x, y| from_right(x) * from_top(y)),
                paint(side, side, peak, |x, y| from_left(x) * from_bottom(y)),
                paint(side, side, peak, |x, y| from_right(x) * from_bottom(y)),
            ],
            // (The sides from the popup's edge outwards, `reach` of them.)
            left: paint(key.reach(), 1, peak, |x, _| from_left(x)),
            right: paint(key.reach(), 1, peak, |x, _| from_right(x + m)),
            top: paint(1, key.reach(), peak, |_, y| from_top(y)),
            bottom: paint(1, key.reach(), peak, |_, y| from_bottom(y + m)),
            key,
        }
    }
}

/// How far round a popup its shadow reaches, in device pixels at `scale`.
pub fn reach(scale: f64) -> i32 {
    key(scale, 0.0).reach()
}

fn key(scale: f64, peak: f32) -> Key {
    Key { drop: (DROP * scale).round() as i32, blur: (BLUR * scale).round() as i32, peak: peak.to_bits() }
}

/// Return the box that needs a compositor shadow. GTK can leave its
/// margin out of the geometry. Firefox can report the whole buffer but
/// leave a border outside the input region.
pub fn casts(surface: &WlSurface) -> Option<Rectangle<i32, Logical>> {
    use smithay::{
        backend::renderer::utils::with_renderer_surface_state,
        wayland::{
            compositor::{SurfaceAttributes, with_states},
            shell::xdg::SurfaceCachedState,
        },
    };

    let whole = smithay::desktop::utils::bbox_from_surface_tree(surface, (0, 0));
    if whole.is_empty() {
        return None;
    }
    let reaches_edge = with_states(surface, |st| {
        if st.cached_state.get::<SurfaceCachedState>().current().geometry.is_some_and(|g| g != whole) {
            return None;
        }
        let mut attrs = st.cached_state.get::<SurfaceAttributes>();
        Some(attrs.current().input_region.as_ref().is_none_or(|region| input_at_edge(region, whole)))
    })?;
    if reaches_edge {
        return Some(whole);
    }

    // An opaque tooltip can take no input at all. Smithay already
    // splits the committed opaque region into disjoint rectangles.
    let area = |rect: Rectangle<i32, Logical>| i64::from(rect.size.w) * i64::from(rect.size.h);
    with_renderer_surface_state(surface, |st| {
        let opaque = st.opaque_regions()?;
        let covered: i64 = opaque.iter().filter_map(|rect| rect.intersection(whole)).map(area).sum();
        (covered == area(whole)).then_some(whole)
    })?
}

/// Rounded corners and holes in a menu don't make an outer margin.
/// Only the last operation at each point of the perimeter matters.
fn input_at_edge(region: &smithay::wayland::compositor::RegionAttributes, whole: Rectangle<i32, Logical>) -> bool {
    use smithay::wayland::compositor::RectangleKind;
    use std::borrow::Cow;

    let (x, y, w, h) = (whole.loc.x, whole.loc.y, whole.size.w, whole.size.h);
    // A rounded menu usually accepts input at the top center. This
    // avoids splitting its edges for every cut at the corners.
    if region.rects.len() > 1 && region.contains((x.saturating_add(w / 2), y)) {
        return true;
    }
    let sides: [Rectangle<i32, Logical>; 4] = [
        Rectangle::new((x, y).into(), (w, 1).into()),
        Rectangle::new((x, y.saturating_add(h - 1)).into(), (w, 1).into()),
        Rectangle::new((x, y).into(), (1, h).into()),
        Rectangle::new((x.saturating_add(w - 1), y).into(), (1, h).into()),
    ];
    let mut left = Cow::Borrowed(&sides[..]);
    for (kind, rect) in region.rects.iter().rev() {
        if rect.is_empty() || !left.iter().any(|side| side.overlaps(*rect)) {
            continue;
        }
        if matches!(kind, RectangleKind::Add) {
            return true;
        }
        left = Cow::Owned(Rectangle::subtract_rects_many_in_place(left.into_owned(), [*rect]));
        if left.is_empty() {
            break;
        }
    }
    false
}

/// The shadow of the popup `surface`, shown at `popup` (device pixels),
/// under it, in the look's darkness at `scale`, `alpha` as the popup is
/// drawn; none for one smaller than its corners.
pub fn elements<R>(renderer: &mut R, surface: &WlSurface, popup: Rectangle<i32, Physical>, scale: f64, alpha: f32) -> Vec<Exact<MemoryRenderBufferRenderElement<R>>>
where
    R: Renderer + ImportMem,
    R::TextureId: Send + Clone + 'static,
{
    let peak = if crate::theme::palette().is_dark() { PEAK_DARK } else { PEAK_LIGHT };
    let key = key(scale, peak);
    let m = key.reach();
    let (l, t, w, h) = (popup.loc.x, popup.loc.y, popup.size.w, popup.size.h);
    if m <= 0 || w < 2 * m || h < 2 * m {
        return Vec::new();
    }
    // (Its own pieces, made the first time and again only for another
    // scale or look; handed out as their buffers, which share their
    // pixels.)
    let pieces = smithay::wayland::compositor::with_states(surface, |st| {
        st.data_map.insert_if_missing(Own::default);
        let own = st.data_map.get::<Own>().unwrap();
        let mut kept = own.0.borrow_mut();
        let at = match kept.iter().position(|p| p.key == key) {
            Some(at) => at,
            None => {
                // (The oldest let go for another: a look changed, its
                // scales' pieces of no more use.)
                if kept.len() >= KEPT {
                    kept.remove(0);
                }
                kept.push(Pieces::make(key));
                kept.len() - 1
            }
        };
        let p = &kept[at];
        [p.corners[0].clone(), p.corners[1].clone(), p.corners[2].clone(), p.corners[3].clone(), p.left.clone(), p.right.clone(), p.top.clone(), p.bottom.clone()]
    });
    let rect = |x: i32, y: i32, w: i32, h: i32| Rectangle::<i32, Physical>::new((x, y).into(), (w, h).into());
    let side = 2 * m;
    let places = [
        (rect(l - m, t - m, side, side), (side, side)),
        (rect(l + w - m, t - m, side, side), (side, side)),
        (rect(l - m, t + h - m, side, side), (side, side)),
        (rect(l + w - m, t + h - m, side, side), (side, side)),
        (rect(l - m, t + m, m, h - side), (m, 1)),
        (rect(l + w, t + m, m, h - side), (m, 1)),
        (rect(l + m, t - m, w - side, m), (1, m)),
        (rect(l + m, t + h, w - side, m), (1, m)),
    ];
    places
        .into_iter()
        .zip(pieces.iter())
        .filter(|((rect, _), _)| rect.size.w > 0 && rect.size.h > 0)
        .filter_map(|((rect, src), buffer)| crate::render::exact(renderer, rect, buffer, src, Some(alpha), Kind::Unspecified))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Darkest a blur into it, half at its edge, nothing a blur out: and
    /// so, falling down and right, darker under the popup's right and
    /// bottom edges than its left and top, as a shadow cast from above
    /// left is.
    #[test]
    fn darker_where_it_falls() {
        let b = 12.0;
        assert_eq!((falloff(-b, b), falloff(0.0, b), falloff(b, b)), (1.0, 0.5, 0.0));
        assert!(falloff(-3.0, b) > falloff(3.0, b));
        // Just outside the popup's right edge (out of its own by −drop)
        // and its left (out by +drop), at 2×.
        let k = key(2.0, PEAK_LIGHT);
        let (d, bl) = (k.drop as f32, k.blur as f32);
        assert!(falloff(0.5 - d, bl) > falloff(0.5 + d, bl));
    }

    /// The pieces meet: along each side the strip goes on from where the
    /// corners leave it, the same darkness either side of the seam (the
    /// corner a blur along from the popup's corner is the strip's).
    #[test]
    fn the_pieces_meet() {
        let k = key(1.5, PEAK_DARK);
        let (d, b, m) = (k.drop as f32, k.blur as f32, k.reach() as f32);
        // The top left corner's last row inwards against the left strip.
        for x in 0..k.reach() {
            let x = x as f32 + 0.5;
            let corner = falloff(m + d - x, b) * falloff(m + d - (2.0 * m - 0.5), b);
            let strip = falloff(m + d - x, b);
            assert!((corner - strip).abs() < 0.02, "{x}: corner {corner} strip {strip}");
        }
    }
}
