use crate::{AtlasKey, AtlasTextureId, AtlasTextureKind, AtlasTile, Bounds, DevicePixels, PlatformAtlas, Point, Size, platform::AtlasTextureList};
use anyhow::Result;
use blade_graphics as gpu;
use blade_util::{BufferBelt, BufferBeltDescriptor};
use etagere::BucketedAtlasAllocator;
use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use std::{borrow::Cow, ops, sync::Arc};

#[cfg(not(gles))]
pub(crate) struct BladeAtlas(Mutex<BladeAtlasState>);

#[cfg(not(gles))]
pub(crate) type SharedTiles = BladeAtlas;

struct PendingUpload {
    id: AtlasTextureId,
    bounds: Bounds<DevicePixels>,
    #[cfg(not(gles))]
    data: gpu::BufferPiece,
    #[cfg(gles)]
    data: Vec<u8>,
}

#[derive(Default)]
struct Uploads {
    initializations: Vec<AtlasTextureId>,
    uploads: Vec<PendingUpload>,
}

struct BladeAtlasState {
    #[cfg(not(gles))]
    gpu: Arc<gpu::Context>,
    #[cfg(not(gles))]
    upload_belt: BufferBelt,
    storage: BladeAtlasStorage,
    tiles_by_key: FxHashMap<AtlasKey, AtlasTile>,
    #[cfg(gles)]
    retired: Vec<AtlasTextureId>,
    pending: Uploads,
    // A recording can still fail before submission. Keep the copies it
    // recorded apart from those other windows add in the meantime.
    recorded: Uploads,
    /// The last frame drawn from it. Until the GPU is done with that one,
    /// it may be reading any texture or upload here.
    #[cfg(not(gles))]
    last_frame: Option<gpu::SyncPoint>,
    /// A frame that copies into it and draws from it is being recorded.
    #[cfg(not(gles))]
    recording: bool,
    /// Textures nothing shows any more, each with the last frame that may
    /// still draw it (none: the one being recorded).
    #[cfg(not(gles))]
    unused: Vec<(BladeAtlasTexture, Option<gpu::SyncPoint>)>,
    /// Textures made so far (each a buffer of the GPU's: 4 MB for one of
    /// pictures): for tests, and to say what a change here costs.
    textures_made: u64,
}

/// The program ends (or its GPU goes): what the atlas took of the GPU's
/// memory is given back first, as each window gives back its own, once the
/// last frame drawn from it is done. The GPU went with it still taken, and
/// said so on stderr for each block of it ("Memory block wasn't
/// deallocated") after the last window of any app.
#[cfg(not(gles))]
impl Drop for BladeAtlasState {
    fn drop(&mut self) {
        // (Panicking, the GPU isn't waited for or taken down either.)
        if std::thread::panicking() {
            return;
        }
        let BladeAtlasStorage { monochrome_textures, polychrome_textures, subpixel_textures, deep_textures } = std::mem::take(&mut self.storage);
        let unused = std::mem::take(&mut self.unused);
        let mut upload_belt = self.upload_belt.take();
        super::once_drawn(&self.gpu, self.last_frame.take(), move |gpu| {
            for mut textures in [monochrome_textures, polychrome_textures, subpixel_textures, deep_textures] {
                for mut texture in textures.drain().flatten() {
                    texture.destroy(gpu);
                }
            }
            for (mut texture, _) in unused {
                texture.destroy(gpu);
            }
            upload_belt.destroy(gpu);
        });
    }
}

// The CPU atlas hands positions to window loopers. Only the display
// thread owns its EGL context, upload buffers, GL textures and fences.
#[cfg(gles)]
pub(crate) struct SharedTiles(Mutex<BladeAtlasState>);

#[cfg(gles)]
pub(crate) struct BladeAtlas {
    tiles: Arc<SharedTiles>,
    gpu: Arc<gpu::Context>,
    pages: std::cell::RefCell<FxHashMap<AtlasTextureId, (gpu::Texture, gpu::TextureView)>>,
    belt: std::cell::RefCell<BufferBelt>,
}

#[cfg(gles)]
impl ops::Deref for BladeAtlas {
    type Target = SharedTiles;
    fn deref(&self) -> &Self::Target {
        &self.tiles
    }
}

#[cfg(gles)]
impl BladeAtlas {
    pub(crate) fn new(gpu: &Arc<gpu::Context>) -> Self {
        let tiles = BladeAtlasState {
            storage: BladeAtlasStorage::default(),
            tiles_by_key: FxHashMap::default(),
            pending: Uploads::default(),
            recorded: Uploads::default(),
            retired: Vec::new(),
            textures_made: 0,
        };
        Self {
            tiles: Arc::new(SharedTiles(Mutex::new(tiles))),
            gpu: gpu.clone(),
            pages: Default::default(),
            belt: std::cell::RefCell::new(BufferBelt::new(BufferBeltDescriptor { memory: gpu::Memory::Upload, min_chunk_size: 0x10000, alignment: 64 })),
        }
    }

