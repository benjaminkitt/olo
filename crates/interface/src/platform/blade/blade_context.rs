#[cfg(not(all(gles, target_os = "linux")))]
use crate::util::ResultExt;
use anyhow::Context as _;
use blade_graphics as gpu;
use std::sync::{Arc, Mutex};

#[cfg_attr(target_os = "macos", derive(Clone))]
pub struct BladeContext {
    pub(super) gpu: Arc<gpu::Context>,
    /// Olo: the pipelines windows draw with, shared (see [`PipelineCache`]).
    pub(super) pipelines: Arc<Mutex<PipelineCache>>,
    /// Olo: the glyphs and pictures windows draw, one atlas for them all:
    /// a window opened (a menu, the command palette) finds what the
    /// others put there, rather than rasterizing and uploading it all
    /// again for its first frame. Its keys hold all a tile depends on
    /// (size, scale, the display's text rendering).
    pub(super) atlas: Arc<super::BladeAtlas>,
}

/// Olo: the pipelines windows draw with, made once for each kind of
/// surface (its format and alpha, and the paths' sample count) and kept
/// while the GPU is: making them (the shader compiled, ten pipelines)
/// took about 30 ms, which every window opened paid (a menu, the command
/// palette at each ⌘Space).
#[derive(Default)]
pub(super) struct PipelineCache {
    /// The kit's shader, compiled (WGSL through naga: ~3 ms), once.
    shader: Option<Arc<gpu::Shader>>,
    pub(super) sets: Vec<((gpu::SurfaceInfo, u32), Arc<super::blade_renderer::BladePipelines>)>,
    /// LCD subpixel glyphs' (the second-source blend), by format.
    pub(super) subpixel: Vec<(gpu::TextureFormat, Arc<gpu::RenderPipeline>)>,
}

impl PipelineCache {
    /// The kit's shader, compiled the first time.
    pub(super) fn shader(&mut self, gpu: &gpu::Context) -> Arc<gpu::Shader> {
        self.shader.get_or_insert_with(|| Arc::new(gpu.create_shader(gpu::ShaderDesc { source: include_str!("shaders.wgsl") }))).clone()
    }
}

impl BladeContext {
    /// Olo: the windows' atlas, for one drawn by an offscreen renderer
    /// (its glyphs and pictures are the windows').
    pub(crate) fn atlas(&self) -> Arc<dyn crate::PlatformAtlas> {
        self.atlas.shared().clone()
    }

    /// Olo: made off the thread that will open the first window, with
    /// its shader compiled, while the app starts (the context ~4.4 ms and
    /// the shader ~3 ms went after the first window was asked for).
    #[cfg(not(gles))]
    pub fn ahead() -> std::thread::JoinHandle<anyhow::Result<BladeContext>> {
        std::thread::spawn(|| {
            let context = BladeContext::new()?;
            context.pipelines.lock().unwrap_or_else(|e| e.into_inner()).shader(&context.gpu);
            Ok(context)
        })
    }

    /// Let the display thread destroy the instance. An offscreen reader
    /// or late frame can still hold the device. In that case keep it to
    /// process exit so no other thread unloads its driver as main returns.
    #[cfg(target_os = "linux")]
    pub(crate) fn release_on_display(self) {
        let Self { gpu, pipelines, atlas } = self;
        drop((pipelines, atlas));
        if let Err(gpu) = Arc::try_unwrap(gpu) {
            keep(&gpu);
        }
    }

    #[cfg(all(gles, target_os = "linux"))]
    pub(crate) fn wayland(connection: &wayland_client::Connection) -> anyhow::Result<Self> {
        let backend = connection.backend();
        let display = std::ptr::NonNull::new(backend.display_ptr().cast()).context("Wayland display missing")?;
        let desc = gpu::ContextDesc { presentation: true, timing: super::gpu_timings(), ..Default::default() };
        // SAFETY: EGL keeps the backend that owns this wl_display until
        // its own context and display have both been released.
        Self::from_device(unsafe { gpu::Context::init_wayland(desc, display, backend) })
    }

