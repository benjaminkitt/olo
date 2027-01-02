// Doing `if let` gives you nice scoping with passes/encoders
#![allow(irrefutable_let_patterns)]

#[cfg(not(gles))]
use super::once_drawn;
use super::pictures::{Pictures, Target};
use super::{BladeAtlas, BladeContext, blade_context::PipelineCache, keep};
use crate::{
    Background, Bounds, DevicePixels, GpuSpecs, ImageTriangle, MonochromeSprite, Path, Point, PolychromeSprite, PrimitiveBatch, Quad, ScaledPixels, Scene, Sector, Segment, Shadow, Size, Underline,
};
use blade_graphics as gpu;
use blade_util::{BufferBelt, BufferBeltDescriptor};
use bytemuck::{Pod, Zeroable};
use std::sync::{Arc, Mutex};

// (Shorter in tests: one whose GPU stays late waits it out.)
const MAX_FRAME_TIME_MS: u32 = if cfg!(test) { 500 } else { 10000 };

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct GlobalParams {
    viewport_size: [f32; 2],
    premultiplied_alpha: u32,
    pad: u32,
}

impl GlobalParams {
    fn path_source(mut self, path: &Path<ScaledPixels>) -> Self {
        // Bit 1 records the source of the intermediate texture.
        self.pad |= u32::from(path.color.display_p3()) << 1;
        self
    }
}

//Note: we can't use `Bounds` directly here because
// it doesn't implement Pod + Zeroable
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct PodBounds {
    origin: [f32; 2],
    size: [f32; 2],
}

impl From<Bounds<ScaledPixels>> for PodBounds {
    fn from(bounds: Bounds<ScaledPixels>) -> Self {
        Self { origin: [bounds.origin.x.0, bounds.origin.y.0], size: [bounds.size.width.0, bounds.size.height.0] }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct SurfaceParams {
    bounds: PodBounds,
    content_mask: PodBounds,
    /// Olo: RGB from (Y', Cb, Cr, 1), in columns: the picture's matrix
    /// and range (`YuvFrame::rgb_matrix`).
    rgb_from_yuv: [[f32; 4]; 4],
}

/// Olo: a video's picture's two textures (luma; chroma interleaved).
struct YuvPair {
    y: gpu::Texture,
    y_view: gpu::TextureView,
    uv: gpu::Texture,
    uv_view: gpu::TextureView,
}

impl YuvPair {
    fn destroy(self, gpu: &gpu::Context) {
        gpu.destroy_texture_view(self.y_view);
        gpu.destroy_texture(self.y);
        gpu.destroy_texture_view(self.uv_view);
        gpu.destroy_texture(self.uv);
    }
}

/// Olo: a video stream's textures (`Window::paint_yuv`): two pairs used
/// in turn, so a new picture is never written into one the frame before
/// may still be reading; the size and depth they were made for; and the
/// picture last uploaded (by address: a stream's frames are new `Arc`s).
#[derive(Default)]
struct YuvTextures {
    pairs: [Option<YuvPair>; 2],
    current: usize,
    size: (u32, u32),
    deep: bool,
    shown: usize,
    used: bool,
}

#[derive(blade_macros::ShaderData)]
struct ShaderQuadsData {
    globals: GlobalParams,
    b_quads: gpu::BufferPiece,
}

#[derive(blade_macros::ShaderData)]
struct ShaderShadowsData {
    globals: GlobalParams,
    b_shadows: gpu::BufferPiece,
}

#[derive(blade_macros::ShaderData)]
struct ShaderPathRasterizationData {
    globals: GlobalParams,
    b_path_vertices: gpu::BufferPiece,
}

#[derive(blade_macros::ShaderData)]
struct ShaderPathsData {
    globals: GlobalParams,
    t_sprite: gpu::TextureView,
    s_sprite: gpu::Sampler,
    b_path_sprites: gpu::BufferPiece,
}

#[derive(blade_macros::ShaderData)]
struct ShaderUnderlinesData {
    globals: GlobalParams,
    b_underlines: gpu::BufferPiece,
}

#[derive(blade_macros::ShaderData)]
struct ShaderSegmentsData {
    globals: GlobalParams,
    b_segments: gpu::BufferPiece,
}

#[derive(blade_macros::ShaderData)]
struct ShaderSectorsData {
    globals: GlobalParams,
    b_sectors: gpu::BufferPiece,
}

#[derive(blade_macros::ShaderData)]
struct ShaderMonoSpritesData {
    globals: GlobalParams,
    gamma_ratios: [f32; 4],
    grayscale_enhanced_contrast: f32,
    t_sprite: gpu::TextureView,
    s_sprite: gpu::Sampler,
    b_mono_sprites: gpu::BufferPiece,
}

#[derive(blade_macros::ShaderData)]
struct ShaderPolySpritesData {
    globals: GlobalParams,
    t_sprite: gpu::TextureView,
    s_sprite: gpu::Sampler,
    b_poly_sprites: gpu::BufferPiece,
}

fn shaded_sprite(
    target: &Target,
    surface: &crate::PaintSurface,
    opacity: f32,
    globals: GlobalParams,
    s_sprite: gpu::Sampler,
    belt: &mut BufferBelt,
    gpu: &gpu::Context,
) -> ShaderPolySpritesData {
    let (t_sprite, sprite) = target.sprite(surface, opacity);
    // SAFETY: the same packed sprite as in an ordinary picture batch.
    let b_poly_sprites = unsafe { belt.alloc_typed(&[sprite], gpu) };
    ShaderPolySpritesData { globals, s_sprite, t_sprite, b_poly_sprites }
}

#[derive(blade_macros::ShaderData)]
struct ShaderImageTrianglesData {
    globals: GlobalParams,
    t_sprite: gpu::TextureView,
    s_sprite: gpu::Sampler,
    b_image_triangles: gpu::BufferPiece,
}

#[derive(blade_macros::ShaderData)]
struct ShaderSurfacesData {
    globals: GlobalParams,
    surface_locals: SurfaceParams,
    t_y: gpu::TextureView,
    t_cb_cr: gpu::TextureView,
    s_surface: gpu::Sampler,
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[repr(C)]
struct PathSprite {
    bounds: Bounds<ScaledPixels>,
}

#[derive(Clone, Debug)]
#[repr(C)]
struct PathRasterizationVertex {
    xy_position: Point<ScaledPixels>,
    st_position: Point<f32>,
    color: Background,
    bounds: Bounds<ScaledPixels>,
}

pub(super) struct BladePipelines {
    quads: gpu::RenderPipeline,
    shadows: gpu::RenderPipeline,
    path_rasterization: gpu::RenderPipeline,
    paths: gpu::RenderPipeline,
    underlines: gpu::RenderPipeline,
    segments: gpu::RenderPipeline,
    sectors: gpu::RenderPipeline,
    mono_sprites: gpu::RenderPipeline,
    poly_sprites: gpu::RenderPipeline,
    image_triangles: gpu::RenderPipeline,
    surfaces: gpu::RenderPipeline,
}

impl BladePipelines {
    fn new(gpu: &gpu::Context, shader: &gpu::Shader, surface_info: gpu::SurfaceInfo, path_sample_count: u32) -> Self {
        use gpu::ShaderData as _;

        log::info!("Initializing Blade pipelines for surface {:?}", surface_info);
        shader.check_struct_size::<GlobalParams>();
        shader.check_struct_size::<SurfaceParams>();
        shader.check_struct_size::<Quad>();
        shader.check_struct_size::<Shadow>();
        shader.check_struct_size::<PathRasterizationVertex>();
        shader.check_struct_size::<PathSprite>();
        shader.check_struct_size::<Underline>();
        shader.check_struct_size::<Segment>();
        shader.check_struct_size::<Sector>();
        shader.check_struct_size::<MonochromeSprite>();
        shader.check_struct_size::<PolychromeSprite>();
        shader.check_struct_size::<ImageTriangle>();

        // See https://apoorvaj.io/alpha-compositing-opengl-blending-and-premultiplied-alpha/
        let blend_mode = match surface_info.alpha {
            gpu::AlphaMode::Ignored => gpu::BlendState::ALPHA_BLENDING,
            gpu::AlphaMode::PreMultiplied => gpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING,
            gpu::AlphaMode::PostMultiplied => gpu::BlendState::ALPHA_BLENDING,
        };
        let color_targets = &[gpu::ColorTargetState { format: surface_info.format, blend: Some(blend_mode), write_mask: gpu::ColorWrites::default() }];

        // Olo: made side by side (the driver compiles each on the thread
        // that asks; one after another they held a window's opening up
        // ~10 ms).
        let shader = &shader;
        std::thread::scope(|s| {
            // EGL serializes pipeline creation on its one context. Keep
            // that context on the thread that will draw the window.
            macro_rules! compile {
                ($make:expr) => {{
                    #[cfg(gles)]
                    {
                        $make
                    }
                    #[cfg(not(gles))]
                    {
                        s.spawn(move || $make)
                    }
                }};
            }
            #[cfg(gles)]
            let _ = s;
            let quads = compile!({
                gpu.create_render_pipeline(gpu::RenderPipelineDesc {
                    name: "quads",
                    data_layouts: &[&ShaderQuadsData::layout()],
                    vertex: shader.at("vs_quad"),
                    vertex_fetches: &[],
                    primitive: gpu::PrimitiveState { topology: gpu::PrimitiveTopology::TriangleStrip, ..Default::default() },
                    depth_stencil: None,
                    fragment: Some(shader.at("fs_quad")),
                    color_targets,
                    multisample_state: gpu::MultisampleState::default(),
                })
            });
            let shadows = compile!({
                gpu.create_render_pipeline(gpu::RenderPipelineDesc {
                    name: "shadows",
                    data_layouts: &[&ShaderShadowsData::layout()],
                    vertex: shader.at("vs_shadow"),
                    vertex_fetches: &[],
                    primitive: gpu::PrimitiveState { topology: gpu::PrimitiveTopology::TriangleStrip, ..Default::default() },
                    depth_stencil: None,
                    fragment: Some(shader.at("fs_shadow")),
                    color_targets,
                    multisample_state: gpu::MultisampleState::default(),
                })
            });
            let path_rasterization = compile!({
                gpu.create_render_pipeline(gpu::RenderPipelineDesc {
                    name: "path_rasterization",
                    data_layouts: &[&ShaderPathRasterizationData::layout()],
                    vertex: shader.at("vs_path_rasterization"),
                    vertex_fetches: &[],
                    primitive: gpu::PrimitiveState { topology: gpu::PrimitiveTopology::TriangleList, ..Default::default() },
                    depth_stencil: None,
                    fragment: Some(shader.at("fs_path_rasterization")),
                    // The original implementation was using ADDITIVE blende mode,
                    // I don't know why
                    // color_targets: &[gpu::ColorTargetState {
                    //     format: PATH_TEXTURE_FORMAT,
                    //     blend: Some(gpu::BlendState::ADDITIVE),
                    //     write_mask: gpu::ColorWrites::default(),
                    // }],
                    color_targets: &[gpu::ColorTargetState { format: surface_info.format, blend: Some(gpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING), write_mask: gpu::ColorWrites::default() }],
                    multisample_state: gpu::MultisampleState { sample_count: path_sample_count, ..Default::default() },
                })
            });
            let paths = compile!({
                gpu.create_render_pipeline(gpu::RenderPipelineDesc {
                    name: "paths",
                    data_layouts: &[&ShaderPathsData::layout()],
                    vertex: shader.at("vs_path"),
                    vertex_fetches: &[],
                    primitive: gpu::PrimitiveState { topology: gpu::PrimitiveTopology::TriangleStrip, ..Default::default() },
                    depth_stencil: None,
                    fragment: Some(shader.at("fs_path")),
                    color_targets: &[gpu::ColorTargetState {
                        format: surface_info.format,
                        blend: Some(gpu::BlendState { color: gpu::BlendComponent::OVER, alpha: gpu::BlendComponent::ADDITIVE }),
                        write_mask: gpu::ColorWrites::default(),
                    }],
                    multisample_state: gpu::MultisampleState::default(),
                })
            });
            let underlines = compile!({
                gpu.create_render_pipeline(gpu::RenderPipelineDesc {
                    name: "underlines",
                    data_layouts: &[&ShaderUnderlinesData::layout()],
                    vertex: shader.at("vs_underline"),
                    vertex_fetches: &[],
                    primitive: gpu::PrimitiveState { topology: gpu::PrimitiveTopology::TriangleStrip, ..Default::default() },
                    depth_stencil: None,
                    fragment: Some(shader.at("fs_underline")),
                    color_targets,
                    multisample_state: gpu::MultisampleState::default(),
                })
            });
            let segments = compile!({
                gpu.create_render_pipeline(gpu::RenderPipelineDesc {
                    name: "segments",
                    data_layouts: &[&ShaderSegmentsData::layout()],
                    vertex: shader.at("vs_segment"),
                    vertex_fetches: &[],
                    primitive: gpu::PrimitiveState { topology: gpu::PrimitiveTopology::TriangleStrip, ..Default::default() },
                    depth_stencil: None,
                    fragment: Some(shader.at("fs_segment")),
                    color_targets,
                    multisample_state: gpu::MultisampleState::default(),
                })
            });
            let sectors = compile!({
                gpu.create_render_pipeline(gpu::RenderPipelineDesc {
                    name: "sectors",
                    data_layouts: &[&ShaderSectorsData::layout()],
                    vertex: shader.at("vs_sector"),
                    vertex_fetches: &[],
                    primitive: gpu::PrimitiveState { topology: gpu::PrimitiveTopology::TriangleStrip, ..Default::default() },
                    depth_stencil: None,
                    fragment: Some(shader.at("fs_sector")),
                    color_targets,
                    multisample_state: gpu::MultisampleState::default(),
                })
            });
            let mono_sprites = compile!({
                gpu.create_render_pipeline(gpu::RenderPipelineDesc {
                    name: "mono-sprites",
                    data_layouts: &[&ShaderMonoSpritesData::layout()],
                    vertex: shader.at("vs_mono_sprite"),
                    vertex_fetches: &[],
                    primitive: gpu::PrimitiveState { topology: gpu::PrimitiveTopology::TriangleStrip, ..Default::default() },
                    depth_stencil: None,
                    fragment: Some(shader.at("fs_mono_sprite")),
                    color_targets,
                    multisample_state: gpu::MultisampleState::default(),
                })
            });
            let poly_sprites = compile!({
                gpu.create_render_pipeline(gpu::RenderPipelineDesc {
                    name: "poly-sprites",
                    data_layouts: &[&ShaderPolySpritesData::layout()],
                    vertex: shader.at("vs_poly_sprite"),
                    vertex_fetches: &[],
                    primitive: gpu::PrimitiveState { topology: gpu::PrimitiveTopology::TriangleStrip, ..Default::default() },
                    depth_stencil: None,
                    fragment: Some(shader.at("fs_poly_sprite")),
                    color_targets,
                    multisample_state: gpu::MultisampleState::default(),
                })
            });
            let image_triangles = compile!({
                gpu.create_render_pipeline(gpu::RenderPipelineDesc {
                    name: "image-triangles",
                    data_layouts: &[&ShaderImageTrianglesData::layout()],
                    vertex: shader.at("vs_image_triangle"),
                    vertex_fetches: &[],
                    primitive: gpu::PrimitiveState { topology: gpu::PrimitiveTopology::TriangleList, ..Default::default() },
                    depth_stencil: None,
                    fragment: Some(shader.at("fs_image_triangle")),
                    color_targets,
                    multisample_state: gpu::MultisampleState::default(),
                })
            });
            let surfaces = compile!({
                gpu.create_render_pipeline(gpu::RenderPipelineDesc {
                    name: "surfaces",
                    data_layouts: &[&ShaderSurfacesData::layout()],
                    vertex: shader.at("vs_surface"),
                    vertex_fetches: &[],
                    primitive: gpu::PrimitiveState { topology: gpu::PrimitiveTopology::TriangleStrip, ..Default::default() },
                    depth_stencil: None,
                    fragment: Some(shader.at("fs_surface")),
                    color_targets,
                    multisample_state: gpu::MultisampleState::default(),
                })
            });
            #[cfg(not(gles))]
            let made = |p: std::thread::ScopedJoinHandle<gpu::RenderPipeline>| p.join().expect("a pipeline made");
            #[cfg(gles)]
            let made = std::convert::identity;
            Self {
                quads: made(quads),
                shadows: made(shadows),
                path_rasterization: made(path_rasterization),
                paths: made(paths),
                underlines: made(underlines),
                segments: made(segments),
                sectors: made(sectors),
                mono_sprites: made(mono_sprites),
                poly_sprites: made(poly_sprites),
                image_triangles: made(image_triangles),
                surfaces: made(surfaces),
            }
        })
    }
}

pub struct BladeSurfaceConfig {
    pub size: gpu::Extent,
    pub transparent: bool,
}

//Note: we could see some of these fields moved into `BladeContext`
// so that they are shared between windows. E.g. `pipelines`.
// But that is complicated by the fact that pipelines depend on
// the format and alpha mode.
type Acquired = (gpu::Frame, Option<Vec<[i32; 4]>>, Option<Vec<[i32; 4]>>);

/// What one of a swapchain's images holds, for drawing only what a
/// frame needs.
#[derive(Clone, Debug, PartialEq)]
enum Held {
    /// Not known (never drawn, or the swapchain was made again): drawn
    /// whole.
    Nothing,
    /// The window as it was, but for these rectangles (apart), changed
    /// since (none: all of it is as the window is now).
    AllBut(Vec<[i32; 4]>),
}

/// How much of a frame is to be drawn (`BladeRenderer::begin_frame`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum FrameRegion {
    /// No frame can be drawn now.
    None,
    All,
    /// Only these, in device pixels, none over another (the rest is
    /// kept).
    Part(Vec<Bounds<ScaledPixels>>),
}

/// At most this many rectangles a frame draws apart: past it, the two
/// whose joining adds least are joined (each is a scissor the frame's
/// draws are made again for, and app_server is told each).
const MOST_APART: usize = 6;

/// Rectangles (x, y, width, height) joined until none is over another
/// (a thing drawn twice where two overlap would be blended twice), and
/// then until there are at most `MOST_APART`; empty ones dropped.
fn apart(mut rects: Vec<[i32; 4]>) -> Vec<[i32; 4]> {
    let over = |a: &[i32; 4], b: &[i32; 4]| a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3];
    let area = |r: &[i32; 4]| r[2] as i64 * r[3] as i64;
    rects.retain(|r| r[2] > 0 && r[3] > 0);
    loop {
        let mut joined = false;
        'look: for i in 0..rects.len() {
            for j in i + 1..rects.len() {
                if over(&rects[i], &rects[j]) {
                    rects[i] = union(rects[i], rects[j]);
                    rects.swap_remove(j);
                    joined = true;
                    break 'look;
                }
            }
        }
        if joined {
            continue;
        }
        if rects.len() <= MOST_APART {
            return rects;
        }
        let mut best = (0, 1, i64::MAX);
        for i in 0..rects.len() {
            for j in i + 1..rects.len() {
                let added = area(&union(rects[i], rects[j])) - area(&rects[i]) - area(&rects[j]);
                if added < best.2 {
                    best = (i, j, added);
                }
            }
        }
        rects[best.0] = union(rects[best.0], rects[best.1]);
        rects.swap_remove(best.1);
    }
}