    pub fn before_frame(&self, encoder: &mut gpu::CommandEncoder) {
        // Take one batch. A tile can be replaced while we record this
        // frame. Its replacement belongs to the next batch, even when
        // both tiles use the same slot. No driver call holds the lock.
        let (retired, create, uploads) = {
            let mut state = self.tiles.0.lock();
            let batch = std::mem::take(&mut state.pending);
            let create: Vec<_> = batch
                .initializations
                .iter()
                .map(|&id| {
                    let page = &state.storage[id];
                    (id, page.allocator.size().into(), page.format)
                })
                .collect();
            (std::mem::take(&mut state.retired), create, batch.uploads)
        };
        let mut pages = self.pages.borrow_mut();
        for id in retired {
            // All commands referencing this name have been submitted
            // on this context. GL retires it after their last use.
            if let Some((raw, view)) = pages.remove(&id) {
                self.gpu.destroy_texture_view(view);
                self.gpu.destroy_texture(raw);
            }
        }
        for (id, size, format) in create {
            let page = make_texture(&self.gpu, size, format);
            encoder.init_texture(page.0);
            pages.insert(id, page);
        }
        if uploads.is_empty() {
            return;
        }
        let mut belt = self.belt.borrow_mut();
        let mut pass = encoder.transfer("atlas");
        let mut written = Vec::new();
        for upload in uploads {
            let texture = pages[&upload.id].0;
            let data = belt.alloc_bytes(&upload.data, &self.gpu);
            if !written.contains(&data.buffer) {
                written.push(data.buffer);
            }
            pass.copy_buffer_to_texture(
                data,
                upload.bounds.size.width.to_bytes(atlas_format(upload.id.kind).block_info().size),
                gpu::TexturePiece { texture, mip_level: 0, array_layer: 0, origin: [upload.bounds.origin.x.into(), upload.bounds.origin.y.into(), 0] },
                gpu::Extent { width: upload.bounds.size.width.into(), height: upload.bounds.size.height.into(), depth: 1 },
            );
        }
        for buffer in written {
            self.gpu.sync_buffer(buffer);
        }
    }

    pub fn after_frame(&self, sync: &gpu::SyncPoint) {
        self.belt.borrow_mut().flush(sync);
    }

    pub fn get_texture_info(&self, id: AtlasTextureId) -> BladeTextureInfo {
        BladeTextureInfo { raw_view: self.pages.borrow()[&id].1 }
    }
}

#[cfg(gles)]
impl Drop for BladeAtlas {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.belt.get_mut().destroy(&self.gpu);
            for (_, (raw, view)) in self.pages.get_mut().drain() {
                self.gpu.destroy_texture_view(view);
                self.gpu.destroy_texture(raw);
            }
        }
    }
}

pub struct BladeTextureInfo {
    pub raw_view: gpu::TextureView,
}

#[cfg(not(gles))]
impl BladeAtlas {
    pub(crate) fn new(gpu: &Arc<gpu::Context>) -> Self {
        BladeAtlas(Mutex::new(BladeAtlasState {
            gpu: Arc::clone(gpu),
            upload_belt: BufferBelt::new(BufferBeltDescriptor {
                memory: gpu::Memory::Upload,
                min_chunk_size: 0x10000,
                alignment: 64, // Vulkan `optimalBufferCopyOffsetAlignment` on Intel XE
            }),
            storage: BladeAtlasStorage::default(),
            tiles_by_key: Default::default(),
            pending: Uploads::default(),
            recorded: Uploads::default(),
            last_frame: None,
            recording: false,
            unused: Vec::new(),
            textures_made: 0,
        }))
    }

    pub fn before_frame(&self, gpu_encoder: &mut gpu::CommandEncoder) {
        let mut lock = self.0.lock();
        let BladeAtlasState { gpu, unused, recording, .. } = &mut *lock;
        *recording = true;
        unused.retain_mut(|(texture, last)| {
            let done = last.as_ref().is_some_and(|last| gpu.wait(last, 0).is_over());
            if done {
                texture.destroy(gpu);
            }
            !done
        });
        lock.flush(gpu_encoder);
    }

    pub fn after_frame(&self, sync_point: &gpu::SyncPoint) {
        let mut lock = self.0.lock();
        lock.last_frame = Some(sync_point.clone());
        lock.recording = false;
        lock.recorded.initializations.clear();
        lock.recorded.uploads.clear();
        for (_, last) in &mut lock.unused {
            last.get_or_insert_with(|| sync_point.clone());
        }
        // Olo: a window's looper puts glyphs in the atlas while the
        // display thread draws. What it put in since this frame took its
        // uploads (`before_frame`) is still to be copied, from the very
        // buffers this would hand back for reuse once the frame is done:
        // the next glyph in would be written over pixels not yet in
        // their texture (text in an alert that opened as its window's
        // scale changed came out as stripes). They're kept until the
        // frame that copies them.
        if lock.pending.uploads.is_empty() {
            lock.upload_belt.flush(sync_point);
        }
    }

    /// The encoder was discarded. Copy the surviving tiles next time,
    /// before any new uploads. The GPU never saw this frame.
    pub(super) fn cancel_frame(&self) {
        let mut lock = self.0.lock();
        let BladeAtlasState { recording, pending, recorded, last_frame, unused, gpu, .. } = &mut *lock;
        if !std::mem::take(recording) {
            return;
        }
        recorded.initializations.append(&mut pending.initializations);
        recorded.uploads.append(&mut pending.uploads);
        std::mem::swap(recorded, pending);
        unused.retain_mut(|(texture, last)| {
            if last.is_none() {
                last.clone_from(last_frame);
                if last.is_none() {
                    texture.destroy(gpu);
                    return false;
                }
            }
            true
        });
    }