    #[cfg(not(all(gles, target_os = "linux")))]
    pub fn new() -> anyhow::Result<Self> {
        let device_id_forced = match std::env::var("ZED_DEVICE_ID") {
            Ok(val) => parse_pci_id(&val).context("Failed to parse device ID from `ZED_DEVICE_ID` environment variable").log_err(),
            Err(std::env::VarError::NotPresent) => None,
            err => {
                err.context("Failed to read value of `ZED_DEVICE_ID` environment variable").log_err();
                None
            }
        };
        // (Olo: which Vulkan driver is loaded is the renderer's to say:
        // the one of the GPU the computer started on, handed to the
        // loader, and NVIDIA's left out beside another GPU where the
        // loader finds them itself. vendor/blade-graphics,
        // `vulkan/direct.rs`.)
        let made = unsafe {
            gpu::Context::init(gpu::ContextDesc {
                presentation: true,
                validation: false,
                // Olo: each pass timed on the GPU, printed a frame at
                // a time by the renderer (for measuring).
                timing: super::gpu_timings(),
                device_id: device_id_forced.unwrap_or(0),
                ..Default::default()
            })
        };
        Self::from_device(made)
    }

    fn from_device(made: Result<gpu::Context, gpu::NotSupportedError>) -> anyhow::Result<Self> {
        let gpu = Arc::new(made.map_err(|e| anyhow::anyhow!("{e:?}"))?);
        let atlas = Arc::new(super::BladeAtlas::new(&gpu));
        let holds: Arc<dyn crate::PlatformAtlas> = atlas.shared().clone();
        crate::assets::holds_images(&holds);
        Ok(Self { gpu, pipelines: Arc::default(), atlas })
    }
}

/// Olo: gives back what frames up to `last` were drawn with (`give_back`),
/// once the GPU is done with them. That is at once if it already is. Else a
/// thread waits for it, however late it is, so that the display thread
/// never does. If no thread can be started, or the GPU can't be waited for,
/// the memory is kept until the program ends (`keep`).
#[cfg(not(gles))]
pub(super) fn once_drawn(gpu: &Arc<gpu::Context>, last: Option<gpu::SyncPoint>, give_back: impl FnOnce(&gpu::Context) + Send + 'static) {
    let Some(last) = last else { return give_back(gpu) };
    match gpu.wait(&last, 0) {
        gpu::WaitStatus::Pending => {}
        gpu::WaitStatus::Failed => return keep(gpu),
        gpu::WaitStatus::Done | gpu::WaitStatus::Lost => return give_back(gpu),
    }
    let held = Arc::clone(gpu);
    let late = std::thread::Builder::new().name("olo-late-frame".into()).spawn(move || {
        loop {
            match held.wait(&last, 10_000) {
                gpu::WaitStatus::Pending => {}
                gpu::WaitStatus::Failed => return keep(&held),
                gpu::WaitStatus::Done | gpu::WaitStatus::Lost => return give_back(&held),
            }
        }
    });
    if let Err(e) = late {
        log::warn!("no thread to wait for a late frame: {e}");
        keep(gpu);
    }
}

/// Olo: keeps the GPU's device until the program ends, for memory on it that
/// can't be given back: the GPU may still be using it.
pub(super) fn keep(gpu: &Arc<gpu::Context>) {
    log::warn!("the GPU may still be drawing: what it draws with is kept until the program ends");
    std::mem::forget(Arc::clone(gpu));
}

#[cfg(any(test, not(all(gles, target_os = "linux"))))]
fn parse_pci_id(id: &str) -> anyhow::Result<u32> {
    let mut id = id.trim();

    if id.starts_with("0x") || id.starts_with("0X") {
        id = &id[2..];
    }
    let is_hex_string = id.chars().all(|c| c.is_ascii_hexdigit());
    let is_4_chars = id.len() == 4;
    anyhow::ensure!(is_4_chars && is_hex_string, "Expected a 4 digit PCI ID in hexadecimal format");

    u32::from_str_radix(id, 16).context("parsing PCI ID as hex")
}

#[cfg(test)]
mod tests {
    use super::parse_pci_id;

    #[test]
    fn test_parse_device_id() {
        assert!(parse_pci_id("0xABCD").is_ok());
        assert!(parse_pci_id("ABCD").is_ok());
        assert!(parse_pci_id("abcd").is_ok());
        assert!(parse_pci_id("1234").is_ok());
        assert!(parse_pci_id("123").is_err());
        assert_eq!(parse_pci_id(&format!("{:x}", 0x1234)).unwrap(), parse_pci_id(&format!("{:X}", 0x1234)).unwrap(),);

        assert_eq!(parse_pci_id(&format!("{:#x}", 0x1234)).unwrap(), parse_pci_id(&format!("{:#X}", 0x1234)).unwrap(),);
        assert_eq!(parse_pci_id(&format!("{:#x}", 0x1234)).unwrap(), parse_pci_id(&format!("{:#X}", 0x1234)).unwrap(),);
    }
}
