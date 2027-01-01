//! A composite depends on the visible tile stack at one location. Weak
//! references let an undo step release a tile as soon as it expires.

use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicBool, Ordering},
};

use super::{
    Document, Dot, Message, Reply, Workspace,
    bitmap::{Alpha, SIDE, Tile},
    layers::Blend,
};
use olo_kit::{Cx, RenderImage};

#[derive(Clone, Default)]
pub struct Composite(Arc<Mutex<Vec<Option<Arc<Surface>>>>>);

struct Surface {
    stack: Vec<(Weak<Tile>, Option<Weak<Tile>>, Blend, u8)>,
    image: Option<Arc<RenderImage>>,
}

impl Surface {
    fn current(&self, doc: &Document, id: usize) -> bool {
        let mut seen = self.stack.iter();
        for layer in doc.layers.iter().filter(|l| l.visible && l.opacity > 0) {
            let Some((tile, mask, blend, opacity)) = seen.next() else {
                return false;
            };
            if tile.as_ptr() != Arc::as_ptr(&layer.tiles[id])
                || *blend != layer.props.blend
                || *opacity != layer.opacity
                || mask.as_ref().map(Weak::as_ptr) != layer.mask.as_ref().map(|tiles| Arc::as_ptr(&tiles[id]))
            {
                return false;
            }
        }
        seen.next().is_none()
    }
}

impl Document {
    // A worker can reuse unchanged surfaces while building new ones
    // privately. Publishing all of them at once keeps a level change
    // from sweeping down the window one tile at a time.
    pub fn for_worker(&self) -> Self {
        let mut doc = self.clone();
        let cached = self.composite.0.lock().unwrap_or_else(|e| e.into_inner()).clone();
        doc.composite = Composite(Arc::new(Mutex::new(cached)));
        doc
    }

    fn many_changes(&self) -> bool {
        let cache = self.composite.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut dirty = 0;
        for id in 0..self.current().tiles.len() {
            if self.composite_needed(id) && !matches!(cache.get(id),Some(Some(s)) if s.current(self,id)) {
                dirty += 1;
                if dirty * self.layers.len() > 24 {
                    return true;
                }
            }
        }
        false
    }

    pub fn cached_tile(&self, id: usize) -> Option<Arc<RenderImage>> {
        let cache = self.composite.0.lock().unwrap_or_else(|e| e.into_inner());
        let surface = cache.get(id)?.as_ref()?;
        if surface.current(self, id) { surface.image.clone() } else { None }
    }

    fn same_picture(&self, other: &Document) -> bool {
        let same = |a: &[Arc<Tile>], b: &[Arc<Tile>]| a.len() == b.len() && a.iter().zip(b).all(|(a, b)| Arc::ptr_eq(a, b));
        (self.width, self.height, self.layers.len()) == (other.width, other.height, other.layers.len())
            && self.layers.iter().zip(&other.layers).all(|(a, b)| {
                (a.visible, a.opacity, a.props.blend) == (b.visible, b.opacity, b.props.blend)
                    && same(&a.tiles, &b.tiles)
                    && same(a.mask.as_deref().unwrap_or_default(), b.mask.as_deref().unwrap_or_default())
            })
    }

    // Drawing over another layer rounds the two colour contributions
    // separately. Combine them first, just as the export does.
    pub fn composite_needed(&self, id: usize) -> bool {
        let mut backdrop = false;
        for layer in self.layers.iter().filter(|l| l.visible && l.opacity > 0) {
            if layer.mask.is_some() || layer.props.blend != Blend::Normal {
                return true;
            }
            let alpha = layer.tiles[id].alpha();
            if alpha == Alpha::Empty {
                continue;
            }
            // One opacity for the whole tile cannot round each pixel's
            // alpha the same way as a mask or an export does.
            if alpha == Alpha::Partial && layer.opacity < 100 {
                return true;
            }
            if backdrop && (alpha == Alpha::Partial || layer.opacity < 100) {
                return true;
            }
            backdrop = true;
        }
        false
    }

    pub fn composite_tile(&self, id: usize) -> Option<Arc<RenderImage>> {
        {
            let cache = self.composite.0.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(Some(surface)) = cache.get(id)
                && surface.current(self, id)
            {
                return surface.image.clone();
            }
        }
        let stack =
            self.layers.iter().filter(|l| l.visible && l.opacity > 0).map(|l| (Arc::downgrade(&l.tiles[id]), l.mask.as_ref().map(|m| Arc::downgrade(&m[id])), l.props.blend, l.opacity)).collect();
        let (x, y) = (id % self.cols() * SIDE, id / self.cols() * SIDE);
        let pixels = (0..SIDE * SIDE).map(|i| self.sample(Dot(x + i % SIDE, y + i / SIDE))).collect();
        let image = Tile::new(pixels).image().cloned();
        let mut cache = self.composite.0.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() <= id {
            cache.resize_with(id + 1, || None);
        }
        cache[id] = Some(Arc::new(Surface { stack, image: image.clone() }));
        image
    }
}

/// Only one compositor job can be in flight. During an opacity drag
/// the next request uses the most recent setting when the worker stops.
pub struct Rendering {
    source: Document,
    stop: Arc<AtomicBool>,
}

impl Drop for Rendering {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Workspace {
    pub(super) fn update_composite(&mut self, cx: &mut Cx<Self>) {
        if let Some(rendering) = &self.rendering {
            if !self.doc.same_picture(&rendering.source) {
                rendering.stop.store(true, Ordering::Relaxed);
            }
            return;
        }
        if self.drag.is_some() || self.presented.as_ref().is_some_and(|last| Arc::ptr_eq(&last.composite.0, &self.doc.composite.0) && self.doc.same_picture(last)) {
            return;
        }
        if !self.doc.many_changes() {
            // Keep the previous picture visible until its replacement
            // is ready. A direct draw or an Undo can leave no cached
            // surfaces. This holds tile references without copying pixels.
            let mut picture = self.doc.clone();
            picture.selection = None;
            self.presented = Some(picture);
            return;
        }
        let doc = self.doc.for_worker();
        let stop = Arc::new(AtomicBool::new(false));
        self.rendering = Some(Rendering { source: doc.clone(), stop: stop.clone() });
        cx.work(
            move || {
                for id in 0..doc.current().tiles.len() {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    if doc.composite_needed(id) {
                        doc.composite_tile(id);
                    }
                }
            },
            |()| Message(Reply::Composed),
        );
    }

    pub(super) fn publish_composite(&mut self) {
        if let Some(rendering) = self.rendering.take()
            && !rendering.stop.load(Ordering::Relaxed)
            && self.doc.same_picture(&rendering.source)
        {
            self.doc.composite = rendering.source.composite.clone();
        }
    }
}