/// Whether frames draw only what changed (`OLO_DAMAGE=0`: all of the
/// window every frame, to compare).
pub(crate) fn damage_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("OLO_DAMAGE").map_or(true, |v| v != "0"))
}

fn union(a: [i32; 4], b: [i32; 4]) -> [i32; 4] {
    let (x0, y0) = (a[0].min(b[0]), a[1].min(b[1]));
    let (x1, y1) = ((a[0] + a[2]).max(b[0] + b[2]), (a[1] + a[3]).max(b[1] + b[3]));
    [x0, y0, x1 - x0, y1 - y0]
}

pub struct BladeRenderer {
    gpu: Arc<gpu::Context>,
    surface: gpu::Surface,
    surface_config: gpu::SurfaceConfig,
    command_encoder: gpu::CommandEncoder,
    last_sync_point: Option<gpu::SyncPoint>,
    /// What each of the swapchain's images holds (`Held`).
    images: Vec<Held>,
    /// Olo: the swapchain was let go while the window rested
    /// (`rest`): made again as its next frame begins.
    resting: bool,
    recovery: super::recovery::Recovery,
    /// Olo: when it was made again and how long that took, until that
    /// frame is drawn (said in the log: what a rest costs).
    woke: Option<(std::time::Instant, std::time::Duration)>,
    /// A frame begun (`begin_frame`) and not drawn yet: its image, the
    /// parts of it to draw (None: all), and what changed in it for the
    /// compositor.
    begun: Option<Acquired>,
    /// Olo: the part of the swapchain drawn in: all of it, or less while
    /// it has room to grow (`update_drawable_size_within`).
    drawn: gpu::Extent,
    pipelines: Arc<BladePipelines>,
    pipeline_cache: Arc<Mutex<PipelineCache>>,
    instance_belt: BufferBelt,
    atlas: Arc<BladeAtlas>,
    atlas_sampler: gpu::Sampler,
    /// Olo: made the first time a frame has paths, and dropped when the
    /// window resizes; most windows never draw a path, and these are
    /// window-sized (the multisampled one four times over).
    path_targets: Option<PathTargets>,
    /// Olo: for LCD subpixel glyphs, made the first time a frame has
    /// some (only where the GPU blends with a second source).
    subpixel_sprites: Option<Arc<gpu::RenderPipeline>>,
    rendering_parameters: RenderingParameters,
    /// Olo: the window draws in Display P3 (`Window::set_gamut`):
    /// the shaders convert sRGB's colours into P3's numbers.
    /// Olo: what the window draws in (`set_gamut`): sRGB, Display P3 or
    /// HDR10, as the surface took it.
    gamut: crate::Gamut,
    /// Olo: the window drawn into, to make its surface again when it's
    /// lost (`remake_surface`).
    window: Option<RawHandles>,
    pictures: Pictures,
    /// Olo: each video stream's textures, and the uploads' staging.
    yuv: std::collections::HashMap<u64, YuvTextures>,
    yuv_belt: BufferBelt,
    /// Olo: textures let go this frame, destroyed once the GPU is past
    /// the frame before (the last that used them).
    yuv_retired: Vec<YuvPair>,
    /// Olo: pictures copied straight from their decoder's memory
    /// (`YuvMemory`) this frame and the one before: each imported buffer
    /// and its picture, kept till the GPU is past the frame that copied
    /// from them.
    yuv_importing: Vec<(gpu::Buffer, std::sync::Arc<crate::YuvFrame>)>,
    yuv_imported: Vec<(gpu::Buffer, std::sync::Arc<crate::YuvFrame>)>,
}

/// Olo: a window's raw handles, kept to make its surface again: they
/// stay valid while the window does, which outlives its renderer.
struct RawHandles {
    window: raw_window_handle::RawWindowHandle,
    display: raw_window_handle::RawDisplayHandle,
}

impl raw_window_handle::HasWindowHandle for RawHandles {
    fn window_handle(&self) -> Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError> {
        // SAFETY: the window this was taken from is still there (above).
        Ok(unsafe { raw_window_handle::WindowHandle::borrow_raw(self.window) })
    }
}

impl raw_window_handle::HasDisplayHandle for RawHandles {
    fn display_handle(&self) -> Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError> {
        // SAFETY: as for the window.
        Ok(unsafe { raw_window_handle::DisplayHandle::borrow_raw(self.display) })
    }
}

/// Olo: the pipelines for a surface like `info`, from the context's
/// cache (made the first time).
fn shared_pipelines(gpu: &gpu::Context, cache: &Mutex<PipelineCache>, info: gpu::SurfaceInfo, path_sample_count: u32) -> Arc<BladePipelines> {
    let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, set)) = cache.sets.iter().find(|(key, _)| *key == (info, path_sample_count)) {
        return set.clone();
    }
    let shader = cache.shader(gpu);
    let set = Arc::new(BladePipelines::new(gpu, &shader, info, path_sample_count));
    cache.sets.push(((info, path_sample_count), set.clone()));
    set
}

impl BladeRenderer {
    /// Olo: draw in Display P3 (`on`) or sRGB from the next frame, the
    /// swapchain made again in that colour space (Mesa's WSI tells the
    /// compositor); whether it is (a surface not offering P3: sRGB).
    /// Olo: draw in `gamut` (`Window::set_gamut`), where the surface
    /// offers it; whether it does.
    pub fn set_gamut(&mut self, gamut: crate::Gamut) -> bool {
        let space = match gamut {
            crate::Gamut::DisplayP3 => gpu::ColorSpace::DisplayP3,
            crate::Gamut::Hdr10 => gpu::ColorSpace::Hdr10,
            crate::Gamut::Srgb => gpu::ColorSpace::Srgb,
        };
        if space != self.surface_config.color_space {
            self.surface_config.color_space = space;
            self.resting = false;
            self.reconfigure_swapchain();
        }
        if gamut != crate::Gamut::Srgb {
            log::info!("asked to draw in {gamut:?}: {}", if self.gamut == gamut { "drawing in it" } else { "the surface doesn't offer it, sRGB" });
        }
        self.gamut == gamut
    }

    pub fn new<I: raw_window_handle::HasWindowHandle + raw_window_handle::HasDisplayHandle>(context: &BladeContext, window: &I, config: BladeSurfaceConfig) -> anyhow::Result<Self> {
        let surface_config = gpu::SurfaceConfig {
            size: config.size,
            usage: gpu::TextureUsage::TARGET,
            display_sync: gpu::DisplaySync::Recent,
            color_space: gpu::ColorSpace::Srgb,
            allow_exclusive_full_screen: false,
            transparent: config.transparent,
        };
        let surface = context.gpu.create_surface_configured(window, surface_config).map_err(|err| anyhow::anyhow!("Failed to create surface: {err:?}"))?;
        let handles = window.window_handle().ok().zip(window.display_handle().ok()).map(|(w, d)| RawHandles { window: w.as_raw(), display: d.as_raw() });
        Ok(Self::with_surface(context, surface, surface_config, handles))
    }

    /// `new`, its surface made and configured.
    fn with_surface(context: &BladeContext, surface: gpu::Surface, surface_config: gpu::SurfaceConfig, window: Option<RawHandles>) -> Self {
        let command_encoder = context.gpu.create_command_encoder(gpu::CommandEncoderDesc { name: "main", buffer_count: 2 });
        let rendering_parameters = RenderingParameters::from_env(context);
        let pipelines = shared_pipelines(&context.gpu, &context.pipelines, surface.info(), rendering_parameters.path_sample_count);
        let instance_belt = BufferBelt::new(BufferBeltDescriptor {
            memory: gpu::Memory::Shared,
            min_chunk_size: 0x1000,
            alignment: 0x40, // Vulkan `minStorageBufferOffsetAlignment` on Intel Xe
        });
        let atlas = context.atlas.clone();
        let atlas_sampler =
            context.gpu.create_sampler(gpu::SamplerDesc { name: "path rasterization sampler", mag_filter: gpu::FilterMode::Linear, min_filter: gpu::FilterMode::Linear, ..Default::default() });

        Self {
            gpu: Arc::clone(&context.gpu),
            surface,
            surface_config,
            command_encoder,
            last_sync_point: None,
            images: Vec::new(),
            resting: false,
            recovery: Default::default(),
            woke: None,
            begun: None,
            drawn: surface_config.size,
            pipelines,
            pipeline_cache: context.pipelines.clone(),
            instance_belt,
            atlas,
            atlas_sampler,
            path_targets: None,
            subpixel_sprites: None,
            rendering_parameters,
            gamut: crate::Gamut::Srgb,
            window,
            pictures: Pictures::default(),
            yuv: std::collections::HashMap::new(),
            yuv_belt: BufferBelt::new(BufferBeltDescriptor { memory: gpu::Memory::Upload, min_chunk_size: 0x100000, alignment: 0x40 }),
            yuv_retired: Vec::new(),
            yuv_importing: Vec::new(),
            yuv_imported: Vec::new(),
        }
    }