    pub fn get_texture_info(&self, id: AtlasTextureId) -> BladeTextureInfo {
        let lock = self.0.lock();
        let texture = &lock.storage[id];
        BladeTextureInfo { raw_view: texture.raw_view }
    }
}

impl BladeAtlas {
    pub(super) fn shared(self: &Arc<Self>) -> &Arc<SharedTiles> {
        #[cfg(gles)]
        return &self.tiles;
        #[cfg(not(gles))]
        return self;
    }
}

impl PlatformAtlas for SharedTiles {
    fn get_or_insert_with<'a>(&self, key: &AtlasKey, build: &mut dyn FnMut() -> Result<Option<(Size<DevicePixels>, Cow<'a, [u8]>)>>) -> Result<Option<AtlasTile>> {
        let mut lock = self.0.lock();
        if let Some(tile) = lock.tiles_by_key.get(key) {
            Ok(Some(tile.clone()))
        } else {
            profiling::scope!("new tile");
            let Some((size, bytes)) = build()? else {
                return Ok(None);
            };
            let tile = lock.allocate(size, key.texture_kind());
            lock.upload_texture(tile.texture_id, tile.bounds, bytes);
            lock.tiles_by_key.insert(key.clone(), tile.clone());
            Ok(Some(tile))
        }
    }

    fn remove(&self, key: &AtlasKey) {
        let mut lock = self.0.lock();

        let Some(tile) = lock.tiles_by_key.remove(key) else {
            return;
        };
        let id = tile.texture_id;

        let Some(texture_slot) = lock.storage[id.kind].textures.get_mut(id.index as usize) else {
            return;
        };

        if let Some(mut texture) = texture_slot.take() {
            texture.decrement_ref_count();
            if texture.is_unreferenced() {
                // A page still in the queue has never reached GL.
                #[cfg(gles)]
                if !lock.pending.initializations.contains(&id) {
                    lock.retired.push(id);
                }
                // Olo: nothing still to do to it at the next frame. A
                // texture made and let go before a frame (a video's
                // picture replaced, in an atlas the app's windows share)
                // left its initialization and upload queued: the frame
                // then indexed its empty slot and panicked (the Viewer
                // crashed playing two videos, 2026-11-05), or wrote into
                // the texture that took its slot meanwhile.
                let BladeAtlasState { pending, recorded, .. } = &mut *lock;
                for batch in [pending, recorded] {
                    batch.initializations.retain(|i| *i != id);
                    batch.uploads.retain(|u| u.id != id);
                }
                lock.storage[id.kind].free_list.push(texture.id.index as usize);
                // (A window lets a frame's pictures go as it begins the
                // next, and the GPU may still be drawing that frame. A
                // looper may let one go that a frame being recorded copies.)
                #[cfg(not(gles))]
                let last = lock.last_frame.clone().filter(|_| !lock.recording);
                #[cfg(not(gles))]
                if lock.recording || last.as_ref().is_some_and(|last| !lock.gpu.wait(last, 0).is_over()) {
                    lock.unused.push((texture, last));
                } else {
                    texture.destroy(&lock.gpu);
                }
            } else {
                // Olo: its place is the next picture's. Upstream left a
                // tile's place taken until its whole texture went, so
                // pictures replaced one for another (a window's live
                // thumbnail, a preview) used a texture up and had a new
                // one made: one of the GPU's buffers, 4 MB, for every
                // eighth thumbnail, which the driver makes of 2 MB
                // pieces it waits for (six choosers left open made one
                // every 8 s each, 2026-11-21; kernel/TUNING.md, "Graphics
                // memory in 2 MB pieces"). The allocator gives a place
                // back with the others of its bucket: a picture's is its
                // own or shared with the one beside it, so two live
                // pictures go round in two rows of one texture. (A scene
                // holds the pictures it shows, `Scene::images`: a tile
                // goes only when nothing drawn shows it, and what is
                // copied into its place after is copied in order.)
                texture.allocator.deallocate(tile.tile_id.into());
                *texture_slot = Some(texture);
                // (Nothing still to copy into it either: made and let go
                // before a frame, its pixels are nobody's.)
                let BladeAtlasState { pending, recorded, .. } = &mut *lock;
                for batch in [pending, recorded] {
                    batch.uploads.retain(|u| !(u.id == id && u.bounds == tile.bounds));
                }
            }
        }
    }
}

fn atlas_format(kind: AtlasTextureKind) -> gpu::TextureFormat {
    match kind {
        AtlasTextureKind::Monochrome => gpu::TextureFormat::R8Unorm,
        AtlasTextureKind::Polychrome => gpu::TextureFormat::Bgra8Unorm,
        AtlasTextureKind::Subpixel => gpu::TextureFormat::Rgba8Unorm,
        AtlasTextureKind::Deep => gpu::TextureFormat::Rgba16Float,
    }
}

