//! A headless backend: renders offscreen on a GPU render node with no
//! window or display, at 60 Hz by default. Input comes only from the
//! IPC `Synthetic` request, and screenshots work as on the other backends.
//! Used for automated UI testing without touching the user's screen:
//!
//! ```text
//! olo-app-server --headless [WIDTHxHEIGHT[,WIDTHxHEIGHT…]]   (physical pixels)
//! ```
//!
//! Each size is a screen (HEADLESS-1, HEADLESS-2, …), offering that size
//! and a few smaller modes so Preferences ▸ Display can be tested.
//! With `OLO_HEADLESS_RESIZE=1`, ConfigureOutput can also give a screen
//! the size of the window showing it and a refresh rate from 60 to 240 Hz.

use std::{fs::OpenOptions, process::ExitCode, sync::atomic::Ordering, time::Duration};

use smithay::{
    backend::{
        allocator::{Fourcc, dmabuf::Dmabuf, gbm::GbmDevice},
        egl::{EGLContext, EGLDevice, EGLDisplay},
        renderer::{
            Bind, ImportDma, ImportMemWl, Offscreen, Renderer,
            damage::OutputDamageTracker,
            gles::{GlesError, GlesMapping, GlesRenderer, GlesTexture},
        },
    },
    input::{keyboard::LedState, pointer::CursorIcon},
    output::{Mode, Output, OutputModeSource, PhysicalProperties, Subpixel, WeakOutput},
    reexports::{
        calloop::{
            EventLoop, LoopHandle, RegistrationToken,
            timer::{TimeoutAction, Timer},
        },
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
        wayland_server::{Display, protocol::wl_surface},
    },
    utils::{Buffer, Monotonic, Physical, Point, Size, Time, Transform},
    wayland::{
        dmabuf::{DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier},
        presentation::Refresh,
    },
};
use tracing::{debug, error, info, warn};

use crate::render::render_output;
use crate::state::{AnvilState, Backend, take_presentation_feedback, update_primary_scanout_output};

/// The first headless screen's name.
pub const OUTPUT_NAME: &str = "HEADLESS-1";

/// The screen a headless test uses as its built-in panel.
pub(crate) static INTERNAL_OUTPUT: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Only on screens made at startup with OLO_HEADLESS_RESIZE=1. Keep
/// their original modes when the viewer moves on to another size.
struct Resizable {
    presets: Vec<Mode>,
}

/// One offscreen screen.
struct Screen {
    output: Output,
    target: GlesTexture,
    damage_tracker: OutputDamageTracker,
    /// Screenshots add the pointer after reading the display buffer.
    pictured_pointer: Option<(Point<i32, Physical>, CursorIcon)>,
    /// The source and fit used for the previous frame on a mirror.
    mirror: Option<(WeakOutput, crate::render::Fit)>,
    /// When its next frame is due.
    due: std::time::Instant,
    presentation: PresentationClock,
    /// When the GPU has finished its last frame. A display takes a frame
    /// only once it has shown the last; drawing on before the GPU is done
    /// piles frames up, and each new one then needs memory of its own
    /// (Mesa's for its commands: bound into the GPU's address space, which
    /// can hold the CPU for tens of milliseconds while the GPU is busy).
    drawn: Option<smithay::backend::renderer::sync::SyncPoint>,
    /// Looks in a row that found nothing new (`render::IDLE_FRAMES`).
    idle_frames: u32,
    /// Resting: its next look is `render::rest_for` away, unless woken.
    asleep: bool,
    /// When it last looked, so a wake comes no sooner than a frame after.
    looked: Option<std::time::Instant>,
    /// Its variable refresh rate, simulated (every screen has one, so
    /// Preferences' switch can be tried and reviewed).
    vrr: bool,
    /// HDR's blending buffer, while it shows HDR (`color`).
    hdr: Option<crate::color::HdrFrame>,
}

/// The GPU priority a headless app_server asks for its drawing: ordinary
/// (EGL's Medium), or High as the person's does (`as_the_persons`:
/// `OLO_REALTIME=1`, to measure). Never Low. It asked Low from
/// 2026-11-15 to 2026-11-20, so that agents' screens drew after the
/// person's desktop, and that is what froze the person's desktop for
/// seconds at a time and restarted its programs (2026-11-20, Ben:
/// "something is really broken my desktop is lagging", "deskbar keeps
/// crashing"):
///
/// * Intel's firmware scheduler (GuC) runs strictly by priority: a
///   queue below ordinary gets the GPU only when no ordinary queue has
///   work. Measured (`tools/dev/gpu-priority-check`): one ordinary
///   program kept the GPU busy for 2.0 s, and a Low context's 0.2 ms
///   draw waited 2012 ms, all of it; an ordinary context's waited 12 ms
///   at the worst.
/// * xe (Linux 7.2) takes a job that hasn't started five seconds after
///   it was handed over for the firmware having failed, and resets the
///   whole GPU (`check_timeout`: "GuC never scheduled this job - let
///   the caller trigger a GT reset"). Every program's work in flight is
///   lost with it: windows lose their GPU device and start again, and
///   the person's screen stands still meanwhile.
///
/// So a busy GPU (a push's live lint: a dozen test desktops) plus one
/// waiting Low job (every agent's screen had one a second) was a reset:
/// fifteen that day, each begun by a headless app_server's job that
/// "never started". Putting the person's desktop first is done from the
/// other side: its own compositor above ordinary (udev.rs, with the
/// capability the driver wants for it), nothing below.
fn gpu_priority(as_the_persons: bool) -> smithay::backend::egl::context::ContextPriority {
    if as_the_persons { smithay::backend::egl::context::ContextPriority::High } else { smithay::backend::egl::context::ContextPriority::Medium }
}

/// The most frames a second an agent's screen is drawn at, whatever its
/// mode says (Ben, 2026-11-20: "agent screens can be 30 fps they don't
/// need to ever be higher than that"). Nobody sits at one; what watches
/// it (the viewer, a recording, a look) is served well at thirty; and a
/// page that animates there (one screen drew 115 frames a second for a
/// browser nobody was looking at, ten such screens beside the person's
/// desktop on the same GPU) costs a quarter of what it did.
const UNATTENDED_MHZ: i32 = 30_000;

/// How long a frame of `output` lasts, at its mode's rate. An agent's
/// screen draws at most thirty times a second.
fn frame_time(output: &Output) -> Duration {
    frame_time_at(output.current_mode().map_or(60_000, |m| m.refresh), crate::power::unattended())
}

fn frame_time_at(mode_mhz: i32, unattended: bool) -> Duration {
    let mhz = if unattended { mode_mhz.min(UNATTENDED_MHZ) } else { mode_mhz }.max(1_000);
    Duration::from_nanos(1_000_000_000_000 / mhz as u64)
}

#[derive(Default)]
struct PresentationClock {
    last: Option<Time<Monotonic>>,
}

impl PresentationClock {
    fn target(&mut self, now: Time<Monotonic>, frame: Duration) -> Time<Monotonic> {
        // After a late frame, a shorter interval can end before the
        // previous target. Advance one nanosecond until the clock catches up.
        let mut target = now + frame;
        if let Some(last) = self.last
            && target <= last
        {
            target = last + Duration::from_nanos(1);
        }
        self.last = Some(target);
        target
    }
}

pub struct HeadlessData {
    renderer: GlesRenderer,
    screens: Vec<Screen>,
    /// (No global and no checks where it draws in software,
    /// `RENDERER_ENV`: clients hand in memory, not GPU buffers.)
    dmabuf_state: (DmabufState, Option<DmabufGlobal>),
    dmabuf_checks: Option<crate::dmabuf_check::Checks>,
    handle: LoopHandle<'static, AnvilState<HeadlessData>>,
    /// The timer for the screen due next (`frames_due`), and when it fires.
    frame_timer: Option<(RegistrationToken, std::time::Instant)>,
    /// In `frames_due`: a wake there only moves screens' times up.
    in_frames: bool,
}

impl DmabufHandler for AnvilState<HeadlessData> {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.backend_data.dmabuf_state.0
    }

    fn dmabuf_imported(&mut self, _global: &DmabufGlobal, dmabuf: Dmabuf, notifier: ImportNotifier) {
        // Checked off the loop (`dmabuf_check`); here only if that can't be.
        let Some(checks) = self.backend_data.dmabuf_checks.as_mut() else {
            notifier.failed();
            return;
        };
        if let Some((dmabuf, notifier)) = checks.start(dmabuf, notifier) {
            self.dmabuf_checked(dmabuf, notifier, true, None);
        }
    }
}

impl AnvilState<HeadlessData> {
    /// Import a checked buffer, tell the client whether it is good, and let
    /// its commits waiting for that through.
    fn dmabuf_checked(&mut self, dmabuf: Dmabuf, notifier: ImportNotifier, ok: bool, gate: Option<crate::dmabuf_check::Gate>) {
        let imported = ok && self.backend_data.renderer.import_dmabuf(&dmabuf, None).is_ok();
        if let Some(checks) = &self.backend_data.dmabuf_checks {
            checks.bound();
        }
        if imported {
            let _ = notifier.successful::<AnvilState<HeadlessData>>();
        } else {
            notifier.failed();
        }
        if let Some(gate) = gate {
            self.gate_opened(&gate);
        }
    }
}