    /// Olo: each video picture painted this frame (`paint_yuv`) whose
    /// stream doesn't have it yet, uploaded into the stream's next pair of
    /// textures (made, at its size and depth, the first time); streams not
    /// painted let go.
    fn upload_yuv(&mut self, scene: &Scene) {
        for t in self.yuv.values_mut() {
            t.used = false;
        }
        let gpu = self.gpu.clone();
        let make = |name: &'static str, format: gpu::TextureFormat, (w, h): (u32, u32), encoder: &mut gpu::CommandEncoder| {
            let texture = gpu.create_texture(gpu::TextureDesc {
                name,
                format,
                size: gpu::Extent { width: w.max(1), height: h.max(1), depth: 1 },
                array_layer_count: 1,
                mip_level_count: 1,
                sample_count: 1,
                dimension: gpu::TextureDimension::D2,
                usage: gpu::TextureUsage::COPY | gpu::TextureUsage::RESOURCE,
                external: None,
            });
            encoder.init_texture(texture);
            let view = gpu.create_texture_view(texture, gpu::TextureViewDesc { name, format, dimension: gpu::ViewDimension::D2, subresources: &Default::default() });
            (texture, view)
        };
        let mut uploads: Vec<(gpu::BufferPiece, u32, gpu::Texture, (u32, u32))> = Vec::new();
        for surface in &scene.surfaces {
            let crate::SurfaceFrame::Video(f) = &surface.frame else { continue };
            let at = std::sync::Arc::as_ptr(f) as usize;
            let t = self.yuv.entry(f.stream).or_default();
            t.used = true;
            if t.size != (f.width, f.height) || t.deep != f.deep {
                for pair in t.pairs.iter_mut().filter_map(Option::take) {
                    self.yuv_retired.push(pair);
                }
                (t.size, t.deep, t.shown) = ((f.width, f.height), f.deep, 0);
            }
            if t.shown == at {
                continue;
            }
            let bytes = if f.deep { 2 } else { 1 };
            let (cw, ch) = f.chroma_size();
            let (row_y, row_uv) = ((f.width * bytes) as usize, (cw * 2 * bytes) as usize);
            let ((luma, pitch_y), (chroma, pitch_uv)) = (f.luma(), f.chroma());
            // (Each plane's rows there, at their pitch.)
            let holds = |len: usize, pitch: usize, row: usize, rows: u32| rows > 0 && pitch >= row && len >= pitch * (rows as usize - 1) + row;
            if !holds(luma.len(), pitch_y, row_y, f.height) || !holds(chroma.len(), pitch_uv, row_uv, ch) {
                continue;
            }
            let next = if t.pairs[t.current].is_some() { (t.current + 1) % 2 } else { t.current };
            if t.pairs[next].is_none() {
                let (yf, uvf) = if f.deep { (gpu::TextureFormat::R16Unorm, gpu::TextureFormat::Rg16Unorm) } else { (gpu::TextureFormat::R8Unorm, gpu::TextureFormat::Rg8Unorm) };
                let (y, y_view) = make("video luma", yf, (f.width, f.height), &mut self.command_encoder);
                let (uv, uv_view) = make("video chroma", uvf, (cw, ch), &mut self.command_encoder);
                t.pairs[next] = Some(YuvPair { y, y_view, uv, uv_view });
            }
            let pair = t.pairs[next].as_ref().expect("made");
            // In its decoder's memory: that memory imported, and copied
            // from by the GPU (the processor copies nothing); else (or the
            // import refused) staged as planes are.
            let imported = f.memory.as_ref().and_then(|m| self.gpu.import_host_buffer("video picture", m.ptr(), m.len() as u64).map(|buffer| (buffer, m.y.0 as u64, m.uv.0 as u64)));
            let (y, uv) = match imported {
                Some((buffer, at_y, at_uv)) => {
                    self.yuv_importing.push((buffer, std::sync::Arc::clone(f)));
                    (gpu::BufferPiece { buffer, offset: at_y }, gpu::BufferPiece { buffer, offset: at_uv })
                }
                None => {
                    (self.yuv_belt.alloc_bytes(&luma[..pitch_y * (f.height as usize - 1) + row_y], &self.gpu), self.yuv_belt.alloc_bytes(&chroma[..pitch_uv * (ch as usize - 1) + row_uv], &self.gpu))
                }
            };
            uploads.push((y, pitch_y as u32, pair.y, (f.width, f.height)));
            uploads.push((uv, pitch_uv as u32, pair.uv, (cw, ch)));
            (t.current, t.shown) = (next, at);
        }
        if !uploads.is_empty() {
            let mut transfers = self.command_encoder.transfer("video pictures");
            for (data, row, texture, (w, h)) in uploads {
                transfers.copy_buffer_to_texture(data, row, gpu::TexturePiece { texture, mip_level: 0, array_layer: 0, origin: [0, 0, 0] }, gpu::Extent { width: w, height: h, depth: 1 });
            }
        }
        // Streams not painted this frame: their textures let go.
        let gone: Vec<u64> = self.yuv.iter().filter(|(_, t)| !t.used).map(|(k, _)| *k).collect();
        for k in gone {
            if let Some(mut t) = self.yuv.remove(&k) {
                self.yuv_retired.extend(t.pairs.iter_mut().filter_map(Option::take));
            }
        }
    }

    /// Olo: after the frame: the uploads' staging kept till the GPU is
    /// past it, and the textures let go destroyed (the GPU is past the
    /// frame before, the last that drew them).
    fn after_yuv(&mut self, sync_point: &gpu::SyncPoint) {
        self.yuv_belt.flush(sync_point);
        for pair in self.yuv_retired.drain(..) {
            pair.destroy(&self.gpu);
        }
        // The frame before's imports (the GPU is past it): their buffers
        // destroyed, their pictures (and decoders' memory) let go.
        release_video_imports(&self.gpu, self.yuv_imported.drain(..));
        self.yuv_imported = std::mem::take(&mut self.yuv_importing);
    }

    /// Olo: the window's surface was lost (its compositor went away and
    /// came back, an upgrade among it: Telegram panicked on it): a new
    /// one on the same window, at most every 2 s; the lost one kept if
    /// none can be made.
    fn remake_surface(&mut self) {
        if !self.recovery.remake(std::time::Instant::now()) {
            return;
        }
        if !self.wait_for_gpu() {
            return;
        }
        let Some(window) = &self.window else { return };
        // A replacement EGL window can fail during configuration.
        // Keep the old owner until the replacement is ready to draw.
        #[cfg(all(gles, target_os = "linux"))]
        let replacement = self.gpu.create_surface_configured(window, self.surface_config);
        #[cfg(not(all(gles, target_os = "linux")))]
        let replacement = self.gpu.create_surface(window);
        let surface = match replacement {
            Ok(s) => s,
            Err(e) => {
                self.recovery.presented(gpu::PresentStatus::SurfaceLost);
                log::warn!("the window's surface is lost and can't be made again ({e:?})");
                return;
            }
        };
        let before = self.surface.info();
        self.gpu.destroy_surface(&mut self.surface);
        self.resting = false;
        #[cfg(not(all(gles, target_os = "linux")))]
        let surface = {
            let mut surface = surface;
            self.gpu.reconfigure_surface(&mut surface, self.surface_config);
            surface
        };
        self.surface = surface;
        self.surface_changed(before);
    }

    fn surface_changed(&mut self, before: gpu::SurfaceInfo) {
        self.images.clear();
        self.recovery.reconfigure = self.surface.invalid_extent();
        let info = self.surface.info();
        if info != before {
            self.pipelines = shared_pipelines(&self.gpu, &self.pipeline_cache, info, self.rendering_parameters.path_sample_count);
            self.subpixel_sprites = None;
            self.destroy_path_targets();
        }
        self.gamut = match self.surface.color_space() {
            gpu::ColorSpace::DisplayP3 => crate::Gamut::DisplayP3,
            gpu::ColorSpace::Hdr10 => crate::Gamut::Hdr10,
            _ => crate::Gamut::Srgb,
        };
    }

    /// Waits for the last frame, however late it is. False: the program is
    /// to start anew (`gpu::device_lost`) and the GPU may still be drawing
    /// that frame, so nothing it is drawn with can be let go.
    #[must_use]
    fn wait_for_gpu(&mut self) -> bool {
        let Some(last_sp) = &self.last_sync_point else { return true };
        let mut told = false;
        loop {
            match self.gpu.wait(last_sp, MAX_FRAME_TIME_MS) {
                gpu::WaitStatus::Done | gpu::WaitStatus::Lost => break,
                // (As when a swapchain can't be waited for.)
                gpu::WaitStatus::Failed => gpu::lose_device(),
                gpu::WaitStatus::Pending => {}
            }
            if !std::mem::replace(&mut told, true) {
                log::error!("GPU hung");
                #[cfg(target_os = "linux")]
                if self.gpu.device_information().driver_name == "radv" {
                    log::error!("there's a known bug with amdgpu/radv, try setting ZED_PATH_SAMPLE_COUNT=0 as a workaround");
                    log::error!("if that helps you're running into https://github.com/zed-industries/zed/issues/26143");
                }
                log::error!("your device information is: {:?}", self.gpu.device_information());
            }
            if gpu::device_lost() {
                return false;
            }
        }
        self.last_sync_point = None;
        true
    }

    pub fn update_drawable_size(&mut self, size: Size<DevicePixels>) {
        self.update_drawable_size_impl(size, false);
    }

    /// Olo: drawn at `size` in a swapchain of at least `room` (each
    /// bigger): a window being resized gets room to grow, so the sizes it
    /// goes through cost nothing (a swapchain made is new GPU memory,
    /// 10 ms and more for a big one on Apple's GPU, every frame of a
    /// resize). It shows only its part (`drawn`, the viewport's source).
    pub fn update_drawable_size_within(&mut self, size: Size<DevicePixels>, room: Size<DevicePixels>) {
        let (w, h) = (size.width.0.max(0) as u32, size.height.0.max(0) as u32);
        let fits = self.surface_config.size.width >= w && self.surface_config.size.height >= h;
        let roomy = self.surface_config.size.width >= room.width.0 as u32 && self.surface_config.size.height >= room.height.0 as u32;
        if !(fits && roomy) {
            let room = Size { width: DevicePixels(room.width.0.max(size.width.0)), height: DevicePixels(room.height.0.max(size.height.0)) };
            self.update_drawable_size_impl(room, false);
        }
        self.drawn = gpu::Extent { width: w, height: h, depth: 1 };
    }

    /// Olo: how much memory the swapchain's images take, each (four
    /// bytes a pixel).
    pub fn image_bytes(&self) -> u64 {
        u64::from(self.surface_config.size.width) * u64::from(self.surface_config.size.height) * 4
    }

    /// Olo: the window rests (nothing drawn for a while): its
    /// swapchain's images are given back, all but the one the compositor
    /// shows (which is the compositor's to keep), and made again as its
    /// next frame begins (`wake`). An idle window filling a 5K display
    /// held three or four images of 50 MiB each whether or not it drew;
    /// twelve such windows, 2.1 GiB (2026-11-16). The atlas gives back what
    /// it keeps to copy pictures from as well.
    pub fn rest(&mut self) {
        if self.resting || self.begun.is_some() || !self.wait_for_gpu() {
            return;
        }
        self.gpu.release_surface(&mut self.surface);
        self.images.clear();
        #[cfg(not(gles))]
        self.atlas.rest();
        self.recovery.reconfigure = false;
        self.resting = true;
    }

    /// Olo: a rested window is about to be used (the keyboard or the
    /// pointer came to it): its swapchain made again now, ahead of the
    /// frame that will want it.
    pub fn wake_now(&mut self) {
        if self.resting {
            self.wake();
            // (Not a frame's cost: said with the next frame all the same.)
        }
    }

    /// Olo: a frame is wanted of a window that rested: its swapchain made
    /// again (new images: its first frame draws all of it).
    fn wake(&mut self) {
        if !std::mem::take(&mut self.resting) {
            return;
        }
        let t = std::time::Instant::now();
        self.reconfigure_swapchain();
        self.woke = Some((t, t.elapsed()));
    }

    /// Olo: the part of the swapchain drawn in (the window's size).
    pub fn drawn_size(&self) -> Size<DevicePixels> {
        Size { width: DevicePixels(self.drawn.width as i32), height: DevicePixels(self.drawn.height as i32) }
    }

    /// Olo: whether the swapchain is bigger than what's drawn (room left
    /// from a resize).
    pub fn has_room(&self) -> bool {
        self.surface_config.size.width > self.drawn.width || self.surface_config.size.height > self.drawn.height
    }

    /// Like `update_drawable_size` but skips the check that the size has changed. This is useful in
    /// cases like restoring a window from minimization where the size is the same but the
    /// renderer's swap chain needs to be recreated.
    #[cfg_attr(any(target_os = "macos", target_os = "linux", target_os = "freebsd"), allow(dead_code))]
    pub fn update_drawable_size_even_if_unchanged(&mut self, size: Size<DevicePixels>) {
        self.update_drawable_size_impl(size, true);
    }

    fn update_drawable_size_impl(&mut self, size: Size<DevicePixels>, always_resize: bool) {
        let gpu_size = gpu::Extent { width: size.width.0.max(0) as u32, height: size.height.0.max(0) as u32, depth: 1 };

        self.drawn = gpu_size;
        if always_resize || gpu_size != self.surface_config.size {
            self.surface_config.size = gpu_size;
            if !self.wait_for_gpu() {
                return;
            }
            // (A resting one stays so, at its new size: made as it wakes.)
            if !self.resting {
                let before = self.surface.info();
                self.gpu.reconfigure_surface(&mut self.surface, self.surface_config);
                self.surface_changed(before);
            }
            self.images.clear();
            self.destroy_path_targets();
        }
    }

    pub fn sprite_atlas(&self) -> &Arc<super::SharedTiles> {
        self.atlas.shared()
    }

    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub fn gpu_specs(&self) -> GpuSpecs {
        let info = self.gpu.device_information();

        GpuSpecs { is_software_emulated: info.is_software_emulated, device_name: info.device_name.clone(), driver_name: info.driver_name.clone(), driver_info: info.driver_info.clone() }
    }

    #[profiling::function]
    fn draw_paths_to_intermediate(&mut self, paths: &[Path<ScaledPixels>], width: f32, height: f32) {
        let targets = self.path_targets();
        self.command_encoder.init_texture(targets.texture);
        if let Some((msaa_texture, _)) = targets.msaa {
            self.command_encoder.init_texture(msaa_texture);
        }

        let target = if let Some((_, msaa_view)) = targets.msaa {
            gpu::RenderTarget { view: msaa_view, init_op: gpu::InitOp::Clear(gpu::TextureColor::TransparentBlack), finish_op: gpu::FinishOp::ResolveTo(targets.view) }
        } else {
            gpu::RenderTarget { view: targets.view, init_op: gpu::InitOp::Clear(gpu::TextureColor::TransparentBlack), finish_op: gpu::FinishOp::Store }
        };
        if let mut pass = self.command_encoder.render("rasterize paths", gpu::RenderTargetSet { colors: &[target], depth_stencil: None }) {
            let globals = GlobalParams { viewport_size: [width, height], premultiplied_alpha: 0, pad: 0 };
            let mut encoder = pass.with(&self.pipelines.path_rasterization);

            let mut vertices = Vec::new();
            for path in paths {
                vertices.extend(path.vertices.iter().map(|v| PathRasterizationVertex { xy_position: v.xy_position, st_position: v.st_position, color: path.color, bounds: path.clipped_bounds() }));
            }
            let vertex_buf = unsafe { self.instance_belt.alloc_typed(&vertices, &self.gpu) };
            encoder.bind(0, &ShaderPathRasterizationData { globals, b_path_vertices: vertex_buf });
            encoder.draw(0, vertices.len() as u32, 0, 1);
        }
    }

    pub fn destroy(&mut self) {
        if !self.wait_for_gpu() {
            keep(&self.gpu);
            // (The GPU may still be copying a video's pictures from their
            // decoder's memory, which would be given back with these.)
            std::mem::forget(std::mem::take(&mut self.yuv_imported));
            std::mem::forget(std::mem::take(&mut self.yuv_importing));
            return;
        }
        self.pictures.destroy(&self.gpu);
        {
            let pairs: Vec<YuvPair> = self.yuv.drain().flat_map(|(_, mut t)| t.pairs.iter_mut().filter_map(Option::take).collect::<Vec<_>>()).chain(self.yuv_retired.drain(..)).collect();
            for pair in pairs {
                pair.destroy(&self.gpu);
            }
            release_video_imports(&self.gpu, self.yuv_imported.drain(..).chain(self.yuv_importing.drain(..)));
            self.yuv_belt.destroy(&self.gpu);
        }
        // (The atlas is the context's, kept for the next window.)
        self.gpu.destroy_sampler(self.atlas_sampler);
        self.instance_belt.destroy(&self.gpu);
        self.gpu.destroy_command_encoder(&mut self.command_encoder);
        // (The pipelines are the context's, kept for the next window.)
        self.gpu.destroy_surface(&mut self.surface);
        self.destroy_path_targets();
    }

    /// Whether this GPU can draw LCD subpixel glyphs.
    pub fn supports_subpixel_text(&self) -> bool {
        self.gpu.capabilities().dual_source_blending
    }

    /// Makes the pipeline for LCD subpixel glyphs, if needed and possible.
    fn prepare_subpixel_sprites(&mut self, scene: &Scene) {
        use gpu::ShaderData as _;
        if self.subpixel_sprites.is_some() || !self.supports_subpixel_text() || !scene.has_glyphs_of(crate::AtlasTextureKind::Subpixel) {
            return;
        }
        let info = self.surface.info();
        let cache = self.pipeline_cache.clone();
        let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, pipeline)) = cache.subpixel.iter().find(|(format, _)| *format == info.format) {
            self.subpixel_sprites = Some(pipeline.clone());
            return;
        }
        let source = format!("enable dual_source_blending;\n{}\n{}", include_str!("shaders.wgsl"), include_str!("subpixel.wgsl"));
        let Ok(shader) = self.gpu.try_create_shader(gpu::ShaderDesc { source: &source }) else {
            log::error!("the LCD subpixel glyph shader didn't compile");
            return;
        };
        let pipeline = Arc::new(self.gpu.create_render_pipeline(gpu::RenderPipelineDesc {
            name: "subpixel-sprites",
            data_layouts: &[&ShaderMonoSpritesData::layout()],
            vertex: shader.at("vs_mono_sprite"),
            vertex_fetches: &[],
            primitive: gpu::PrimitiveState { topology: gpu::PrimitiveTopology::TriangleStrip, ..Default::default() },
            depth_stencil: None,
            fragment: Some(shader.at("fs_subpixel_sprite")),
            color_targets: &[gpu::ColorTargetState {
                format: info.format,
                blend: Some(gpu::BlendState {
                    color: gpu::BlendComponent { src_factor: gpu::BlendFactor::One, dst_factor: gpu::BlendFactor::OneMinusSrc1, operation: gpu::BlendOperation::Add },
                    alpha: gpu::BlendComponent { src_factor: gpu::BlendFactor::One, dst_factor: gpu::BlendFactor::OneMinusSrc1Alpha, operation: gpu::BlendOperation::Add },
                }),
                write_mask: gpu::ColorWrites::default(),
            }],
            multisample_state: gpu::MultisampleState::default(),
        }));
        cache.subpixel.push((info.format, pipeline.clone()));
        self.subpixel_sprites = Some(pipeline);
    }

    /// The textures paths are drawn into, made if not yet.
    fn path_targets(&mut self) -> PathTargets {
        if let Some(targets) = self.path_targets {
            return targets;
        }
        let format = self.surface.info().format;
        let size = self.surface_config.size;
        let targets = PathTargets::new(&self.gpu, format, size, self.rendering_parameters.path_sample_count);
        self.path_targets = Some(targets);
        targets
    }

    fn destroy_path_targets(&mut self) {
        if let Some(targets) = self.path_targets.take() {
            targets.destroy(&self.gpu);
        }
    }

    /// Olo: recreates the swapchain in place on the existing `VkSurfaceKHR`
    /// when the compositor invalidates it without changing the window's size.
    fn reconfigure_swapchain(&mut self) {
        if !self.wait_for_gpu() {
            return;
        }
        let before = self.surface.info();
        self.gpu.reconfigure_surface(&mut self.surface, self.surface_config);
        self.surface_changed(before);
    }

    pub fn retry_after(&self) -> Option<std::time::Duration> {
        (!gpu::device_lost() && !self.surface.invalid_extent()).then(|| self.recovery.wait(std::time::Instant::now()))
    }

    // Each image keeps its last contents. Paint just what changed since
    // we last used that image, or everything after a replacement.
    fn acquire(&mut self, damage: Option<&[Bounds<ScaledPixels>]>) -> Option<Acquired> {
        self.wake();
        if self.recovery.waiting_for_remake() {
            self.remake_surface();
            if self.recovery.waiting_for_remake() {
                return None;
            }
        }
        let frame = super::recovery::acquire(|again| {
            if again || self.recovery.reconfigure {
                self.reconfigure_swapchain();
            }
            let frame = self.surface.acquire_frame();
            self.recovery.reconfigure = frame.is_out_of_date() || self.surface.invalid_extent();
            (!frame.is_out_of_date()).then_some(frame)
        })?;
        if gpu::device_lost() || self.surface.invalid_extent() {
            return None;
        }
        if frame.is_lost() {
            self.images.clear();
            self.recovery.presented(gpu::PresentStatus::SurfaceLost);
            self.remake_surface();
            return None;
        }
        if frame.is_suboptimal() {
            self.recovery.reconfigure = true;
        }
        let (width, height) = (self.surface_config.size.width as i32, self.surface_config.size.height as i32);
        // (Whole pixels first: two apart can meet once rounded out.)
        let changed = damage.filter(|_| damage_enabled()).map(|rects| {
            apart(
                rects
                    .iter()
                    .map(|d| {
                        let (x0, y0) = ((d.origin.x.0.floor() as i32).clamp(0, width), (d.origin.y.0.floor() as i32).clamp(0, height));
                        let (x1, y1) = (((d.origin.x.0 + d.size.width.0).ceil() as i32).clamp(0, width), ((d.origin.y.0 + d.size.height.0).ceil() as i32).clamp(0, height));
                        [x0, y0, x1 - x0, y1 - y0]
                    })
                    .collect(),
            )
        });
        let Some(index) = frame.image_index() else {
            self.images.clear();
            return Some((frame, None, None));
        };
        let index = index as usize;
        if self.images.len() <= index {
            self.images.resize(index + 1, Held::Nothing);
        }
        // Every image misses what this frame changes, on top of what it
        // missed already.
        for image in &mut self.images {
            *image = match (std::mem::replace(image, Held::Nothing), &changed) {
                (Held::AllBut(mut missing), Some(now)) => {
                    missing.extend_from_slice(now);
                    Held::AllBut(apart(missing))
                }
                _ => Held::Nothing,
            };
        }
        let part = match std::mem::replace(&mut self.images[index], Held::AllBut(Vec::new())) {
            Held::AllBut(missing) => Some(missing),
            Held::Nothing => None,
        };
        let shown = changed.filter(|_| part.is_some());
        Some((frame, part, shown))
    }

    /// Begins a frame that shows `damage` (what changed since the last
    /// one; None: everything): how much of it is to be drawn. The scene
    /// then handed to [`Self::draw`] need hold no more than that.
    pub fn begin_frame(&mut self, damage: Option<&[Bounds<ScaledPixels>]>) -> FrameRegion {
        if gpu::device_lost() {
            return FrameRegion::None;
        }
        if self.begun.is_none() {
            self.begun = self.acquire(damage);
        }
        match &self.begun {
            None => FrameRegion::None,
            Some((_, Some(parts), _)) => FrameRegion::Part(
                parts
                    .iter()
                    .map(|p| Bounds { origin: crate::point(ScaledPixels(p[0] as f32), ScaledPixels(p[1] as f32)), size: crate::size(ScaledPixels(p[2] as f32), ScaledPixels(p[3] as f32)) })
                    .collect(),
            ),
            _ => FrameRegion::All,
        }
    }

    /// Draws `scene` and presents it; returns `false` when no image was
    /// presented (device lost, surface lost, or swapchain out of date).
    pub fn draw(&mut self, scene: &Scene) -> bool {
        // Olo: nothing to draw with (a driver reset); the program starts
        // anew at the end of this turn of its loop.
        if gpu::device_lost() {
            self.begun = None;
            return false;
        }
        let Some((frame, part, shown)) = self.begun.take().or_else(|| self.acquire(None)) else { return false };
        self.prepare_subpixel_sprites(scene);
        self.command_encoder.start();
        if super::gpu_timings() {
            // (The passes of the frame this command buffer last drew.)
            let t = self.command_encoder.timings();
            if !t.is_empty() {
                let total: std::time::Duration = t.iter().map(|(_, d)| *d).sum();
                let passes: Vec<String> = t.iter().map(|(n, d)| format!("{n} {:.3}", d.as_secs_f64() * 1e3)).collect();
                // What this frame fills: its quads' area, in screens.
                let screen = (self.surface_config.size.width * self.surface_config.size.height).max(1) as f64;
                let area = |b: &Bounds<ScaledPixels>| (b.size.width.0 * b.size.height.0).max(0.0) as f64;
                let quads: f64 = scene.quads.iter().map(|q| area(&q.bounds.intersect(&q.content_mask.bounds))).sum::<f64>() / screen;
                let big: Vec<String> = scene
                    .quads
                    .iter()
                    .filter(|q| area(&q.bounds.intersect(&q.content_mask.bounds)) > screen * 0.05)
                    .map(|q| {
                        let b = q.bounds.intersect(&q.content_mask.bounds);
                        format!(
                            "[{:.0}×{:.0} at {:.0},{:.0} order {} {:?} alpha {:.7}{}]",
                            b.size.width.0,
                            b.size.height.0,
                            b.origin.x.0,
                            b.origin.y.0,
                            q.order,
                            q.background.tag,
                            q.background.solid.a,
                            if q.corner_radii != crate::Corners::default() || q.border_widths != crate::Edges::default() {
                                format!(" radii {:?} borders {:?}", q.corner_radii, q.border_widths)
                            } else {
                                String::new()
                            }
                        )
                    })
                    .collect();
                eprintln!(
                    "olo gpu frame {:.3} ms: {} | quads {} ({quads:.2} screens) sprites {} {}",
                    total.as_secs_f64() * 1e3,
                    passes.join(", "),
                    scene.quads.len(),
                    scene.glyph_count() + scene.polychrome_sprites.len(),
                    big.join(" ")
                );
            }
        }
        self.atlas.before_frame(&mut self.command_encoder);
        self.upload_yuv(scene);
        self.pictures.prepare(scene, &self.gpu, &mut self.command_encoder, &mut self.instance_belt);

        // Each part has its own scissor. They don't overlap, so nothing
        // is blended twice.
        let scissor: Option<Vec<gpu::ScissorRect>> = part.map(|parts| parts.iter().map(|&[x, y, w, h]| gpu::ScissorRect { x, y, w: w.max(0) as u32, h: h.max(0) as u32 }).collect());
        macro_rules! each_part {
            ($encoder:ident, $draw:expr) => {
                match &scissor {
                    Some(rects) => {
                        for rect in rects {
                            $encoder.set_scissor_rect(rect);
                            $draw;
                        }
                    }
                    None => {
                        $draw;
                    }
                }
            };
        }
        let globals = GlobalParams {
            viewport_size: [self.surface_config.size.width as f32, self.surface_config.size.height as f32],
            premultiplied_alpha: match self.surface.info().alpha {
                gpu::AlphaMode::Ignored | gpu::AlphaMode::PostMultiplied => 0,
                gpu::AlphaMode::PreMultiplied => 1,
            },
            // (Bit 0: the window draws in Display P3; bit 2, in HDR10.)
            pad: match self.gamut {
                crate::Gamut::DisplayP3 => 1,
                crate::Gamut::Hdr10 => 4,
                crate::Gamut::Srgb => 0,
            },
        };

        let target = |init_op| gpu::RenderTarget { view: frame.texture_view(), init_op, finish_op: gpu::FinishOp::Store };
        let mut pass = match &scissor {
            // Only Vulkan identifies a previously presented image.
            // Keep its contents outside the rectangles we draw again.
            #[cfg(all(not(gles), any(vulkan, windows, target_os = "linux", target_os = "android", target_os = "freebsd")))]
            Some(rects) => {
                self.command_encoder.init_texture_kept(frame.texture());
                let mut pass = self.command_encoder.render("main", gpu::RenderTargetSet { colors: &[target(gpu::InitOp::Load)], depth_stencil: None });
                for rect in rects.iter().filter(|r| r.w > 0 && r.h > 0) {
                    pass.clear_rect(rect);
                }
                pass
            }
            _ => {
                self.command_encoder.init_texture(frame.texture());
                let clear = gpu::InitOp::Clear(gpu::TextureColor::TransparentBlack);
                self.command_encoder.render("main", gpu::RenderTargetSet { colors: &[target(clear)], depth_stencil: None })
            }
        };

        profiling::scope!("render pass");
        let mut next_picture = 0;
        for batch in scene.batches() {
            match batch {
                PrimitiveBatch::Quads(quads) => {
                    let instance_buf = unsafe { self.instance_belt.alloc_typed(quads, &self.gpu) };
                    let mut encoder = pass.with(&self.pipelines.quads);
                    encoder.bind(0, &ShaderQuadsData { globals, b_quads: instance_buf });
                    each_part!(encoder, encoder.draw(0, 4, 0, quads.len() as u32));
                }
                PrimitiveBatch::Shadows(shadows) => {
                    let instance_buf = unsafe { self.instance_belt.alloc_typed(shadows, &self.gpu) };
                    let mut encoder = pass.with(&self.pipelines.shadows);
                    encoder.bind(0, &ShaderShadowsData { globals, b_shadows: instance_buf });
                    each_part!(encoder, encoder.draw(0, 4, 0, shadows.len() as u32));
                }
                PrimitiveBatch::Paths(paths) => {
                    let Some(first_path) = paths.first() else {
                        continue;
                    };
                    drop(pass);
                    self.draw_paths_to_intermediate(paths, self.surface_config.size.width as f32, self.surface_config.size.height as f32);
                    let path_view = self.path_targets().view;
                    pass = self.command_encoder.render(
                        "main",
                        gpu::RenderTargetSet { colors: &[gpu::RenderTarget { view: frame.texture_view(), init_op: gpu::InitOp::Load, finish_op: gpu::FinishOp::Store }], depth_stencil: None },
                    );
                    let mut encoder = pass.with(&self.pipelines.paths);
                    // When copying paths from the intermediate texture to the drawable,
                    // each pixel must only be copied once, in case of transparent paths.
                    //
                    // If all paths have the same draw order, then their bounds are all
                    // disjoint, so we can copy each path's bounds individually. If this
                    // batch combines different draw orders, we perform a single copy
                    // for a minimal spanning rect.
                    let sprites = if paths.last().unwrap().order == first_path.order {
                        paths.iter().map(|path| PathSprite { bounds: path.clipped_bounds() }).collect()
                    } else {
                        let mut bounds = first_path.clipped_bounds();
                        for path in paths.iter().skip(1) {
                            bounds = bounds.union(&path.clipped_bounds());
                        }
                        vec![PathSprite { bounds }]
                    };
                    let instance_buf = unsafe { self.instance_belt.alloc_typed(&sprites, &self.gpu) };
                    encoder.bind(0, &ShaderPathsData { globals: globals.path_source(first_path), t_sprite: path_view, s_sprite: self.atlas_sampler, b_path_sprites: instance_buf });
                    each_part!(encoder, encoder.draw(0, 4, 0, sprites.len() as u32));
                }
                PrimitiveBatch::Underlines(underlines) => {
                    let instance_buf = unsafe { self.instance_belt.alloc_typed(underlines, &self.gpu) };
                    let mut encoder = pass.with(&self.pipelines.underlines);
                    encoder.bind(0, &ShaderUnderlinesData { globals, b_underlines: instance_buf });
                    each_part!(encoder, encoder.draw(0, 4, 0, underlines.len() as u32));
                }
                PrimitiveBatch::Segments(segments) => {
                    let instance_buf = unsafe { self.instance_belt.alloc_typed(segments, &self.gpu) };
                    let mut encoder = pass.with(&self.pipelines.segments);
                    encoder.bind(0, &ShaderSegmentsData { globals, b_segments: instance_buf });
                    each_part!(encoder, encoder.draw(0, 4, 0, segments.len() as u32));
                }
                PrimitiveBatch::Sectors(sectors) => {
                    let instance_buf = unsafe { self.instance_belt.alloc_typed(sectors, &self.gpu) };
                    let mut encoder = pass.with(&self.pipelines.sectors);
                    encoder.bind(0, &ShaderSectorsData { globals, b_sectors: instance_buf });
                    each_part!(encoder, encoder.draw(0, 4, 0, sectors.len() as u32));
                }
                PrimitiveBatch::MonochromeSprites { texture_id, sprites } => {
                    let tex_info = self.atlas.get_texture_info(texture_id);
                    // (Copied run by run from the views' kept drawings, each
                    // glyph put in place on its way: the frame holds no
                    // copy of them.)
                    let count = sprites.len();
                    let instance_buf = self.instance_belt.alloc((count * std::mem::size_of::<crate::scene::MonochromeSprite>()) as u64, &self.gpu);
                    let to = instance_buf.data() as *mut crate::scene::MonochromeSprite;
                    let mut at = 0;
                    sprites.pieces(|piece| match piece {
                        crate::scene::Piece::AsIs(list) => {
                            debug_assert!(at + list.len() <= count);
                            // SAFETY: the belt gave room for `count`, and the pieces are `count` glyphs.
                            unsafe { std::ptr::copy_nonoverlapping(list.as_ptr(), to.add(at), list.len()) };
                            at += list.len();
                        }
                        crate::scene::Piece::One(glyph) => {
                            debug_assert!(at < count);
                            // SAFETY: as above.
                            unsafe { std::ptr::write_unaligned(to.add(at), glyph) };
                            at += 1;
                        }
                    });
                    let pipeline = match &self.subpixel_sprites {
                        Some(subpixel) if texture_id.kind == crate::AtlasTextureKind::Subpixel => &**subpixel,
                        _ => &self.pipelines.mono_sprites,
                    };
                    let mut encoder = pass.with(pipeline);
                    encoder.bind(
                        0,
                        &ShaderMonoSpritesData {
                            globals,
                            gamma_ratios: self.rendering_parameters.gamma_ratios,
                            grayscale_enhanced_contrast: self.rendering_parameters.grayscale_enhanced_contrast,
                            t_sprite: tex_info.raw_view,
                            s_sprite: self.atlas_sampler,
                            b_mono_sprites: instance_buf,
                        },
                    );
                    each_part!(encoder, encoder.draw(0, 4, 0, count as u32));
                }
                PrimitiveBatch::PolychromeSprites { texture_id, sprites } => {
                    let tex_info = self.atlas.get_texture_info(texture_id);
                    let instance_buf = unsafe { self.instance_belt.alloc_typed(sprites, &self.gpu) };
                    let mut encoder = pass.with(&self.pipelines.poly_sprites);
                    encoder.bind(0, &ShaderPolySpritesData { globals, t_sprite: tex_info.raw_view, s_sprite: self.atlas_sampler, b_poly_sprites: instance_buf });
                    each_part!(encoder, encoder.draw(0, 4, 0, sprites.len() as u32));
                }
                PrimitiveBatch::ImageTriangles { texture_id, triangles } => {
                    let tex_info = self.atlas.get_texture_info(texture_id);
                    let instance_buf = unsafe { self.instance_belt.alloc_typed(triangles, &self.gpu) };
                    let mut encoder = pass.with(&self.pipelines.image_triangles);
                    encoder.bind(0, &ShaderImageTrianglesData { globals, t_sprite: tex_info.raw_view, s_sprite: self.atlas_sampler, b_image_triangles: instance_buf });
                    each_part!(encoder, encoder.draw(0, 3, 0, triangles.len() as u32));
                }
                PrimitiveBatch::Surfaces(surfaces) => {
                    for surface in surfaces {
                        match &surface.frame {
                            crate::SurfaceFrame::Paint(_, opacity) => {
                                let target = &self.pictures.targets[next_picture];
                                next_picture += 1;
                                let mut draw = pass.with(&self.pipelines.poly_sprites);
                                draw.bind(0, &shaded_sprite(target, surface, *opacity, globals, self.atlas_sampler, &mut self.instance_belt, &self.gpu));
                                each_part!(draw, draw.draw(0, 4, 0, 1));
                            }
                            crate::SurfaceFrame::Video(frame) => {
                                let Some(pair) = self.yuv.get(&frame.stream).and_then(|t| t.pairs[t.current].as_ref()) else {
                                    continue;
                                };
                                let mut draw = pass.with(&self.pipelines.surfaces);
                                draw.bind(
                                    0,
                                    &ShaderSurfacesData {
                                        globals,
                                        surface_locals: SurfaceParams { bounds: surface.bounds.into(), content_mask: surface.content_mask.bounds.into(), rgb_from_yuv: frame.rgb_matrix() },
                                        t_y: pair.y_view,
                                        t_cb_cr: pair.uv_view,
                                        s_surface: self.atlas_sampler,
                                    },
                                );
                                each_part!(draw, draw.draw(0, 4, 0, 1));
                            }
                        }
                    }
                }
            }
        }
        drop(pass);

        if let Some(shown) = shown {
            self.command_encoder.set_present_damage(&shown);
        }
        self.command_encoder.present(frame);
        let sync_point = self.gpu.submit(&mut self.command_encoder);

        profiling::scope!("finish");
        self.instance_belt.flush(&sync_point);
        self.atlas.after_frame(&sync_point);

        if self.wait_for_gpu() {
            self.after_yuv(&sync_point);
            self.pictures.release(&self.gpu);
        }
        self.last_sync_point = Some(sync_point);
        let present_status = self.command_encoder.take_present_status();
        // Olo: the first frame after a rest, from its swapchain's making
        // to its last GPU work done.
        if let Some((at, made)) = self.woke.take() {
            log::info!(
                "a rested window's swapchain was made again: {}×{} in {:.1} ms, {:.1} ms before its next frame was done",
                self.surface_config.size.width,
                self.surface_config.size.height,
                made.as_secs_f64() * 1e3,
                at.elapsed().as_secs_f64() * 1e3
            );
        }
        if gpu::device_lost() {
            return false;
        }
        if self.recovery.presented(present_status) {
            return true;
        }
        self.images.clear();
        self.remake_surface();
        false
    }
}