fn make_texture(gpu: &gpu::Context, size: Size<DevicePixels>, format: gpu::TextureFormat) -> (gpu::Texture, gpu::TextureView) {
    let raw = gpu.create_texture(gpu::TextureDesc {
        name: "atlas",
        format,
        size: gpu::Extent { width: size.width.into(), height: size.height.into(), depth: 1 },
        array_layer_count: 1,
        mip_level_count: 1,
        sample_count: 1,
        dimension: gpu::TextureDimension::D2,
        usage: gpu::TextureUsage::COPY | gpu::TextureUsage::RESOURCE,
        external: None,
    });
    super::blade_renderer::with_texture_view(gpu, raw, "", format).keep()
}

impl BladeAtlasState {
    fn allocate(&mut self, size: Size<DevicePixels>, texture_kind: AtlasTextureKind) -> AtlasTile {
        {
            let textures = &mut self.storage[texture_kind];

            if let Some(tile) = textures.iter_mut().rev().find_map(|texture| texture.allocate(size)) {
                return tile;
            }
        }

        let texture = self.push_texture(size, texture_kind);
        texture.allocate(size).unwrap()
    }

    fn push_texture(&mut self, min_size: Size<DevicePixels>, kind: AtlasTextureKind) -> &mut BladeAtlasTexture {
        const DEFAULT_ATLAS_SIZE: Size<DevicePixels> = Size { width: DevicePixels(1024), height: DevicePixels(1024) };

        let size = min_size.max(&DEFAULT_ATLAS_SIZE);
        let format = atlas_format(kind);
        #[cfg(not(gles))]
        let (raw, raw_view) = make_texture(&self.gpu, size, format);

        let texture_list = &mut self.storage[kind];
        let index = texture_list.free_list.pop();

        let atlas_texture = BladeAtlasTexture {
            id: AtlasTextureId { index: index.unwrap_or(texture_list.textures.len()) as u32, kind },
            allocator: etagere::BucketedAtlasAllocator::new(size.into()),
            format,
            #[cfg(not(gles))]
            raw,
            #[cfg(not(gles))]
            raw_view,
            live_atlas_keys: 0,
        };

        self.pending.initializations.push(atlas_texture.id);
        self.textures_made += 1;

        if let Some(ix) = index {
            texture_list.textures[ix] = Some(atlas_texture);
            texture_list.textures.get_mut(ix).unwrap().as_mut().unwrap()
        } else {
            texture_list.textures.push(Some(atlas_texture));
            texture_list.textures.last_mut().unwrap().as_mut().unwrap()
        }
    }

    fn upload_texture(&mut self, id: AtlasTextureId, bounds: Bounds<DevicePixels>, bytes: Cow<'_, [u8]>) {
        #[cfg(not(gles))]
        let data = self.upload_belt.alloc_bytes(&bytes, &self.gpu);
        #[cfg(gles)]
        let data = bytes.into_owned();
        self.pending.uploads.push(PendingUpload { id, bounds, data });
    }

    #[cfg(not(gles))]
    fn flush(&mut self, encoder: &mut gpu::CommandEncoder) {
        std::mem::swap(&mut self.pending, &mut self.recorded);
        for &id in &self.recorded.initializations {
            let texture = &self.storage[id];
            encoder.init_texture(texture.raw);
        }

        let mut transfers = encoder.transfer("atlas");
        for upload in &self.recorded.uploads {
            let texture = &self.storage[upload.id];
            transfers.copy_buffer_to_texture(
                upload.data,
                upload.bounds.size.width.to_bytes(texture.bytes_per_pixel()),
                gpu::TexturePiece { texture: texture.raw, mip_level: 0, array_layer: 0, origin: [upload.bounds.origin.x.into(), upload.bounds.origin.y.into(), 0] },
                gpu::Extent { width: upload.bounds.size.width.into(), height: upload.bounds.size.height.into(), depth: 1 },
            );
        }
    }
}

#[derive(Default)]
struct BladeAtlasStorage {
    monochrome_textures: AtlasTextureList<BladeAtlasTexture>,
    polychrome_textures: AtlasTextureList<BladeAtlasTexture>,
    subpixel_textures: AtlasTextureList<BladeAtlasTexture>,
    deep_textures: AtlasTextureList<BladeAtlasTexture>,
}

impl ops::Index<AtlasTextureKind> for BladeAtlasStorage {
    type Output = AtlasTextureList<BladeAtlasTexture>;
    fn index(&self, kind: AtlasTextureKind) -> &Self::Output {
        match kind {
            crate::AtlasTextureKind::Monochrome => &self.monochrome_textures,
            crate::AtlasTextureKind::Polychrome => &self.polychrome_textures,
            crate::AtlasTextureKind::Subpixel => &self.subpixel_textures,
            crate::AtlasTextureKind::Deep => &self.deep_textures,
        }
    }
}

impl ops::IndexMut<AtlasTextureKind> for BladeAtlasStorage {
    fn index_mut(&mut self, kind: AtlasTextureKind) -> &mut Self::Output {
        match kind {
            crate::AtlasTextureKind::Monochrome => &mut self.monochrome_textures,
            crate::AtlasTextureKind::Polychrome => &mut self.polychrome_textures,
            crate::AtlasTextureKind::Subpixel => &mut self.subpixel_textures,
            crate::AtlasTextureKind::Deep => &mut self.deep_textures,
        }
    }
}