impl Backend for HeadlessData {
    // A test of clients on an sRGB-only compositor. An sRGB output by
    // itself still accepts a P3 surface and converts its colors.
    fn offers_color_management(&self) -> bool {
        if std::env::var("OLO_HEADLESS_SRGB_ONLY").as_deref() == Ok("1")
            && std::env::var("OLO_TEST_DESKTOP_ID").is_ok_and(|id| !id.is_empty())
            && std::env::var(RENDERER_ENV).as_deref() == Ok("software")
            && self.renderer.is_software()
        {
            info!("software test without wp_color_manager_v1");
            return false;
        }
        true
    }

    // (A synthetic touch screen's two fingers pinch: `input_handler`.)
    const HAS_GESTURES: bool = true;
    fn dmabuf_gate(&self, dmabuf: &Dmabuf) -> Option<crate::dmabuf_check::Gate> {
        self.dmabuf_checks.as_ref()?.gate(dmabuf)
    }
    fn buffer_gone(&self) {
        if let Some(checks) = &self.dmabuf_checks {
            checks.gone();
        }
    }
    fn seat_name(&self) -> String {
        "headless".into()
    }
    /// (Tests: the pointing devices a JSON file names, as
    /// `Reply::InputDevices` has them: `OLO_HEADLESS_INPUT_DEVICES`. Read
    /// when asked.)
    fn input_devices(&self) -> Vec<olo_protocol::touchpad::InputDeviceInfo> {
        std::env::var_os("OLO_HEADLESS_INPUT_DEVICES").and_then(|p| std::fs::read_to_string(p).ok()).and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }
    fn reset_buffers(&mut self, _output: &Output) {}
    fn wake(&mut self, outputs: Option<&[Output]>) {
        let now = std::time::Instant::now();
        let mut first = None::<std::time::Instant>;
        for s in &mut self.screens {
            if !s.asleep {
                continue;
            }
            // (A mirror shows its source's frame.)
            if let Some(outputs) = outputs {
                let source = crate::render::mirror_source(&s.output);
                if !outputs.iter().any(|o| *o == s.output || source.as_ref() == Some(o)) {
                    continue;
                }
            }
            s.asleep = false;
            // (A frame after its last look at least: a storm of wakes, the
            // pointer moving, stays a look a frame.)
            s.due = s.looked.map_or(now, |l| (l + frame_time(&s.output)).max(now));
            first = Some(first.map_or(s.due, |f| f.min(s.due)));
        }
        // The timer set for later: sooner.
        if let Some(at) = first
            && !self.in_frames
            && self.frame_timer.as_ref().is_none_or(|(_, when)| *when > at)
        {
            if let Some((token, _)) = self.frame_timer.take() {
                self.handle.remove(token);
            }
            schedule_frames(self, at);
        }
    }
    fn early_import(&mut self, _surface: &wl_surface::WlSurface) {}
    fn update_led_state(&mut self, _led_state: LedState) {}

    fn set_displays_on(&mut self, on: bool) {
        tracing::info!(on, "displays (simulated)");
    }

    fn set_output_on(&mut self, output: &Output, on: bool) -> bool {
        tracing::info!(output = output.name(), on, "a display (simulated)");
        true
    }

    /// No scan-out to warm; logged so tests can follow a fade.
    fn set_white_point(&mut self, gains: [f64; 3]) {
        tracing::info!(r = gains[0], g = gains[1], b = gains[2], "white point");
    }

    fn test_display(&self, name: &str) -> Result<Output, String> {
        self.screens.iter().find(|s| s.output.name() == name).map(|s| s.output.clone()).ok_or_else(|| format!("no screen {name}"))
    }

    fn vrr(&self, output: &Output) -> Option<bool> {
        self.screens.iter().find(|s| s.output == *output).map(|s| s.vrr)
    }

    fn color_changed(&mut self, output: &Output) -> Result<(), String> {
        let screen = self.screens.iter_mut().find(|s| s.output == *output).ok_or("no such screen")?;
        // Every pixel again, in the new colours.
        screen.damage_tracker = OutputDamageTracker::from_output(output);
        screen.hdr = None;
        info!(output = output.name(), drawing = ?crate::color::drawing(output), "colors (simulated)");
        Ok(())
    }

    fn sdr_white_changed(&mut self, output: &Output) -> Result<(), String> {
        // As udev's: the blending buffer composed whole again, nothing
        // made anew.
        let screen = self.screens.iter_mut().find(|s| s.output == *output).ok_or("no such screen")?;
        match screen.hdr.as_mut() {
            Some(hdr) => hdr.compose_whole(),
            None => return self.color_changed(output),
        }
        debug!(output = output.name(), "SDR's white (simulated)");
        Ok(())
    }

    fn set_vrr(&mut self, output: &Output, on: bool) -> Result<(), String> {
        let screen = self.screens.iter_mut().find(|s| s.output == *output).ok_or("no such screen")?;
        screen.vrr = on;
        info!(output = output.name(), on, "variable refresh rate (simulated)");
        Ok(())
    }

    fn add_remote_output(&mut self, output: &Output) -> Result<(), String> {
        let mode = output.current_mode().ok_or("no mode")?;
        let target = bound_target(&mut self.renderer, Fourcc::Abgr8888, (mode.size.w, mode.size.h).into());
        free_textures(&mut self.renderer);
        let target = target.map_err(|e| e.to_string())?;
        // (Resting, and woken below: its first frame now.)
        self.screens.push(Screen::new(output.clone(), target, true));
        info!(output = output.name(), ?mode, "a screen for a remote device");
        self.wake(Some(std::slice::from_ref(output)));
        Ok(())
    }

    fn resize_remote_output(&mut self, output: &Output, size: (i32, i32)) -> Result<(), String> {
        let screen = self.screens.iter_mut().find(|s| s.output == *output).ok_or("no such screen")?;
        screen.resize(&mut self.renderer, size.into())?;
        self.wake(Some(std::slice::from_ref(output)));
        Ok(())
    }

    fn remove_remote_output(&mut self, output: &Output) {
        self.screens.retain(|s| s.output != *output);
        free_textures(&mut self.renderer);
    }

    fn supports_mode(&self, output: &Output, mode: Mode) -> bool {
        let Some(screen) = output.user_data().get::<Resizable>() else { return output.modes().contains(&mode) };
        if screen.presets.contains(&mode) {
            return true;
        }
        // At most 64 MiB per RGBA buffer. Check both sides before multiplying.
        let (w, h) = (mode.size.w, mode.size.h);
        (320..=6144).contains(&w) && (240..=6144).contains(&h) && w * h <= 16_777_216 && (60_000..=240_000).contains(&mode.refresh)
    }

    fn set_mode(&mut self, output: &Output, mode: Mode) -> Result<(), String> {
        if !self.supports_mode(output, mode) {
            return Err("the screen doesn't offer that mode".into());
        }
        let screen = self.screens.iter_mut().find(|s| s.output == *output).ok_or("no such screen")?;
        screen.resize(&mut self.renderer, (mode.size.w, mode.size.h).into())?;
        let previous = output.current_mode();
        output.change_current_state(Some(mode), None, None, None);
        if let Some(old) = previous
            && old != mode
            && let Some(resizable) = output.user_data().get::<Resizable>()
            && !resizable.presets.contains(&old)
        {
            output.delete_mode(old);
        }
        info!(output = output.name(), ?mode, "mode changed");
        Ok(())
    }
}

impl Screen {
    fn new(output: Output, target: GlesTexture, asleep: bool) -> Self {
        let damage_tracker = OutputDamageTracker::from_output(&output);
        Self {
            output,
            target,
            damage_tracker,
            pictured_pointer: None,
            mirror: None,
            due: std::time::Instant::now(),
            presentation: PresentationClock::default(),
            drawn: None,
            idle_frames: 0,
            asleep,
            looked: None,
            vrr: false,
            hdr: None,
        }
    }

    /// Smithay measures surfaces, damage and opacity at the scene's scale.
    /// The buffer size and transform still belong to the display drawing it.
    fn follow_scene(&mut self, mirror: Option<(&Output, crate::render::Fit)>, hdr: bool) {
        if !hdr && mirror.is_none() && self.mirror.is_none() {
            return;
        }
        let next = mirror.map(|(source, fit)| (source.downgrade(), fit));
        let scale = mirror.map_or(&self.output, |(source, _)| source).current_scale().fractional_scale();
        let mode = if hdr || mirror.is_some() {
            let size = smithay::backend::renderer::Texture::size(&self.target);
            // HDR rotates the desktop as it composes it. The final
            // colour pass reads those pixels in their native orientation.
            let transform = if hdr { Transform::Normal } else { self.output.current_transform() };
            OutputModeSource::Static { size: (size.w, size.h).into(), scale: scale.into(), transform }
        } else {
            OutputModeSource::from(&self.output)
        };
        if self.mirror == next && self.damage_tracker.mode() == &mode {
            return;
        }
        self.mirror = next;
        self.damage_tracker = OutputDamageTracker::from_mode_source(mode);
        // Recompose the new scene without allocating another float texture.
        if let Some(hdr) = self.hdr.take() {
            let size = hdr.size();
            self.hdr = Some(crate::color::HdrFrame::new(hdr.texture, size, scale));
        }
    }