#[derive(Clone, Copy)]
struct PathTargets {
    texture: gpu::Texture,
    view: gpu::TextureView,
    msaa: Option<(gpu::Texture, gpu::TextureView)>,
}

impl PathTargets {
    fn new(gpu: &gpu::Context, format: gpu::TextureFormat, size: gpu::Extent, samples: u32) -> Self {
        let target = render_target(gpu, "path intermediate", format, size, 1, gpu::TextureUsage::COPY | gpu::TextureUsage::RESOURCE);
        let msaa = (samples > 1).then(|| render_target(gpu, "path intermediate msaa", format, size, samples, gpu::TextureUsage::empty()).keep());
        let (texture, view) = target.keep();
        Self { texture, view, msaa }
    }

    fn destroy(self, gpu: &gpu::Context) {
        destroy_target(gpu, (self.texture, self.view));
        if let Some(msaa) = self.msaa {
            destroy_target(gpu, msaa);
        }
    }
}

/// A broken allocator can leave Vulkan holding a decoder's page even
/// after the last frame and buffer are gone. Keep those pictures with
/// the device until the process ends.
fn release_video_imports(gpu: &Arc<gpu::Context>, imports: impl Iterator<Item = (gpu::Buffer, Arc<crate::YuvFrame>)>) {
    let mut retained = false;
    for (buffer, picture) in imports {
        if !gpu.release_buffer(buffer) {
            std::mem::forget(picture);
            retained = true;
        }
    }
    if retained {
        keep(gpu);
    }
}