impl ops::Index<AtlasTextureId> for BladeAtlasStorage {
    type Output = BladeAtlasTexture;
    fn index(&self, id: AtlasTextureId) -> &Self::Output {
        let textures = match id.kind {
            crate::AtlasTextureKind::Monochrome => &self.monochrome_textures,
            crate::AtlasTextureKind::Polychrome => &self.polychrome_textures,
            crate::AtlasTextureKind::Subpixel => &self.subpixel_textures,
            crate::AtlasTextureKind::Deep => &self.deep_textures,
        };
        textures[id.index as usize].as_ref().unwrap()
    }
}

struct BladeAtlasTexture {
    id: AtlasTextureId,
    allocator: BucketedAtlasAllocator,
    #[cfg(not(gles))]
    raw: gpu::Texture,
    #[cfg(not(gles))]
    raw_view: gpu::TextureView,
    format: gpu::TextureFormat,
    live_atlas_keys: u32,
}

impl BladeAtlasTexture {
    fn allocate(&mut self, size: Size<DevicePixels>) -> Option<AtlasTile> {
        let allocation = self.allocator.allocate(size.into())?;
        let tile = AtlasTile { texture_id: self.id, tile_id: allocation.id.into(), padding: 0, bounds: Bounds { origin: allocation.rectangle.min.into(), size } };
        self.live_atlas_keys += 1;
        Some(tile)
    }

    #[cfg(not(gles))]
    fn destroy(&mut self, gpu: &gpu::Context) {
        gpu.destroy_texture_view(self.raw_view);
        gpu.destroy_texture(self.raw);
    }

    #[cfg(not(gles))]
    fn bytes_per_pixel(&self) -> u8 {
        self.format.block_info().size
    }

    fn decrement_ref_count(&mut self) {
        self.live_atlas_keys -= 1;
    }

    fn is_unreferenced(&mut self) -> bool {
        self.live_atlas_keys == 0
    }
}

impl From<Size<DevicePixels>> for etagere::Size {
    fn from(size: Size<DevicePixels>) -> Self {
        etagere::Size::new(size.width.into(), size.height.into())
    }
}

impl From<etagere::Point> for Point<DevicePixels> {
    fn from(value: etagere::Point) -> Self {
        Point { x: DevicePixels::from(value.x), y: DevicePixels::from(value.y) }
    }
}

impl From<etagere::Size> for Size<DevicePixels> {
    fn from(size: etagere::Size) -> Self {
        Size { width: DevicePixels::from(size.width), height: DevicePixels::from(size.height) }
    }
}