    /// Keep the current picture and its damage until GL accepts the new size.
    fn resize(&mut self, renderer: &mut GlesRenderer, size: Size<i32, Buffer>) -> Result<(), String> {
        use smithay::backend::renderer::Texture;
        // Battery Saver changes the refresh rate without changing
        // the pixels. Keep the current colour and HDR targets.
        if self.target.size() == size {
            return Ok(());
        }
        let made = bound_target(renderer, Fourcc::Abgr8888, size).map(|target| {
            self.target = target;
            self.damage_tracker = OutputDamageTracker::from_output(&self.output);
            self.hdr = None;
        });
        free_textures(renderer);
        made.map_err(|e| format!("a screen of {}×{} can't be drawn: {e}", size.w, size.h))
    }
}

/// GL can return a texture even when it had no memory for its pixels.
fn bound_target(renderer: &mut GlesRenderer, format: Fourcc, size: Size<i32, Buffer>) -> Result<GlesTexture, GlesError> {
    let mut target = renderer.create_buffer(format, size)?;
    renderer.bind(&mut target)?;
    Ok(target)
}

/// A burst of resizes can replace many textures before the next frame
/// would free them. A failed allocation may leave no frame to do it.
fn free_textures(renderer: &mut GlesRenderer) {
    if let Err(e) = renderer.cleanup_texture_cache() {
        warn!("can't free the last screen's texture: {e}");
    }
}

/// The GPU a headless app_server draws on, as its render node: the one
/// named (`OLO_RENDER_NODE`); else the GPU the computer started on,
/// which is the one the person's desktop draws on (programs move
/// between an agent's screen and theirs with their buffers); else the
/// first there is. It was the first by number whatever it was: on a
/// computer whose second card's driver happened to come up first, every
/// agent's screen would have drawn on that card and kept it awake.
pub(crate) fn render_node() -> Option<std::path::PathBuf> {
    if let Ok(p) = std::env::var("OLO_RENDER_NODE") {
        return Some(p.into());
    }
    if let Some(node) = boot_gpu_node(std::path::Path::new("/sys")) {
        return Some(node);
    }
    let mut nodes: Vec<_> = std::fs::read_dir("/dev/dri").ok()?.flatten().map(|e| e.path()).filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("renderD"))).collect();
    nodes.sort();
    nodes.into_iter().next()
}

/// The render node of the boot GPU or the rendering preference,
/// if it is known and has one.
fn boot_gpu_node(sys: &std::path::Path) -> Option<std::path::PathBuf> {
    olo_boot_gpu::started_on(sys)?.gpu.render_node()
}

/// "2560x1600,1920x1080" → one size per screen; nothing usable → one 2560×1600.
fn parse_sizes(arg: Option<&str>) -> Vec<(i32, i32)> {
    let sizes: Vec<(i32, i32)> = arg
        .unwrap_or_default()
        .split(',')
        .filter_map(|s| s.split_once('x'))
        .filter_map(|(w, h)| Some((w.trim().parse().ok()?, h.trim().parse().ok()?)))
        .filter(|&(w, h): &(i32, i32)| w > 0 && h > 0)
        .collect();
    if sizes.is_empty() { vec![(2560, 1600)] } else { sizes }
}

/// The modes a screen of `size` offers: its own at 60 and 120 Hz, then
/// common smaller sizes at 60 Hz.
fn modes_for((w, h): (i32, i32)) -> Vec<Mode> {
    let mut modes = vec![Mode { size: (w, h).into(), refresh: 60_000 }, Mode { size: (w, h).into(), refresh: 120_000 }];
    for (mw, mh) in [(1920, 1200), (1920, 1080), (1680, 1050), (1280, 800), (1280, 720)] {
        if mw < w && mh <= h {
            modes.push(Mode { size: (mw, mh).into(), refresh: 60_000 });
        }
    }
    modes
}

/// The variable that says where a headless app_server and the programs
/// on it draw: "software" (Mesa's own drawing on the processors: its
/// llvmpipe for app_server and GL programs, lavapipe for the kit's
/// Vulkan), anything else or unset the GPU. A test desktop draws in
/// software (`tools/dev/tsession` sets it, with what makes Mesa's
/// programs follow; `TSESSION_GPU=1` for a check of the GPU itself):
/// what tests draw then touches the person's GPU not at all. A push's
/// live lint, a dozen desktops drawing at once on the GPU the person's
/// desktop draws on, froze that desktop and restarted its programs
/// fifteen times on 2026-11-20 (`gpu_priority`); and at the ordinary
/// priority it would still take the GPU's turns from them. On the
/// processors, tests are ordinary work, which the desktop's realtime
/// threads never wait for. An agent's screen stays on the GPU: programs
/// are moved between it and the person's screen with their GPU buffers.
pub const RENDERER_ENV: &str = "OLO_HEADLESS_RENDERER";

/// The EGL display a headless app_server draws on, and the GPU's render
/// node where that is a GPU's (None: in software, `RENDERER_ENV`).
fn headless_display() -> Result<(EGLDisplay, Option<std::path::PathBuf>), String> {
    let asked = std::env::var(RENDERER_ENV).as_deref() == Ok("software");
    // A computer with no GPU draws in software without being told: a
    // server, where an agent's screens are the only desktops there are
    // (a Rex host's own Agent Screens; the README's pictures taken on a
    // dev server). It refused before ("no GPU render node in /dev/dri")
    // unless whoever started it knew to set the variable.
    let node = if asked { None } else { render_node() };
    let Some(node) = node else {
        if !asked {
            info!("no GPU render node in /dev/dri: drawing in software");
        }
        let device = EGLDevice::enumerate().map_err(|e| format!("no EGL devices: {e}"))?.find(EGLDevice::is_software).ok_or("Mesa's software EGL device isn't here (mesa-dri-drivers)")?;
        // SAFETY: the display keeps the device it was made from.
        let egl = unsafe { EGLDisplay::new(device) }.map_err(|e| format!("the software EGL display: {e}"))?;
        return Ok((egl, None));
    };
    let file = OpenOptions::new().read(true).write(true).open(&node).map_err(|e| format!("cannot open render node {}: {e}", node.display()))?;
    let gbm = GbmDevice::new(file).map_err(|e| format!("gbm device: {e}"))?;
    // SAFETY: the gbm device outlives the display (moved into it).
    let egl = unsafe { EGLDisplay::new(gbm) }.map_err(|e| format!("EGL display: {e}"))?;
    Ok((egl, Some(node)))
}