/// Blade returns plain handles. Give each one back if a later allocation
/// fails before a frame or a picture takes ownership.
pub(super) struct Allocation<'a, T> {
    gpu: &'a gpu::Context,
    value: Option<T>,
    destroy: fn(&gpu::Context, T),
}

impl<T> Allocation<'_, T> {
    pub(super) fn keep(mut self) -> T {
        self.value.take().unwrap()
    }

    pub(super) fn handle(&self) -> T
    where
        T: Copy,
    {
        self.value.unwrap()
    }
}

impl<T> Drop for Allocation<'_, T> {
    fn drop(&mut self) {
        if let Some(value) = self.value.take() {
            (self.destroy)(self.gpu, value);
        }
    }
}

pub(super) fn render_target<'a>(
    gpu: &'a gpu::Context,
    name: &str,
    format: gpu::TextureFormat,
    size: gpu::Extent,
    sample_count: u32,
    usage: gpu::TextureUsage,
) -> Allocation<'a, (gpu::Texture, gpu::TextureView)> {
    let texture = gpu.create_texture(gpu::TextureDesc {
        name,
        format,
        size,
        array_layer_count: 1,
        mip_level_count: 1,
        sample_count,
        dimension: gpu::TextureDimension::D2,
        usage: gpu::TextureUsage::TARGET | usage,
        external: None,
    });
    with_texture_view(gpu, texture, name, format)
}

/// The texture needs an owner even if Vulkan refuses its view.
pub(super) fn with_texture_view<'a>(gpu: &'a gpu::Context, texture: gpu::Texture, name: &str, format: gpu::TextureFormat) -> Allocation<'a, (gpu::Texture, gpu::TextureView)> {
    let held = Allocation { gpu, value: Some(texture), destroy: |gpu, t| gpu.destroy_texture(t) };
    let view = gpu.create_texture_view(texture, gpu::TextureViewDesc { name, format, dimension: gpu::ViewDimension::D2, subresources: &Default::default() });
    Allocation { gpu, value: Some((held.keep(), view)), destroy: destroy_target }
}

pub(super) fn destroy_target(gpu: &gpu::Context, (texture, view): (gpu::Texture, gpu::TextureView)) {
    gpu.destroy_texture_view(view);
    gpu.destroy_texture(texture);
}

/// A set of parameters that can be set using a corresponding environment variable.
struct RenderingParameters {
    // Env var: ZED_PATH_SAMPLE_COUNT
    // workaround for https://github.com/zed-industries/zed/issues/26143
    path_sample_count: u32,

    // Env var: ZED_FONTS_GAMMA
    // Allowed range [1.0, 2.2], other values are clipped
    // Default: 1.8
    gamma_ratios: [f32; 4],
    // Env var: ZED_FONTS_GRAYSCALE_ENHANCED_CONTRAST
    // Allowed range: [0.0, ..), other values are clipped
    // Default: 1.0
    grayscale_enhanced_contrast: f32,
}

impl RenderingParameters {
    fn from_env(context: &BladeContext) -> Self {
        use std::env;

        let path_sample_count =
            env::var("ZED_PATH_SAMPLE_COUNT").ok().and_then(|v| v.parse().ok()).or_else(|| [4, 2, 1].into_iter().find(|&n| (context.gpu.capabilities().sample_count_mask & n) != 0)).unwrap_or(1);
        let gamma = env::var("ZED_FONTS_GAMMA").ok().and_then(|v| v.parse().ok()).unwrap_or(1.8_f32).clamp(1.0, 2.2);
        let gamma_ratios = Self::get_gamma_ratios(gamma);
        let grayscale_enhanced_contrast = env::var("ZED_FONTS_GRAYSCALE_ENHANCED_CONTRAST").ok().and_then(|v| v.parse().ok()).unwrap_or(1.0_f32).max(0.0);

        Self { path_sample_count, gamma_ratios, grayscale_enhanced_contrast }
    }

    // Gamma ratios for brightening/darkening edges for better contrast
    // https://github.com/microsoft/terminal/blob/1283c0f5b99a2961673249fa77c6b986efb5086c/src/renderer/atlas/dwrite.cpp#L50
    fn get_gamma_ratios(gamma: f32) -> [f32; 4] {
        const GAMMA_INCORRECT_TARGET_RATIOS: [[f32; 4]; 13] = [
            [0.0000 / 4.0, 0.0000 / 4.0, 0.0000 / 4.0, 0.0000 / 4.0],   // gamma = 1.0
            [0.0166 / 4.0, -0.0807 / 4.0, 0.2227 / 4.0, -0.0751 / 4.0], // gamma = 1.1
            [0.0350 / 4.0, -0.1760 / 4.0, 0.4325 / 4.0, -0.1370 / 4.0], // gamma = 1.2
            [0.0543 / 4.0, -0.2821 / 4.0, 0.6302 / 4.0, -0.1876 / 4.0], // gamma = 1.3
            [0.0739 / 4.0, -0.3963 / 4.0, 0.8167 / 4.0, -0.2287 / 4.0], // gamma = 1.4
            [0.0933 / 4.0, -0.5161 / 4.0, 0.9926 / 4.0, -0.2616 / 4.0], // gamma = 1.5
            [0.1121 / 4.0, -0.6395 / 4.0, 1.1588 / 4.0, -0.2877 / 4.0], // gamma = 1.6
            [0.1300 / 4.0, -0.7649 / 4.0, 1.3159 / 4.0, -0.3080 / 4.0], // gamma = 1.7
            [0.1469 / 4.0, -0.8911 / 4.0, 1.4644 / 4.0, -0.3234 / 4.0], // gamma = 1.8
            [0.1627 / 4.0, -1.0170 / 4.0, 1.6051 / 4.0, -0.3347 / 4.0], // gamma = 1.9
            [0.1773 / 4.0, -1.1420 / 4.0, 1.7385 / 4.0, -0.3426 / 4.0], // gamma = 2.0
            [0.1908 / 4.0, -1.2652 / 4.0, 1.8650 / 4.0, -0.3476 / 4.0], // gamma = 2.1
            [0.2031 / 4.0, -1.3864 / 4.0, 1.9851 / 4.0, -0.3501 / 4.0], // gamma = 2.2
        ];

        const NORM13: f32 = ((0x10000 as f64) / (255.0 * 255.0) * 4.0) as f32;
        const NORM24: f32 = ((0x100 as f64) / (255.0) * 4.0) as f32;

        let index = ((gamma * 10.0).round() as usize).clamp(10, 22) - 10;
        let ratios = GAMMA_INCORRECT_TARGET_RATIOS[index];

        [ratios[0] * NORM13, ratios[1] * NORM24, ratios[2] * NORM13, ratios[3] * NORM24]
    }
}