impl From<etagere::Rectangle> for Bounds<DevicePixels> {
    fn from(rectangle: etagere::Rectangle) -> Self {
        Bounds { origin: rectangle.min.into(), size: rectangle.size().into() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(all(target_os = "linux", not(gles)))]
    use crate::platform::blade::alone::{alone, count, destroyed, made, only_one};
    use crate::{ImageId, RenderImageParams};

    /// A picture's texture made and let go before a frame (as a video
    /// does, a picture a frame): nothing is left to do to it, the frame
    /// doesn't panic on its empty slot, and a texture that takes its slot
    /// gets only its own picture. Needs a GPU (skipped without one).
    /// One test's GPU at a time: two made and let go at once in one process
    /// (the tests, in parallel; never a program, which has one renderer)
    /// ended the test program with a segmentation fault as it exited,
    /// under lavapipe on the dev server, every time; each alone, never.
    static ONE_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

    // The app looper can replace its tile before the display submits
    // the frame that first uploads it. Each frame must get its own ink.
    #[cfg(all(gles, target_os = "linux"))]
    #[test]
    #[ignore = "requires software EGL on a private surfaceless display"]
    fn a_gles_frame_keeps_its_ink_when_the_looper_replaces_a_tile() {
        use crate::{FontId, GlyphId, RenderGlyphParams, SubpixelLayout, TextRendering, point, px, size};
        assert_eq!(std::env::var("EGL_PLATFORM").as_deref(), Ok("surfaceless"));
        assert_eq!(std::env::var("LIBGL_ALWAYS_SOFTWARE").as_deref(), Ok("1"));
        let _one = ONE_GPU.lock().unwrap_or_else(|e| e.into_inner());
        let gpu = Arc::new(unsafe { gpu::Context::init(gpu::ContextDesc::default()) }.unwrap());
        let atlas = Arc::new(BladeAtlas::new(&gpu));
        let put = |rgba: [u8; 4]| {
            let tiles = atlas.shared().clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let key = AtlasKey::Glyph(RenderGlyphParams {
                    font_id: FontId(0),
                    glyph_id: GlyphId(7),
                    font_size: px(12.),
                    subpixel_variant: point(0, 0),
                    scale_factor: 1.,
                    is_emoji: false,
                    rendering: TextRendering::Subpixel(SubpixelLayout::Rgb),
                });
                tiles.remove(&key);
                let tile = tiles.get_or_insert_with(&key, &mut || Ok(Some((size(DevicePixels(1), DevicePixels(1)), Cow::Owned(rgba.to_vec()))))).unwrap().unwrap();
                tx.send(tile).unwrap();
            });
            rx.recv_timeout(std::time::Duration::from_secs(3)).expect("the looper did not finish painting")
        };
        let mut encoder = gpu.create_command_encoder(gpu::CommandEncoderDesc { name: "", buffer_count: 1 });
        let red = [202, 11, 25, 255];
        let blue = [12, 33, 199, 255];
        let mut tile = put(red);
        for ink in [red, blue] {
            encoder.start();
            atlas.before_frame(&mut encoder);
            let next = (ink == red).then(|| put(blue));
            let sync = gpu.submit(&mut encoder);
            atlas.after_frame(&sync);
            assert!(gpu.wait_for(&sync, 1_000), "GLES did not finish the atlas transfer");
            let view = atlas.get_texture_info(tile.texture_id).raw_view;
            let p = tile.bounds.origin;
            assert_eq!(gpu.test_atlas_pixel(view, p.x.0, p.y.0), ink);
            if let Some(next) = next {
                tile = next;
            }
        }
        gpu.destroy_command_encoder(&mut encoder);
    }

    #[test]
    fn a_texture_let_go_before_its_frame() {
        let _one = ONE_GPU.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(gpu) = (unsafe { gpu::Context::init(gpu::ContextDesc { presentation: false, ..Default::default() }) }) else {
            eprintln!("no GPU here: nothing to try");
            return;
        };
        let gpu = Arc::new(gpu);
        let atlas = BladeAtlas::new(&gpu);
        let key = |n| AtlasKey::Image(RenderImageParams { image_id: ImageId(n), frame_index: 0, deep: false });
        let bytes = vec![255u8; 2048 * 2048 * 4];
        let big = Size { width: DevicePixels(2048), height: DevicePixels(2048) };
        let small = Size { width: DevicePixels(16), height: DevicePixels(16) };
        let mut encoder = gpu.create_command_encoder(gpu::CommandEncoderDesc { name: "test", buffer_count: 1 });
        let mut frame = |atlas: &BladeAtlas| {
            encoder.start();
            atlas.before_frame(&mut encoder);
            let sync = gpu.submit(&mut encoder);
            assert!(gpu.wait_for(&sync, 75_000), "the hang guard expired: the GPU never drew the frame");
            atlas.after_frame(&sync);
        };
        // Made and let go: its slot empty at the frame.
        atlas.get_or_insert_with(&key(1), &mut || Ok(Some((big, Cow::Borrowed(&bytes[..]))))).unwrap();
        atlas.remove(&key(1));
        {
            let state = atlas.0.lock();
            assert!(state.pending.initializations.is_empty() && state.pending.uploads.is_empty(), "nothing left to do to it");
        }
        frame(&atlas);
        // Made, let go, and another taking its slot before the frame: only
        // the other's picture uploaded.
        atlas.get_or_insert_with(&key(2), &mut || Ok(Some((big, Cow::Borrowed(&bytes[..]))))).unwrap();
        atlas.remove(&key(2));
        let tile = atlas.get_or_insert_with(&key(3), &mut || Ok(Some((small, Cow::Borrowed(&bytes[..16 * 16 * 4]))))).unwrap().unwrap();
        {
            let state = atlas.0.lock();
            assert_eq!(state.pending.uploads.len(), 1);
            assert_eq!(state.pending.uploads[0].id, tile.texture_id);
            assert_eq!(state.pending.uploads[0].bounds.size, small);
        }
        frame(&atlas);
        gpu.destroy_command_encoder(&mut encoder);
    }

    /// Pictures replaced one for another (two live thumbnails, each made
    /// again a hundred times; then one picture alone) go round in the
    /// texture they began in: none is made for them, and what was to be
    /// copied into a tile let go before its frame isn't. Needs a GPU
    /// (skipped without one).
    #[test]
    fn pictures_replaced_keep_their_texture() {
        let _one = ONE_GPU.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(gpu) = (unsafe { gpu::Context::init(gpu::ContextDesc { presentation: false, ..Default::default() }) }) else {
            eprintln!("no GPU here: nothing to try");
            return;
        };
        let gpu = Arc::new(gpu);
        let atlas = BladeAtlas::new(&gpu);
        let key = |n| AtlasKey::Image(RenderImageParams { image_id: ImageId(n), frame_index: 0, deep: false });
        // (A thumbnail as a chooser shows one at 2.5x: 160 by 100 points.)
        let size = Size { width: DevicePixels(400), height: DevicePixels(250) };
        let bytes = vec![128u8; 400 * 250 * 4];
        let mut encoder = gpu.create_command_encoder(gpu::CommandEncoderDesc { name: "test", buffer_count: 1 });
        let mut frame = |atlas: &BladeAtlas| {
            encoder.start();
            atlas.before_frame(&mut encoder);
            let sync = gpu.submit(&mut encoder);
            assert!(gpu.wait_for(&sync, 75_000), "the hang guard expired: the GPU never drew the frame");
            atlas.after_frame(&sync);
        };
        let put = |n: usize| atlas.get_or_insert_with(&key(n), &mut || Ok(Some((size, Cow::Borrowed(&bytes[..]))))).unwrap().unwrap();
        // An icon that stays, as a window has: the texture is never empty.
        let small = Size { width: DevicePixels(32), height: DevicePixels(32) };
        atlas.get_or_insert_with(&key(1_000_000), &mut || Ok(Some((small, Cow::Borrowed(&bytes[..32 * 32 * 4]))))).unwrap();
        let (mut a, mut b) = (0, 1);
        put(a);
        put(b);
        frame(&atlas);
        let began = std::time::Instant::now();
        for round in 1..=100 {
            // Each made again, the one before it let go once the new one
            // is shown (as a view's picture is replaced).
            let (na, nb) = (2 * round, 2 * round + 1);
            put(na);
            atlas.remove(&key(a));
            put(nb);
            atlas.remove(&key(b));
            (a, b) = (na, nb);
            if round % 3 == 0 {
                frame(&atlas);
            }
        }
        let took = began.elapsed();
        frame(&atlas);
        {
            let state = atlas.0.lock();
            eprintln!("200 pictures replaced: {} textures made in all, {:.1} µs a picture", state.textures_made, took.as_secs_f64() * 1e6 / 200.0);
            assert_eq!(state.textures_made, 1, "a texture made for pictures that replaced others");
            assert_eq!(state.tiles_by_key.len(), 3, "two pictures and the icon");
        }
        // Made and let go before a frame: nothing of it is copied.
        let t = put(5_000);
        atlas.remove(&key(5_000));
        {
            let state = atlas.0.lock();
            assert!(!state.pending.uploads.iter().any(|u| u.id == t.texture_id && u.bounds == t.bounds), "a tile let go is still to be copied into");
        }
        // One picture alone, replaced by the next before it is let go.
        let mut last = put(6_000);
        for n in 6_001..6_050 {
            let next = put(n);
            atlas.remove(&key(n - 1));
            assert_eq!(next.texture_id, last.texture_id);
            last = next;
        }
        assert_eq!(atlas.0.lock().textures_made, 1);
        frame(&atlas);
        gpu.destroy_command_encoder(&mut encoder);
    }

    /// Puts a square of `side` pixels in the atlas, as `key`.
    #[cfg(all(target_os = "linux", not(gles)))]
    fn put(atlas: &BladeAtlas, key: AtlasKey, side: i32) {
        let pixel = match key.texture_kind() {
            AtlasTextureKind::Monochrome => 1,
            AtlasTextureKind::Polychrome | AtlasTextureKind::Subpixel => 4,
            AtlasTextureKind::Deep => 8,
        };
        let size = Size { width: DevicePixels(side), height: DevicePixels(side) };
        atlas.get_or_insert_with(&key, &mut || Ok(Some((size, Cow::Owned(vec![255; (side * side * pixel) as usize]))))).unwrap();
    }

    #[cfg(all(target_os = "linux", not(gles)))]
    fn picture(n: usize) -> AtlasKey {
        AtlasKey::Image(RenderImageParams { image_id: ImageId(n), frame_index: 0, deep: false })
    }

    #[cfg(all(target_os = "linux", not(gles), debug_assertions))]
    #[test]
    #[ignore = "live: rendering, a Vulkan device (lavapipe will do)"]
    fn a_refused_atlas_picture_releases_its_texture_and_upload_buffer() {
        use gpu::ResourceRefusal::{BufferBind, ImageBind, ImageView};
        alone("platform::blade::blade_atlas::tests::a_refused_atlas_picture_releases_its_texture_and_upload_buffer", |gpu| {
            count();
            let mut kept = Vec::new();
            for refusal in [ImageBind, ImageView, BufferBind] {
                let atlas = BladeAtlas::new(gpu);
                let before = made() - destroyed();
                refusal.once();
                let denied = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| put(&atlas, picture(1), 16)));
                assert!(denied.is_err(), "the driver was to refuse {refusal:?}");
                put(&atlas, picture(1), 16);
                drop(atlas);
                only_one(gpu);
                if made() - destroyed() != before {
                    kept.push(refusal);
                }
            }
            assert!(kept.is_empty(), "the atlas left memory on the GPU after {kept:?}");
        });
    }

    #[cfg(all(target_os = "linux", not(gles), debug_assertions))]
    #[test]
    #[ignore = "live: rendering, a Vulkan device with host memory support"]
    fn a_refused_external_buffer_leaves_the_atlas_able_to_draw() {
        alone("platform::blade::blade_atlas::tests::a_refused_external_buffer_leaves_the_atlas_able_to_draw", |gpu| {
            let Some(page) = gpu.host_alignment().map(|align| align.max(4096) as usize) else {
                eprintln!("this GPU cannot import host memory");
                return;
            };
            let bytes = vec![0u8; page * 2];
            let address = bytes.as_ptr().wrapping_add(bytes.as_ptr().align_offset(page));
            gpu::ResourceRefusal::ExternalTypes.once();
            let denied = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let memory = gpu::Memory::External(gpu::ExternalMemorySource::HostAllocation(address as usize));
                let buffer = gpu.create_buffer(gpu::BufferDesc { name: "external picture", size: page as u64, memory });
                gpu.destroy_buffer(buffer);
            }));
            assert!(denied.is_err());
            put(&BladeAtlas::new(gpu), picture(1), 16);
        });
    }

    /// A program that ends gives back all of the GPU's memory its atlas
    /// took: each kind of glyph and picture, drawn, and what they were
    /// copied from, one of them not copied yet. What isn't is told on
    /// stderr by the GPU's allocator, which is where a person sees it.
    /// Needs a GPU (says so without one).
    #[cfg(all(target_os = "linux", not(gles)))]
    #[test]
    fn a_program_that_ends_leaves_no_gpu_memory_taken() {
        use crate::{FontId, GlyphId, RenderGlyphParams, SubpixelLayout, TextRendering, px};

        alone("platform::blade::blade_atlas::tests::a_program_that_ends_leaves_no_gpu_memory_taken", |gpu| {
            let atlas = BladeAtlas::new(gpu);
            let glyph = |rendering| {
                AtlasKey::Glyph(RenderGlyphParams {
                    font_id: FontId(0),
                    glyph_id: GlyphId(1),
                    font_size: px(12.0),
                    subpixel_variant: Default::default(),
                    scale_factor: 1.0,
                    is_emoji: false,
                    rendering,
                })
            };
            put(&atlas, glyph(TextRendering::Hinted), 16);
            put(&atlas, glyph(TextRendering::Subpixel(SubpixelLayout::Rgb)), 16);
            put(&atlas, picture(1), 16);
            put(&atlas, AtlasKey::Image(RenderImageParams { image_id: ImageId(2), frame_index: 0, deep: true }), 16);
            assert_eq!(atlas.0.lock().textures_made, 4, "a texture for each kind");
            let mut encoder = gpu.create_command_encoder(gpu::CommandEncoderDesc { name: "test", buffer_count: 1 });
            encoder.start();
            atlas.before_frame(&mut encoder);
            let frame = gpu.submit(&mut encoder);
            atlas.after_frame(&frame);
            assert!(gpu.wait_for(&frame, 75_000), "the hang guard expired: the GPU never drew the frame");
            gpu.destroy_command_encoder(&mut encoder);
            put(&atlas, picture(3), 2048);
        });
    }

    /// What the GPU may still be drawing is never given back: a picture let
    /// go as a frame is recorded or once it's submitted, or the whole atlas
    /// (its last window gone, not waited for), while that frame is late.
    /// All of it is, once, when the frame is done. Needs a GPU (says so
    /// without one).
    #[cfg(all(target_os = "linux", not(gles)))]
    #[test]
    fn what_a_late_frame_draws_is_kept_until_it_is_done() {
        alone("platform::blade::blade_atlas::tests::what_a_late_frame_draws_is_kept_until_it_is_done", |gpu| {
            count();
            let atlas = BladeAtlas::new(gpu);
            let mut encoder = gpu.create_command_encoder(gpu::CommandEncoderDesc { name: "test", buffer_count: 2 });
            // (What a window's looper does as the frame is recorded.)
            let mut frame = |meanwhile: &dyn Fn()| {
                encoder.start();
                atlas.before_frame(&mut encoder);
                meanwhile();
                atlas.after_frame(&gpu.submit(&mut encoder));
            };
            put(&atlas, picture(1), 2048);
            put(&atlas, picture(2), 2048);
            let late = gpu.hold_queue();
            frame(&|| atlas.remove(&picture(1)));
            atlas.remove(&picture(2));
            assert_eq!(destroyed(), 0, "pictures the GPU may be drawing");
            gpu.release_queue(late);

            let late = gpu.hold_queue();
            frame(&|| put(&atlas, picture(3), 2048));
            assert_eq!(destroyed(), 2, "the pictures let go, at the next frame");
            drop(atlas);
            assert_eq!(destroyed(), 2, "an atlas the GPU may be drawing from");
            gpu.release_queue(late);
            only_one(gpu);
            assert_eq!(destroyed(), made(), "all it made");
            gpu.destroy_command_encoder(&mut encoder);
        });
    }

    /// A program about to start anew (one window's trouble with the GPU is
    /// enough) doesn't take a late frame for a finished one. It destroys
    /// nothing that frame draws, and doesn't write over what it copies from.
    /// Needs a GPU (says so without one).
    #[cfg(all(target_os = "linux", not(gles)))]
    #[test]
    fn a_program_to_start_anew_keeps_what_a_late_frame_draws() {
        alone("platform::blade::blade_atlas::tests::a_program_to_start_anew_keeps_what_a_late_frame_draws", |gpu| {
            count();
            let atlas = BladeAtlas::new(gpu);
            let mut encoder = gpu.create_command_encoder(gpu::CommandEncoderDesc { name: "test", buffer_count: 2 });
            let mut frame = || {
                encoder.start();
                atlas.before_frame(&mut encoder);
                let frame = gpu.submit(&mut encoder);
                atlas.after_frame(&frame);
                frame
            };
            put(&atlas, picture(1), 2048);
            let late = gpu.hold_queue();
            let first = frame();
            gpu::lose_device();
            let done = gpu.wait_for(&first, 0);
            let had = made();
            put(&atlas, picture(2), 2048);
            let new = made() - had;
            atlas.remove(&picture(1));
            frame();
            let let_go = destroyed();
            drop(atlas);
            assert_eq!(
                (done, new, let_go, destroyed()),
                (false, 2, 0, 0),
                "the late frame done; made for a second picture (its texture, and a buffer to copy it from); destroyed with the first picture, and with the atlas"
            );
            gpu.release_queue(late);
            only_one(gpu);
            assert!(gpu.wait_for(&first, 0), "done once the GPU goes on");
            assert_eq!(destroyed(), made(), "all it made");
            gpu.destroy_command_encoder(&mut encoder);
        });
    }
}