pub fn run_headless(size_arg: Option<&str>, running: std::sync::Arc<std::sync::atomic::AtomicBool>) -> ExitCode {
    // An Agent Screen can outlive its runtime folder. Hold the original
    // lock file so a replacement on this display cannot reuse its inode.
    let screen_lock = (std::env::var_os("OLO_WAYLAND_FD").is_some() && olo_xdg::screen().is_some()).then(|| {
        use std::os::unix::fs::OpenOptionsExt;
        let path = olo_xdg::runtime_dir().join(format!("{}.lock", olo_xdg::display_name()));
        let lock = OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_NOFOLLOW).open(&path).ok();
        (path, lock)
    });
    // The timings count each picture drawn, a display's or a share's.
    let _ = smithay::backend::renderer::PHASE_HOOK.set(crate::render::add_part);
    let sizes = parse_sizes(size_arg);
    if let Ok(name) = std::env::var("OLO_INTERNAL_OUTPUT")
        && !name.is_empty()
    {
        let _ = INTERNAL_OUTPUT.set(name);
    }

    let mut event_loop = EventLoop::<AnvilState<HeadlessData>>::try_new().unwrap();
    let display = Display::new().unwrap();
    let display_handle = display.handle();

    let (egl, node) = match headless_display() {
        Ok(found) => found,
        Err(why) => {
            error!("{why}");
            return ExitCode::FAILURE;
        }
    };
    // A headless app_server (an agent's screen, a test session) draws at
    // the GPU's ordinary priority: never above the person's desktop
    // (it asked High once, as the person's does), and **never below
    // ordinary** (`gpu_priority`, which says why: a queue below is given
    // nothing while any ordinary one has work, and Intel's driver resets
    // the whole GPU when a job has waited five seconds to start).
    // `OLO_REALTIME=1`, to measure one as the person's: High.
    let priority = gpu_priority(std::env::var("OLO_REALTIME").as_deref() == Ok("1"));
    let context = EGLContext::new_with_priority(&egl, priority).expect("EGL context");
    // SAFETY: the context is current only on this thread.
    let mut renderer = unsafe { GlesRenderer::new(context) }.expect("GLES renderer");
    // (Asked for software and given a GPU, or the other way about, is
    // not what was asked: a test must not draw on the person's GPU
    // believing it doesn't.)
    if node.is_none() != renderer.is_software() {
        error!(software = renderer.is_software(), "the headless renderer isn't the kind asked for ({RENDERER_ENV})");
        return ExitCode::FAILURE;
    }
    if renderer.is_software() {
        // A private compositor test exercises the GPU's periodic pixel
        // without using the GPU. Only its own parent opts it in at startup.
        let test_warmup = std::env::var(RENDERER_ENV).as_deref() == Ok("software")
            && std::env::var("OLO_TEST_DESKTOP_ID").as_deref() == Ok("warm-pixel")
            && std::env::var("OLO_HEADLESS_TEST_WARMUP").is_ok_and(|pid| pid == std::os::unix::process::parent_id().to_string());
        if !test_warmup {
            crate::render::drawing_in_software();
        }
    }
    info!(?node, software = renderer.is_software(), "headless renderer ready");

    // The displays come this long after the start, one after another (a
    // test of what a real one sees: windows reconnecting before DRM has
    // found the displays).
    let late = std::env::var("OLO_HEADLESS_LATE_MS").ok().and_then(|v| v.parse::<u64>().ok()).filter(|&ms| ms > 0).map(Duration::from_millis);
    // The displays don't say who they are until this long after they're
    // found (a test of a monitor whose EDID comes late, as Apple's DCP
    // gives it after an upgrade: `display_identified`).
    let anonymous = std::env::var("OLO_HEADLESS_ANONYMOUS_MS").ok().and_then(|v| v.parse::<u64>().ok()).filter(|&ms| ms > 0).map(Duration::from_millis);
    let resizable = std::env::var("OLO_HEADLESS_RESIZE").as_deref() == Ok("1");
    let mut screens = Vec::new();
    for (i, &size) in sizes.iter().enumerate() {
        let modes = modes_for(size);
        let (make, model) = if anonymous.is_some() { ("Unknown", "Unknown") } else { ("Olo", "Headless") };
        // A panel to test display-aware drawing with: its size in
        // millimetres and its stripes' order, for every screen
        // (`OLO_HEADLESS_PANEL=530x300,rgb`, a 24" 1080p LCD's).
        let (mm, subpixel) = headless_panel();
        let output = Output::new(format!("HEADLESS-{}", i + 1), PhysicalProperties { size: mm.into(), subpixel, make: make.into(), model: model.into(), serial_number: i.to_string() });
        output.user_data().insert_if_missing(|| crate::desktop::DrmSubpixel(subpixel));
        // Its colours: what `OLO_HEADLESS_COLOR` pretends ("p3",
        // "p3-hdr"), for trying wide colour and HDR; else sRGB.
        if let Some((display, hdr)) = crate::color::simulated() {
            crate::color::init(&output, display, hdr);
        }
        // (Late, as DRM's come, for tests: `OLO_HEADLESS_LATE_MS`.)
        if late.is_none() {
            let global = output.create_global::<AnvilState<HeadlessData>>(&display_handle);
            output.user_data().insert_if_missing(|| crate::desktop::OutputGlobal(std::cell::RefCell::new(Some(global))));
        }
        for &m in &modes {
            output.add_mode(m);
        }
        output.change_current_state(Some(modes[0]), Some(Transform::Normal), None, Some((0, 0).into()));
        output.set_preferred(modes[0]);
        if resizable {
            output.user_data().insert_if_missing(|| Resizable { presets: modes });
        }
        let buffer_size: Size<i32, Buffer> = size.into();
        let target: GlesTexture = renderer.create_buffer(Fourcc::Abgr8888, buffer_size).expect("offscreen buffer");
        screens.push(Screen::new(output, target, false));
    }

    // Feedback naming the render node: Mesa's EGL finds the GPU through it
    // (without, GL clients fall back to software rendering). In software
    // there is no global at all: clients draw on the processors too and
    // hand in memory (wl_shm).
    let mut dmabuf_state = DmabufState::new();
    let dmabuf_global = node.as_ref().map(|node| {
        let formats = renderer.dmabuf_formats();
        let feedback = smithay::backend::drm::DrmNode::from_path(node).ok().and_then(|n| smithay::wayland::dmabuf::DmabufFeedbackBuilder::new(n.dev_id(), formats.clone()).build().ok());
        match &feedback {
            Some(f) => dmabuf_state.create_global_with_default_feedback::<AnvilState<HeadlessData>>(&display_handle, f),
            None => dmabuf_state.create_global::<AnvilState<HeadlessData>>(&display_handle, formats),
        }
    });

    let dmabuf_checks = node.as_ref().map(|node| {
        let (checked, answers) = smithay::reexports::calloop::channel::channel();
        let checks = crate::dmabuf_check::Checks::new(renderer.egl_context().display().clone(), Some(node.clone()), checked);
        event_loop
            .handle()
            .insert_source(answers, |event, _, state: &mut AnvilState<HeadlessData>| {
                use crate::dmabuf_check::Answer;
                match event {
                    smithay::reexports::calloop::channel::Event::Msg(Answer::Checked { id, ok }) => {
                        if let Some((dmabuf, notifier, gate)) = state.backend_data.dmabuf_checks.as_mut().and_then(|checks| checks.finish(id)) {
                            state.dmabuf_checked(dmabuf, notifier, ok, Some(gate));
                        }
                    }
                    smithay::reexports::calloop::channel::Event::Msg(Answer::Bind) => {
                        let data = &mut state.backend_data;
                        let Some(checks) = data.dmabuf_checks.as_mut() else { return };
                        checks.bind_renderer(|| {
                            let _ = smithay::backend::renderer::Renderer::cleanup_texture_cache(&mut data.renderer);
                            let _ = data.renderer.with_context(|gl| unsafe { gl.Finish() });
                        });
                    }
                    smithay::reexports::calloop::channel::Event::Closed => {}
                }
            })
            .expect("dmabuf checks");
        checks
    });

    // Screen captures draw into dmabufs of what this GPU renders.
    let capture_dma =
        node.as_ref().and_then(|node| smithay::backend::drm::DrmNode::from_path(node).ok()).and_then(|n| crate::capture::dma_constraints(n, renderer.egl_context().dmabuf_render_formats()));
    let outputs: Vec<Output> = screens.iter().map(|s| s.output.clone()).collect();
    let data = HeadlessData { renderer, screens, dmabuf_state: (dmabuf_state, dmabuf_global), dmabuf_checks, handle: event_loop.handle(), frame_timer: None, in_frames: false };
    let mut state = match AnvilState::init(display, event_loop.handle(), data, true, running) {
        Ok(state) => state,
        Err(why) => {
            error!("{why}");
            return ExitCode::FAILURE;
        }
    };
    state.sensors = crate::sensors::Sensors::stand_in();
    if state.sensors.reads() {
        state.listen_to_sensors();
    }
    state.captures.dma = capture_dma;
    let shm_formats = state.backend_data.renderer.shm_formats();
    state.shm_state.update_formats(shm_formats);
    match late {
        None => {
            for output in &outputs {
                add_output(&mut state, output);
            }
            state.displays_changed();
        }
        Some(after) => {
            for (i, output) in outputs.iter().enumerate() {
                let output = output.clone();
                let _ = event_loop.handle().insert_source(Timer::from_duration(after * (i as u32 + 1)), move |_, _, state| {
                    let global = output.create_global::<AnvilState<HeadlessData>>(&state.display_handle);
                    output.user_data().insert_if_missing(|| crate::desktop::OutputGlobal(std::cell::RefCell::new(Some(global))));
                    info!(output = output.name(), "headless display added late");
                    add_output(state, &output);
                    state.displays_changed();
                    TimeoutAction::Drop
                });
            }
        }
    }

    // A touch screen on the seat (`OLO_HEADLESS_TOUCH`: "0" at once, or
    // after that many ms, as libinput finds a real one seconds after
    // app_server starts): programs then ask for touches (wl_touch), and an
    // upgrade's replay of them is tried as on the ThinkPad.
    if let Some(ms) = std::env::var("OLO_HEADLESS_TOUCH").ok().and_then(|v| v.parse::<u64>().ok()) {
        let _ = event_loop.handle().insert_source(Timer::from_duration(Duration::from_millis(ms)), |_, _, state| {
            if state.seat.get_touch().is_none() {
                state.seat.add_touch();
                info!("headless touch screen added");
            }
            TimeoutAction::Drop
        });
    }

    // A named fixture also tells Preferences which displays take touch.
    // The numeric value above keeps the old seat-only fixture.
    if let Ok(named) = std::env::var("OLO_HEADLESS_TOUCH") {
        for name in named.split(',') {
            if outputs.iter().any(|output| output.name() == name) {
                state.touch_screen_added(name, Some(name.to_owned()), 0);
            }
        }
    }

    // A pen tablet on the seat (`OLO_HEADLESS_TABLET`), as the ThinkPad's
    // screen has: programs bind it and keep a cursor of their own for it,
    // and an upgrade tells them it went (it comes again from the next
    // app_server).
    if std::env::var_os("OLO_HEADLESS_TABLET").is_some() {
        use smithay::input::tablet::{TabletDescriptor, TabletSeatTrait as _};
        let dh = state.display_handle.clone();
        state.seat.tablet_seat().add_wp_tablet(&dh, &TabletDescriptor { name: "Headless Pen".into(), usb_id: None, syspath: None });
        info!("headless pen tablet added");
    }

    // Each screen draws at its mode's rate, on time (`frames_due`).
    schedule_frames(&mut state.backend_data, std::time::Instant::now());

    info!("Initialization completed, starting the main loop.");
    let mut status = ExitCode::SUCCESS;
    let mut readbacks = Readbacks::default();
    let mut fences = crate::udev::CaptureFences::default();
    while state.running.load(Ordering::SeqCst) {
        let timeout = readbacks.timeout(fences.timeout(state.loop_timeout()));
        if let Err(err) = event_loop.dispatch(Some(timeout), &mut state) {
            if state.running.swap(false, Ordering::SeqCst) {
                error!(%err, "the headless event loop failed");
                status = ExitCode::FAILURE;
            }
            break;
        }
        let start = std::time::Instant::now();
        state.space.refresh();
        state.popups.cleanup();
        state.timings.phase("space refresh", start);
        if !readbacks.0.is_empty() {
            let t = std::time::Instant::now();
            if readbacks.finish(&state.handle, &mut state.backend_data.renderer, &mut state.ipc) {
                state.timings.phase("screenshot read back", t);
            }
        }
        let t = std::time::Instant::now();
        state.tick();
        state.timings.phase("tick", t);
        state.timings.handled(|| "tick".into(), start);
        let mut shots = Vec::new();
        // Remote Desktop can add a screen after startup. Only look for
        // it while there are pictures to take.
        for i in 0..state.backend_data.screens.len() {
            if state.ipc.pending_screenshots.is_empty() {
                break;
            }
            let output = state.backend_data.screens[i].output.clone();
            for shot in state.ipc.take_shots(&output, |s| !s.reads_display()) {
                let source = crate::render::mirror_source(&output);
                let scene = source.as_ref().unwrap_or(&output);
                let color = state.desktop_color(scene);
                let mut overlays = twitcher_overlay(&mut state, scene);
                let locked = state.lock.locked();
                let pointer = state.pointer.current_location();
                // What is being dragged, under the pointer (on top).
                if let Some(icon) = state.dnd_icon.as_ref().filter(|i| smithay::utils::IsAlive::alive(&i.surface) && !locked) {
                    use smithay::backend::renderer::element::AsRenderElements;
                    let origin = state.space.output_geometry(scene).map(|g| g.loc).unwrap_or_default();
                    let scale = scene.current_scale().fractional_scale();
                    let at = (pointer - origin.to_f64() + icon.offset.to_f64()).to_physical(scale).to_i32_round();
                    let tree = smithay::desktop::space::SurfaceTree::from_surface(&icon.surface);
                    let dragged: Vec<crate::render::CustomRenderElements<GlesRenderer>> =
                        AsRenderElements::<GlesRenderer>::render_elements(&tree, &mut state.backend_data.renderer, at, scale.into(), 1.0);
                    overlays.splice(0..0, dragged);
                }
                let t = std::time::Instant::now();
                let pending = crate::screenshot::start::<_, GlesTexture>(
                    shot,
                    &mut state.backend_data.renderer,
                    &output,
                    &state.space,
                    overlays,
                    state.overview.as_ref(),
                    color,
                    locked,
                    (pointer, crate::cursor::pictured(&crate::saver::shown_cursor(&state.saver, &state.cursor_status))),
                );
                shots.push(pending);
                state.timings.phase("screenshot", t);
            }
        }
        readbacks.submit(&state.handle, &mut state.backend_data.renderer, &mut state.ipc, shots, crate::udev::shot_fence);
        crate::render::let_go_of_kept_target();
        for i in 0..state.backend_data.screens.len() {
            if !state.captures.pending() && !state.captures.has_cursors() {
                break;
            }
            let output = state.backend_data.screens[i].output.clone();
            let source = crate::render::mirror_source(&output);
            let scene = source.as_ref().unwrap_or(&output);
            // Like render_frame, wait for a desktop to draw. A mirror
            // uses its source's desktop even when it has none of its own.
            if state.space.output_geometry(scene).is_none() {
                continue;
            }
            let here = if source.is_none() && state.captures.pending() { state.capture_windows_on(scene, state.lock.locked()) } else { Vec::new() };
            let on_output = |id| here.contains(&id);
            if state.captures.pending() && state.captures.wanted(&output, on_output) {
                let desk = if state.captures.workspace_pending() { state.capture_desk(scene) } else { Default::default() };
                let color = state.desktop_color(scene);
                let locked = state.lock.locked();
                let shown = if locked { None } else { state.twitcher_entries() };
                let pointer = (state.pointer.current_location(), crate::saver::shown_cursor(&state.saver, &state.cursor_status));
                let now = state.clock.now().into();
                let (space, overview) = (&state.space, state.overview.as_ref());
                let parked = state.parked.0.borrow();
                // Only a plain, unrotated software display has the same
                // pixel layout and colours as the capture texture.
                let screen = &mut state.backend_data.screens[i];
                let available = (source.is_none()
                    && !locked
                    && state.backend_data.renderer.is_software()
                    && output.current_transform() == Transform::Normal
                    && matches!(crate::color::drawing(&output), crate::color::Drawing::Plain))
                .then_some((&screen.damage_tracker, &mut screen.target));
                state.captures.take_with_display(&mut state.backend_data.renderer, &output, now, on_output, available, |renderer, what, cursor| {
                    // A fitted share builds a separate picture and needs
                    // its own lock surface or desktop overlays.
                    let overlays = match what {
                        crate::capture::Target::Window(_) => Vec::new(),
                        crate::capture::Target::Workspace(i) if !locked && !desk.shows(i) => Vec::new(),
                        _ => overlay_elements(renderer, scene, space, &state.lock, &mut state.veil, &state.handle, &mut state.hints, &state.shared_windows, &mut state.twitcher, shown.as_ref()),
                    };
                    crate::capture::picture(renderer, &output, space, &parked, &desk, what, locked, || (overlays, overview, color, cursor.then_some((pointer.0, &pointer.1))))
                });
            }
            // The cursor, apart, for those following it.
            if state.captures.has_cursors()
                && let Some(area) = state.space.output_geometry(scene)
            {
                let status = crate::saver::shown_cursor(&state.saver, &state.cursor_status);
                let now = state.clock.now().into();
                let at = state.pointer.current_location();
                state.captures.cursors(&mut state.backend_data.renderer, &output, area.to_f64(), now, at, &status);
            }
        }
        // Include captures submitted this turn before the loop can sleep.
        fences.after_dispatch(&mut state);
        // Recording (finding flicker): what this turn left on screen.
        if let Some(name) = state.ipc.recording.as_ref().and_then(|r| r.output.as_ref()) {
            let output = state.backend_data.screens.iter().map(|s| &s.output).find(|o| *name == o.name()).cloned();
            if let Some(output) = output {
                let source = crate::render::mirror_source(&output);
                let scene = source.as_ref().unwrap_or(&output);
                let color = state.desktop_color(scene);
                let overlays = twitcher_overlay(&mut state, scene);
                let locked = state.lock.locked();
                let shot = crate::render::capture::<_, GlesTexture>(&mut state.backend_data.renderer, &output, &state.space, overlays, state.overview.as_ref(), color, locked);
                let more = match shot {
                    Ok(img) => state.ipc.recording.as_mut().is_some_and(|r| r.add(img)),
                    Err(e) => {
                        warn!(%e, "recording failed");
                        false
                    }
                };
                if !more {
                    state.ipc.recording = None;
                }
            } else {
                state.ipc.recording = None;
            }
        }
        let start = std::time::Instant::now();
        let _ = state.display_handle.flush_clients();
        state.timings.handled(|| "flushing to clients".into(), start);
    }
    if screen_lock.as_ref().is_none_or(|(path, lock)| {
        use std::os::unix::fs::MetadataExt;
        let Some(held) = lock.as_ref().and_then(|f| f.metadata().ok()) else { return false };
        held.is_file() && std::fs::symlink_metadata(path).is_ok_and(|current| (held.dev(), held.ino()) == (current.dev(), current.ino()))
    }) {
        state.save_layout();
        state.save_handover();
    }
    // The dmabuf worker ends while EGL is still up.
    if let Some(checks) = state.backend_data.dmabuf_checks.as_mut() {
        checks.stop();
    }
    status
}