#[cfg(all(test, not(gles)))]
#[path = "p3_tests.rs"]
mod p3_tests;

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(all(target_os = "linux", not(gles)))]
    use crate::platform::blade::alone::{alone, buffers_destroyed, count, destroyed, end_kept, made, only_one, with_no_more_threads};

    /// Rectangles a frame draws apart: those over one another joined,
    /// never more than `MOST_APART`, the two joined each time the ones
    /// that add least, and everything given still covered.
    #[test]
    fn rectangles_apart_cover_all_and_never_overlap() {
        // A line typed in, the status line far below: two.
        assert_eq!(apart(vec![[30, 120, 400, 33], [0, 1700, 2000, 32]]), vec![[30, 120, 400, 33], [0, 1700, 2000, 32]]);
        // Two over each other: one; an empty one: gone.
        assert_eq!(apart(vec![[0, 0, 10, 10], [5, 5, 10, 10], [50, 50, 0, 7]]), vec![[0, 0, 15, 15]]);
        let mut seed = 99u64;
        let mut next = |n: i32| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((seed >> 33) % n as u64) as i32
        };
        for _ in 0..300 {
            let given: Vec<[i32; 4]> = (0..1 + next(14)).map(|_| [next(900), next(700), 1 + next(120), 1 + next(80)]).collect();
            let got = apart(given.clone());
            assert!(got.len() <= MOST_APART, "{got:?}");
            let over = |a: &[i32; 4], b: &[i32; 4]| a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3];
            for (i, a) in got.iter().enumerate() {
                assert!(got[i + 1..].iter().all(|b| !over(a, b)), "{got:?}");
            }
            for g in &given {
                assert!(got.iter().any(|r| r[0] <= g[0] && r[1] <= g[1] && g[0] + g[2] <= r[0] + r[2] && g[1] + g[3] <= r[1] + r[3]), "{g:?} not in {got:?}");
            }
        }
    }

    /// An overlay in front of a saver, an opaque surface in the middle,
    /// and a light that only shows where the surface is behind it.
    #[test]
    #[ignore = "live: rendering, a Vulkan device (lavapipe will do)"]
    #[cfg(not(gles))]
    fn a_shaded_picture_keeps_its_own_depth_and_its_place_in_the_window() {
        use crate::{ContentMask, PaintSurface, ShadeBlend, ShadeDraw, ShadePicture, SurfaceFrame, point, size};

        let Ok(context) = BladeContext::new() else { return };
        let mut renderer = OffscreenRenderer::new(&context);
        const SHADER: &str = r#"
            var<storage, read> b_scene: array<vec4f>;
            @vertex fn surface(@builtin(vertex_index) n: u32) -> @builtin(position) vec4f {
                return vec4f(4.0 * vec2f(f32(n & 1u), f32(n >> 1u)) - 1.0, 0.5, 1.0);
            }
            @fragment fn paint() -> @location(0) vec4f { return b_scene[0]; }
            struct Light { @builtin(frag_depth) z: f32, @location(0) ink: vec4f }
            @fragment fn lamp(@builtin(position) p: vec4f) -> Light {
                return Light(select(0.8, 0.2, p.x < 3.0), b_scene[1]);
            }
        "#;
        let rect = |x: f32, w: f32| Bounds { origin: point(ScaledPixels(x), ScaledPixels(0.0)), size: size(ScaledPixels(w), ScaledPixels(6.0)) };
        let scene = |width, red| {
            let mut scene = Scene::default();
            let bounds = rect(0.0, 12.0);
            let paper = |bounds, hex| Quad { bounds, content_mask: ContentMask { bounds }, background: crate::solid_background(crate::rgb(hex)), ..Default::default() };
            scene.insert_primitive(paper(bounds, 0));
            let picture = ShadePicture {
                shader: SHADER,
                data: Box::new([[red, 0.0, 0.0, 1.0], [0.0, 1.0, 0.0, 1.0]]),
                draws: Box::new([
                    ShadeDraw { vertex: "surface", fragment: "paint", count: 3, blend: ShadeBlend::Opaque },
                    ShadeDraw { vertex: "surface", fragment: "lamp", count: 3, blend: ShadeBlend::Additive },
                ]),
            };
            scene.insert_primitive(PaintSurface { order: 0, bounds: rect(2.0, width), content_mask: ContentMask { bounds: rect(3.0, 7.0) }, frame: SurfaceFrame::Paint(Arc::new(picture), 1.0) });
            scene.insert_primitive(paper(rect(5.0, 1.0), 0x0000ff));
            scene.finish();
            scene
        };
        let mut was = scene(7.0, 0.0);
        for (width, red) in [(7.0, 1.0), (9.0, 0.0)] {
            let next = scene(width, red);
            let mut damage = Vec::new();
            assert!(next.changed_since(&was, &mut damage));
            assert_eq!(damage, [rect(3.0, (width - 1.0).min(7.0))]);
            let frame = renderer.record(&next, 12, 6);
            let picture = read_back(&context.gpu, frame).unwrap();
            let image = image::load_from_memory(&picture.png).unwrap().to_rgba8();
            let pixel = |x| image.get_pixel(x, 3).0;
            let r = (red * 255.0) as u8;
            assert_eq!(pixel(2), [0, 0, 0, 255]);
            assert_eq!(pixel(3), [r, 255, 0, 255]);
            assert_eq!(pixel(5), [0, 0, 255, 255]);
            assert_eq!(pixel(6), [r, 0, 0, 255]);
            was = next;
        }
    }

    #[test]
    #[ignore = "live: rendering, a Vulkan device (lavapipe will do)"]
    #[cfg(not(gles))]
    fn overlapping_translucent_paths_blend_each_stroke_once() {
        use crate::{ContentMask, point, px, size, solid_background};

        let context = BladeContext::new().expect("a Vulkan device for the offscreen check");
        let mut renderer = OffscreenRenderer::new(&context);
        let mut drawing = Scene::recording();
        let bounds = Bounds::new(Point::default(), size(px(12.), px(8.)));
        let clip = bounds.scale(1.);
        drawing.insert_primitive(Quad { bounds: clip, content_mask: ContentMask { bounds: clip }, background: solid_background(crate::black()), ..Default::default() });
        for x in [0., 4.] {
            let mut path = Path::new(point(px(x), px(0.)));
            path.line_to(point(px(x + 8.), px(0.)));
            path.line_to(point(px(x + 8.), px(8.)));
            path.line_to(point(px(x), px(8.)));
            path.content_mask = ContentMask { bounds };
            path.color = solid_background(crate::rgba(0xffffff80));
            drawing.insert_primitive(path.scale(1.));
        }
        drawing.seal();
        let mut scene = Scene::default();
        scene.append(&drawing, Point::default(), &clip);
        scene.finish();
        let frame = renderer.record(&scene, 12, 8);
        let picture = read_back(&context.gpu, frame).unwrap();
        let image = image::load_from_memory(&picture.png).unwrap().to_rgba8();
        // Half-white over black is 128. The second pass brings it to 192.
        for (x, want) in [(2, 128), (6, 192), (10, 128)] {
            let got = image.get_pixel(x, 3).0;
            assert!(got[..3].iter().all(|c| c.abs_diff(want) <= 2), "x={x}, got {got:?}, expected {want}");
        }
    }

    // At Paint's 1.75× display scale a 64-pixel tile can cover 140
    // device pixels. Some pixel centres land exactly between two texels.
    // Rebuilding an unchanged tile in a new atlas slot moved those edges.
    #[test]
    #[ignore = "live: rendering, a Vulkan device (lavapipe will do)"]
    #[cfg(not(gles))]
    fn nearest_pixels_keep_their_edges_when_the_atlas_entry_moves() {
        use crate::{AtlasKey, ContentMask, ImageId, PlatformAtlas as _, RenderImageParams, point, size};

        let Ok(context) = BladeContext::new() else {
            println!("not tried: no Vulkan device here");
            return;
        };
        let mut renderer = OffscreenRenderer::new(&context);
        let mut scene = Scene::default();
        // These are the tile positions in a 976 × 648 pt Paint window.
        let cases = [(868, 140, false), (1289, 140, false), (727, 141, false), (5, 64, false), (389, 140, true)];
        let top = 577;
        let pixels = (0..64 * 64).flat_map(|p| if (p / 64 + p % 64) % 2 == 0 { [255u8; 4] } else { [0; 4] }).collect::<Vec<_>>();
        for (i, (left, side, grayscale)) in cases.into_iter().enumerate() {
            let key = AtlasKey::Image(RenderImageParams { image_id: ImageId(i + 1), frame_index: 0, deep: false });
            let tile = renderer.atlas.get_or_insert_with(&key, &mut || Ok(Some((size(DevicePixels(64), DevicePixels(64)), pixels.as_slice().into())))).unwrap().unwrap();
            let edge = ScaledPixels(side as f32);
            let bounds = Bounds { origin: point(ScaledPixels(left as f32), ScaledPixels(top as f32)), size: size(edge, edge) };
            scene.insert_primitive(Quad { bounds, content_mask: ContentMask { bounds }, background: crate::solid_background(crate::rgb(0)), ..Default::default() });
            scene.insert_primitive(PolychromeSprite { order: 0, nearest: 1, grayscale, opacity: 1.0, bounds, content_mask: ContentMask { bounds }, corner_radii: Default::default(), tile });
        }
        scene.finish();
        let frame = renderer.record(&scene, 1708, 1134);
        let picture = read_back(&context.gpu, frame).unwrap();
        let image = image::load_from_memory(&picture.png).unwrap().to_rgba8();
        for (left, side, grayscale) in cases {
            let texel = |v: u32| (2 * v + 1) * 64 / (2 * side);
            for y in 0..side {
                for x in 0..side {
                    let expected = if (texel(x) + texel(y)) % 2 == 0 { [255; 4] } else { [0, 0, 0, 255] };
                    assert_eq!(image.get_pixel(left + x, top + y).0, expected, "left {left}, pixel ({x}, {y}), grayscale {grayscale}");
                }
            }
        }
    }

    /// What is drawn offscreen comes back in its PNG as the colours it was given, as a
    /// window shows them: a light panel's and a dark ink's. (Fault: drawn into an sRGB
    /// texture, every colour came back lighter, the ink (19, 26, 38) as (77, 90, 108), so
    /// an agent judged its pin by a picture paler than the person's.)
    #[test]
    #[ignore = "live: rendering, a Vulkan device (lavapipe will do)"]
    #[cfg(not(gles))]
    fn a_colour_drawn_offscreen_comes_back_as_it_was_given() {
        let Ok(context) = BladeContext::new() else {
            println!("not tried: no Vulkan device here");
            return;
        };
        let mut renderer = OffscreenRenderer::new(&context);
        let mut scene = Scene::default();
        for (i, hex) in [0xdbe3ee, 0x131a26].into_iter().enumerate() {
            let bounds = Bounds { origin: crate::point(ScaledPixels(i as f32 * 4.0), ScaledPixels(0.0)), size: Size { width: ScaledPixels(4.0), height: ScaledPixels(8.0) } };
            scene.insert_primitive(Quad { bounds, content_mask: crate::ContentMask { bounds }, background: crate::solid_background(crate::rgb(hex)), ..Default::default() });
        }
        scene.finish();
        let (tx, rx) = std::sync::mpsc::channel();
        renderer.draw(&scene, Size { width: DevicePixels(8), height: DevicePixels(8) }, Box::new(move |got| drop(tx.send(got))));
        let picture = rx.recv_timeout(std::time::Duration::from_secs(5)).expect("read back in time").expect("drawn");
        let image = image::load_from_memory(&picture.png).expect("a PNG").to_rgba8();
        assert_eq!((image.get_pixel(1, 4).0, image.get_pixel(6, 4).0), ([0xdb, 0xe3, 0xee, 0xff], [0x13, 0x1a, 0x26, 0xff]));
    }

    #[cfg(all(target_os = "linux", not(gles)))]
    fn context(gpu: &Arc<gpu::Context>) -> BladeContext {
        BladeContext { gpu: Arc::clone(gpu), pipelines: Arc::default(), atlas: Arc::new(BladeAtlas::new(gpu)) }
    }

    /// Draws a red picture from the atlas beside a small scene of its own
    /// (`ShadePicture`), eight pixels square. What comes back is received.
    #[cfg(all(target_os = "linux", not(gles)))]
    fn start(renderer: &mut OffscreenRenderer) -> std::sync::mpsc::Receiver<Result<crate::OffscreenPicture, String>> {
        start_with_limit(renderer, None)
    }

    #[cfg(all(target_os = "linux", not(gles)))]
    fn start_with_limit(renderer: &mut OffscreenRenderer, limit: Option<u32>) -> std::sync::mpsc::Receiver<Result<crate::OffscreenPicture, String>> {
        use crate::{AtlasKey, ContentMask, ImageId, PaintSurface, PlatformAtlas as _, RenderImageParams, ShadeBlend, ShadeDraw, ShadePicture, SurfaceFrame, point, size};

        const SHADER: &str = r#"
            var<storage, read> b_scene: array<vec4f>;
            @vertex fn all(@builtin(vertex_index) n: u32) -> @builtin(position) vec4f {
                return vec4f(4.0 * vec2f(f32(n & 1u), f32(n >> 1u)) - 1.0, 0.5, 1.0);
            }
            @fragment fn paint() -> @location(0) vec4f { return b_scene[0]; }
        "#;
        let red = AtlasKey::Image(RenderImageParams { image_id: ImageId(1), frame_index: 0, deep: false });
        let pixels = || Ok(Some((size(DevicePixels(4), DevicePixels(8)), [0, 0, 255, 255].repeat(32).into())));
        let tile = renderer.atlas.get_or_insert_with(&red, &mut || pixels()).unwrap().unwrap();
        let half = |x| Bounds { origin: point(ScaledPixels(x), ScaledPixels(0.0)), size: size(ScaledPixels(4.0), ScaledPixels(8.0)) };
        let mut scene = Scene::default();
        let (bounds, content_mask) = (half(0.0), ContentMask { bounds: half(0.0) });
        scene.insert_primitive(PolychromeSprite { order: 0, nearest: 1, grayscale: false, opacity: 1.0, bounds, content_mask, corner_radii: Default::default(), tile });
        let draws = Box::new([ShadeDraw { vertex: "all", fragment: "paint", count: 3, blend: ShadeBlend::Opaque }]);
        let green = ShadePicture { shader: SHADER, data: Box::new([[0.0, 1.0, 0.0, 1.0]]), draws };
        scene.insert_primitive(PaintSurface { order: 0, bounds: half(4.0), content_mask: ContentMask { bounds: half(4.0) }, frame: SurfaceFrame::Paint(Arc::new(green), 1.0) });
        scene.finish();
        let (tx, rx) = std::sync::mpsc::channel();
        if limit.is_some() {
            renderer.gpu.refuse_memory_after(limit);
        }
        renderer.draw(&scene, size(DevicePixels(8), DevicePixels(8)), Box::new(move |got| drop(tx.send(got))));
        if limit.is_some() {
            renderer.gpu.refuse_memory(false);
        }
        rx
    }

    #[cfg(all(target_os = "linux", not(gles)))]
    fn draw(renderer: &mut OffscreenRenderer) -> Result<crate::OffscreenPicture, String> {
        start(renderer).recv().expect("told how it went")
    }

    /// A program's last frame, one the GPU is late with, is told as that.
    /// Then its window goes, and the program's last hold on the atlas with
    /// it, while the GPU may still be drawing it: all it is drawn with is
    /// kept until it's done, and given back then, once.
    #[cfg(all(target_os = "linux", not(gles)))]
    #[test]
    #[ignore = "live: rendering, a Vulkan device (lavapipe will do)"]
    fn a_late_offscreen_frame_keeps_what_it_is_drawn_with() {
        alone("platform::blade::blade_renderer::tests::a_late_offscreen_frame_keeps_what_it_is_drawn_with", |gpu| {
            count();
            let mut renderer = OffscreenRenderer::new(&context(gpu));
            let late = gpu.hold_queue();
            assert_eq!(draw(&mut renderer).unwrap_err(), "the GPU didn't finish drawing it within 1.5 s");
            drop(renderer);
            assert_eq!(destroyed(), 0, "memory the GPU may be drawing with");
            gpu.release_queue(late);
            only_one(gpu);
            assert_eq!(destroyed(), made(), "all it made");
        });
    }

    /// The same as the program is about to start anew: the late frame isn't
    /// read, half drawn, as if it were done.
    #[cfg(all(target_os = "linux", not(gles)))]
    #[test]
    #[ignore = "live: rendering, a Vulkan device (lavapipe will do)"]
    fn a_late_offscreen_frame_is_not_read_by_a_program_to_start_anew() {
        alone("platform::blade::blade_renderer::tests::a_late_offscreen_frame_is_not_read_by_a_program_to_start_anew", |gpu| {
            count();
            let mut renderer = OffscreenRenderer::new(&context(gpu));
            let late = gpu.hold_queue();
            let told = start(&mut renderer);
            gpu::lose_device();
            let read = told.recv().unwrap().map(|picture| picture.png.len());
            drop(renderer);
            assert_eq!((read, destroyed()), (Err("the GPU didn't finish drawing it within 1.5 s".into()), 0), "what was read, and what was destroyed");
            gpu.release_queue(late);
            only_one(gpu);
            assert_eq!(destroyed(), made(), "all it made");
        });
    }

    /// A decoder's memory. As it is given back, it adds how many of the
    /// GPU's buffers were destroyed by then.
    #[cfg(all(target_os = "linux", not(gles)))]
    struct Decoded(#[allow(dead_code)] Vec<u8>, Arc<Mutex<Vec<usize>>>);

    #[cfg(all(target_os = "linux", not(gles)))]
    impl Drop for Decoded {
        fn drop(&mut self) {
            self.1.lock().unwrap().push(buffers_destroyed());
        }
    }

    /// A window's renderer after three pictures of a video, each copied
    /// straight from its decoder's memory. The GPU is held before the
    /// second, and the program is to start anew before the third. None if
    /// this GPU can't copy from there (it says so).
    #[cfg(all(target_os = "linux", not(gles)))]
    fn late_video(gpu: &Arc<gpu::Context>) -> Option<(BladeRenderer, gpu::QueueHold, Arc<Mutex<Vec<usize>>>)> {
        use crate::{ContentMask, PaintSurface, SurfaceFrame, YuvFrame, YuvMemory};

        let Some(page) = gpu.host_alignment().map(|align| align.max(4096) as usize) else {
            eprintln!("this GPU can't copy from a decoder's memory: nothing to try");
            return None;
        };
        let given_back = Arc::<Mutex<Vec<usize>>>::default();
        let config = gpu::SurfaceConfig {
            size: gpu::Extent { width: 64, height: 16, depth: 1 },
            usage: gpu::TextureUsage::TARGET,
            display_sync: gpu::DisplaySync::Recent,
            color_space: gpu::ColorSpace::Srgb,
            allow_exclusive_full_screen: false,
            transparent: false,
        };
        let mut surface = gpu.surface_of_no_window();
        gpu.reconfigure_surface(&mut surface, config);
        assert!(surface.acquire_frame().is_lost());
        let mut renderer = BladeRenderer::with_surface(&context(gpu), surface, config, None);
        let stream = YuvFrame::new_stream();
        let mut frame = || {
            let memory = vec![0; 2 * page];
            let at = memory.as_ptr().wrapping_add(memory.as_ptr().align_offset(page));
            let owner = Box::new(Decoded(memory, Arc::clone(&given_back)));
            // SAFETY: the owner has the page at `at`, nothing writes to it,
            // and both planes fit in it.
            let memory = Some(unsafe { YuvMemory::new(at, page, (0, 64), (1024, 64), owner) });
            let picture = YuvFrame { stream, width: 64, height: 16, deep: false, y: Vec::new(), uv: Vec::new(), matrix: Default::default(), full_range: false, memory };
            let bounds = Bounds::default();
            let mut scene = Scene::default();
            scene.surfaces.push(PaintSurface { order: 0, bounds, content_mask: ContentMask { bounds }, frame: SurfaceFrame::Video(Arc::new(picture)) });
            renderer.command_encoder.start();
            renderer.upload_yuv(&scene);
            let sync = gpu.submit(&mut renderer.command_encoder);
            // (As `draw` ends.)
            if renderer.wait_for_gpu() {
                renderer.after_yuv(&sync);
            }
            renderer.last_sync_point = Some(sync);
        };
        frame();
        let late = gpu.hold_queue();
        frame();
        gpu::lose_device();
        frame();
        assert_eq!((renderer.yuv_imported.len(), renderer.yuv_importing.len()), (1, 1), "pictures the GPU is late with, of the frame before and the last one");
        assert_eq!(*given_back.lock().unwrap(), [1], "the first picture's memory, given back once its buffer was destroyed");
        Some((renderer, late, given_back))
    }

    /// A window that closes while the GPU may still be copying its video
    /// keeps the decoder's memory. (Given back, the decoder writes its next
    /// pictures there, or it is freed.)
    #[cfg(all(target_os = "linux", not(gles)))]
    #[test]
    #[ignore = "live: rendering, a Vulkan device (lavapipe will do)"]
    fn a_window_closed_on_a_late_video_keeps_its_decoders_memory() {
        alone("platform::blade::blade_renderer::tests::a_window_closed_on_a_late_video_keeps_its_decoders_memory", |gpu| {
            count();
            let Some((mut renderer, late, given_back)) = late_video(gpu) else { return };
            renderer.destroy();
            drop(renderer);
            let given_back = given_back.lock().unwrap().clone();
            gpu.release_queue(late);
            assert_eq!(given_back, [1], "the first picture's memory alone was given back");
            end_kept(gpu);
        });
    }

    #[cfg(all(target_os = "linux", not(gles), debug_assertions))]
    #[test]
    #[ignore = "live: rendering, a Vulkan device with host memory support"]
    fn a_broken_allocator_keeps_the_video_memory_it_cannot_release() {
        alone("platform::blade::blade_renderer::tests::a_broken_allocator_keeps_the_video_memory_it_cannot_release", |gpu| {
            count();
            let Some((mut renderer, late, _)) = late_video(gpu) else { return };
            gpu.release_queue(late);
            // Keep the imported addresses valid until this process ends,
            // even if the renderer gives up its own references too soon.
            let backup = std::mem::ManuallyDrop::new(renderer.yuv_imported.iter().chain(&renderer.yuv_importing).map(|(_, frame)| Arc::clone(frame)).collect::<Vec<_>>());
            let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| gpu.interrupt_allocator_for_test()));
            assert!(interrupted.is_err());
            renderer.destroy();
            drop(renderer);
            assert!(backup.iter().all(|frame| Arc::strong_count(frame) > 1), "the decoder could reuse memory still imported into Vulkan");
            end_kept(gpu);
        });
    }

    /// Once the GPU is done with them, a closing window gives that memory
    /// back, each piece after the GPU's buffer on it is destroyed.
    #[cfg(all(target_os = "linux", not(gles)))]
    #[test]
    #[ignore = "live: rendering, a Vulkan device (lavapipe will do)"]
    fn a_window_closed_after_its_video_gives_back_its_decoders_memory() {
        alone("platform::blade::blade_renderer::tests::a_window_closed_after_its_video_gives_back_its_decoders_memory", |gpu| {
            count();
            let Some((mut renderer, late, given_back)) = late_video(gpu) else { return };
            gpu.release_queue(late);
            renderer.destroy();
            assert_eq!(*given_back.lock().unwrap(), [1, 2, 3], "buffers destroyed as each picture's memory was given back");
        });
    }

    #[cfg(all(target_os = "linux", not(gles)))]
    #[test]
    #[ignore = "live: rendering, a Vulkan device (lavapipe will do)"]
    fn a_refused_offscreen_frame_leaves_the_uploads_for_the_next_window() {
        alone("platform::blade::blade_renderer::tests::a_refused_offscreen_frame_leaves_the_uploads_for_the_next_window", |gpu| {
            count();
            // Refuse the readback buffer, the picture's colour and depth
            // textures, then its drawing data. The two windows share an atlas.
            for limit in 1..=4 {
                let shared = context(gpu);
                let mut first = OffscreenRenderer::new(&shared);
                let failed = start_with_limit(&mut first, Some(limit)).recv().unwrap();
                assert!(failed.is_err(), "the first window drew with only {limit} allocations");
                let mut other = OffscreenRenderer::new(&shared);
                let image = image::load_from_memory(&draw(&mut other).unwrap().png).unwrap().to_rgba8();
                assert_eq!(image.get_pixel(1, 4).0, [255, 0, 0, 255], "the other window lost the picture with a limit of {limit}");
            }
            only_one(gpu);
            assert_eq!(destroyed(), made(), "the refused frames kept GPU memory");
        });
    }

    /// An offscreen frame refused its memory, and one refused a thread to
    /// read it, each say so. Neither spoils anything: the next is drawn, and
    /// the program ends giving all of the GPU's memory back.
    #[cfg(all(target_os = "linux", not(gles)))]
    #[test]
    #[ignore = "live: rendering, a Vulkan device (lavapipe will do)"]
    fn a_refused_offscreen_frame_spoils_nothing() {
        alone("platform::blade::blade_renderer::tests::a_refused_offscreen_frame_spoils_nothing", |gpu| {
            count();
            let mut renderer = OffscreenRenderer::new(&context(gpu));
            draw(&mut renderer).expect("drawn, its picture in the atlas");

            gpu.refuse_memory(true);
            assert_eq!(draw(&mut renderer).unwrap_err(), "the GPU refused to draw it");
            gpu.refuse_memory(false);

            // (Root is refused no thread.)
            // SAFETY: only reads who runs this.
            if unsafe { libc::geteuid() } != 0 {
                // A previous frame is still on the GPU when a second
                // picture cannot get a reader. Keep the window open.
                let held = gpu.hold_queue();
                let pending = renderer.record(&Scene::default(), 8, 8);
                let before = (made(), destroyed());
                let refused = with_no_more_threads(|| draw(&mut renderer));
                let after = (made(), destroyed());
                gpu.release_queue(held);
                read_back(gpu, pending).expect("the earlier picture still reads back");
                assert!(refused.unwrap_err().starts_with("no thread could be started"));
                assert_eq!(after.1, before.1, "nothing the GPU is drawing with can be freed");
                assert_eq!(after.0, before.0, "the refused picture left memory on the GPU");
            }

            let drawn = draw(&mut renderer).expect("drawn after both");
            let image = image::load_from_memory(&drawn.png).unwrap().to_rgba8();
            assert_eq!((image.get_pixel(1, 4).0, image.get_pixel(6, 4).0), ([255, 0, 0, 255], [0, 255, 0, 255]));
        });
    }
}