/// Keyboard hints and Twitcher, if they are up, as elements for `output`
/// (or, while locked, the lock screen).
fn twitcher_overlay(state: &mut AnvilState<HeadlessData>, output: &Output) -> Vec<crate::render::CustomRenderElements<GlesRenderer>> {
    let shown = if state.lock.locked() { None } else { state.twitcher_entries() };
    overlay_elements(&mut state.backend_data.renderer, output, &state.space, &state.lock, &mut state.veil, &state.handle, &mut state.hints, &state.shared_windows, &mut state.twitcher, shown.as_ref())
}

#[allow(clippy::too_many_arguments)]
fn overlay_elements(
    renderer: &mut GlesRenderer,
    output: &Output,
    space: &smithay::desktop::Space<crate::shell::WindowElement>,
    lock: &crate::lock::Lock,
    veil: &mut Option<crate::veil::Veil>,
    handle: &LoopHandle<'static, AnvilState<HeadlessData>>,
    hints: &mut crate::hints::Hints,
    shared_windows: &[u64],
    twitcher: &mut crate::twitcher::Overlay,
    shown: Option<&crate::twitcher::Shown>,
) -> Vec<crate::render::CustomRenderElements<GlesRenderer>> {
    if lock.locked() {
        // (Never the veil over the lock screen, nor after it.)
        *veil = None;
        return crate::lock::elements(lock, renderer, output);
    }
    let geo = space.output_geometry(output).unwrap_or_default();
    let scale = output.current_scale().fractional_scale();
    // "Upgrading Olo", in front of all, while a restart's windows come back.
    let (displays, back) = (space.outputs().filter(|o| o.current_mode().is_some()).count(), space.elements().count());
    let shell = crate::veil::shell_up(space);
    let (mut out, again) = crate::veil::frame(veil, false, displays, back, shell, renderer, output);
    if again {
        let _ = handle.insert_source(smithay::reexports::calloop::timer::Timer::immediate(), |_, _, state| {
            state.backend_data.wake(None);
            smithay::reexports::calloop::timer::TimeoutAction::Drop
        });
    }
    out.extend(hints.elements(renderer, geo, scale).into_iter().map(crate::render::CustomRenderElements::Overlay));
    out.extend(crate::private::shared_rings(output, space, shared_windows).into_iter().map(crate::render::CustomRenderElements::Warm));
    if let Some(shown) = shown {
        out.extend(twitcher.elements(renderer, shown, &output.name(), geo.size, scale).into_iter().map(crate::render::CustomRenderElements::Overlay));
    }
    out
}