#[cfg(not(gles))]
/// Olo: the format an offscreen window draws in: eight bits a channel,
/// RGBA, the bytes as a window's surface holds them (its shaders write
/// sRGB-encoded colours, and a PNG keeps those). An sRGB texture encoded
/// them again: every colour of an agent's picture of its pin lighter
/// than the person's, its darkest ink (19, 26, 38) read back as
/// (77, 90, 108).
const OFFSCREEN_FORMAT: gpu::TextureFormat = gpu::TextureFormat::Rgba8Unorm;

#[cfg(not(gles))]
use crate::OFFSCREEN_MOST;

#[cfg(not(gles))]
/// Olo: how long a worker waits for the GPU to finish an offscreen frame.
const OFFSCREEN_GPU_WAIT_MS: u32 = 1500;

#[cfg(not(gles))]
/// Olo: an offscreen window's drawing (`WindowKind::Offscreen`): a scene
/// drawn into a texture of its own and read back as a PNG. It draws as a
/// window does (the same shader and pipelines, made for an sRGB texture;
/// the same glyphs and pictures, from the context's atlas), but has no
/// surface and shares nothing of a [`BladeRenderer`]'s: a window's own
/// drawing is untouched by it. The display thread records and submits
/// the frame and its copy into memory the CPU reads; a worker waits for
/// the GPU (never the display thread), makes the PNG and lets the frame's
/// textures go. A video's picture (`Surfaces`) isn't drawn.
pub struct OffscreenRenderer {
    #[cfg(test)]
    test_target: crate::Gamut,
    pictures: Pictures,
    gpu: Arc<gpu::Context>,
    pipelines: Arc<BladePipelines>,
    instance_belt: BufferBelt,
    atlas: Arc<BladeAtlas>,
    atlas_sampler: gpu::Sampler,
    rendering_parameters: RenderingParameters,
    /// The last frame submitted: what it's drawn with is given back once
    /// it's done.
    last: Option<gpu::SyncPoint>,
}

#[cfg(not(gles))]
/// A frame recorded and submitted, for a worker to read back.
struct OffscreenFrame {
    retired: Vec<Target>,
    sync: gpu::SyncPoint,
    encoder: gpu::CommandEncoder,
    target: (gpu::Texture, gpu::TextureView),
    paths: Option<PathTargets>,
    buffer: gpu::Buffer,
    width: u32,
    height: u32,
    row: u32,
}

#[cfg(not(gles))]
impl OffscreenFrame {
    /// Gives its memory back, once the GPU is done with it.
    fn destroy(mut self, gpu: &gpu::Context) {
        gpu.destroy_buffer(self.buffer);
        for target in self.retired {
            target.destroy(gpu);
        }
        destroy_target(gpu, self.target);
        if let Some(paths) = self.paths {
            paths.destroy(gpu);
        }
        gpu.destroy_command_encoder(&mut self.encoder);
    }
}

#[cfg(not(gles))]
impl OffscreenRenderer {
    pub fn new(context: &BladeContext) -> Self {
        let rendering_parameters = RenderingParameters::from_env(context);
        let info = gpu::SurfaceInfo { format: OFFSCREEN_FORMAT, alpha: gpu::AlphaMode::PostMultiplied };
        let pipelines = shared_pipelines(&context.gpu, &context.pipelines, info, rendering_parameters.path_sample_count);
        let atlas_sampler = context.gpu.create_sampler(gpu::SamplerDesc { name: "offscreen sampler", mag_filter: gpu::FilterMode::Linear, min_filter: gpu::FilterMode::Linear, ..Default::default() });
        OffscreenRenderer {
            #[cfg(test)]
            test_target: crate::Gamut::Srgb,
            pictures: Pictures::default(),
            gpu: Arc::clone(&context.gpu),
            pipelines,
            instance_belt: BufferBelt::new(BufferBeltDescriptor { memory: gpu::Memory::Shared, min_chunk_size: 0x1000, alignment: 0x40 }),
            atlas: context.atlas.clone(),
            atlas_sampler,
            rendering_parameters,
            last: None,
        }
    }