/// Put `output` in the layout, as a DRM display is once found: its
/// resolution chosen in Preferences, its settings, its place.
fn add_output(state: &mut AnvilState<HeadlessData>, output: &Output) {
    if let Some(after) = std::env::var("OLO_HEADLESS_ANONYMOUS_MS").ok().and_then(|v| v.parse::<u64>().ok()).filter(|&ms| ms > 0) {
        let (output, serial) = (output.clone(), output.physical_properties().serial_number);
        let _ = state.handle.insert_source(Timer::from_duration(Duration::from_millis(after)), move |_, _, state| {
            state.display_identified(&output, "Olo".into(), "Headless".into(), serial.clone());
            TimeoutAction::Drop
        });
    }
    let saved = state.settings.display.config(&crate::desktop::display_key(output), &output.name()).and_then(|c| c.mode.clone());
    if let Some(m) = saved {
        let requested = Mode { size: (m.width, m.height).into(), refresh: m.refresh };
        // A resizable screen can also accept a size outside its presets.
        let mode = if state.backend_data.supports_mode(output, requested) { requested } else { crate::desktop::saved_resolution(&m, output.modes()).unwrap_or(requested) };
        if output.current_mode() != Some(mode)
            && let Err(e) = state.backend_data.set_mode(output, mode)
        {
            warn!(output = output.name(), "can't restore the saved mode: {e}");
        }
    }
    state.apply_output_settings(output);
    if let Err(e) = state.apply_color(output) {
        warn!(output = output.name(), "colors: {e}");
    }
    state.space.map_output(output, (0, 0));
    crate::shell::fixup_positions(&mut state.space, &state.settings.display, state.pointer.current_location());
    state.apply_mirroring();
}

/// Each screen draws at its mode's rate, on time; one that found nothing
/// new for `render::IDLE_FRAMES` rests, looking after `render::rest_for`
/// until woken (`Backend::wake`). The timer wakes for whichever is due
/// next.
fn schedule_frames(data: &mut HeadlessData, at: std::time::Instant) {
    let token = data.handle.insert_source(Timer::from_deadline(at), move |_, _, state| {
        state.backend_data.frame_timer = None;
        let next = frames_due(state);
        schedule_frames(&mut state.backend_data, next);
        TimeoutAction::Drop
    });
    data.frame_timer = token.ok().map(|t| (t, at));
}

/// A timed commit can be blocked before it can wake the display.
/// Check even covered windows, their popups and subsurfaces. Leave
/// throttled callbacks and FIFO barriers to the usual repaint path.
fn waiting_for_frame(state: &AnvilState<HeadlessData>, output: &Output) -> bool {
    use smithay::{
        desktop::utils::with_surfaces_surface_tree,
        input::pointer::CursorImageStatus,
        wayland::{
            commit_timing::CommitTimerBarrierStateUserData,
            compositor::{SurfaceAttributes, SurfaceData},
            fifo::FifoBarrierCachedState,
        },
    };

    // A preview or share can show a window outside the space.
    if state.overview.is_some()
        || state.captures.live()
        || state.captures.pending()
        || !state.ipc.pending_screenshots.is_empty()
        || state.ipc.recording.is_some()
        || state.lock.locked()
        || state.veil.is_some()
        || state.snap.is_some()
        || !state.glides.is_empty()
        || state.round.is_some()
        || crate::wallpaper::coming(output)
        || crate::render::mirror_source(output).is_some()
    {
        return true;
    }
    let mut waiting = false;
    let mut check = |_: &wl_surface::WlSurface, states: &SurfaceData| {
        waiting = waiting
            || !states.cached_state.get::<SurfaceAttributes>().current().frame_callbacks.is_empty()
            || states.cached_state.get::<FifoBarrierCachedState>().current().barrier.is_some()
            || states.data_map.get::<CommitTimerBarrierStateUserData>().is_some_and(|timer| timer.lock().unwrap().next_deadline().is_some());
    };
    for window in state.space.elements() {
        window.with_surfaces(&mut check);
    }
    for layer in smithay::desktop::layer_map_for_output(output).layers() {
        layer.with_surfaces(&mut check);
    }
    if let CursorImageStatus::Surface(surface) = &state.cursor_status {
        with_surfaces_surface_tree(surface, &mut check);
    }
    if let Some(icon) = &state.dnd_icon {
        with_surfaces_surface_tree(&icon.surface, &mut check);
    }
    waiting
}

/// Draw the screens due; when the next is due.
fn frames_due(state: &mut AnvilState<HeadlessData>) -> std::time::Instant {
    let now = std::time::Instant::now();
    state.backend_data.in_frames = true;
    for i in 0..state.backend_data.screens.len() {
        let screen = &mut state.backend_data.screens[i];
        if screen.due > now + Duration::from_micros(500) {
            continue;
        }
        let frame = frame_time(&screen.output);
        // Late by more than a frame (a stall): start afresh.
        screen.due = if screen.due + frame < now { now + frame } else { screen.due + frame };
        // The GPU still on the last: this one waits for the next
        // tick (its damage kept, its clients' frames not yet done).
        if screen.drawn.as_ref().is_some_and(|s| !s.is_reached()) {
            tracing::debug!(output = screen.output.name(), "frame skipped: the GPU is still drawing the last one");
            continue;
        }
        let screen = &state.backend_data.screens[i];
        let awake = state.keeps_awake();
        // A wake always gets a full look. So does the safety check,
        // measured from the last full look, not the last timer tick.
        if screen.asleep
            && !awake
            && let Some(check) = screen.looked.map(|last| last + crate::render::IDLE_SAFETY)
            && check > now + Duration::from_micros(500)
            && let Some(delay) = crate::render::software_rest(&screen.output, || waiting_for_frame(state, &screen.output))
        {
            state.backend_data.screens[i].due = (now + delay).min(check);
            continue;
        }
        let screen = &mut state.backend_data.screens[i];
        let was_asleep = std::mem::replace(&mut screen.asleep, false);
        screen.looked = Some(now);
        let t = std::time::Instant::now();
        RESTING_LOOK.set(was_asleep);
        let rendered = render_frame(state, i, frame);
        state.timings.phase("look (whole)", t);
        for (name, took) in crate::render::take_parts() {
            state.timings.add(name, took);
        }
        let data = &mut state.backend_data;
        let screen = &mut data.screens[i];
        // A resize can replace the target in the same batch as a request
        // for its pixels. Read it only after a successful frame.
        for shot in state.ipc.take_shots(&screen.output, crate::screenshot::Shot::reads_display) {
            let img = match rendered {
                Some(_) => read_target(&mut data.renderer, &mut screen.target),
                None => Err("the display could not draw its picture".into()),
            };
            let hdr = matches!(crate::color::drawing(&screen.output), crate::color::Drawing::Hdr { .. });
            crate::screenshot::save_taken(&mut state.ipc, shot, img, screen.output.current_scale().fractional_scale(), state.white_point, hdr);
        }
        // (A resting look that found only the keep-warm pixel changed
        // rests on.)
        let output = screen.output.clone();
        // A disconnected output keeps its decoded picture. It cannot
        // upload any strips until it returns, so let it sleep meanwhile.
        let uploading = crate::wallpaper::coming(&output) && state.space.output_geometry(&output).is_some();
        let new = rendered == Some(true) && !(was_asleep && crate::render::warm_changed(&output)) || uploading || awake;
        screen.idle_frames = if new { 0 } else { screen.idle_frames.saturating_add(1) };
        if new && was_asleep {
            // Something changed without waking it (worth a wake): where.
            let damage = RESTING_DAMAGE.take();
            tracing::debug!(output = screen.output.name(), ?damage, "a resting display found something new at its look");
        }
        if screen.idle_frames >= crate::render::IDLE_FRAMES && crate::render::rests(false) {
            screen.asleep = true;
            screen.due = now + crate::render::rest_for();
        }
    }
    state.backend_data.in_frames = false;
    state.backend_data.screens.iter().map(|s| s.due).min().unwrap_or(now + Duration::from_millis(16))
}