    /// Draws `scene` into a texture `size` large (each side at most
    /// [`crate::OFFSCREEN_MOST`]) and has a worker read it back: `done` hears the
    /// PNG, or why there's none. Nothing here waits for the GPU, and a
    /// fault (the device lost, a texture refused) is `done`'s `Err`,
    /// never the program's.
    pub fn draw(&mut self, scene: &Scene, size: Size<DevicePixels>, done: Box<dyn FnOnce(Result<crate::OffscreenPicture, String>) + Send>) {
        if gpu::device_lost() {
            done(Err("the GPU was lost".into()));
            return;
        }
        // Get a reader before submitting anything. If the system refuses
        // the thread, no frame needs to wait on the GPU to be freed.
        let gpu = Arc::clone(&self.gpu);
        let (hand, handed) = std::sync::mpsc::channel::<(OffscreenFrame, Box<dyn FnOnce(_) + Send>)>();
        let reader = std::thread::Builder::new().name("olo-offscreen".into()).spawn(move || {
            if let Ok((frame, done)) = handed.recv() {
                done(read_back(&gpu, frame));
            }
        });
        if let Err(e) = reader {
            log::warn!("an offscreen frame's reader couldn't start: {e}");
            done(Err(format!("no thread could be started to read it back: {e}")));
            return;
        }
        let (width, height) = ((size.width.0.max(1) as u32).min(OFFSCREEN_MOST), (size.height.0.max(1) as u32).min(OFFSCREEN_MOST));
        let frame = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.record(scene, width, height))) {
            Ok(frame) => frame,
            Err(_) => {
                drop(hand);
                self.atlas.cancel_frame();
                // The discarded encoder may have initialized new picture
                // targets. Older ones may still be in use by the last frame.
                let mut pictures = std::mem::take(&mut self.pictures);
                let mut belt = self.instance_belt.take();
                once_drawn(&self.gpu, self.last.clone(), move |gpu| {
                    pictures.destroy(gpu);
                    belt.destroy(gpu);
                });
                done(Err("the GPU refused to draw it".into()));
                return;
            }
        };
        self.last = Some(frame.sync.clone());
        drop(hand.send((frame, done)));
    }

    fn record(&mut self, scene: &Scene, width: u32, height: u32) -> OffscreenFrame {
        let gpu = Arc::clone(&self.gpu);
        let extent = gpu::Extent { width, height, depth: 1 };
        let target = render_target(&gpu, "offscreen", OFFSCREEN_FORMAT, extent, 1, gpu::TextureUsage::COPY);
        let (texture, view) = target.handle();
        let paths = (!scene.paths.is_empty()).then(|| PathTargets::new(&gpu, OFFSCREEN_FORMAT, extent, self.rendering_parameters.path_sample_count));
        let held_paths = paths.map(|paths| Allocation { gpu: &gpu, value: Some(paths), destroy: |gpu, p| p.destroy(gpu) });
        // (Rows apart by a multiple of 256 bytes, as every backend takes.)
        let row = (width * 4).next_multiple_of(256);
        let buffer = gpu.create_buffer(gpu::BufferDesc { name: "offscreen read", size: row as u64 * height as u64, memory: gpu::Memory::Shared });
        let read = Allocation { gpu: &gpu, value: Some(buffer), destroy: |gpu, b| gpu.destroy_buffer(b) };
        let encoder = gpu.create_command_encoder(gpu::CommandEncoderDesc { name: "offscreen", buffer_count: 1 });
        let mut commands = Allocation { gpu: &gpu, value: Some(encoder), destroy: |gpu, mut e| gpu.destroy_command_encoder(&mut e) };
        let encoder = commands.value.as_mut().unwrap();
        encoder.start();
        self.atlas.before_frame(encoder);
        encoder.init_texture(texture);
        self.pictures.prepare(scene, &gpu, encoder, &mut self.instance_belt);
        if let Some(paths) = paths {
            encoder.init_texture(paths.texture);
            if let Some((msaa, _)) = paths.msaa {
                encoder.init_texture(msaa);
            }
        }
        let globals = GlobalParams { viewport_size: [width as f32, height as f32], premultiplied_alpha: 0, pad: 0 };
        #[cfg(test)]
        let globals = GlobalParams { pad: u32::from(self.test_target == crate::Gamut::DisplayP3), ..globals };
        let mut pass = encoder.render(
            "offscreen",
            gpu::RenderTargetSet { colors: &[gpu::RenderTarget { view, init_op: gpu::InitOp::Clear(gpu::TextureColor::TransparentBlack), finish_op: gpu::FinishOp::Store }], depth_stencil: None },
        );
        let mut next_picture = 0;
        for batch in scene.batches() {
            match batch {
                PrimitiveBatch::Quads(quads) => {
                    let instance_buf = unsafe { self.instance_belt.alloc_typed(quads, &gpu) };
                    let mut draw = pass.with(&self.pipelines.quads);
                    draw.bind(0, &ShaderQuadsData { globals, b_quads: instance_buf });
                    draw.draw(0, 4, 0, quads.len() as u32);
                }
                PrimitiveBatch::Shadows(shadows) => {
                    let instance_buf = unsafe { self.instance_belt.alloc_typed(shadows, &gpu) };
                    let mut draw = pass.with(&self.pipelines.shadows);
                    draw.bind(0, &ShaderShadowsData { globals, b_shadows: instance_buf });
                    draw.draw(0, 4, 0, shadows.len() as u32);
                }
                PrimitiveBatch::Paths(paths_batch) => {
                    let (Some(first_path), Some(targets)) = (paths_batch.first(), paths) else { continue };
                    drop(pass);
                    rasterize_paths(&gpu, encoder, &self.pipelines, &mut self.instance_belt, targets, paths_batch, width as f32, height as f32);
                    pass =
                        encoder.render("offscreen", gpu::RenderTargetSet { colors: &[gpu::RenderTarget { view, init_op: gpu::InitOp::Load, finish_op: gpu::FinishOp::Store }], depth_stencil: None });
                    let mut draw = pass.with(&self.pipelines.paths);
                    // (Each pixel copied once, as a window's are: see `BladeRenderer::draw`.)
                    let sprites: Vec<PathSprite> = if paths_batch.last().is_some_and(|p| p.order == first_path.order) {
                        paths_batch.iter().map(|path| PathSprite { bounds: path.clipped_bounds() }).collect()
                    } else {
                        let bounds = paths_batch.iter().skip(1).fold(first_path.clipped_bounds(), |b, p| b.union(&p.clipped_bounds()));
                        vec![PathSprite { bounds }]
                    };
                    let instance_buf = unsafe { self.instance_belt.alloc_typed(&sprites, &gpu) };
                    draw.bind(0, &ShaderPathsData { globals: globals.path_source(first_path), t_sprite: targets.view, s_sprite: self.atlas_sampler, b_path_sprites: instance_buf });
                    draw.draw(0, 4, 0, sprites.len() as u32);
                }
                PrimitiveBatch::Underlines(underlines) => {
                    let instance_buf = unsafe { self.instance_belt.alloc_typed(underlines, &gpu) };
                    let mut draw = pass.with(&self.pipelines.underlines);
                    draw.bind(0, &ShaderUnderlinesData { globals, b_underlines: instance_buf });
                    draw.draw(0, 4, 0, underlines.len() as u32);
                }
                PrimitiveBatch::Segments(segments) => {
                    let instance_buf = unsafe { self.instance_belt.alloc_typed(segments, &gpu) };
                    let mut draw = pass.with(&self.pipelines.segments);
                    draw.bind(0, &ShaderSegmentsData { globals, b_segments: instance_buf });
                    draw.draw(0, 4, 0, segments.len() as u32);
                }
                PrimitiveBatch::Sectors(sectors) => {
                    let instance_buf = unsafe { self.instance_belt.alloc_typed(sectors, &gpu) };
                    let mut draw = pass.with(&self.pipelines.sectors);
                    draw.bind(0, &ShaderSectorsData { globals, b_sectors: instance_buf });
                    draw.draw(0, 4, 0, sectors.len() as u32);
                }
                PrimitiveBatch::MonochromeSprites { texture_id, sprites } => {
                    let tex_info = self.atlas.get_texture_info(texture_id);
                    let count = sprites.len();
                    let instance_buf = self.instance_belt.alloc((count * std::mem::size_of::<crate::scene::MonochromeSprite>()) as u64, &gpu);
                    let to = instance_buf.data() as *mut crate::scene::MonochromeSprite;
                    let mut at = 0;
                    sprites.pieces(|piece| match piece {
                        crate::scene::Piece::AsIs(list) => {
                            debug_assert!(at + list.len() <= count);
                            // SAFETY: the belt gave room for `count`, and the pieces are `count` glyphs.
                            unsafe { std::ptr::copy_nonoverlapping(list.as_ptr(), to.add(at), list.len()) };
                            at += list.len();
                        }
                        crate::scene::Piece::One(glyph) => {
                            debug_assert!(at < count);
                            // SAFETY: as above.
                            unsafe { std::ptr::write_unaligned(to.add(at), glyph) };
                            at += 1;
                        }
                    });
                    // (Its glyphs are greyscale: an offscreen window's text
                    // is drawn for no display's subpixels.)
                    let mut draw = pass.with(&self.pipelines.mono_sprites);
                    draw.bind(
                        0,
                        &ShaderMonoSpritesData {
                            globals,
                            gamma_ratios: self.rendering_parameters.gamma_ratios,
                            grayscale_enhanced_contrast: self.rendering_parameters.grayscale_enhanced_contrast,
                            t_sprite: tex_info.raw_view,
                            s_sprite: self.atlas_sampler,
                            b_mono_sprites: instance_buf,
                        },
                    );
                    draw.draw(0, 4, 0, count as u32);
                }
                PrimitiveBatch::PolychromeSprites { texture_id, sprites } => {
                    let tex_info = self.atlas.get_texture_info(texture_id);
                    let instance_buf = unsafe { self.instance_belt.alloc_typed(sprites, &gpu) };
                    let mut draw = pass.with(&self.pipelines.poly_sprites);
                    draw.bind(0, &ShaderPolySpritesData { globals, t_sprite: tex_info.raw_view, s_sprite: self.atlas_sampler, b_poly_sprites: instance_buf });
                    draw.draw(0, 4, 0, sprites.len() as u32);
                }
                PrimitiveBatch::ImageTriangles { texture_id, triangles } => {
                    let tex_info = self.atlas.get_texture_info(texture_id);
                    let instance_buf = unsafe { self.instance_belt.alloc_typed(triangles, &gpu) };
                    let mut draw = pass.with(&self.pipelines.image_triangles);
                    draw.bind(0, &ShaderImageTrianglesData { globals, t_sprite: tex_info.raw_view, s_sprite: self.atlas_sampler, b_image_triangles: instance_buf });
                    draw.draw(0, 3, 0, triangles.len() as u32);
                }
                PrimitiveBatch::Surfaces(surfaces) => {
                    for surface in surfaces {
                        if let crate::SurfaceFrame::Paint(_, opacity) = &surface.frame {
                            let target = &self.pictures.targets[next_picture];
                            next_picture += 1;
                            let mut draw = pass.with(&self.pipelines.poly_sprites);
                            draw.bind(0, &shaded_sprite(target, surface, *opacity, globals, self.atlas_sampler, &mut self.instance_belt, &gpu));
                            draw.draw(0, 4, 0, 1);
                        }
                    }
                }
            }
        }
        drop(pass);
        if let mut transfer = encoder.transfer("offscreen read") {
            transfer.copy_texture_to_buffer(texture.into(), buffer.into(), row, extent);
        }
        let sync = gpu.submit(encoder);
        let frame = OffscreenFrame {
            retired: std::mem::take(&mut self.pictures.retired),
            sync,
            encoder: commands.keep(),
            target: target.keep(),
            paths: held_paths.map(Allocation::keep),
            buffer: read.keep(),
            width,
            height,
            row,
        };
        self.instance_belt.flush(&frame.sync);
        self.atlas.after_frame(&frame.sync);
        frame
    }
}

#[cfg(not(gles))]
/// A path batch rasterised into `targets`, as `BladeRenderer::draw_paths_to_intermediate` does a window's.
#[allow(clippy::too_many_arguments)]
fn rasterize_paths(
    gpu: &gpu::Context,
    encoder: &mut gpu::CommandEncoder,
    pipelines: &BladePipelines,
    belt: &mut BufferBelt,
    targets: PathTargets,
    paths: &[Path<ScaledPixels>],
    width: f32,
    height: f32,
) {
    let target = if let Some((_, msaa_view)) = targets.msaa {
        gpu::RenderTarget { view: msaa_view, init_op: gpu::InitOp::Clear(gpu::TextureColor::TransparentBlack), finish_op: gpu::FinishOp::ResolveTo(targets.view) }
    } else {
        gpu::RenderTarget { view: targets.view, init_op: gpu::InitOp::Clear(gpu::TextureColor::TransparentBlack), finish_op: gpu::FinishOp::Store }
    };
    if let mut pass = encoder.render("offscreen paths", gpu::RenderTargetSet { colors: &[target], depth_stencil: None }) {
        let globals = GlobalParams { viewport_size: [width, height], premultiplied_alpha: 0, pad: 0 };
        let mut draw = pass.with(&pipelines.path_rasterization);
        let mut vertices = Vec::new();
        for path in paths {
            vertices.extend(path.vertices.iter().map(|v| PathRasterizationVertex { xy_position: v.xy_position, st_position: v.st_position, color: path.color, bounds: path.clipped_bounds() }));
        }
        let vertex_buf = unsafe { belt.alloc_typed(&vertices, gpu) };
        draw.bind(0, &ShaderPathRasterizationData { globals, b_path_vertices: vertex_buf });
        draw.draw(0, vertices.len() as u32, 0, 1);
    }
}

#[cfg(not(gles))]
/// On a worker: waits for an offscreen frame, makes its PNG and lets its
/// textures go. A frame the GPU takes too long over keeps them until it's
/// done. Only a frame that is done is read, and none once the GPU is lost.
fn read_back(gpu: &Arc<gpu::Context>, frame: OffscreenFrame) -> Result<crate::OffscreenPicture, String> {
    let refused = match gpu.wait(&frame.sync, OFFSCREEN_GPU_WAIT_MS) {
        gpu::WaitStatus::Done if !gpu::device_lost() => None,
        gpu::WaitStatus::Done | gpu::WaitStatus::Lost => Some("the GPU was lost".to_owned()),
        gpu::WaitStatus::Pending => Some(format!("the GPU didn't finish drawing it within {:.1} s", OFFSCREEN_GPU_WAIT_MS as f32 / 1000.0)),
        gpu::WaitStatus::Failed => Some("the GPU couldn't be waited for".to_owned()),
    };
    if let Some(why) = refused {
        once_drawn(gpu, Some(frame.sync.clone()), move |gpu| frame.destroy(gpu));
        return Err(why);
    }
    let (width, height, row) = (frame.width as usize, frame.height as usize, frame.row as usize);
    let mut rgba = Vec::with_capacity(width * height * 4);
    // SAFETY: the buffer is `row * height` bytes of shared memory, mapped
    // while it lives, and the GPU is done with it (waited for above).
    let bytes = unsafe { std::slice::from_raw_parts(frame.buffer.data() as *const u8, row * height) };
    for line in bytes.chunks_exact(row) {
        rgba.extend_from_slice(&line[..width * 4]);
    }
    let (width, height) = (frame.width, frame.height);
    frame.destroy(gpu);
    let mut png = Vec::new();
    image::ImageEncoder::write_image(image::codecs::png::PngEncoder::new(&mut png), &rgba, width, height, image::ExtendedColorType::Rgba8).map_err(|e| format!("its PNG couldn't be made: {e}"))?;
    Ok(crate::OffscreenPicture { width, height, png })
}

#[cfg(not(gles))]
impl Drop for OffscreenRenderer {
    fn drop(&mut self) {
        // (Its last frame was most often read back before its window
        // closed. One the GPU is late with is drawn with all of these.)
        let (mut pictures, mut belt, sampler) = (std::mem::take(&mut self.pictures), self.instance_belt.take(), self.atlas_sampler);
        once_drawn(&self.gpu, self.last.take(), move |gpu| {
            pictures.destroy(gpu);
            belt.destroy(gpu);
            gpu.destroy_sampler(sampler);
        });
    }
}

// Blade's GLES backend has no texture-to-buffer copy. Reject the
// request before submitting the unimplemented command to the driver.
#[cfg(gles)]
pub struct OffscreenRenderer;

#[cfg(gles)]
impl OffscreenRenderer {
    pub fn new(_: &BladeContext) -> Self {
        Self
    }

    pub fn draw(&mut self, _: &Scene, _: Size<DevicePixels>, done: Box<dyn FnOnce(Result<crate::OffscreenPicture, String>) + Send>) {
        done(Err("Offscreen capture is unavailable with OpenGL ES.".into()));
    }
}