thread_local! {
    /// The look being drawn is a resting display's, and what it found
    /// damaged (for the debug line saying what changed without a wake).
    static RESTING_LOOK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static RESTING_DAMAGE: std::cell::RefCell<Vec<smithay::utils::Rectangle<i32, smithay::utils::Physical>>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// A fence covers only the screenshots submitted in its own turn.
/// A stalled notification cannot delay another client's later batch.
#[derive(Default)]
pub(crate) struct Readbacks(Vec<crate::udev::ShotBatch<GlesMapping>>);

impl Readbacks {
    pub(crate) fn timeout(&self, idle: Duration) -> Duration {
        self.0.iter().fold(idle, |left, batch| batch.timeout(left))
    }

    pub(crate) fn submit<S: 'static>(
        &mut self,
        handle: &LoopHandle<'static, S>,
        renderer: &mut GlesRenderer,
        ipc: &mut crate::ipc::IpcState,
        shots: Vec<crate::screenshot::Pending<GlesMapping>>,
        fence: impl FnOnce(&mut GlesRenderer) -> Option<smithay::backend::renderer::sync::SyncPoint>,
    ) {
        if shots.is_empty() {
            return;
        }
        if let Some(sync) = fence(renderer) {
            let batch = crate::udev::ShotBatch::new(handle, renderer, shots, sync);
            if batch.ready() {
                batch.finish(handle, ipc, Some(renderer));
            } else {
                self.0.push(batch);
            }
        } else {
            for shot in shots {
                crate::screenshot::finish(ipc, renderer, shot);
            }
        }
    }

    pub(crate) fn finish<S: 'static>(&mut self, handle: &LoopHandle<'static, S>, renderer: &mut GlesRenderer, ipc: &mut crate::ipc::IpcState) -> bool {
        let before = self.0.len();
        for batch in self.0.extract_if(.., |batch| batch.ready()) {
            batch.finish(handle, ipc, Some(&mut *renderer));
        }
        self.0.len() != before
    }
}

/// What a resting look found damaged, kept for its debug line.
fn note_resting_damage(damage: Option<&Vec<smithay::utils::Rectangle<i32, smithay::utils::Physical>>>) {
    if RESTING_LOOK.get() {
        RESTING_DAMAGE.set(damage.cloned().unwrap_or_default());
    }
}

/// Whether the frame changed. None means there is no frame to read.
fn render_frame(state: &mut AnvilState<HeadlessData>, index: usize, frame: Duration) -> Option<bool> {
    let screen = state.backend_data.screens[index].output.clone();
    // Only the source of a mirror has a place in the desktop.
    let source = crate::render::mirror_source(&screen);
    let output = source.as_ref().unwrap_or(&screen);
    let area = state.space.output_geometry(output)?;
    let mirror = source.as_ref().map(|s| (s, crate::render::fit_outputs(&screen, s, &state.space)));
    let (start, name) = (std::time::Instant::now(), screen.name());
    let frame_target = mirror.is_none().then(|| state.backend_data.screens[index].presentation.target(state.clock.now(), frame));
    if let Some(frame_target) = frame_target {
        let t = std::time::Instant::now();
        state.pre_repaint(output, frame_target);
        // pre_repaint queued the clients' frame callbacks. Let them
        // draw the next frame while we draw and read back this one.
        // The usual flush still delivers the capture and presentation.
        if state.captures.pending() || !state.ipc.pending_screenshots.is_empty() || state.ipc.recording.is_some() {
            let _ = state.display_handle.flush_clients();
        }
        state.timings.phase("pre_repaint", t);
    }
    let desktop_color = state.desktop_color(output);
    let overlay = twitcher_overlay(state, output);
    let locked = state.lock.locked();
    // (Compared with the last frame only while someone watches.)
    let watched = mirror.is_none() && state.ipc.wanted(olo_protocol::EventKind::Painted);
    let pointer = if watched && !locked {
        let at = state.pointer.current_location();
        crate::cursor::pictured(&crate::saver::shown_cursor(&state.saver, &state.cursor_status))
            .filter(|_| area.to_f64().contains(at))
            .map(|icon| ((at - area.loc.to_f64()).to_physical(output.current_scale().fractional_scale()).to_i32_round(), icon))
    } else {
        None
    };
    crate::render::watch_content(watched);
    let data = &mut state.backend_data;
    let screen = &mut data.screens[index];
    let drawing = crate::color::drawing(&screen.output);
    screen.follow_scene(mirror, matches!(drawing, crate::color::Drawing::Hdr { .. }));
    let result = {
        let bind = std::time::Instant::now();
        let Ok(mut fb) = data.renderer.bind(&mut screen.target) else {
            warn!("cannot bind offscreen target");
            return None;
        };
        // (Binding should be nothing; when it isn't, the GPU was busy.)
        if bind.elapsed() > std::time::Duration::from_millis(4) {
            tracing::info!("slow frame on {name}: {:.1} ms binding the target", bind.elapsed().as_secs_f64() * 1e3);
        }
        if let Some(checks) = &data.dmabuf_checks {
            checks.frame_done();
        }
        match drawing {
            crate::color::Drawing::Plain => render_output(
                &screen.output,
                &state.space,
                overlay,
                &mut data.renderer,
                &mut fb,
                &mut screen.damage_tracker,
                // The single offscreen buffer always holds the last frame.
                1,
                state.overview.as_ref(),
                desktop_color,
                locked,
                mirror,
            )
            .map(|r| {
                note_resting_damage(r.damage);
                (r.damage.is_some(), r.sync, r.states)
            }),
            crate::color::Drawing::Sdr(target) => {
                data.renderer.set_color_target(Some(target));
                let r = render_output(&screen.output, &state.space, overlay, &mut data.renderer, &mut fb, &mut screen.damage_tracker, 1, state.overview.as_ref(), desktop_color, locked, mirror)
                    .map(|r| (r.damage.is_some(), r.sync, r.states));
                data.renderer.set_color_target(None);
                r
            }
            crate::color::Drawing::Hdr { blend, signal } => {
                drop(fb);
                // Keep the float buffer through a quarter turn. Allocating
                // a second one can fail even after GL deletes the first.
                let size = screen.output.current_mode()?.size;
                let transform = screen.output.current_transform();
                let scale = output.current_scale().fractional_scale();
                if screen.hdr.as_ref().is_none_or(|h| h.size() != size) {
                    screen.hdr = None;
                    free_textures(&mut data.renderer);
                    let Ok(t) = bound_target(&mut data.renderer, Fourcc::Abgr16161616f, (size.w, size.h).into()) else {
                        free_textures(&mut data.renderer);
                        warn!("no float buffer for HDR");
                        return None;
                    };
                    screen.hdr = Some(crate::color::HdrFrame::new(t, size, scale));
                }
                let hdr = screen.hdr.as_mut().expect("made above");
                hdr.set_scale(scale);
                let mode = OutputModeSource::Static { size, scale: scale.into(), transform };
                if hdr.tracker.mode() != &mode {
                    hdr.tracker = OutputDamageTracker::from_mode_source(mode);
                }
                data.renderer.set_color_target(Some(blend));
                let composed = match data.renderer.bind(&mut hdr.texture) {
                    Ok(mut fb) => render_output(&screen.output, &state.space, overlay, &mut data.renderer, &mut fb, &mut hdr.tracker, 1, state.overview.as_ref(), desktop_color, locked, mirror)
                        .map(|r| (r.damage.cloned(), r.states)),
                    Err(e) => Err(smithay::backend::renderer::damage::Error::Rendering(e)),
                };
                data.renderer.set_color_target(Some(signal));
                let out = composed.and_then(|(mut damage, states)| {
                    // Smithay reports damage in desktop coordinates. The
                    // signal pass needs the same regions in native pixels.
                    if transform != Transform::Normal
                        && let Some(rects) = &mut damage
                    {
                        let desktop = transform.transform_size(size);
                        for rect in rects {
                            *rect = transform.invert().transform_rect_in(*rect, &desktop);
                        }
                    }
                    hdr.drawn(damage.as_ref());
                    let element = hdr.element();
                    let mut fb = data.renderer.bind(&mut screen.target).map_err(smithay::backend::renderer::damage::Error::Rendering)?;
                    let r = screen.damage_tracker.render_output(&mut data.renderer, &mut fb, 1, &[element], smithay::backend::renderer::Color32F::BLACK)?;
                    Ok((damage.is_some(), r.sync, states))
                });
                data.renderer.set_color_target(None);
                out
            }
        }
    };
    let new = match (result, frame_target) {
        // Only the source can present its clients' frames and release
        // their FIFO barriers. The mirror waits on its own GPU work.
        (Ok((damaged, sync, _)), None) => {
            screen.drawn = Some(sync);
            Some(damaged)
        }
        (Ok((damaged, sync, states)), Some(frame_target)) => {
            // Moving the pointer on an empty desktop leaves the buffer unchanged.
            let seen = watched && (pointer != screen.pictured_pointer || damaged && crate::render::content_changed());
            screen.pictured_pointer = pointer;
            screen.drawn = Some(sync);
            // Without this every surface counts as off-screen and Smithay
            // throttles its frame callbacks to one a second.
            update_primary_scanout_output(&state.space, output, &state.dnd_icon, &state.cursor_status, &states);
            if damaged {
                let mut feedback = take_presentation_feedback(output, &state.space, &states);
                feedback.presented(frame_target, Refresh::fixed(frame), 0, wp_presentation_feedback::Kind::empty());
                // (A key or a click followed to the display: a screen with
                // no display shows a frame as it is drawn.)
                crate::state::felt_framed(&mut state.felt, &state.space, output);
                crate::state::felt_shown(&mut state.felt, output);
                let mut drawn = state.sight_drawn(output);
                drawn.confirm(&states);
                state.sight_presented(drawn, frame_target.into());
            }
            let t = std::time::Instant::now();
            state.post_repaint(output, None, &states);
            state.timings.phase("post_repaint", t);
            // Watchers take a picture now (Agent Screens' Live).
            if seen {
                state.ipc.broadcast(olo_protocol::Event::Painted { output: name.clone() });
            }
            Some(damaged)
        }
        (Err(e), _) => {
            warn!("headless render: {e:?}");
            None
        }
    };
    state.timings.frame(&name, start.elapsed());
    new
}

#[cfg(test)]
mod render_node_tests {
    /// A headless app_server draws on the card the computer started
    /// on, whichever card's driver took the lower number.
    #[test]
    fn the_boot_gpus_node_whatever_its_number() {
        let scratch = tempfile::tempdir().unwrap();
        let sys = scratch.path();
        let pci = sys.join("bus/pci/devices");
        let (first, second) = (pci.join("0000:00:02.0"), pci.join("0000:01:00.0"));
        for (dir, card, class, boot, node) in [(&first, "card1", "0x038000", None, "renderD129"), (&second, "card0", "0x030000", Some("0"), "renderD128")] {
            let card = sys.join("class/drm").join(card);
            std::fs::create_dir_all(&card).unwrap();
            std::fs::create_dir_all(dir.join("drm").join(node)).unwrap();
            std::os::unix::fs::symlink(dir, card.join("device")).unwrap();
            std::fs::write(dir.join("class"), class).unwrap();
            if let Some(boot) = boot {
                std::fs::write(dir.join("boot_vga"), boot).unwrap();
            }
        }
        assert_eq!(super::boot_gpu_node(sys), Some("/dev/dri/renderD129".into()));
        std::fs::write(sys.join("class/drm/card0/boot_display"), "1").unwrap();
        assert_eq!(super::boot_gpu_node(sys), Some("/dev/dri/renderD128".into()));
        // The boot card has no render node. Use the normal EGL fallback.
        std::fs::remove_dir(second.join("drm/renderD128")).unwrap();
        assert_eq!(super::boot_gpu_node(sys), None);
    }
}

#[cfg(test)]
mod gpu_timing {
    use smithay::{
        backend::{
            allocator::{Fourcc, gbm::GbmDevice},
            egl::{EGLContext, EGLDisplay},
            renderer::{
                Bind, Color32F, Frame, ImportMem, Offscreen, Renderer,
                gles::{GlesRenderer, GlesTexture},
            },
        },
        utils::{Buffer, Rectangle, Size, Transform},
    };
    use std::time::Instant;

    /// What putting small pictures (a tab's look) on the GPU costs: new
    /// textures against writing into one made before, with the GPU idle
    /// and busy drawing a full frame (`cargo test --release -p app_server
    /// gpu_upload_timing -- --ignored --nocapture`).
    #[test]
    #[ignore]
    fn gpu_upload_timing() {
        let node = super::render_node().expect("a render node");
        let file = std::fs::OpenOptions::new().read(true).write(true).open(&node).unwrap();
        let gbm = GbmDevice::new(file).unwrap();
        let egl = unsafe { EGLDisplay::new(gbm) }.unwrap();
        let context = EGLContext::new(&egl).unwrap();
        let mut r = unsafe { GlesRenderer::new(context) }.unwrap();
        let (w, h) = (147, 31);
        let data = vec![0x80u8; (w * h * 4) as usize];
        let size: Size<i32, Buffer> = (w, h).into();
        let screen: Size<i32, Buffer> = (3456, 2234).into();
        let mut target: GlesTexture = r.create_buffer(Fourcc::Abgr8888, screen).unwrap();
        let big = r.import_memory(&vec![0x40u8; (1600 * 1000 * 4) as usize], Fourcc::Abgr8888, (1600, 1000).into(), false).unwrap();
        let mut busy = |r: &mut GlesRenderer| {
            let mut fb = r.bind(&mut target).unwrap();
            let s = (3456, 2234).into();
            let mut f = r.render(&mut fb, s, Transform::Normal).unwrap();
            let all = Rectangle::from_size(s);
            f.clear(Color32F::new(0.2, 0.2, 0.2, 1.0), &[all]).unwrap();
            for _ in 0..20 {
                f.render_texture_from_to(&big, Rectangle::from_size((1600.0, 1000.0).into()), all, &[all], &[], Transform::Normal, 0.5, None, &[]).unwrap();
            }
            let _ = f.finish().unwrap();
        };
        let ms = |t: Instant| t.elapsed().as_secs_f64() * 1e3;
        let report = |what: &str, times: &mut Vec<f64>| {
            times.sort_by(f64::total_cmp);
            eprintln!("{what:40} median {:.3} ms, worst {:.3} ms", times[times.len() / 2], times[times.len() - 1]);
        };
        for gpu_busy in [false, true] {
            let mut fresh = Vec::new();
            let mut kept = Vec::new();
            let reused = r.import_memory(&data, Fourcc::Abgr8888, size, false).unwrap();
            let mut textures = Vec::new();
            for _ in 0..60 {
                if gpu_busy {
                    busy(&mut r);
                }
                let t = Instant::now();
                textures.push(r.import_memory(&data, Fourcc::Abgr8888, size, false).unwrap());
                fresh.push(ms(t));
                if textures.len() > 6 {
                    textures.remove(0);
                }
                if gpu_busy {
                    busy(&mut r);
                }
                let t = Instant::now();
                r.update_memory(&reused, &data, Rectangle::from_size(size)).unwrap();
                kept.push(ms(t));
            }
            let when = if gpu_busy { "GPU busy" } else { "GPU idle" };
            report(&format!("new texture, {when}"), &mut fresh);
            report(&format!("into one made before, {when}"), &mut kept);
        }
        let mut frames = Vec::new();
        for _ in 0..30 {
            let t = Instant::now();
            busy(&mut r);
            frames.push(ms(t));
        }
        report("a full frame's commands", &mut frames);
    }
}

/// `OLO_HEADLESS_PANEL`: "WxH" millimetres, then a stripe order (`rgb`,
/// `bgr`, `vrgb`, `vbgr`, `none`), for every headless screen.
fn headless_panel() -> ((i32, i32), Subpixel) {
    let Ok(v) = std::env::var("OLO_HEADLESS_PANEL") else {
        return ((0, 0), Subpixel::Unknown);
    };
    let mut parts = v.split(',');
    let mm = parts.next().and_then(|s| s.split_once('x')).and_then(|(w, h)| Some((w.trim().parse().ok()?, h.trim().parse().ok()?))).unwrap_or((0, 0));
    let subpixel = match parts.next().map(str::trim) {
        Some("rgb") => Subpixel::HorizontalRgb,
        Some("bgr") => Subpixel::HorizontalBgr,
        Some("vrgb") => Subpixel::VerticalRgb,
        Some("vbgr") => Subpixel::VerticalBgr,
        Some("none") => Subpixel::None,
        _ => Subpixel::Unknown,
    };
    (mm, subpixel)
}

/// A screen's buffer as it holds it (8 bits a channel, top row first).
fn read_target(renderer: &mut GlesRenderer, target: &mut GlesTexture) -> Result<image::RgbaImage, String> {
    use smithay::backend::renderer::{ExportMem, Texture};
    let size = target.size();
    let fb = renderer.bind(target).map_err(|e| e.to_string())?;
    let mapping = renderer.copy_framebuffer(&fb, smithay::utils::Rectangle::from_size(size), Fourcc::Abgr8888).map_err(|e| e.to_string())?;
    drop(fb);
    crate::render::offscreen_finish(renderer, crate::render::Readback { mapping, size: (size.w, size.h).into() })
}

#[cfg(test)]
mod gpu_priority_tests {
    use smithay::backend::egl::context::ContextPriority;

    /// A headless desktop never asks the GPU for less than the ordinary
    /// priority: below it a job can wait for as long as the GPU is busy,
    /// and the driver resets the GPU for everyone at five seconds.
    #[test]
    fn a_headless_desktop_never_asks_for_less_than_ordinary() {
        assert!(matches!(super::gpu_priority(false), ContextPriority::Medium));
        assert!(matches!(super::gpu_priority(true), ContextPriority::High));
    }
}

#[cfg(test)]
mod frame_time_tests {
    use super::*;

    #[test]
    fn a_faster_refresh_after_a_late_frame_keeps_presentation_times_in_order() {
        let mut clock = PresentationClock::default();
        // The 60 Hz frame started only 2 ms before the next deadline.
        let late = Time::from(Duration::from_millis(100));
        let first = clock.target(late, frame_time_at(60_000, false));
        let fast = frame_time_at(240_000, false);
        let next = clock.target(late + Duration::from_millis(2), fast);
        assert!(next > first, "presentation went from {first:?} to {next:?}");
        let later = late + Duration::from_millis(20);
        assert_eq!(clock.target(later, fast), later + fast);
    }

    /// A screen nobody sits at is drawn thirty times a second at the
    /// most. The person's screen draws at its mode's rate.
    #[test]
    fn an_agents_screen_is_never_drawn_faster_than_thirty() {
        let ms = |mhz, unattended| frame_time_at(mhz, unattended).as_micros();
        assert_eq!((ms(60_000, true), ms(120_000, true), ms(24_000, true)), (33_333, 33_333, 41_666));
        assert_eq!((ms(60_000, false), ms(120_000, false)), (16_666, 8_333));
        assert_eq!((ms(240_000, true), ms(240_000, false)), (33_333, 4_166));
    }
}
